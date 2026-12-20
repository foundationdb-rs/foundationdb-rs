// Copyright 2026 foundationdb-rs developers, https://github.com/foundationdb-rs/foundationdb-rs/graphs/contributors
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! The leaf cursor: a key range read in one transaction.

use foundationdb_tuple::Subspace;

use super::scan::Page;
use super::{Continuation, ContinuationError, Cursor, CursorResult, NoNextReason, StickyStop};
use crate::future::{FdbValue, FdbValuesIter};
use std::num::NonZeroUsize;

use crate::options::StreamingMode;
use crate::{BudgetExceeded, BudgetKind, FdbBindingError, KeySelector, RangeOption, Transaction};

/// Per-cursor read options: they may change from one transaction to the next
/// without invalidating a continuation.
#[derive(Debug, Clone)]
pub struct CursorOptions {
    snapshot: bool,
    mode: StreamingMode,
    row_limit: Option<NonZeroUsize>,
    target_bytes: usize,
    fail_on_limit: bool,
}

impl Default for CursorOptions {
    fn default() -> Self {
        Self {
            snapshot: false,
            mode: StreamingMode::Iterator,
            row_limit: None,
            target_bytes: 0,
            fail_on_limit: false,
        }
    }
}

impl CursorOptions {
    /// Snapshot reads (no read conflict ranges). Default `false`.
    #[must_use]
    pub fn snapshot(mut self, snapshot: bool) -> Self {
        self.snapshot = snapshot;
        self
    }

    /// The streaming mode of the underlying reads. Default
    /// [`StreamingMode::Iterator`]. [`StreamingMode::Exact`] reads exactly
    /// what the row limit or the key budget leaves; without either, it reads
    /// as [`StreamingMode::WantAll`].
    #[must_use]
    pub fn mode(mut self, mode: StreamingMode) -> Self {
        self.mode = mode;
        self
    }

    /// Stop with [`ReturnLimitReached`](NoNextReason::ReturnLimitReached) after
    /// this many items. There is no limit by default. A limit is never zero:
    /// a computed page size of 0 cannot turn into "no limit" by accident.
    #[must_use]
    pub fn row_limit(mut self, row_limit: NonZeroUsize) -> Self {
        self.row_limit = Some(row_limit);
        self
    }

    /// Removes the [row limit](Self::row_limit), the default.
    #[must_use]
    pub fn no_row_limit(mut self) -> Self {
        self.row_limit = None;
        self
    }

    /// A soft cap on the bytes of each batch, `0` (the default) letting the
    /// streaming mode decide. The cursor lowers it further to what is left of
    /// the [`max_bytes_read`](crate::ClientBudget::max_bytes_read) budget.
    #[must_use]
    pub fn target_bytes(mut self, target_bytes: usize) -> Self {
        self.target_bytes = target_bytes;
        self
    }

    /// Fail with [`FdbBindingError::ClientBudgetExceeded`] instead of stopping
    /// when an out-of-band limit is reached (`failOnScanLimitReached` in the
    /// Record Layer). Default `false`.
    #[must_use]
    pub fn fail_on_limit(mut self, fail: bool) -> Self {
        self.fail_on_limit = fail;
        self
    }
}

/// Builds a [`KeyValueCursor`], see [`KeyValueCursor::builder`].
#[derive(Debug, Clone)]
pub struct KeyValueCursorBuilder {
    begin: Vec<u8>,
    end: Vec<u8>,
    reverse: bool,
    continuation: Continuation,
    options: CursorOptions,
    scan_id: Option<u64>,
    /// Removed from the keys in continuations, see [`Self::strip_prefix`].
    strip: Vec<u8>,
}

impl KeyValueCursorBuilder {
    /// Leaves `prefix` out of the continuations: a token then holds the key
    /// without it, and the prefix is put back on resume. Both bounds must
    /// start with it, except an end that is the first key after the prefix
    /// (`[p, strinc(p))`). [`KeyValueCursor::builder`] strips its subspace;
    /// [`KeyValueCursor::builder_range`] strips nothing by default.
    ///
    /// The prefix is fixed by the code, not derived from the bounds: a scan
    /// whose bounds change between pages (an end that moves to "now") still
    /// resumes at the right key.
    #[must_use]
    pub fn strip_prefix(mut self, prefix: impl Into<Vec<u8>>) -> Self {
        self.strip = prefix.into();
        self
    }

    /// Resumes from `continuation`. Default [`Continuation::Start`].
    #[must_use]
    pub fn continuation(mut self, continuation: Continuation) -> Self {
        self.continuation = continuation;
        self
    }

    /// Scans from the end of the range to its beginning. Default `false`.
    ///
    /// A continuation is only valid for the direction it was produced in.
    #[must_use]
    pub fn reverse(mut self, reverse: bool) -> Self {
        self.reverse = reverse;
        self
    }

    /// Replaces every per-cursor option.
    #[must_use]
    pub fn options(mut self, options: CursorOptions) -> Self {
        self.options = options;
        self
    }

    /// See [`CursorOptions::snapshot`].
    #[must_use]
    pub fn snapshot(mut self, snapshot: bool) -> Self {
        self.options = self.options.snapshot(snapshot);
        self
    }

    /// See [`CursorOptions::mode`].
    #[must_use]
    pub fn mode(mut self, mode: StreamingMode) -> Self {
        self.options = self.options.mode(mode);
        self
    }

    /// See [`CursorOptions::row_limit`].
    #[must_use]
    pub fn row_limit(mut self, row_limit: NonZeroUsize) -> Self {
        self.options = self.options.row_limit(row_limit);
        self
    }

    /// See [`CursorOptions::no_row_limit`].
    #[must_use]
    pub fn no_row_limit(mut self) -> Self {
        self.options = self.options.no_row_limit();
        self
    }

    /// See [`CursorOptions::target_bytes`].
    #[must_use]
    pub fn target_bytes(mut self, target_bytes: usize) -> Self {
        self.options = self.options.target_bytes(target_bytes);
        self
    }

    /// See [`CursorOptions::fail_on_limit`].
    #[must_use]
    pub fn fail_on_limit(mut self, fail: bool) -> Self {
        self.options = self.options.fail_on_limit(fail);
        self
    }

    pub(crate) fn scan_id(mut self, scan_id: u64) -> Self {
        self.scan_id = Some(scan_id);
        self
    }

    /// Builds the cursor on `trx`.
    ///
    /// The cursor borrows the transaction and never changes its
    /// [`ClientBudget`](crate::ClientBudget): set the budget before, once for
    /// every cursor of the attempt.
    ///
    /// # Errors
    ///
    /// When the continuation resumes outside of the range, or is a
    /// [`Nested`](Continuation::Nested) one: a continuation of another cursor.
    /// When a bound does not start with the [stripped prefix](Self::strip_prefix).
    pub fn build(self, trx: &Transaction) -> Result<KeyValueCursor<'_>, ContinuationError> {
        // Every key of the range starts with the prefix when both bounds do,
        // or when the end is the first key after all of them (`strinc`).
        let end_fits =
            self.end.starts_with(&self.strip) || strinc(&self.strip) == Some(self.end.clone());
        if !self.begin.starts_with(&self.strip) || !end_fits {
            return Err(ContinuationError::new(
                "both bounds of the range must start with the stripped prefix",
            ));
        }
        let prefix = self.strip;

        let (mut fetch_begin, mut fetch_end) = (
            KeySelector::first_greater_or_equal(self.begin.clone()),
            KeySelector::first_greater_or_equal(self.end.clone()),
        );
        if let Continuation::At(suffix) = &self.continuation {
            let mut key = prefix.clone();
            key.extend_from_slice(suffix);
            if key < self.begin || key >= self.end {
                return Err(ContinuationError::new(
                    "the continuation resumes outside of the range of this cursor",
                ));
            }
            if self.reverse {
                fetch_end = KeySelector::first_greater_or_equal(key);
            } else {
                fetch_begin = KeySelector::first_greater_than(key);
            }
        }

        if let Continuation::Nested(_) = &self.continuation {
            return Err(ContinuationError::new(
                "expected a key position, found a nested continuation",
            ));
        }
        let exhausted = self.continuation.is_end() || self.begin >= self.end;
        Ok(KeyValueCursor {
            trx,
            prefix,
            reverse: self.reverse,
            options: self.options,
            fetch_begin,
            fetch_end,
            iteration: 0,
            batch: None,
            more: !exhausted,
            returned: 0,
            start: self.continuation.clone(),
            last: self.continuation,
            stopped: StickyStop::default(),
            scan_id: self.scan_id,
        })
    }
}

/// A cursor over the key-values of a range, in one transaction.
///
/// Its continuation is the last key it returned, without the subspace of
/// [`builder`](Self::builder) (or the prefix given to
/// [`strip_prefix`](KeyValueCursorBuilder::strip_prefix)). On resume the
/// prefix is put back and the bound becomes exclusive: the low bound going
/// forward, the high bound in reverse.
///
/// ```text
/// range  [ prefix/a , prefix/z )          subspace "prefix/" is stripped
/// keys      prefix/b   prefix/c   prefix/f   prefix/k
/// items     b          c          f  <- stop (budget), continuation At("f")
/// resume                             ( f ...        exclusive: starts at k
///
/// reverse: the same keys from the end, resume bound is the high one:
/// items     k          f  <- stop, continuation At("f")
/// resume       ... f )                    exclusive: continues with c
/// ```
///
///
/// # Limits
///
/// * [`row_limit`](CursorOptions::row_limit): in-band, stops with
///   [`ReturnLimitReached`](NoNextReason::ReturnLimitReached).
/// * the [`ClientBudget`](crate::ClientBudget) of the transaction:
///   out-of-band. The cursor checks it before every batch it would fetch,
///   except for its first item (the free initial pass), and caps the size of
///   each batch to what is left of the byte and key-value allowances. Rows of
///   a batch already fetched are paid for: the read limits do not stop the
///   cursor before it hands them out, so cursors sharing the budget do not
///   waste it; the time and write limits do. Usage is recorded when a batch resolves, so a time stop can
///   still overshoot by one batch.
///
/// ```text
/// max_keys_values_fetched = 2, several cursors on one transaction:
/// cursor A:  a1 (free)  a2       | ScanLimitReached
/// cursor B:  b1 (free)           | ScanLimitReached   every cursor still
///                                                     returns its first item
/// ```
///
///
/// ```no_run
/// # use foundationdb::*;
/// # use foundationdb::cursor::*;
/// # use std::num::NonZeroUsize;
/// # use foundationdb::tuple::Subspace;
/// # async fn example(db: &Database, token: Continuation) -> Result<(), FdbBindingError> {
/// let subspace = Subspace::from("users");
/// let (rows, next) = db
///     .run(|trx, _| {
///         let (subspace, token) = (&subspace, &token);
///         async move {
///             let mut cursor = KeyValueCursor::builder(subspace)
///                 .continuation(token.clone())
///                 .row_limit(NonZeroUsize::new(100).expect("not zero"))
///                 .build(&trx)?;
///             let mut rows = Vec::new();
///             loop {
///                 match cursor.next().await? {
///                     CursorResult::Next { value, .. } => rows.push(value.key().to_vec()),
///                     CursorResult::Stop { continuation, .. } => {
///                         break Ok::<_, FdbBindingError>((rows, continuation));
///                     }
///                 }
///             }
///         }
///     })
///     .await?;
/// # let _: (Vec<Vec<u8>>, Continuation) = (rows, next);
/// # Ok(())
/// # }
/// ```
pub struct KeyValueCursor<'t> {
    trx: &'t Transaction,
    /// The prefix stripped from continuations, see `strip_prefix`.
    prefix: Vec<u8>,
    reverse: bool,
    options: CursorOptions,
    /// The range left to fetch.
    fetch_begin: KeySelector<'static>,
    fetch_end: KeySelector<'static>,
    iteration: usize,
    batch: Option<FdbValuesIter>,
    /// Whether the range may hold more than what was fetched.
    more: bool,
    /// Items handed out by this cursor.
    returned: usize,
    /// Where this cursor started.
    start: Continuation,
    /// The continuation of the last item handed out, `start` before any.
    last: Continuation,
    stopped: StickyStop,
    scan_id: Option<u64>,
}

impl std::fmt::Debug for KeyValueCursor<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyValueCursor")
            .field("reverse", &self.reverse)
            .field("options", &self.options)
            .field("returned", &self.returned)
            .field("last", &self.last)
            .field("stopped", &self.stopped)
            .finish_non_exhaustive()
    }
}

impl KeyValueCursor<'static> {
    /// A builder scanning every key of `subspace`.
    #[must_use]
    pub fn builder(subspace: &Subspace) -> KeyValueCursorBuilder {
        let (begin, end) = subspace.range();
        Self::builder_range(begin, end).strip_prefix(subspace.bytes())
    }

    /// A builder scanning the keys `begin <= key < end`. Its continuations
    /// hold whole keys, unless a prefix is
    /// [stripped](KeyValueCursorBuilder::strip_prefix).
    pub fn builder_range(
        begin: impl Into<Vec<u8>>,
        end: impl Into<Vec<u8>>,
    ) -> KeyValueCursorBuilder {
        KeyValueCursorBuilder {
            begin: begin.into(),
            end: end.into(),
            reverse: false,
            continuation: Continuation::Start,
            options: CursorOptions::default(),
            scan_id: None,
            strip: Vec::new(),
        }
    }
}

impl KeyValueCursor<'_> {
    /// The continuation of the last item handed out, or the starting one
    /// before any. Once the cursor stopped, the continuation of the stop.
    #[must_use]
    pub fn continuation(&self) -> &Continuation {
        self.stopped.continuation().unwrap_or(&self.last)
    }

    /// Why the cursor stopped, `None` while it may still return items.
    #[must_use]
    pub fn stop_reason(&self) -> Option<NoNextReason> {
        self.stopped.reason()
    }

    /// The next item, `None` once the cursor stopped. The reason is then in
    /// [`stop_reason`](Self::stop_reason), and in the [`Page`].
    ///
    /// # Errors
    ///
    /// When a read fails, or when `fail_on_limit` is set and a budget stops
    /// the cursor.
    pub async fn try_next(&mut self) -> Result<Option<FdbValue>, FdbBindingError> {
        match self.next().await? {
            CursorResult::Next { value, .. } => Ok(Some(value)),
            CursorResult::Stop { .. } => Ok(None),
        }
    }

    /// The progress of this cursor: where it started, the continuation of the
    /// last item handed out (not the last one fetched), and the stop reason if
    /// it stopped. Return it from a [`Database::run`](crate::Database::run)
    /// closure and give it to [`ScanState::advance`](super::ScanState::advance)
    /// once the run succeeded.
    pub fn into_page(self) -> Page {
        Page {
            scan_id: self.scan_id,
            start: self.start.clone(),
            end: self.continuation().clone(),
            reason: self.stop_reason(),
            items: self.returned,
        }
    }

    fn continuation_of(&self, key: &[u8]) -> Continuation {
        Continuation::At(key[self.prefix.len()..].to_vec())
    }

    fn halt(&mut self, reason: NoNextReason) -> CursorResult<FdbValue> {
        self.batch = None;
        self.stopped.stop(reason, self.last.clone())
    }

    fn out_of_band(
        &mut self,
        exceeded: BudgetExceeded,
    ) -> Result<CursorResult<FdbValue>, FdbBindingError> {
        if self.options.fail_on_limit {
            return Err(FdbBindingError::ClientBudgetExceeded(exceeded));
        }
        Ok(self.halt(exceeded.kind.into()))
    }

    /// The budget check before the next item: every limit before a fetch,
    /// only time and bytes written while rows are buffered.
    fn check_budget(&self, buffered: bool) -> Result<(), BudgetExceeded> {
        if buffered {
            self.trx.check_client_budget_unread()
        } else {
            self.trx.check_client_budget_ref()
        }
    }

    async fn next_impl(&mut self) -> Result<CursorResult<FdbValue>, FdbBindingError> {
        if let Some(stop) = self.stopped.replay() {
            return Ok(stop);
        }
        loop {
            let row_limit = self.options.row_limit.map_or(0, NonZeroUsize::get);
            if row_limit != 0 && self.returned >= row_limit {
                return Ok(self.halt(NoNextReason::ReturnLimitReached));
            }
            // The free initial pass: the first item is never stopped by the
            // budget, so that a page always makes progress.
            let free_pass = self.returned == 0;
            let buffered = self.batch.as_ref().is_some_and(|batch| batch.len() > 0);
            // Nothing left to hand out nor to fetch: exhausted, whatever the
            // budget says.
            if !buffered && !self.more {
                self.batch = None;
                return Ok(self.halt(NoNextReason::SourceExhausted));
            }
            // Rows already fetched are paid for: the read limits do not stop
            // them. Other cursors of the transaction may have spent the read
            // allowance since this batch was fetched; dropping the batch then
            // would waste it. Time and bytes written still stop at once: each
            // row handed out may make the caller write more.
            if !free_pass && let Err(exceeded) = self.check_budget(buffered) {
                return self.out_of_band(exceeded);
            }

            if let Some(kv) = self.batch.as_mut().and_then(Iterator::next) {
                self.returned += 1;
                self.last = self.continuation_of(kv.key());
                return Ok(CursorResult::Next {
                    value: kv,
                    continuation: self.last.clone(),
                });
            }
            self.batch = None;
            if !self.more {
                return Ok(self.halt(NoNextReason::SourceExhausted));
            }

            // Size the batch to what the budget still allows.
            let allowance = self.trx.client_read_allowance();
            let mut limit = if row_limit == 0 {
                0
            } else {
                row_limit - self.returned
            };
            let mut target_bytes = self.options.target_bytes;
            if let Some((used, max)) = allowance.keys_values_fetched {
                if used >= max && !free_pass {
                    return self.out_of_band(BudgetExceeded {
                        kind: BudgetKind::KeysValuesFetched,
                        used,
                        limit: max,
                    });
                }
                let left = usize::try_from(max.saturating_sub(used))
                    .unwrap_or(usize::MAX)
                    .max(1);
                limit = if limit == 0 { left } else { limit.min(left) };
            }
            if let Some((used, max)) = allowance.bytes_read {
                if used >= max && !free_pass {
                    return self.out_of_band(BudgetExceeded {
                        kind: BudgetKind::BytesRead,
                        used,
                        limit: max,
                    });
                }
                let left = usize::try_from(max.saturating_sub(used))
                    .unwrap_or(usize::MAX)
                    .max(1);
                target_bytes = if target_bytes == 0 {
                    left
                } else {
                    target_bytes.min(left)
                };
            }

            let opt = RangeOption {
                begin: self.fetch_begin.clone(),
                end: self.fetch_end.clone(),
                limit: Some(limit),
                target_bytes,
                // Exact needs a limit (exact_mode_without_limits): without a
                // row limit or a key budget, the whole range is wanted.
                mode: match self.options.mode {
                    StreamingMode::Exact if limit == 0 => StreamingMode::WantAll,
                    mode => mode,
                },
                reverse: self.reverse,
                ..RangeOption::default()
            };
            self.iteration += 1;
            let values = self
                .trx
                .get_range(&opt, self.iteration, self.options.snapshot)
                .await?;
            match values.last() {
                Some(last) => {
                    let key = last.key().to_vec();
                    if self.reverse {
                        self.fetch_end = KeySelector::first_greater_or_equal(key);
                    } else {
                        self.fetch_begin = KeySelector::first_greater_than(key);
                    }
                    self.more = values.more();
                }
                None => self.more = false,
            }
            self.batch = Some(values.into_iter());
        }
    }
}

impl Cursor for KeyValueCursor<'_> {
    type Item = FdbValue;

    async fn next(&mut self) -> Result<CursorResult<FdbValue>, FdbBindingError> {
        self.next_impl().await
    }
}

/// The first key after every key starting with `prefix`, `None` when there
/// is none (empty, or all `0xff`).
fn strinc(prefix: &[u8]) -> Option<Vec<u8>> {
    let end = prefix.iter().rposition(|&byte| byte != 0xff)?;
    let mut key = prefix[..=end].to_vec();
    key[end] += 1;
    Some(key)
}
