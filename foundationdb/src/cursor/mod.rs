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
//! # What is here
//!
//! 1. Leaves: [`KeyValueCursor`], a scan of a key range in one transaction,
//!    and [`Chained`], a cursor over an async generator (skip scans). They
//!    stop on their own when the range is exhausted, when their row limit is
//!    reached, or when the [`ClientBudget`](crate::ClientBudget) of the
//!    transaction is spent (time, bytes, key-values fetched).
//! 2. Adapters ([`CursorExt`]): `map`, `filter`, `map_while`, `limit_rows`,
//!    `collect`, `into_stream`. They pass the continuation of their cursor
//!    through, so a filtered or mapped scan is still resumable.
//! 3. [`ScanState`]: a scan that spans several transactions, with the loop in
//!    your code. The state lives outside [`Database::run`](crate::Database::run),
//!    the closure builds a cursor from it, returns a [`Page`], and the page is
//!    applied with [`ScanState::advance`] once the run (and so the commit)
//!    succeeded. It drives a [`KeyValueCursor`] directly, and any other cursor
//!    through [`ScanState::track`].
//!
//! A [`Continuation`] is a structured value; how it becomes a token is up to a
//! [`ContinuationCodec`], [`DefaultCodec`] unless you bring your own.
//!
//! # Writing your own cursor
//!
//! Combinators that keep state of their own (a concatenation, an ordered
//! merge of index ranges, a nested loop join) are query-plan operators: they
//! are not in this crate, but everything needed to write them is public. A
//! cursor keeps this contract:
//!
//! 1. Once it stopped, it keeps returning the same stop: start
//!    [`next`](Cursor::next) with [`StickyStop::replay`].
//! 2. A stop carries [`Continuation::End`] if and only if its reason is
//!    [`SourceExhausted`](NoNextReason::SourceExhausted): stop with
//!    [`StickyStop::stop`].
//! 3. The continuation of an item resumes right after *that* item, not after
//!    the last thing read: it is never [`End`](Continuation::End), and never
//!    the continuation the cursor started from. The continuation of a stop
//!    resumes where it stopped.
//! 4. Resuming means building the same tree of cursors again from the token.
//!    A node with children nests their positions with [`Continuation::nest`]
//!    and reads them back with [`Continuation::unnest`], where
//!    [`Start`](Continuation::Start) and [`End`](Continuation::End) fan out
//!    to every child.
//! 5. A node merging children that stopped reports
//!    [`NoNextReason::strongest`] when any child may still have items, and
//!    [`NoNextReason::weakest`] when it needs them all.
//! 6. A leaf of your own keeps the *free initial pass* and stops on the
//!    budget with [`budget_stop`], and can size its reads with
//!    [`Transaction::client_read_allowance`](crate::Transaction::client_read_allowance).
//!
//! Children whose shape is only known at run time (a merge of as many index
//! ranges as the query names) become one type with [`CursorExt::boxed`]. A
//! token that does not decode, or does not fit the cursor, is a
//! [`ContinuationError`]; return it with `?`, it becomes
//! [`FdbBindingError::ContinuationError`].
//!
//! `examples/cursor_join.rs` writes one this way: the join of two index
//! ranges on the id, paged across transactions with [`ScanState::track`].
//!
//! Cursors nest like iterator adapters. Only the leaves read the database;
//! every node hands out items with a continuation that nests those of its
//! children, so the whole tree resumes from one token:
//!
//! ```text
//!            Union (your own)         continuation:
//!           /     \                   Nested[ child 0, child 1 ]
//!   KeyValueCursor  Filter
//!   (index A)       |                 leaf: At(last key returned)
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
//! | `cursor_chained.rs` | [`Chained`]: distinct values by skip scan |
//! | `cursor_scan.rs` | [`ScanState`]: a scan, and a purge resumed from a stored token |
//! | `cursor_join.rs` | a cursor of your own: the join of two indexes, paged with [`ScanState::track`] |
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
mod scan;

use std::fmt;
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;

use futures::Stream;

use crate::{BudgetKind, FdbBindingError};

pub use chained::Chained;
pub use combinators::{Filter, LimitRows, Map, MapWhile};
pub use continuation::{Continuation, ContinuationCodec, ContinuationError, DefaultCodec};
pub use kv::{CursorOptions, KeyValueCursor, KeyValueCursorBuilder};
pub use scan::{Page, ScanError, ScanState, Tracked};

/// Why a cursor stopped returning items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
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

    /// The stronger of two reasons: the one that most constrains what can be
    /// returned next. Out-of-band beats return limit beats exhaustion, and
    /// among out-of-band reasons byte beats scan beats time.
    ///
    /// A cursor merging children that each stopped reports the strongest
    /// reason when any child may still have items (an ordered union), so that
    /// a child out of budget is never reported as a complete page.
    #[must_use]
    pub fn strongest(self, other: Self) -> Self {
        if other.strength() > self.strength() {
            other
        } else {
            self
        }
    }

    /// The weaker of two reasons, see [`strongest`](Self::strongest). A cursor
    /// that needs every child (an intersection) reports the weakest reason.
    #[must_use]
    pub fn weakest(self, other: Self) -> Self {
        if other.strength() < self.strength() {
            other
        } else {
            self
        }
    }

    fn strength(self) -> u8 {
        match self {
            NoNextReason::SourceExhausted => 0,
            NoNextReason::ReturnLimitReached => 1,
            NoNextReason::TimeLimitReached => 2,
            NoNextReason::ScanLimitReached => 3,
            NoNextReason::ByteLimitReached => 4,
        }
    }
}

/// The out-of-band reason of an exceeded budget limit: what a cursor reports
/// when the [`ClientBudget`](crate::ClientBudget) stops it.
impl From<BudgetKind> for NoNextReason {
    fn from(kind: BudgetKind) -> Self {
        match kind {
            BudgetKind::Time => NoNextReason::TimeLimitReached,
            BudgetKind::KeysValuesFetched => NoNextReason::ScanLimitReached,
            BudgetKind::BytesRead | BudgetKind::BytesWritten => NoNextReason::ByteLimitReached,
        }
    }
}

/// Whether a leaf cursor that already returned `returned` items must stop
/// for the [`ClientBudget`](crate::ClientBudget) of `trx`, and why.
///
/// This is the rule of [`KeyValueCursor`] and [`Chained`], for leaves of your
/// own:
///
/// * the *free initial pass*: a leaf that returned nothing yet is never
///   stopped, so a scan across transactions always makes progress;
/// * otherwise the leaf stops once a limit is exceeded, and also once the
///   key-value or byte limit is *reached*: its next read would exceed it.
///
/// Call it before each read of the leaf. Items it already read are paid
/// for: hand them out rather than dropping them, or leaves sharing the
/// budget waste it. Only the time and write limits should still stop those,
/// as [`KeyValueCursor`] does.
#[must_use]
pub fn budget_stop(trx: &crate::Transaction, returned: usize) -> Option<NoNextReason> {
    if returned == 0 {
        return None;
    }
    if let Err(exceeded) = trx.check_client_budget_ref() {
        return Some(exceeded.kind.into());
    }
    let allowance = trx.client_read_allowance();
    if allowance
        .keys_values_fetched
        .is_some_and(|(used, max)| used >= max)
    {
        return Some(NoNextReason::ScanLimitReached);
    }
    if allowance.bytes_read.is_some_and(|(used, max)| used >= max) {
        return Some(NoNextReason::ByteLimitReached);
    }
    None
}

/// The stop of a cursor, which sticks: once set, every later call returns it.
///
/// It also keeps the invariant of [`CursorResult`]: a stop carries
/// [`Continuation::End`] if and only if its reason is
/// [`SourceExhausted`](NoNextReason::SourceExhausted). A cursor of your own
/// starts each [`next`](Cursor::next) with [`replay`](Self::replay) and stops
/// with [`stop`](Self::stop):
///
/// ```
/// use foundationdb::FdbBindingError;
/// use foundationdb::cursor::{Cursor, CursorResult, StickyStop};
///
/// use foundationdb::cursor::{Continuation, NoNextReason};
///
/// /// The numbers `next..end`, resumable: the continuation is the next number.
/// struct Numbers {
///     next: u64,
///     end: u64,
///     stopped: StickyStop,
/// }
///
/// impl Numbers {
///     fn new(continuation: &Continuation, end: u64) -> Self {
///         let next = match continuation.position() {
///             Some(bytes) => bytes.try_into().map(u64::from_be_bytes).unwrap_or(end),
///             None => 0,
///         };
///         Self { next, end, stopped: StickyStop::exhausted_if(continuation.is_end()) }
///     }
/// }
///
/// impl Cursor for Numbers {
///     type Item = u64;
///
///     async fn next(&mut self) -> Result<CursorResult<u64>, FdbBindingError> {
///         if let Some(stop) = self.stopped.replay() {
///             return Ok(stop);
///         }
///         if self.next >= self.end {
///             return Ok(self.stopped.stop(NoNextReason::SourceExhausted, Continuation::End));
///         }
///         let value = self.next;
///         self.next += 1;
///         Ok(CursorResult::Next {
///             value,
///             // Resumes right after this item.
///             continuation: Continuation::At(self.next.to_be_bytes().to_vec()),
///         })
///     }
/// }
/// ```
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StickyStop(Option<(NoNextReason, Continuation)>);

impl StickyStop {
    /// Not stopped.
    #[must_use]
    pub fn new() -> Self {
        Self(None)
    }

    /// Already stopped as exhausted when `end`: a cursor resumed from
    /// [`Continuation::End`] has nothing left.
    #[must_use]
    pub fn exhausted_if(end: bool) -> Self {
        Self(end.then_some((NoNextReason::SourceExhausted, Continuation::End)))
    }

    /// The stop to return again, if the cursor stopped.
    #[must_use]
    pub fn replay<T>(&self) -> Option<CursorResult<T>> {
        self.0
            .as_ref()
            .map(|(reason, continuation)| CursorResult::stop(*reason, continuation.clone()))
    }

    /// Records the stop and returns it. An exhausted stop carries
    /// [`Continuation::End`] whatever `continuation` is; any other stop must
    /// not carry it.
    ///
    /// # Panics
    ///
    /// When a reason other than `SourceExhausted` comes with
    /// [`Continuation::End`]: a scan would end early, without any error.
    pub fn stop<T>(&mut self, reason: NoNextReason, continuation: Continuation) -> CursorResult<T> {
        assert!(
            reason.is_source_exhausted() || !continuation.is_end(),
            "a {reason:?} stop must not carry Continuation::End"
        );
        let continuation = if reason.is_source_exhausted() {
            Continuation::End
        } else {
            continuation
        };
        self.0 = Some((reason, continuation.clone()));
        CursorResult::stop(reason, continuation)
    }

    /// Why the cursor stopped, `None` while it may still return items.
    #[must_use]
    pub fn reason(&self) -> Option<NoNextReason> {
        self.0.as_ref().map(|(reason, _)| *reason)
    }

    /// The continuation of the stop, `None` while not stopped.
    #[must_use]
    pub fn continuation(&self) -> Option<&Continuation> {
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
    /// When a reason other than
    /// [`SourceExhausted`](NoNextReason::SourceExhausted) comes with
    /// [`End`](Continuation::End): a scan would end early, without any error.
    /// In debug builds, also when `SourceExhausted` comes with another
    /// continuation; release builds then force [`End`](Continuation::End).
    #[must_use]
    pub fn stop(reason: NoNextReason, continuation: Continuation) -> Self {
        assert!(
            reason.is_source_exhausted() || !continuation.is_end(),
            "a {reason:?} stop must not carry Continuation::End"
        );
        if reason.is_source_exhausted() {
            debug_assert!(
                continuation.is_end(),
                "an exhausted stop must carry Continuation::End"
            );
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
    /// `limit` items.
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
    fn limit_rows(self, limit: NonZeroUsize) -> LimitRows<Self> {
        LimitRows::new(self, limit)
    }

    /// Reads every item until the cursor stops: the items, why it stopped,
    /// and where to resume. What one page of a scan needs, where
    /// [`into_stream`](Self::into_stream) drops the reason and the
    /// continuation.
    ///
    /// # Errors
    ///
    /// When the cursor fails.
    fn collect(
        mut self,
    ) -> impl Future<Output = Result<Collected<Self::Item>, FdbBindingError>> + Send
    where
        Self: Send,
        Self::Item: Send,
    {
        async move {
            let mut items = Vec::new();
            loop {
                match self.next().await? {
                    CursorResult::Next { value, .. } => items.push(value),
                    CursorResult::Stop {
                        reason,
                        continuation,
                    } => {
                        return Ok(Collected {
                            items,
                            reason,
                            continuation,
                        });
                    }
                }
            }
        }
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

    /// Erases the type of the cursor, so that cursors of different shapes,
    /// such as the children of a merge chosen at run time, are one type.
    /// Each step then costs one allocation.
    fn boxed<'a>(self) -> BoxCursor<'a, Self::Item>
    where
        Self: Send + 'a,
    {
        BoxCursor {
            inner: Box::new(self),
        }
    }
}

impl<C: Cursor> CursorExt for C {}

/// A cursor borrowed mutably is a cursor: adapters and
/// [`collect`](CursorExt::collect) can then run on `&mut cursor` and leave
/// it to its owner, for [`KeyValueCursor::into_page`] or
/// [`Tracked::into_page`] afterwards.
///
/// The page of a borrowed cursor only knows what that cursor did. An adapter
/// that ends the scan by itself ([`map_while`](CursorExt::map_while), or one
/// of your own) must not be run on a borrowed leaf whose page is then used:
/// the leaf is not exhausted, and the scan would go on past the end the
/// adapter saw. Give the whole pipeline to [`ScanState::track`] instead, and
/// take the page from the [`Tracked`].
impl<C: Cursor + Send + ?Sized> Cursor for &mut C {
    type Item = C::Item;

    fn next(
        &mut self,
    ) -> impl Future<Output = Result<CursorResult<Self::Item>, FdbBindingError>> + Send {
        (**self).next()
    }
}

type BoxedNext<'a, T> =
    Pin<Box<dyn Future<Output = Result<CursorResult<T>, FdbBindingError>> + Send + 'a>>;

/// [`Cursor::next`] behind a vtable: `Cursor` itself returns an anonymous
/// future, so it cannot be a trait object.
trait DynCursor<T>: Send {
    fn next_boxed(&mut self) -> BoxedNext<'_, T>;
}

impl<C: Cursor + Send> DynCursor<C::Item> for C {
    fn next_boxed(&mut self) -> BoxedNext<'_, C::Item> {
        Box::pin(self.next())
    }
}

/// A cursor of any type yielding `T`, see [`CursorExt::boxed`].
pub struct BoxCursor<'a, T> {
    inner: Box<dyn DynCursor<T> + 'a>,
}

impl<T> fmt::Debug for BoxCursor<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoxCursor").finish_non_exhaustive()
    }
}

impl<T> Cursor for BoxCursor<'_, T> {
    type Item = T;

    fn next(&mut self) -> impl Future<Output = Result<CursorResult<T>, FdbBindingError>> + Send {
        self.inner.next_boxed()
    }
}

/// What [`CursorExt::collect`] read: the items, why the cursor stopped, and
/// where to resume.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Collected<T> {
    /// Every item, in order.
    pub items: Vec<T>,
    /// Why the cursor stopped.
    pub reason: NoNextReason,
    /// Where to resume, [`Continuation::End`] when exhausted.
    pub continuation: Continuation,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sticky_stop_replays_and_forces_end_only_when_exhausted() {
        let mut stopped = StickyStop::new();
        assert!(stopped.replay::<()>().is_none());
        let at = Continuation::At(vec![7]);
        let first: CursorResult<()> = stopped.stop(NoNextReason::ScanLimitReached, at.clone());
        assert_eq!(
            first,
            CursorResult::stop(NoNextReason::ScanLimitReached, at.clone())
        );
        assert_eq!(stopped.replay::<()>(), Some(first));
        assert_eq!(stopped.reason(), Some(NoNextReason::ScanLimitReached));
        assert_eq!(stopped.continuation(), Some(&at));

        let mut exhausted = StickyStop::new();
        let stop: CursorResult<()> = exhausted.stop(NoNextReason::SourceExhausted, at);
        assert_eq!(stop.continuation(), &Continuation::End);
        assert_eq!(
            StickyStop::exhausted_if(true).replay::<()>(),
            Some(CursorResult::exhausted())
        );
        assert!(StickyStop::exhausted_if(false).replay::<()>().is_none());
    }

    #[test]
    fn reasons_order_from_exhausted_to_byte_limit() {
        use NoNextReason::*;
        let order = [
            SourceExhausted,
            ReturnLimitReached,
            TimeLimitReached,
            ScanLimitReached,
            ByteLimitReached,
        ];
        for (i, a) in order.iter().enumerate() {
            for (j, b) in order.iter().enumerate() {
                assert_eq!(a.strongest(*b), order[i.max(j)], "{a:?} {b:?}");
                assert_eq!(a.weakest(*b), order[i.min(j)], "{a:?} {b:?}");
            }
        }
    }

    #[test]
    fn budget_kinds_map_to_out_of_band_reasons() {
        for kind in [
            BudgetKind::Time,
            BudgetKind::BytesRead,
            BudgetKind::BytesWritten,
            BudgetKind::KeysValuesFetched,
        ] {
            assert!(NoNextReason::from(kind).is_out_of_band(), "{kind:?}");
        }
        assert_eq!(
            NoNextReason::from(BudgetKind::KeysValuesFetched),
            NoNextReason::ScanLimitReached
        );
        assert_eq!(
            NoNextReason::from(BudgetKind::BytesWritten),
            NoNextReason::ByteLimitReached
        );
    }
}
