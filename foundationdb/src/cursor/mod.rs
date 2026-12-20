// Copyright 2026 foundationdb-rs developers, https://github.com/foundationdb-rs/foundationdb-rs/graphs/contributors
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! Resumable range scans: cursors with continuations and typed stop reasons.
//!
//! This is a port of the key-value part of the `FoundationDB` Record Layer
//! `RecordCursor`.
//!
//! A [`futures::Stream`] ends with `None`: it cannot say *why* it ended
//! nor *where* to resume. A [`Cursor`] answers both. Every call to
//! [`Cursor::next`] returns a [`CursorResult`], either an item with the
//! [`Continuation`] that resumes right after it, or a [`NoNextReason`] with the
//! continuation that resumes where the cursor stopped.
//!
//! # The three layers
//!
//! 1. [`KeyValueCursor`]: the leaf, a scan of a key range in one transaction.
//!    It stops on its own when the range is exhausted, when its row limit is
//!    reached, or when the [`ClientBudget`](crate::ClientBudget) of the
//!    transaction is spent (time, bytes, key-values fetched).
//! 2. Combinators ([`CursorExt`], [`FlatMap`], [`Concat`], [`Union`],
//!    [`Intersection`]) and [`Chained`] (skip scans): they thread the
//!    continuation of their children, so a filtered, mapped or merged scan is
//!    still resumable.
//! 3. [`ScanState`]: a scan that spans several transactions, with the loop in
//!    your code. The state lives outside [`Database::run`](crate::Database::run),
//!    the closure builds a cursor from it, returns a [`Page`], and the page is
//!    applied with [`ScanState::advance`] once the run (and so the commit)
//!    succeeded.
//!
//! A [`Continuation`] is a structured value; how it becomes a token is up to a
//! [`ContinuationCodec`], [`DefaultCodec`] unless you bring your own.
//!
//! Cursors nest like iterator adapters. Only the leaves read the database;
//! every node hands out items with a continuation that nests those of its
//! children, so the whole tree resumes from one token:
//!
//! ```text
//!                 FlatMap                 continuation:
//!                /       \                 Nested[ outer position,
//!            Union      KeyValueCursor             inner positions ]
//!           /     \     (built per outer item)
//!   KeyValueCursor  Filter                 Union: Nested[ child 0, child 1 ]
//!   (index A)       |                      leaf:  At(last key returned)
//!            KeyValueCursor
//!            (index B)
//! ```
//!
//! A scan over several transactions, one page each:
//!
//! ```text
//!   token = Start
//!   +--------- transaction 1 ---------+   +--------- transaction 2 ---------+
//!   | build the cursor from the token |   | build the cursor from the token |
//!   | read items until it stops       |-->| read items until it stops       |--> ...
//!   |   (budget, row limit, ...)      |   |                                 |
//!   | token = its continuation        |   | token = its continuation        |
//!   +---------------------------------+   +---------------------------------+
//!   until a stop with SourceExhausted (continuation End)
//! ```
//!
//! # Examples
//!
//! One runnable example per cursor, in `foundationdb/examples`, each paging
//! across transactions with resume tokens:
//!
//! | Example | Shows |
//! |---|---|
//! | `cursor_key_value.rs` | [`KeyValueCursor`]: row limit, key-value budget, reverse |
//! | `cursor_filter_map.rs` | [`CursorExt`]: `filter`, `map`, `map_while`, `limit_rows`, `into_stream` |
//! | `cursor_skip.rs` | [`Skip`]: an offset that survives a budget stop |
//! | `cursor_concat.rs` | [`Concat`]: one range, then another |
//! | `cursor_union.rs` | [`Union`]: OR of index ranges |
//! | `cursor_intersection.rs` | [`Intersection`]: AND of index ranges |
//! | `cursor_flat_map.rs` | [`FlatMap`]: outer rows, then the inner rows of each |
//! | `cursor_chained.rs` | [`Chained`]: distinct values by skip scan |
//! | `cursor_scan.rs` | [`ScanState`]: a scan and an exactly-once purge across transactions |
//! | `cursor_index.rs` | all of it: intersection, flat map, a custom [`ContinuationCodec`] |
//!
//! # Stop reasons
//!
//! [`SourceExhausted`](NoNextReason::SourceExhausted) and
//! [`ReturnLimitReached`](NoNextReason::ReturnLimitReached) are *in-band*: they
//! depend on the data and the query. The others are *out-of-band*: they depend
//! on the environment (how fast the cluster answered, how big the values were)
//! and mean "there may be more, resume from the continuation".
//!
//! ```text
//!   SourceExhausted     nothing left             in-band      continuation End
//!   ReturnLimitReached  row limit reached        in-band      resume from it
//!   TimeLimitReached    \
//!   ScanLimitReached     > ClientBudget spent    out-of-band  resume from it
//!   ByteLimitReached    /
//! ```
//!
//! Out-of-band limits come from the [`ClientBudget`](crate::ClientBudget) of the
//! transaction. Since usage is accounted per attempt, every cursor on the same
//! transaction draws from the same allowance. Each [`KeyValueCursor`] gets one
//! *free initial pass*: it always returns its first item before a budget can
//! stop it, so that a multi-transaction scan always makes progress.

mod chained;
mod combinators;
mod continuation;
mod kv;
mod ordered;
mod scan;

use std::future::Future;

use futures::Stream;

use crate::{BudgetKind, FdbBindingError};

pub use chained::Chained;
pub use combinators::{Concat, Filter, FlatMap, LimitRows, Map, MapWhile, Skip};
pub use continuation::{Continuation, ContinuationCodec, ContinuationError, DefaultCodec};
pub use kv::{CursorOptions, KeyValueCursor, KeyValueCursorBuilder};
pub use ordered::{Intersection, Union};
pub use scan::{Page, ScanError, ScanState};

/// Why a cursor stopped returning items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NoNextReason {
    /// In-band: there is nothing left. The continuation is
    /// [`Continuation::End`].
    SourceExhausted,
    /// In-band: the row limit of the cursor was reached.
    ReturnLimitReached,
    /// Out-of-band: the [time limit](crate::ClientBudget::time_limit) of the
    /// transaction budget was reached.
    TimeLimitReached,
    /// Out-of-band: the [key-value limit](crate::ClientBudget::max_keys_values_fetched)
    /// of the transaction budget was reached.
    ScanLimitReached,
    /// Out-of-band: the [bytes read](crate::ClientBudget::max_bytes_read) or
    /// [bytes written](crate::ClientBudget::max_bytes_written) limit of the
    /// transaction budget was reached.
    ByteLimitReached,
}

impl NoNextReason {
    /// `true` for [`SourceExhausted`](Self::SourceExhausted).
    #[must_use]
    pub fn is_source_exhausted(self) -> bool {
        self == NoNextReason::SourceExhausted
    }

    /// `true` for the reasons that depend on the environment rather than on the
    /// data: time, scan and byte limits.
    #[must_use]
    pub fn is_out_of_band(self) -> bool {
        matches!(
            self,
            NoNextReason::TimeLimitReached
                | NoNextReason::ScanLimitReached
                | NoNextReason::ByteLimitReached
        )
    }

    /// Strength used by [`Union`]: the reason that most constrains what can be
    /// returned next. Out-of-band beats return limit beats exhaustion.
    pub(crate) fn strength(self) -> u8 {
        match self {
            NoNextReason::SourceExhausted => 0,
            NoNextReason::ReturnLimitReached => 1,
            NoNextReason::TimeLimitReached => 2,
            NoNextReason::ScanLimitReached => 3,
            NoNextReason::ByteLimitReached => 4,
        }
    }
}

/// The out-of-band reason of an exceeded budget limit.
pub(crate) fn reason_of(kind: BudgetKind) -> NoNextReason {
    match kind {
        BudgetKind::Time => NoNextReason::TimeLimitReached,
        BudgetKind::KeysValuesFetched => NoNextReason::ScanLimitReached,
        BudgetKind::BytesRead | BudgetKind::BytesWritten => NoNextReason::ByteLimitReached,
    }
}

/// The stop of a cursor, which sticks: once set, every later call returns it.
#[derive(Debug, Default)]
pub(crate) struct Stopped(Option<(NoNextReason, Continuation)>);

impl Stopped {
    /// Already stopped as exhausted, when resuming from [`Continuation::End`].
    pub(crate) fn exhausted_if(end: bool) -> Self {
        Self(end.then_some((NoNextReason::SourceExhausted, Continuation::End)))
    }

    /// The stop to return again, if the cursor stopped.
    pub(crate) fn replay<T>(&self) -> Option<CursorResult<T>> {
        self.0
            .as_ref()
            .map(|(reason, continuation)| CursorResult::stop(*reason, continuation.clone()))
    }

    /// Records the stop and returns it. An exhausted stop carries
    /// [`Continuation::End`] whatever `continuation` is.
    pub(crate) fn stop<T>(
        &mut self,
        reason: NoNextReason,
        continuation: Continuation,
    ) -> CursorResult<T> {
        let continuation = if reason.is_source_exhausted() {
            Continuation::End
        } else {
            continuation
        };
        self.0 = Some((reason, continuation.clone()));
        CursorResult::stop(reason, continuation)
    }

    pub(crate) fn reason(&self) -> Option<NoNextReason> {
        self.0.as_ref().map(|(reason, _)| *reason)
    }

    pub(crate) fn continuation(&self) -> Option<&Continuation> {
        self.0.as_ref().map(|(_, continuation)| continuation)
    }
}

/// What a [`Cursor`] returns: an item, or the reason it stopped. Either way
/// with the continuation that resumes right after.
///
/// The cursors of this module keep the invariant of the Record Layer: a stop
/// carries [`Continuation::End`] if and only if its reason is
/// [`SourceExhausted`](NoNextReason::SourceExhausted). A cursor of your own
/// must keep it too; [`CursorResult::stop`] enforces half of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorResult<T> {
    /// An item, and the continuation that resumes right after it.
    Next {
        /// The item.
        value: T,
        /// Resumes right after `value`.
        continuation: Continuation,
    },
    /// The cursor stopped. It keeps returning this result.
    Stop {
        /// Why it stopped.
        reason: NoNextReason,
        /// Resumes where it stopped, [`Continuation::End`] when exhausted.
        continuation: Continuation,
    },
}

impl<T> CursorResult<T> {
    /// A stop because the source is exhausted.
    #[must_use]
    pub fn exhausted() -> Self {
        CursorResult::Stop {
            reason: NoNextReason::SourceExhausted,
            continuation: Continuation::End,
        }
    }

    /// A stop for `reason`, resuming at `continuation`.
    ///
    /// # Panics
    ///
    /// In debug builds, if `reason` is
    /// [`SourceExhausted`](NoNextReason::SourceExhausted) and `continuation` is
    /// not [`End`](Continuation::End), or the other way around. In release
    /// builds the exhausted reason forces [`End`](Continuation::End).
    #[must_use]
    pub fn stop(reason: NoNextReason, continuation: Continuation) -> Self {
        debug_assert_eq!(
            reason.is_source_exhausted(),
            continuation.is_end(),
            "a stop has an end continuation if and only if the source is exhausted"
        );
        if reason.is_source_exhausted() {
            return Self::exhausted();
        }
        CursorResult::Stop {
            reason,
            continuation,
        }
    }

    /// The continuation of this result.
    pub fn continuation(&self) -> &Continuation {
        match self {
            CursorResult::Next { continuation, .. } | CursorResult::Stop { continuation, .. } => {
                continuation
            }
        }
    }

    /// The stop reason, `None` for an item.
    pub fn reason(&self) -> Option<NoNextReason> {
        match self {
            CursorResult::Next { .. } => None,
            CursorResult::Stop { reason, .. } => Some(*reason),
        }
    }

    /// Maps the item, keeping the continuation.
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> CursorResult<U> {
        match self {
            CursorResult::Next {
                value,
                continuation,
            } => CursorResult::Next {
                value: f(value),
                continuation,
            },
            CursorResult::Stop {
                reason,
                continuation,
            } => CursorResult::Stop {
                reason,
                continuation,
            },
        }
    }
}

/// An asynchronous source of items that can say why it stopped and where to
/// resume.
///
/// Once a cursor returned [`CursorResult::Stop`], every later call returns the
/// same stop. The error type is [`FdbBindingError`], so `?` works inside a
/// [`Database::run`](crate::Database::run) closure, and a retryable
/// [`FdbError`](crate::FdbError) is still retried.
pub trait Cursor {
    /// The items.
    type Item;

    /// Returns the next item, or why there is none.
    fn next(
        &mut self,
    ) -> impl Future<Output = Result<CursorResult<Self::Item>, FdbBindingError>> + Send;
}

/// Combinators over any [`Cursor`]. They forward the continuation of the
/// cursor they wrap, so a resume needs the same pipeline rebuilt over a cursor
/// resumed from that continuation.
pub trait CursorExt: Cursor + Sized {
    /// Maps each item.
    fn map<U, F>(self, f: F) -> Map<Self, F>
    where
        F: FnMut(Self::Item) -> U,
    {
        Map::new(self, f)
    }

    /// Keeps the items matching `predicate`.
    ///
    /// The continuation still moves past the items that are filtered out, and
    /// an out-of-band stop can come before any item passed: check the reason,
    /// not only whether items came out.
    ///
    /// ```text
    /// inner:  k1    k2    k3    k4  | budget stop
    /// keep?:  no    yes   no    no  |
    /// out:          k2              | stop, continuation At(k4)
    /// ```
    ///
    fn filter<F>(self, predicate: F) -> Filter<Self, F>
    where
        F: FnMut(&Self::Item) -> bool,
    {
        Filter::new(self, predicate)
    }

    /// Maps items while `f` returns `Some`, then stops as
    /// [`SourceExhausted`](NoNextReason::SourceExhausted): the logical end of
    /// the scan was found.
    ///
    /// ```text
    /// inner:  k1    k2    k3    k4 ...
    /// f:      Some  Some  None
    /// out:    v1    v2    | SourceExhausted (continuation End)
    /// ```
    ///
    fn map_while<U, F>(self, f: F) -> MapWhile<Self, F>
    where
        F: FnMut(Self::Item) -> Option<U>,
    {
        MapWhile::new(self, f)
    }

    /// Stops with [`ReturnLimitReached`](NoNextReason::ReturnLimitReached) after
    /// `limit` items, `0` meaning unlimited.
    ///
    /// The limit is not part of the continuation: when resuming, choose the
    /// limit of the new page again.
    ///
    /// ```text
    /// limit_rows(2):
    /// inner:  k1  k2  k3 ...
    /// out:    k1  k2  | ReturnLimitReached, continuation At(k2)
    /// ```
    ///
    fn limit_rows(self, limit: usize) -> LimitRows<Self> {
        LimitRows::new(self, limit)
    }

    /// Drops the continuations: a [`Stream`] of the items, ending at the first
    /// stop whatever its reason.
    fn into_stream(self) -> impl Stream<Item = Result<Self::Item, FdbBindingError>> + Send
    where
        Self: Send,
        Self::Item: Send,
    {
        futures::stream::unfold(Some(self), |state| async move {
            let mut cursor = state?;
            match cursor.next().await {
                Ok(CursorResult::Next { value, .. }) => Some((Ok(value), Some(cursor))),
                Ok(CursorResult::Stop { .. }) => None,
                Err(e) => Some((Err(e), None)),
            }
        })
    }
}

impl<C: Cursor> CursorExt for C {}
