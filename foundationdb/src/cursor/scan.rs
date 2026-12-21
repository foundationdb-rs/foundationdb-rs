// Copyright 2026 foundationdb-rs developers, https://github.com/foundationdb-rs/foundationdb-rs/graphs/contributors
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! Scans across transactions, with the loop in user code.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use foundationdb_tuple::Subspace;

use super::kv::{CursorOptions, KeyValueCursor};
use super::{Continuation, ContinuationError, Cursor, CursorResult, NoNextReason};
use crate::{FdbBindingError, Transaction};

/// Gives each [`ScanState`] an identity, so a page of one scan cannot advance
/// another one.
static NEXT_SCAN_ID: AtomicU64 = AtomicU64::new(1);

/// A scan of a key range that spans several transactions.
///
/// ```text
/// let mut scan = ScanState::new(&subspace);       // outside the run
/// loop {
///     let page = db.run(|trx, _| async {           // may retry: the state
///         let mut cursor = scan.cursor(&trx)?;     // is only read here
///         ... read items ...
///         Ok(cursor.into_page())
///     }).await?;
///     scan.advance(page)?;                         // after the commit
///     if scan.is_exhausted() { break }
/// }
/// ```
///
///
/// Declare it outside [`Database::run`](crate::Database::run). Inside the run,
/// build a cursor from it with [`cursor`](Self::cursor): every attempt starts
/// from the *committed* continuation, since the closure only borrows the state.
/// Return [`KeyValueCursor::into_page`] from the closure, and once the run
/// returned `Ok` (the commit succeeded), apply the page with
/// [`advance`](Self::advance):
///
/// ```no_run
/// # use foundationdb::*;
/// # use foundationdb::cursor::*;
/// # use foundationdb::tuple::Subspace;
/// # async fn example(db: &Database) -> Result<(), FdbBindingError> {
/// let subspace = Subspace::from("events");
/// let budget = ClientBudget {
///     max_keys_values_fetched: Some(1_000),
///     ..ClientBudget::default()
/// };
/// let mut scan = ScanState::new(&subspace);
/// while !scan.is_exhausted() {
///     let page = db
///         .run(|trx, _| {
///             let (scan, budget) = (&scan, &budget); // shared borrows: the closure stays Fn
///             async move {
///                 trx.set_client_budget(budget.clone());
///                 let mut cursor = scan.cursor(&trx)?;
///                 while let Some(kv) = cursor.try_next().await? {
///                     trx.clear(kv.key());
///                 }
///                 Ok::<_, FdbBindingError>(cursor.into_page())
///             }
///         })
///         .await?;
///     scan.advance(page)?;
/// }
/// # Ok(())
/// # }
/// ```
///
/// # What it guarantees
///
/// * Retries restart from the committed continuation: the state has no
///   interior mutability, and only [`advance`](Self::advance) moves it.
/// * [`advance`](Self::advance) rejects a page of another scan, and a page that
///   does not start where the state is (a stale page applied twice, or a page
///   computed before another one was applied).
/// * A `commit_unknown_result` that the runner retries replays the page: the
///   effects of the closure are at-least-once, unless it also writes
///   [`KeyValueCursor::continuation`] in the same transaction and starts from
///   that checkpoint instead.
///
/// # Any cursor
///
/// A scan of another cursor (a filtered or mapped scan, a combinator of your
/// own, a [`Chained`](super::Chained) skip scan) starts from
/// [`ScanState::from_start`]: it holds no range. Build the cursor from
/// [`continuation`](Self::continuation) and wrap it with
/// [`track`](Self::track), whose [`Tracked::into_page`] gives the page:
///
/// ```no_run
/// # use foundationdb::*;
/// # use foundationdb::cursor::*;
/// # use std::num::NonZeroUsize;
/// # use foundationdb::future::FdbValue;
/// # use foundationdb::tuple::Subspace;
/// # async fn example(db: &Database) -> Result<(), FdbBindingError> {
/// let logs = Subspace::from("logs");
/// let mut scan = ScanState::from_start();
/// while !scan.is_exhausted() {
///     let (page, errors) = db
///         .run(|trx, _| {
///             let (scan, logs) = (&scan, &logs);
///             async move {
///                 let errors = KeyValueCursor::builder(logs)
///                     .continuation(scan.continuation().clone())
///                     .row_limit(NonZeroUsize::new(100).expect("not zero"))
///                     .build(&trx)?
///                     .filter(|kv: &FdbValue| kv.value() == b"ERROR");
///                 let mut cursor = scan.track(errors);
///                 let mut keys = Vec::new();
///                 while let Some(kv) = cursor.try_next().await? {
///                     keys.push(kv.key().to_vec());
///                 }
///                 Ok::<_, FdbBindingError>((cursor.into_page(), keys))
///             }
///         })
///         .await?;
///     scan.advance(page)?;
/// }
/// # Ok(())
/// # }
/// ```
///
/// Range and direction live here, so the pages of a scan cannot be applied to
/// a scan over another range or in the other direction: a clone, and a state
/// whose direction or continuation was set again, are new scans whose pages
/// are foreign to the original. Snapshot, streaming mode and limits are per
/// cursor ([`cursor_with`](Self::cursor_with)).
///
/// A token, [`continuation`](Self::continuation) encoded, holds neither the
/// range nor the direction: to resume, build the same state again (same
/// subspace or range, same prefix, [`reverse`](Self::reverse) again for a
/// reverse scan) and give it the decoded token with
/// [`with_continuation`](Self::with_continuation):
///
/// ```
/// # use foundationdb::cursor::*;
/// # use foundationdb::tuple::Subspace;
/// # fn example(token: &[u8]) -> Result<(), ContinuationError> {
/// let scan = ScanState::new(&Subspace::from("events"))
///     .with_continuation(Continuation::from_bytes(token)?);
/// # let _ = scan;
/// # Ok(())
/// # }
/// ```
///
/// Two states are never equal, not even a state and its clone: each is its
/// own scan.
#[derive(Debug)]
pub struct ScanState {
    id: u64,
    /// `None` for a scan of any cursor, see [`ScanState::from_start`].
    range: Option<(Vec<u8>, Vec<u8>)>,
    /// Left out of the continuations, see [`KeyValueCursorBuilder::strip_prefix`](super::KeyValueCursorBuilder::strip_prefix).
    strip: Vec<u8>,
    reverse: bool,
    continuation: Continuation,
}

fn next_scan_id() -> u64 {
    NEXT_SCAN_ID.fetch_add(1, Ordering::Relaxed)
}

impl Clone for ScanState {
    /// Another scan from the same position: pages of one are foreign to the
    /// other, so two forks of a scan cannot be mixed up.
    fn clone(&self) -> Self {
        Self {
            id: next_scan_id(),
            range: self.range.clone(),
            strip: self.strip.clone(),
            reverse: self.reverse,
            continuation: self.continuation.clone(),
        }
    }
}

impl ScanState {
    /// A scan of every key of `subspace`, from the start.
    #[must_use]
    pub fn new(subspace: &Subspace) -> Self {
        let (begin, end) = subspace.range();
        Self {
            strip: subspace.bytes().to_vec(),
            ..Self::range(begin, end)
        }
    }

    /// A scan of the keys `begin <= key < end`, from the start. Its tokens
    /// hold whole keys; [`new`](Self::new) leaves the subspace out.
    pub fn range(begin: impl Into<Vec<u8>>, end: impl Into<Vec<u8>>) -> Self {
        Self {
            id: next_scan_id(),
            range: Some((begin.into(), end.into())),
            strip: Vec::new(),
            reverse: false,
            continuation: Continuation::Start,
        }
    }

    /// A scan of any cursor, from the start: it holds no range, so
    /// [`cursor`](Self::cursor) refuses it. Build the cursor from
    /// [`continuation`](Self::continuation) and [`track`](Self::track) it.
    /// Resume with [`with_continuation`](Self::with_continuation).
    #[must_use]
    pub fn from_start() -> Self {
        Self {
            id: next_scan_id(),
            range: None,
            strip: Vec::new(),
            reverse: false,
            continuation: Continuation::Start,
        }
    }

    /// Wraps a cursor built from [`continuation`](Self::continuation), so that
    /// its progress can be returned as a [`Page`] of this scan.
    pub fn track<C: Cursor>(&self, cursor: C) -> Tracked<C> {
        Tracked {
            inner: cursor,
            scan_id: self.id,
            start: self.continuation.clone(),
            last: self.continuation.clone(),
            stopped: None,
            items: 0,
        }
    }

    /// Leaves `prefix` out of the tokens of a [range](Self::range) scan, see
    /// [`KeyValueCursorBuilder::strip_prefix`](super::KeyValueCursorBuilder::strip_prefix):
    /// a sub-range of a subspace then does not leak the subspace. Set it
    /// before the first page, and again on resume. Pages of the scan before
    /// are foreign to the result. No effect on a state
    /// [`from_start`](Self::from_start): the cursors you build strip their own.
    #[must_use]
    pub fn strip_prefix(mut self, prefix: impl Into<Vec<u8>>) -> Self {
        self.strip = prefix.into();
        self.id = next_scan_id();
        self
    }

    /// Resumes from `continuation`, which must come from a scan of the same
    /// range, in the same direction. Pages of the scan before are foreign to
    /// the result.
    #[must_use]
    pub fn with_continuation(mut self, continuation: Continuation) -> Self {
        self.continuation = continuation;
        self.id = next_scan_id();
        self
    }

    /// Scans from the end of the range to its beginning. Set it before the
    /// first page, or together with a continuation produced in reverse. Pages
    /// of the scan before are foreign to the result.
    #[must_use]
    pub fn reverse(mut self, reverse: bool) -> Self {
        self.reverse = reverse;
        self.id = next_scan_id();
        self
    }

    /// Whether the scan is in reverse.
    #[must_use]
    pub fn is_reverse(&self) -> bool {
        self.reverse
    }

    /// The committed continuation: where the next page starts.
    #[must_use]
    pub fn continuation(&self) -> &Continuation {
        &self.continuation
    }

    /// `true` once a page reported the range exhausted.
    #[must_use]
    pub fn is_exhausted(&self) -> bool {
        self.continuation.is_end()
    }

    /// A cursor on `trx` starting from the committed continuation, with the
    /// default [`CursorOptions`].
    ///
    /// # Errors
    ///
    /// When the committed continuation does not belong to the range, or the
    /// scan has no range ([`ScanState::from_start`]).
    pub fn cursor<'t>(
        &self,
        trx: &'t Transaction,
    ) -> Result<KeyValueCursor<'t>, ContinuationError> {
        self.cursor_with(trx, CursorOptions::default())
    }

    /// A cursor on `trx` starting from the committed continuation.
    ///
    /// # Errors
    ///
    /// When the committed continuation does not belong to the range, or the
    /// scan has no range ([`ScanState::from_start`]).
    pub fn cursor_with<'t>(
        &self,
        trx: &'t Transaction,
        options: CursorOptions,
    ) -> Result<KeyValueCursor<'t>, ContinuationError> {
        let Some((begin, end)) = &self.range else {
            return Err(ContinuationError::new(
                "this scan has no key range: build the cursor from its continuation and track it",
            ));
        };
        KeyValueCursor::builder_range(begin.clone(), end.clone())
            .strip_prefix(self.strip.clone())
            .reverse(self.reverse)
            .continuation(self.continuation.clone())
            .options(options)
            .scan_id(self.id)
            .build(trx)
    }

    /// Moves the scan forward by a page whose transaction committed.
    ///
    /// # Errors
    ///
    /// [`ScanError::ForeignPage`] for a page of another scan (or of a cursor
    /// not built from a [`ScanState`]), [`ScanError::StalePage`] for a page that
    /// does not start at the committed continuation. The state is unchanged.
    pub fn advance(&mut self, page: Page) -> Result<(), ScanError> {
        if page.scan_id != Some(self.id) {
            return Err(ScanError::ForeignPage);
        }
        if page.start != self.continuation {
            return Err(ScanError::StalePage);
        }
        self.continuation = page.end;
        Ok(())
    }
}

/// A cursor whose progress becomes a [`Page`] of a [`ScanState`], see
/// [`ScanState::track`].
#[derive(Debug)]
pub struct Tracked<C> {
    inner: C,
    scan_id: u64,
    start: Continuation,
    /// The continuation of the last item handed out, or the start.
    last: Continuation,
    stopped: Option<(NoNextReason, Continuation)>,
    items: usize,
}

impl<C: Cursor + Send> Tracked<C> {
    /// The next item, `None` once the cursor stopped. The reason is then in
    /// [`stop_reason`](Self::stop_reason), and in the [`Page`].
    ///
    /// # Errors
    ///
    /// When the cursor fails.
    pub async fn try_next(&mut self) -> Result<Option<C::Item>, FdbBindingError> {
        match self.next().await? {
            CursorResult::Next { value, .. } => Ok(Some(value)),
            CursorResult::Stop { .. } => Ok(None),
        }
    }

    /// The continuation of the last item handed out, or the starting one
    /// before any. Once the cursor stopped, the continuation of the stop.
    #[must_use]
    pub fn continuation(&self) -> &Continuation {
        self.stopped
            .as_ref()
            .map_or(&self.last, |(_, continuation)| continuation)
    }

    /// Why the cursor stopped, `None` while it may still return items.
    #[must_use]
    pub fn stop_reason(&self) -> Option<NoNextReason> {
        self.stopped.as_ref().map(|(reason, _)| *reason)
    }

    /// The progress of the cursor: where it started, the continuation of the
    /// last item handed out, and the stop reason if it stopped. Give it to
    /// [`ScanState::advance`] once the run succeeded.
    pub fn into_page(self) -> Page {
        let (end, reason) = (self.continuation().clone(), self.stop_reason());
        Page {
            scan_id: Some(self.scan_id),
            start: self.start,
            end,
            reason,
            items: self.items,
        }
    }
}

impl<C> Cursor for Tracked<C>
where
    C: Cursor + Send,
{
    type Item = C::Item;

    async fn next(&mut self) -> Result<CursorResult<C::Item>, FdbBindingError> {
        // The page records the first stop: replay it, whatever the inner
        // cursor would return after it.
        if let Some((reason, continuation)) = &self.stopped {
            return Ok(CursorResult::stop(*reason, continuation.clone()));
        }
        let result = self.inner.next().await?;
        match &result {
            CursorResult::Next { continuation, .. } => {
                self.items += 1;
                self.last.clone_from(continuation);
            }
            CursorResult::Stop {
                reason,
                continuation,
            } => self.stopped = Some((*reason, continuation.clone())),
        }
        Ok(result)
    }
}

/// The progress of one cursor of a [`ScanState`] in one transaction, from
/// [`KeyValueCursor::into_page`] or [`Tracked::into_page`].
///
/// It is applied to its [`ScanState`] with [`ScanState::advance`], only after
/// the transaction committed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "a page does nothing until it is applied with ScanState::advance"]
pub struct Page {
    pub(crate) scan_id: Option<u64>,
    pub(crate) start: Continuation,
    pub(crate) end: Continuation,
    pub(crate) reason: Option<NoNextReason>,
    pub(crate) items: usize,
}

impl Page {
    /// Where the next page starts.
    #[must_use]
    pub fn continuation(&self) -> &Continuation {
        &self.end
    }

    /// Why the cursor stopped, `None` when the closure stopped reading before
    /// the cursor did.
    #[must_use]
    pub fn reason(&self) -> Option<NoNextReason> {
        self.reason
    }

    /// How many items the cursor handed out.
    #[must_use]
    pub fn items(&self) -> usize {
        self.items
    }

    /// `true` when the page reached the end of the range.
    #[must_use]
    pub fn is_exhausted(&self) -> bool {
        self.end.is_end()
    }
}

/// A [`Page`] could not be applied to a [`ScanState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScanError {
    /// The page comes from another scan.
    ForeignPage,
    /// The page does not start at the committed continuation of the scan.
    StalePage,
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScanError::ForeignPage => write!(f, "the page belongs to another scan"),
            ScanError::StalePage => write!(
                f,
                "the page does not start at the committed continuation of the scan"
            ),
        }
    }
}

impl std::error::Error for ScanError {}

impl From<ScanError> for FdbBindingError {
    fn from(e: ScanError) -> Self {
        FdbBindingError::ScanError(e)
    }
}
