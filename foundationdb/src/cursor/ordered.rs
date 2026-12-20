// Copyright 2026 foundationdb-rs developers, https://github.com/foundationdb-rs/foundationdb-rs/graphs/contributors
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! Ordered merges of several cursors: union and intersection.
//!
//! Every child must return its items in the order of the comparison key (for
//! instance index entries of the same value, ordered by primary key). The
//! continuation nests one continuation per child, each one the position of the
//! last item *consumed* from that child: an item a child fetched but that was
//! not handed out yet is fetched again on resume.

use super::{Continuation, Cursor, CursorResult, NoNextReason, Stopped};
use crate::FdbBindingError;
use std::cmp::Ordering;

/// One child of a merge, with the item it fetched but did not hand out yet.
struct Child<C: Cursor> {
    cursor: C,
    head: Option<CursorResult<C::Item>>,
    /// The position of the last item consumed from this child.
    consumed: Continuation,
}

impl<C: Cursor + Send> Child<C> {
    async fn fill(&mut self) -> Result<(), FdbBindingError> {
        if self.head.is_none() {
            let head = self.cursor.next().await?;
            // A child can move without handing out an item (a filter, a skip,
            // an intersection skipping what does not match) and then stop
            // out-of-band: its stop continuation is past everything it read,
            // the last consumed item is not. Resuming from the latter would
            // read the same rows again, and stop at the same place, forever.
            // A head is only filled once the previous one was consumed, so the
            // stop continuation is where this child resumes.
            if let CursorResult::Stop {
                reason,
                continuation,
            } = &head
                && !reason.is_source_exhausted()
            {
                self.consumed = continuation.clone();
            }
            self.head = Some(head);
        }
        Ok(())
    }

    fn stop_reason(&self) -> Option<NoNextReason> {
        self.head.as_ref().and_then(CursorResult::reason)
    }

    /// Takes the head item, which must be an item, and records its position.
    fn consume(&mut self) -> C::Item {
        match self.head.take() {
            Some(CursorResult::Next {
                value,
                continuation,
            }) => {
                self.consumed = continuation;
                value
            }
            _ => unreachable!("only an item head is consumed"),
        }
    }

    fn key<K>(&self, key: &impl Fn(&C::Item) -> K) -> Option<K> {
        match &self.head {
            Some(CursorResult::Next { value, .. }) => Some(key(value)),
            _ => None,
        }
    }
}

fn build_children<C>(
    continuation: &Continuation,
    count: usize,
    mut make: impl FnMut(usize, &Continuation) -> Result<C, FdbBindingError>,
) -> Result<Vec<Child<C>>, FdbBindingError>
where
    C: Cursor,
{
    continuation
        .unnest(count)?
        .into_iter()
        .enumerate()
        .map(|(index, consumed)| {
            Ok(Child {
                cursor: make(index, &consumed)?,
                head: None,
                consumed,
            })
        })
        .collect()
}

fn nest_children<C: Cursor>(children: &[Child<C>]) -> Continuation {
    if children.iter().all(|child| child.consumed.is_end()) {
        return Continuation::End;
    }
    let positions: Vec<&Continuation> = children.iter().map(|child| &child.consumed).collect();
    Continuation::nest(&positions)
}

/// The ordered union of several cursors, without duplicates: items with equal
/// comparison keys are returned once (the item of the first child).
///
/// ```text
/// child 0:  1     3     5
/// child 1:     2  3        6
/// out:      1  2  3     5  6        3 comes once, from child 0
/// continuation: Nested[ last consumed of child 0, last consumed of child 1 ]
/// ```
///
///
/// It stops when every child is exhausted, or as soon as a child that is not
/// exhausted stops: without its next item the order cannot be kept. The
/// reason is then the strongest reason among the stopped children.
///
/// A child seen exhausted is recorded as [`End`](Continuation::End): rows
/// inserted into it before the next page are not read. Resuming it from its
/// last item instead could return a row behind what the union already
/// returned, out of order. The Record Layer's union does the same.
pub struct Union<C: Cursor, F> {
    children: Vec<Child<C>>,
    key: F,
    stopped: Stopped,
}

impl<C, F, K> Union<C, F>
where
    C: Cursor,
    F: Fn(&C::Item) -> K,
    K: Ord,
{
    /// Builds the union of `count` children resuming at `continuation`;
    /// `make(index, continuation)` builds child `index` from its own
    /// continuation.
    ///
    /// # Errors
    ///
    /// When `continuation` is not one of this cursor, or a builder fails.
    pub fn new(
        continuation: &Continuation,
        count: usize,
        make: impl FnMut(usize, &Continuation) -> Result<C, FdbBindingError>,
        key: F,
    ) -> Result<Self, FdbBindingError> {
        Ok(Self {
            children: build_children(continuation, count, make)?,
            key,
            stopped: Stopped::default(),
        })
    }
}

impl<C, F, K> Cursor for Union<C, F>
where
    C: Cursor + Send,
    C::Item: Send,
    F: Fn(&C::Item) -> K + Send,
    K: Ord + Send,
{
    type Item = C::Item;

    async fn next(&mut self) -> Result<CursorResult<C::Item>, FdbBindingError> {
        if let Some(stop) = self.stopped.replay() {
            return Ok(stop);
        }
        for child in &mut self.children {
            child.fill().await?;
            if child.stop_reason() == Some(NoNextReason::SourceExhausted) {
                child.consumed = Continuation::End;
            }
        }

        let strongest = self
            .children
            .iter()
            .filter_map(Child::stop_reason)
            .filter(|reason| !reason.is_source_exhausted())
            .max_by_key(|reason| reason.strength());
        let all_exhausted = self
            .children
            .iter()
            .all(|child| child.stop_reason() == Some(NoNextReason::SourceExhausted));
        if let Some(reason) = strongest.or(all_exhausted.then_some(NoNextReason::SourceExhausted)) {
            return Ok(self.stopped.stop(reason, nest_children(&self.children)));
        }

        // Every child has an item or is exhausted: take the smallest key,
        // and drop the items of the other children with the same key.
        let key = &self.key;
        let min = self
            .children
            .iter()
            .filter_map(|child| child.key(key))
            .min()
            .expect("at least one child has an item");
        let mut value = None;
        for child in &mut self.children {
            if child
                .key(key)
                .is_some_and(|k| k.cmp(&min) == Ordering::Equal)
            {
                let item = child.consume();
                value.get_or_insert(item);
            }
        }
        Ok(CursorResult::Next {
            value: value.expect("the child with the smallest key was consumed"),
            continuation: nest_children(&self.children),
        })
    }
}

/// The ordered intersection of several cursors: the items whose comparison key
/// every child returns (the item of the first child).
///
/// ```text
/// child 0:  1  2  3     5     7
/// child 1:     2     4  5  6  7
/// out:         2        5     7     the others are skipped
/// continuation: Nested[ last consumed of child 0, last consumed of child 1 ]
/// ```
///
///
/// It is exhausted as soon as one child is exhausted: nothing more can match.
/// Otherwise it stops when a child stops, with the reason of that child.
pub struct Intersection<C: Cursor, F> {
    children: Vec<Child<C>>,
    key: F,
    stopped: Stopped,
}

impl<C, F, K> Intersection<C, F>
where
    C: Cursor,
    F: Fn(&C::Item) -> K,
    K: Ord,
{
    /// Builds the intersection of `count` children resuming at `continuation`;
    /// `make(index, continuation)` builds child `index` from its own
    /// continuation.
    ///
    /// # Errors
    ///
    /// When `continuation` is not one of this cursor, or a builder fails.
    pub fn new(
        continuation: &Continuation,
        count: usize,
        make: impl FnMut(usize, &Continuation) -> Result<C, FdbBindingError>,
        key: F,
    ) -> Result<Self, FdbBindingError> {
        Ok(Self {
            children: build_children(continuation, count, make)?,
            key,
            stopped: Stopped::exhausted_if(continuation.is_end() || count == 0),
        })
    }
}

impl<C, F, K> Cursor for Intersection<C, F>
where
    C: Cursor + Send,
    C::Item: Send,
    F: Fn(&C::Item) -> K + Send,
    K: Ord + Send,
{
    type Item = C::Item;

    async fn next(&mut self) -> Result<CursorResult<C::Item>, FdbBindingError> {
        if let Some(stop) = self.stopped.replay() {
            return Ok(stop);
        }
        loop {
            for child in &mut self.children {
                child.fill().await?;
            }
            let reasons: Vec<NoNextReason> = self
                .children
                .iter()
                .filter_map(Child::stop_reason)
                .collect();
            if !reasons.is_empty() {
                let reason = if reasons.iter().any(|reason| reason.is_source_exhausted()) {
                    NoNextReason::SourceExhausted
                } else {
                    reasons
                        .into_iter()
                        .min_by_key(|reason| reason.strength())
                        .expect("not empty")
                };
                return Ok(self.stopped.stop(reason, nest_children(&self.children)));
            }

            let key = &self.key;
            let max = self
                .children
                .iter()
                .filter_map(|child| child.key(key))
                .max()
                .expect("every child has an item");
            let mut all_equal = true;
            for child in &mut self.children {
                if child
                    .key(key)
                    .is_some_and(|k| k.cmp(&max) == Ordering::Less)
                {
                    // Behind: this item cannot match, skip it.
                    child.consume();
                    all_equal = false;
                }
            }
            if all_equal {
                let mut value = None;
                for child in &mut self.children {
                    let item = child.consume();
                    value.get_or_insert(item);
                }
                return Ok(CursorResult::Next {
                    value: value.expect("at least one child"),
                    continuation: nest_children(&self.children),
                });
            }
        }
    }
}
