// Copyright 2026 foundationdb-rs developers, https://github.com/foundationdb-rs/foundationdb-rs/graphs/contributors
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! Combinators that thread continuations.

use std::num::NonZeroUsize;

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
    pub(crate) fn new(inner: C, limit: NonZeroUsize) -> Self {
        let limit = limit.get();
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
        if self.returned >= self.limit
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
            if self.returned >= self.limit {
                self.last = Some(continuation.clone());
            }
        }
        Ok(result)
    }
}
