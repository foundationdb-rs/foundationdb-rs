// Copyright 2026 foundationdb-rs developers, https://github.com/foundationdb-rs/foundationdb-rs/graphs/contributors
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! Combinators that thread continuations.

use super::{Continuation, ContinuationError, Cursor, CursorResult, NoNextReason, Stopped};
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
                CursorResult::Next { value, .. } if !(self.predicate)(&value) => {}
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
            } => {
                if let Some(value) = (self.f)(value) {
                    Ok(CursorResult::Next {
                        value,
                        continuation,
                    })
                } else {
                    self.done = true;
                    Ok(CursorResult::exhausted())
                }
            }
            stop @ CursorResult::Stop { .. } => Ok(stop.map(|_| unreachable!())),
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
            // Only the continuation of the last item is needed.
            if self.limit != 0 && self.returned >= self.limit {
                self.last = Some(continuation.clone());
            }
        }
        Ok(result)
    }
}

/// Skips the first items of a cursor.
///
/// What is left to skip is part of the continuation: a page that stops before
/// the skip is done (on a budget or a row limit of the inner cursor) resumes
/// skipping where it stopped. The continuation nests the position of the inner
/// cursor and the count left to skip. The Record Layer drops the count when a
/// skip is interrupted, which loses it.
///
/// ```text
/// skip(3), with a budget stop in the middle of the skip:
/// page 1  inner: k1 k2 | stop      out: (nothing)  continuation Nested[At(k2), 1 left]
/// page 2  inner: k3 k4 k5 ...      out: k4 k5 ...  (k3 was the last one to skip)
/// ```
///
#[derive(Debug)]
pub struct Skip<C> {
    inner: C,
    remaining: u64,
}

impl<C: Cursor> Skip<C> {
    /// Builds the cursor resuming at `continuation`, skipping `count` items
    /// on a new scan ([`Continuation::Start`]); `make` builds the inner
    /// cursor from its own continuation.
    ///
    /// # Errors
    ///
    /// When `continuation` is not one of this cursor, or a builder fails.
    pub fn new(
        continuation: &Continuation,
        count: u64,
        make: impl FnOnce(&Continuation) -> Result<C, FdbBindingError>,
    ) -> Result<Self, FdbBindingError> {
        let (inner, remaining) = match continuation {
            Continuation::Start => (Continuation::Start, count),
            Continuation::End => (Continuation::End, 0),
            nested => {
                let [inner, remaining] = nested.unnest_array::<2>()?;
                let remaining = remaining
                    .position()
                    .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
                    .map(u64::from_be_bytes)
                    .ok_or_else(|| ContinuationError::new("malformed skip count"))?;
                (inner, remaining)
            }
        };
        Ok(Self {
            inner: make(&inner)?,
            remaining,
        })
    }

    fn wrap(&self, inner: Continuation) -> Continuation {
        if inner.is_end() {
            return Continuation::End;
        }
        Continuation::Nested(vec![
            inner,
            Continuation::At(self.remaining.to_be_bytes().to_vec()),
        ])
    }
}

impl<C> Cursor for Skip<C>
where
    C: Cursor + Send,
{
    type Item = C::Item;

    async fn next(&mut self) -> Result<CursorResult<C::Item>, FdbBindingError> {
        loop {
            match self.inner.next().await? {
                CursorResult::Next { .. } if self.remaining > 0 => self.remaining -= 1,
                CursorResult::Next {
                    value,
                    continuation,
                } => {
                    return Ok(CursorResult::Next {
                        value,
                        continuation: self.wrap(continuation),
                    });
                }
                CursorResult::Stop {
                    reason,
                    continuation,
                } => return Ok(CursorResult::stop(reason, self.wrap(continuation))),
            }
        }
    }
}

/// For each item of an outer cursor, the items of an inner cursor built from
/// it: index entry then record lookup, or one range per outer key.
///
/// The continuation nests the position of the outer cursor *before* the
/// current outer item, and the inner positions of the outer items the scan
/// stopped in, each with the identity of its outer item. On resume the outer
/// cursor is rebuilt from the first, and an outer item whose identity has an
/// inner position resumes its inner cursor there; any other outer item starts
/// its inner cursor from the beginning.
///
/// The identity, given by `identity(&item)`, matters when the scan spans
/// transactions: if the outer item was deleted in between, the outer cursor
/// returns another item first, and the inner position means nothing for it.
/// It must tell outer items apart (a primary key, an index entry), and not
/// depend on anything else: the continuation of a combined outer cursor also
/// holds the positions of its other children, it is no identity. An inner
/// position waits for its outer item until the outer cursor reaches it, across
/// pages: an outer item inserted before the current one is expanded, even over
/// several pages, then the current one resumes where it stopped. The position
/// of an outer item that was deleted waits until the scan ends.
///
/// An inner cursor that stops out-of-band stops the whole cursor: they usually
/// share the transaction budget.
///
/// ```text
/// outer:   p1 ------------- p2 ------------- p3
/// inner:   p1/a p1/b p1/c   p2/a p2/b        (none)
/// out:     p1/a p1/b p1/c   p2/a p2/b
///                                ^ stop here: continuation
///                                  Nested[ outer before p2,
///                                          [ (identity p2, At(p2/b)) ] ]
/// resume:  outer from before p2, p2 is recognized by its identity and its
///          inner cursor resumes after p2/b
/// ```
///
pub struct FlatMap<O: Cursor, I, F, D> {
    outer: O,
    make_inner: F,
    identity: D,
    /// The inner cursor of the current outer item, with its identity.
    inner: Option<(I, Vec<u8>)>,
    /// The outer position before the current outer item.
    outer_before: Continuation,
    /// The outer position after the current outer item.
    outer_after: Continuation,
    /// Inner positions waiting for their outer item, by identity.
    pending: Vec<(Vec<u8>, Continuation)>,
    stopped: Stopped,
}

impl<O, I, F, D> FlatMap<O, I, F, D>
where
    O: Cursor,
    F: FnMut(O::Item, &Continuation) -> Result<I, FdbBindingError>,
    D: Fn(&O::Item) -> Vec<u8>,
{
    /// Builds the cursor resuming at `continuation`.
    ///
    /// `make_outer` builds the outer cursor from its own continuation;
    /// `identity` names an outer item; `make_inner` builds the inner cursor
    /// of an outer item, from the inner continuation to resume at
    /// ([`Continuation::Start`] for a new item).
    ///
    /// # Errors
    ///
    /// When `continuation` is not one of this cursor, or a builder fails.
    pub fn new(
        continuation: &Continuation,
        make_outer: impl FnOnce(&Continuation) -> Result<O, FdbBindingError>,
        identity: D,
        make_inner: F,
    ) -> Result<Self, FdbBindingError> {
        let [outer_before, positions] = continuation.unnest_array::<2>()?;
        let pending = match positions {
            Continuation::Start | Continuation::End => Vec::new(),
            Continuation::Nested(entries) => entries
                .iter()
                .map(|entry| {
                    let [identity, inner] = entry.unnest_array::<2>()?;
                    match identity {
                        Continuation::At(identity) => Ok((identity, inner)),
                        _ => Err(ContinuationError::new("malformed outer item identity")),
                    }
                })
                .collect::<Result<_, ContinuationError>>()?,
            Continuation::At(_) => {
                return Err(ContinuationError::new("malformed inner positions").into());
            }
        };
        Ok(Self {
            outer: make_outer(&outer_before)?,
            make_inner,
            identity,
            inner: None,
            outer_after: outer_before.clone(),
            outer_before,
            pending,
            stopped: Stopped::exhausted_if(continuation.is_end()),
        })
    }
}

impl<O: Cursor, I, F, D> FlatMap<O, I, F, D> {
    /// The continuation at `outer`, with the current outer item at `inner`
    /// when there is one.
    fn nest(&self, outer: &Continuation, current: Option<(&[u8], &Continuation)>) -> Continuation {
        let entry = |identity: &[u8], inner: &Continuation| {
            Continuation::Nested(vec![Continuation::At(identity.to_vec()), inner.clone()])
        };
        let entries: Vec<Continuation> = current
            .into_iter()
            .map(|(identity, inner)| entry(identity, inner))
            .chain(
                self.pending
                    .iter()
                    .map(|(identity, inner)| entry(identity, inner)),
            )
            .collect();
        let positions = if entries.is_empty() {
            Continuation::Start
        } else {
            Continuation::Nested(entries)
        };
        Continuation::Nested(vec![outer.clone(), positions])
    }

    fn halt(&mut self, reason: NoNextReason, continuation: Continuation) -> CursorResult<I::Item>
    where
        I: Cursor,
    {
        self.stopped.stop(reason, continuation)
    }
}

impl<O, I, F, D> Cursor for FlatMap<O, I, F, D>
where
    O: Cursor + Send,
    O::Item: Send,
    I: Cursor + Send,
    F: FnMut(O::Item, &Continuation) -> Result<I, FdbBindingError> + Send,
    D: Fn(&O::Item) -> Vec<u8> + Send,
{
    type Item = I::Item;

    async fn next(&mut self) -> Result<CursorResult<I::Item>, FdbBindingError> {
        if let Some(stop) = self.stopped.replay() {
            return Ok(stop);
        }
        loop {
            if let Some((inner, identity)) = self.inner.as_mut() {
                match inner.next().await? {
                    CursorResult::Next {
                        value,
                        continuation,
                    } => {
                        let identity = identity.clone();
                        return Ok(CursorResult::Next {
                            value,
                            continuation: self
                                .nest(&self.outer_before, Some((&identity, &continuation))),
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
                        let identity = identity.clone();
                        let nested =
                            self.nest(&self.outer_before, Some((&identity, &continuation)));
                        return Ok(self.halt(reason, nested));
                    }
                }
            }
            match self.outer.next().await? {
                CursorResult::Next {
                    value,
                    continuation,
                } => {
                    // An inner position only belongs to the outer item it was
                    // taken in; any other item starts from the beginning.
                    let identity = (self.identity)(&value);
                    let resume = match self.pending.iter().position(|(id, _)| *id == identity) {
                        Some(index) => self.pending.remove(index).1,
                        None => Continuation::Start,
                    };
                    let inner = (self.make_inner)(value, &resume)?;
                    self.inner = Some((inner, identity));
                    self.outer_after = continuation;
                }
                CursorResult::Stop {
                    reason,
                    continuation,
                } => {
                    // Between two outer items: the inner positions still
                    // waiting for their outer item go on waiting.
                    let nested = self.nest(&continuation, None);
                    return Ok(self.halt(reason, nested));
                }
            }
        }
    }
}

/// The items of a first cursor, then those of a second one: several ranges
/// scanned as one.
///
/// ```text
/// first:   a1 a2 a3 | exhausted
/// second:              b1 b2 | exhausted
/// out:     a1 a2 a3 b1 b2  | exhausted
/// continuation: Nested[ first, second ]   (first is End once it is done)
/// ```
///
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
    ///
    /// # Errors
    ///
    /// When `continuation` is not one of this cursor, or a builder fails.
    pub fn new(
        continuation: &Continuation,
        make_first: impl FnOnce(&Continuation) -> Result<A, FdbBindingError>,
        make_second: G,
    ) -> Result<Self, FdbBindingError> {
        let [first, second] = continuation.unnest_array::<2>()?;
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
                        continuation: Continuation::Nested(vec![continuation, Continuation::Start]),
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
                        Continuation::Nested(vec![continuation, Continuation::Start]),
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
                continuation: Continuation::Nested(vec![Continuation::End, continuation]),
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
                Continuation::Nested(vec![Continuation::End, continuation]),
            ),
        })
    }
}
