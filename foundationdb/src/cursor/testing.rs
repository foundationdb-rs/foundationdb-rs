// Copyright 2026 foundationdb-rs developers, https://github.com/foundationdb-rs/foundationdb-rs/graphs/contributors
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! Tools to test a cursor of your own: an in-memory leaf, a fault injector,
//! and [`assert_resumable`], which checks the contract of [`Cursor`].
//!
//! Enabled by the `cursor-testing` feature; meant for `dev-dependencies`.
//!
//! ```
//! # futures::executor::block_on(async {
//! use foundationdb::cursor::testing::{Faults, VecCursor, assert_resumable};
//! use foundationdb::cursor::{CursorExt, Continuation};
//!
//! // The pipeline under test, rebuilt from a continuation: here a filter over
//! // an in-memory leaf that the harness can stop anywhere.
//! assert_resumable(|continuation: &Continuation, faults: Faults| {
//!     let leaf = VecCursor::new(continuation, (0..20).collect::<Vec<u32>>())?;
//!     Ok(faults.wrap(leaf).filter(|n: &u32| n % 3 != 0))
//! })
//! .await;
//! # });
//! ```

use std::fmt::Debug;

use super::{
    Continuation, ContinuationCodec, ContinuationError, Cursor, CursorResult, DefaultCodec,
    NoNextReason, StickyStop,
};
use crate::FdbBindingError;

/// A leaf over the items of a `Vec`, resumable by position: the continuation
/// is the number of items already handed out.
///
/// ```text
/// items:  a   b   c   d
/// page 1: a   b  | stop       continuation At(2)
/// page 2:         c   d  | SourceExhausted
/// ```
///
#[derive(Debug)]
pub struct VecCursor<T> {
    items: std::vec::IntoIter<T>,
    position: u64,
    stopped: StickyStop,
}

impl<T> VecCursor<T> {
    /// A cursor over `items`, resuming at `continuation`.
    ///
    /// # Errors
    ///
    /// When `continuation` is not one of this cursor.
    pub fn new(continuation: &Continuation, items: Vec<T>) -> Result<Self, ContinuationError> {
        let mut iter = items.into_iter();
        let position = match continuation {
            Continuation::Start | Continuation::End => 0,
            Continuation::At(bytes) => {
                let position = <[u8; 8]>::try_from(bytes.as_slice())
                    .map(u64::from_be_bytes)
                    .map_err(|_| ContinuationError::new("malformed VecCursor position"))?;
                let skip = usize::try_from(position)
                    .map_err(|_| ContinuationError::new("VecCursor position out of range"))?;
                if skip > iter.len() {
                    return Err(ContinuationError::new("VecCursor position past the end"));
                }
                if skip > 0 {
                    iter.nth(skip - 1);
                }
                position
            }
            Continuation::Nested(_) => {
                return Err(ContinuationError::new(
                    "a VecCursor resumes from a position",
                ));
            }
        };
        Ok(Self {
            items: iter,
            position,
            stopped: StickyStop::exhausted_if(continuation.is_end()),
        })
    }
}

impl<T: Send> Cursor for VecCursor<T> {
    type Item = T;

    async fn next(&mut self) -> Result<CursorResult<T>, FdbBindingError> {
        if let Some(stop) = self.stopped.replay() {
            return Ok(stop);
        }
        Ok(match self.items.next() {
            Some(value) => {
                self.position += 1;
                CursorResult::Next {
                    value,
                    continuation: Continuation::At(self.position.to_be_bytes().to_vec()),
                }
            }
            None => self
                .stopped
                .stop(NoNextReason::SourceExhausted, Continuation::End),
        })
    }
}

/// Where the harness stops leaves: [`wrap`](Self::wrap) each leaf of the
/// cursor under test with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Faults {
    stop_after: Option<usize>,
    reason: NoNextReason,
}

impl Faults {
    /// No fault: leaves run to their end.
    #[must_use]
    pub fn none() -> Self {
        Self {
            stop_after: None,
            reason: NoNextReason::ScanLimitReached,
        }
    }

    /// Each leaf stops with `reason` after handing out `items` items (at
    /// least one: leaves keep their free first item, so a scan progresses).
    #[must_use]
    pub fn stop_after(items: usize, reason: NoNextReason) -> Self {
        Self {
            stop_after: Some(items.max(1)),
            reason,
        }
    }

    /// The leaf, stopped as this fault says.
    pub fn wrap<C: Cursor>(&self, leaf: C) -> StopAfter<C> {
        StopAfter {
            inner: leaf,
            faults: *self,
            returned: 0,
            last: None,
            stopped: StickyStop::new(),
        }
    }
}

/// A leaf stopped by [`Faults`], as a budget or a row limit would stop it.
#[derive(Debug)]
pub struct StopAfter<C> {
    inner: C,
    faults: Faults,
    returned: usize,
    last: Option<Continuation>,
    stopped: StickyStop,
}

impl<C: Cursor + Send> Cursor for StopAfter<C> {
    type Item = C::Item;

    async fn next(&mut self) -> Result<CursorResult<C::Item>, FdbBindingError> {
        if let Some(stop) = self.stopped.replay() {
            return Ok(stop);
        }
        if let (Some(limit), Some(last)) = (self.faults.stop_after, &self.last)
            && self.returned >= limit
        {
            let last = last.clone();
            return Ok(self.stopped.stop(self.faults.reason, last));
        }
        let result = self.inner.next().await?;
        match &result {
            CursorResult::Next { continuation, .. } => {
                self.returned += 1;
                self.last = Some(continuation.clone());
            }
            CursorResult::Stop {
                reason,
                continuation,
            } => {
                self.stopped.stop::<()>(*reason, continuation.clone());
            }
        }
        Ok(result)
    }
}

/// Every item until the stop, checking that the stop sticks.
async fn drain<C>(cursor: &mut C, what: &str) -> (Vec<C::Item>, NoNextReason, Continuation)
where
    C: Cursor,
    C::Item: Debug,
{
    let mut items = Vec::new();
    loop {
        match cursor.next().await {
            Ok(CursorResult::Next { value, .. }) => items.push(value),
            Ok(CursorResult::Stop {
                reason,
                continuation,
            }) => {
                assert_eq!(
                    reason.is_source_exhausted(),
                    continuation.is_end(),
                    "{what}: stopped by {reason:?} with {continuation:?}: End if and only if exhausted"
                );
                match cursor.next().await {
                    Ok(CursorResult::Stop {
                        reason: again,
                        continuation: again_at,
                    }) => assert!(
                        again == reason && again_at == continuation,
                        "{what}: the stop does not stick: {reason:?} at {continuation:?}, then {again:?} at {again_at:?}"
                    ),
                    other => panic!("{what}: the stop does not stick: {other:?} after {reason:?}"),
                }
                return (items, reason, continuation);
            }
            Err(error) => panic!("{what}: the cursor failed: {error:?}"),
        }
    }
}

fn through_token(continuation: &Continuation, what: &str) -> Continuation {
    let token = DefaultCodec.encode(continuation);
    match DefaultCodec.decode(&token) {
        Ok(decoded) => decoded,
        Err(error) => panic!("{what}: {continuation:?} does not round-trip: {error}"),
    }
}

/// Checks the contract of [`Cursor`] on the cursor `build(continuation,
/// faults)` builds, panicking with what went wrong:
///
/// 1. one pass from [`Continuation::Start`] ends with
///    [`SourceExhausted`](NoNextReason::SourceExhausted) and
///    [`Continuation::End`], and every stop sticks;
/// 2. resumed from [`Continuation::End`], it is exhausted at once;
/// 3. resumed from the continuation of any item, it returns exactly the items
///    after it;
/// 4. read page after page, with its leaves stopped by [`Faults`] after 1, 2,
///    3 and 5 items (an out-of-band stop, then a row limit), the pages put
///    together are the one pass, and every page returns an item or moves its
///    continuation.
///
/// Every continuation goes through the [`DefaultCodec`] before a resume.
/// `build` must give the same items for the same continuation every time, as
/// a scan of data that does not change does.
///
/// # Panics
///
/// When the cursor breaks the contract, or fails.
pub async fn assert_resumable<C, B>(mut build: B)
where
    C: Cursor,
    C::Item: PartialEq + Debug,
    B: FnMut(&Continuation, Faults) -> Result<C, FdbBindingError>,
{
    let mut make =
        |continuation: &Continuation, faults: Faults, what: &str| match build(continuation, faults)
        {
            Ok(cursor) => cursor,
            Err(error) => panic!("{what}: building from {continuation:?} failed: {error:?}"),
        };

    // 1. One pass, and the continuation of every item.
    let mut cursor = make(&Continuation::Start, Faults::none(), "one pass");
    let mut reference = Vec::new();
    let mut positions = Vec::new();
    loop {
        match cursor.next().await {
            Ok(CursorResult::Next {
                value,
                continuation,
            }) => {
                reference.push(value);
                positions.push(continuation);
            }
            Ok(CursorResult::Stop {
                reason,
                continuation,
            }) => {
                assert!(
                    reason.is_source_exhausted() && continuation.is_end(),
                    "one pass: stopped by {reason:?} at {continuation:?} without faults"
                );
                break;
            }
            Err(error) => panic!("one pass: the cursor failed: {error:?}"),
        }
    }

    // 2. Nothing after the end.
    let (items, reason, _) = drain(
        &mut make(&Continuation::End, Faults::none(), "from End"),
        "from End",
    )
    .await;
    assert!(
        items.is_empty() && reason.is_source_exhausted(),
        "from End: {items:?}, stopped by {reason:?}"
    );

    // 3. From every item.
    for (index, position) in positions.iter().enumerate() {
        let what = format!("resumed after item {index}");
        let position = through_token(position, &what);
        let (items, _, _) = drain(&mut make(&position, Faults::none(), &what), &what).await;
        assert!(
            items[..] == reference[index + 1..],
            "{what} ({position:?}): got {items:?}, expected {:?}",
            &reference[index + 1..]
        );
    }

    // 4. Page after page, leaves stopped by faults.
    let max_pages = 4 * (reference.len() + 4);
    for faults in [1, 2, 3, 5].into_iter().flat_map(|n| {
        [
            Faults::stop_after(n, NoNextReason::ScanLimitReached),
            Faults::stop_after(n, NoNextReason::ReturnLimitReached),
        ]
    }) {
        let mut token = Continuation::Start;
        let mut paged = Vec::new();
        for page in 0.. {
            let what = format!("page {page} with {faults:?}");
            assert!(
                page < max_pages,
                "{what}: no end after {max_pages} pages, at {token:?}"
            );
            let start = through_token(&token, &what);
            let (items, reason, continuation) =
                drain(&mut make(&start, faults, &what), &what).await;
            if items.is_empty() && !reason.is_source_exhausted() {
                assert!(
                    continuation != start,
                    "{what}: stopped by {reason:?} without an item and without moving from {start:?}"
                );
            }
            paged.extend(items);
            if reason.is_source_exhausted() {
                break;
            }
            token = continuation;
        }
        assert!(
            paged == reference,
            "pages with {faults:?}: got {paged:?}, expected {reference:?}"
        );
    }
}
