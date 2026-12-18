// Copyright 2026 foundationdb-rs developers, https://github.com/foundationdb-rs/foundationdb-rs/graphs/contributors
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! Combinators that thread continuations.

use super::{Continuation, Cursor, CursorResult, NoNextReason};
use crate::FdbBindingError;

/// See [`CursorExt::map`](super::CursorExt::map).
#[derive(Debug)]
pub struct Map<C, F> {
    inner: C,
    f: F,
}

impl<C, F> Map<C, F> {
    pub(crate) fn new(inner: C, f: F) -> Self {
        Self { inner, f }
    }
}

impl<C, F, U> Cursor for Map<C, F>
where
    C: Cursor + Send,
    F: FnMut(C::Item) -> U + Send,
{
    type Item = U;

    async fn next(&mut self) -> Result<CursorResult<U>, FdbBindingError> {
        Ok(self.inner.next().await?.map(&mut self.f))
    }
}

/// See [`CursorExt::filter`](super::CursorExt::filter).
#[derive(Debug)]
pub struct Filter<C, F> {
    inner: C,
    predicate: F,
}

impl<C, F> Filter<C, F> {
    pub(crate) fn new(inner: C, predicate: F) -> Self {
        Self { inner, predicate }
    }
}

impl<C, F> Cursor for Filter<C, F>
where
    C: Cursor + Send,
    C::Item: Send,
    F: FnMut(&C::Item) -> bool + Send,
{
    type Item = C::Item;

    async fn next(&mut self) -> Result<CursorResult<C::Item>, FdbBindingError> {
        loop {
            match self.inner.next().await? {
                CursorResult::Next { value, .. } if !(self.predicate)(&value) => continue,
                result => return Ok(result),
            }
        }
    }
}

/// See [`CursorExt::map_while`](super::CursorExt::map_while).
#[derive(Debug)]
pub struct MapWhile<C, F> {
    inner: C,
    f: F,
    done: bool,
}

impl<C, F> MapWhile<C, F> {
    pub(crate) fn new(inner: C, f: F) -> Self {
        Self {
            inner,
            f,
            done: false,
        }
    }
}

impl<C, F, U> Cursor for MapWhile<C, F>
where
    C: Cursor + Send,
    F: FnMut(C::Item) -> Option<U> + Send,
{
    type Item = U;

    async fn next(&mut self) -> Result<CursorResult<U>, FdbBindingError> {
        if self.done {
            return Ok(CursorResult::exhausted());
        }
        match self.inner.next().await? {
            CursorResult::Next {
                value,
                continuation,
            } => match (self.f)(value) {
                Some(value) => Ok(CursorResult::Next {
                    value,
                    continuation,
                }),
                None => {
                    self.done = true;
                    Ok(CursorResult::exhausted())
                }
            },
            stop => Ok(stop.map(|_| unreachable!())),
        }
    }
}

/// See [`CursorExt::limit_rows`](super::CursorExt::limit_rows).
#[derive(Debug)]
pub struct LimitRows<C> {
    inner: C,
    limit: usize,
    returned: usize,
    last: Option<Continuation>,
}

impl<C> LimitRows<C> {
    pub(crate) fn new(inner: C, limit: usize) -> Self {
        Self {
            inner,
            limit,
            returned: 0,
            last: None,
        }
    }
}

impl<C> Cursor for LimitRows<C>
where
    C: Cursor + Send,
{
    type Item = C::Item;

    async fn next(&mut self) -> Result<CursorResult<C::Item>, FdbBindingError> {
        if self.limit != 0
            && self.returned >= self.limit
            && let Some(last) = &self.last
        {
            return Ok(CursorResult::stop(
                NoNextReason::ReturnLimitReached,
                last.clone(),
            ));
        }
        let result = self.inner.next().await?;
        if let CursorResult::Next { continuation, .. } = &result {
            self.returned += 1;
            self.last = Some(continuation.clone());
        }
        Ok(result)
    }
}

/// See [`CursorExt::skip`](super::CursorExt::skip).
#[derive(Debug)]
pub struct Skip<C> {
    inner: C,
    remaining: usize,
}

impl<C> Skip<C> {
    pub(crate) fn new(inner: C, count: usize) -> Self {
        Self {
            inner,
            remaining: count,
        }
    }
}

impl<C> Cursor for Skip<C>
where
    C: Cursor + Send,
{
    type Item = C::Item;

    async fn next(&mut self) -> Result<CursorResult<C::Item>, FdbBindingError> {
        loop {
            let result = self.inner.next().await?;
            if self.remaining > 0 && matches!(result, CursorResult::Next { .. }) {
                self.remaining -= 1;
                continue;
            }
            return Ok(result);
        }
    }
}

/// For each item of an outer cursor, the items of an inner cursor built from
/// it: index entry then record lookup, or one range per outer key.
///
/// The continuation nests the position of the outer cursor *before* the
/// current outer item, the continuation the outer cursor gave with that item
/// (its identity), and the position in its inner cursor. On resume the outer
/// cursor is rebuilt from the first, and the inner cursor of the outer item
/// that comes with the second is rebuilt from the third.
///
/// The identity matters when the scan spans transactions: if the outer item
/// was deleted in between, the outer cursor returns another item first, and
/// the inner position means nothing for it. Any other outer item starts its
/// inner cursor from the beginning, so nothing is lost. The position is kept
/// until the page ends: an outer item inserted before the current one is
/// expanded, then the current one resumes where it stopped.
///
/// An inner cursor that stops out-of-band stops the whole cursor: they usually
/// share the transaction budget.
pub struct FlatMap<O: Cursor, I, F> {
    outer: O,
    make_inner: F,
    inner: Option<I>,
    /// The outer position before the current outer item.
    outer_before: Continuation,
    /// The outer position after the current outer item.
    outer_after: Continuation,
    /// On resume: the continuation the outer cursor gave with the outer item
    /// the scan stopped in, and the inner position to resume that item from.
    resume: Option<(Continuation, Continuation)>,
    stopped: Option<(NoNextReason, Continuation)>,
}

impl<O, I, F> FlatMap<O, I, F>
where
    O: Cursor,
    F: FnMut(O::Item, &Continuation) -> Result<I, FdbBindingError>,
{
    /// Builds the cursor resuming at `continuation`.
    ///
    /// `make_outer` builds the outer cursor from its own continuation;
    /// `make_inner` builds the inner cursor of an outer item, from the inner
    /// continuation to resume at ([`Continuation::Start`] for a new item).
    pub fn new(
        continuation: &Continuation,
        make_outer: impl FnOnce(&Continuation) -> Result<O, FdbBindingError>,
        make_inner: F,
    ) -> Result<Self, FdbBindingError> {
        let [outer_before, outer_at, inner] =
            <[Continuation; 3]>::try_from(continuation.unnest(3)?)
                .expect("unnest returns the expected count");
        let stopped = continuation
            .is_end()
            .then_some((NoNextReason::SourceExhausted, Continuation::End));
        Ok(Self {
            outer: make_outer(&outer_before)?,
            make_inner,
            inner: None,
            outer_after: outer_before.clone(),
            outer_before,
            resume: (!inner.is_start()).then_some((outer_at, inner)),
            stopped,
        })
    }

    fn halt(&mut self, reason: NoNextReason, continuation: Continuation) -> CursorResult<I::Item>
    where
        I: Cursor,
    {
        let continuation = if reason.is_source_exhausted() {
            Continuation::End
        } else {
            continuation
        };
        self.stopped = Some((reason, continuation.clone()));
        CursorResult::stop(reason, continuation)
    }
}

impl<O, I, F> Cursor for FlatMap<O, I, F>
where
    O: Cursor + Send,
    O::Item: Send,
    I: Cursor + Send,
    F: FnMut(O::Item, &Continuation) -> Result<I, FdbBindingError> + Send,
{
    type Item = I::Item;

    async fn next(&mut self) -> Result<CursorResult<I::Item>, FdbBindingError> {
        if let Some((reason, continuation)) = &self.stopped {
            return Ok(CursorResult::stop(*reason, continuation.clone()));
        }
        loop {
            if let Some(inner) = self.inner.as_mut() {
                match inner.next().await? {
                    CursorResult::Next {
                        value,
                        continuation,
                    } => {
                        return Ok(CursorResult::Next {
                            value,
                            continuation: Continuation::nest(&[
                                &self.outer_before,
                                &self.outer_after,
                                &continuation,
                            ]),
                        });
                    }
                    CursorResult::Stop {
                        reason: NoNextReason::SourceExhausted,
                        ..
                    } => {
                        self.inner = None;
                        self.outer_before = self.outer_after.clone();
                    }
                    CursorResult::Stop {
                        reason,
                        continuation,
                    } => {
                        let nested = Continuation::nest(&[
                            &self.outer_before,
                            &self.outer_after,
                            &continuation,
                        ]);
                        return Ok(self.halt(reason, nested));
                    }
                }
            }
            match self.outer.next().await? {
                CursorResult::Next {
                    value,
                    continuation,
                } => {
                    // The inner position only belongs to the outer item it
                    // was taken in. Another item (the one it belonged to was
                    // deleted, or this one was inserted before it) starts
                    // from the beginning.
                    let resume = match self.resume.take() {
                        Some((at, inner)) if at == continuation => inner,
                        pending => {
                            self.resume = pending;
                            Continuation::Start
                        }
                    };
                    self.inner = Some((self.make_inner)(value, &resume)?);
                    self.outer_after = continuation;
                }
                CursorResult::Stop {
                    reason,
                    continuation,
                } => {
                    // Between two outer items. An inner position that is
                    // still waiting for its outer item goes on waiting.
                    let (at, inner) = self.resume.take().unwrap_or_default();
                    let nested = Continuation::nest(&[&continuation, &at, &inner]);
                    return Ok(self.halt(reason, nested));
                }
            }
        }
    }
}

/// The items of a first cursor, then those of a second one: several ranges
/// scanned as one.
///
/// The second cursor is only built once the first one is exhausted. A stop of
/// the first one for any other reason stops the concatenation.
pub struct Concat<A, B, G> {
    first: Option<A>,
    second: Option<B>,
    make_second: Option<G>,
    resume_second: Continuation,
}

impl<A, B, G> Concat<A, B, G>
where
    A: Cursor,
    B: Cursor<Item = A::Item>,
    G: FnOnce(&Continuation) -> Result<B, FdbBindingError>,
{
    /// Builds the cursor resuming at `continuation`, with the builders of both
    /// cursors from their own continuation.
    pub fn new(
        continuation: &Continuation,
        make_first: impl FnOnce(&Continuation) -> Result<A, FdbBindingError>,
        make_second: G,
    ) -> Result<Self, FdbBindingError> {
        let [first, second] = <[Continuation; 2]>::try_from(continuation.unnest(2)?)
            .expect("unnest returns the expected count");
        let mut this = Self {
            first: None,
            second: None,
            make_second: Some(make_second),
            resume_second: second,
        };
        if first.is_end() {
            this.start_second()?;
        } else {
            this.first = Some(make_first(&first)?);
        }
        Ok(this)
    }

    fn start_second(&mut self) -> Result<(), FdbBindingError> {
        self.first = None;
        if let Some(make) = self.make_second.take() {
            self.second = Some(make(&self.resume_second)?);
        }
        Ok(())
    }
}

impl<A, B, G> Cursor for Concat<A, B, G>
where
    A: Cursor + Send,
    B: Cursor<Item = A::Item> + Send,
    G: FnOnce(&Continuation) -> Result<B, FdbBindingError> + Send,
{
    type Item = A::Item;

    async fn next(&mut self) -> Result<CursorResult<A::Item>, FdbBindingError> {
        if let Some(first) = self.first.as_mut() {
            match first.next().await? {
                CursorResult::Next {
                    value,
                    continuation,
                } => {
                    return Ok(CursorResult::Next {
                        value,
                        continuation: Continuation::nest(&[&continuation, &Continuation::Start]),
                    });
                }
                CursorResult::Stop {
                    reason: NoNextReason::SourceExhausted,
                    ..
                } => self.start_second()?,
                CursorResult::Stop {
                    reason,
                    continuation,
                } => {
                    return Ok(CursorResult::stop(
                        reason,
                        Continuation::nest(&[&continuation, &Continuation::Start]),
                    ));
                }
            }
        }
        let second = self
            .second
            .as_mut()
            .expect("the second cursor is built once the first one is exhausted");
        Ok(match second.next().await? {
            CursorResult::Next {
                value,
                continuation,
            } => CursorResult::Next {
                value,
                continuation: Continuation::nest(&[&Continuation::End, &continuation]),
            },
            CursorResult::Stop {
                reason: NoNextReason::SourceExhausted,
                ..
            } => CursorResult::exhausted(),
            CursorResult::Stop {
                reason,
                continuation,
            } => CursorResult::stop(
                reason,
                Continuation::nest(&[&Continuation::End, &continuation]),
            ),
        })
    }
}
