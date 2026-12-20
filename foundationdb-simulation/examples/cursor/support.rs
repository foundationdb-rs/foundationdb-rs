//! The building blocks of the cursor workload: key spans, page plans (the
//! swarm knobs of one page), the custom continuation codec, and the checks
//! every page goes through whatever the operation that read it.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use foundationdb::cursor::{
    Continuation, ContinuationCodec, ContinuationError, Cursor, CursorOptions, CursorResult,
    DefaultCodec, KeyValueCursor, NoNextReason, Page,
};
use foundationdb::env::Clock;
use foundationdb::future::FdbValue;
use foundationdb::options::StreamingMode;
use foundationdb::tuple::Subspace;
use foundationdb::{
    ClientBudget, Database, FdbBindingError, RangeOption, RetryableTransaction, Transaction,
    UsageSnapshot,
};
use futures_util::TryStreamExt;

/// Coverage and outcome counters, by name. A `BTreeMap` so that iterating it
/// (metrics, traces) is deterministic.
pub type Stats = BTreeMap<&'static str, u64>;

pub fn bump(stats: &mut Stats, name: &'static str) {
    *stats.entry(name).or_default() += 1;
}

pub fn merge(into: &mut Stats, from: &Stats) {
    for (name, count) in from {
        *into.entry(name).or_default() += count;
    }
}

pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes.iter().take(48) {
        let _ = write!(out, "{b:02x}");
    }
    if bytes.len() > 48 {
        let _ = write!(out, "..({} bytes)", bytes.len());
    }
    out
}

pub fn hex_list(keys: &[Vec<u8>]) -> String {
    let shown: Vec<String> = keys.iter().take(4).map(|k| hex(k)).collect();
    format!("[{}]({} items)", shown.join(","), keys.len())
}

/// The first key that is greater than every key starting with `prefix`.
pub fn strinc(prefix: &[u8]) -> Vec<u8> {
    let mut out = prefix.to_vec();
    while let Some(last) = out.pop() {
        if last != 0xff {
            out.push(last + 1);
            return out;
        }
    }
    unreachable!("the prefixes of this workload never are all 0xff")
}

pub fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

/// What the closures running inside `db.run` may touch: everything here is
/// `Sync`, so the futures of the cursors stay `Send`, and none of it is
/// control flow. Violations are recorded here and reported once the run
/// returned: a protocol violation seen by an attempt that is later retried is
/// still a violation, so it must not be lost with the attempt.
#[derive(Default)]
pub struct Shared {
    violations: Mutex<Vec<String>>,
    attempts: AtomicU64,
    maybe_committed: AtomicU64,
    retries: AtomicU64,
}

impl Shared {
    pub fn violation(&self, message: String) {
        self.violations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(message);
    }

    pub fn take_violations(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .violations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// `db.run`, counting the attempts, the retries, and the attempts that ran
    /// after one that may have committed. The closure gets that flag as a
    /// `bool`.
    pub async fn run<T, F, Fut>(&self, db: &Database, closure: F) -> Result<T, FdbBindingError>
    where
        F: Fn(RetryableTransaction, bool) -> Fut,
        Fut: Future<Output = Result<T, FdbBindingError>>,
    {
        let attempts = AtomicU64::new(0);
        db.run(|trx, maybe_committed| {
            let maybe_committed: bool = maybe_committed.into();
            self.attempts.fetch_add(1, Ordering::Relaxed);
            if attempts.fetch_add(1, Ordering::Relaxed) > 0 {
                self.retries.fetch_add(1, Ordering::Relaxed);
            }
            if maybe_committed {
                self.maybe_committed.fetch_add(1, Ordering::Relaxed);
            }
            closure(trx, maybe_committed)
        })
        .await
    }

    pub fn retries(&self) -> u64 {
        self.retries.load(Ordering::Relaxed)
    }

    pub fn attempts(&self) -> u64 {
        self.attempts.load(Ordering::Relaxed)
    }

    pub fn maybe_committed(&self) -> u64 {
        self.maybe_committed.load(Ordering::Relaxed)
    }
}

/// A key range `begin <= key < end`, in absolute keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub begin: Vec<u8>,
    pub end: Vec<u8>,
}

impl Span {
    pub fn contains(&self, key: &[u8]) -> bool {
        self.begin.as_slice() <= key && key < self.end.as_slice()
    }

    /// The bytes a [`KeyValueCursor`] strips from its continuations: what both
    /// bounds share.
    pub fn continuation_prefix(&self) -> &[u8] {
        &self.begin[..common_prefix_len(&self.begin, &self.end)]
    }

    /// The absolute key of a key position of a cursor over this span.
    pub fn absolute(&self, position: &[u8]) -> Vec<u8> {
        [self.continuation_prefix(), position].concat()
    }
}

/// The keys of `rows` inside `span`, in scan order.
pub fn keys_in(rows: &[(Vec<u8>, Vec<u8>)], span: &Span, reverse: bool) -> Vec<Vec<u8>> {
    let mut keys: Vec<Vec<u8>> = rows
        .iter()
        .filter(|(key, _)| span.contains(key))
        .map(|(key, _)| key.clone())
        .collect();
    if reverse {
        keys.reverse();
    }
    keys
}

/// One table of a client: a key range and the reference model of its content.
///
/// The client is the only writer of its tables, and it runs one operation at a
/// time, so the model is exact: after every committed mutation it holds what a
/// read of the range must return.
pub struct Table {
    /// Every key of the table is `prefix ++ suffix`.
    pub prefix: Vec<u8>,
    pub subspace: Subspace,
    /// The scanned range. Either `subspace.range()` or `[prefix, strinc(prefix))`
    /// (swarm knob), which also holds the key `prefix` itself and the suffixes
    /// starting with 0xff.
    pub span: Span,
    /// Whether `span` is `subspace.range()`.
    pub subspace_range: bool,
    /// Keys planted right outside of the range, at its bounds. No cursor may
    /// ever return them and no mutation of the workload touches them.
    pub sentinels: Vec<Vec<u8>>,
    /// key -> value, absolute keys.
    pub model: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl Table {
    pub fn new(root: &Subspace, client_id: i32, index: usize, raw_range: bool) -> Self {
        // Table ids are spaced out so that the sentinel right before a table and
        // the one right after the previous table never land inside another one.
        let subspace = root.subspace(&("table", i64::from(client_id), (index as i64 + 1) * 10));
        let prefix = subspace.bytes().to_vec();
        let (span, sentinels) = if raw_range {
            let mut before = prefix.clone();
            *before.last_mut().expect("not empty") -= 1;
            before.extend_from_slice(&[0xff, 0xff]);
            let end = strinc(&prefix);
            (
                Span {
                    begin: prefix.clone(),
                    end: end.clone(),
                },
                // The largest key before the range we can name, and the end
                // bound itself, which is excluded.
                vec![before, end],
            )
        } else {
            let (begin, end) = subspace.range();
            (
                Span { begin, end },
                // `prefix` is right before `prefix ++ 0x00`, the inclusive begin;
                // `prefix ++ 0xff` is the excluded end.
                vec![
                    prefix.clone(),
                    [prefix.as_slice(), &[0xff]].concat(),
                    [prefix.as_slice(), &[0xff, 0x01]].concat(),
                ],
            )
        };
        Self {
            prefix,
            subspace,
            span,
            subspace_range: !raw_range,
            sentinels,
            model: BTreeMap::new(),
        }
    }

    pub fn key(&self, suffix: &[u8]) -> Vec<u8> {
        [self.prefix.as_slice(), suffix].concat()
    }

    pub fn suffix<'k>(&self, key: &'k [u8]) -> &'k [u8] {
        &key[self.prefix.len()..]
    }

    pub fn rows(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.model
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// The range of the keys of this table that belong to the group of
    /// `suffix`: the keys whose suffix starts with the same byte (the keys
    /// with an empty suffix are their own group). Used as the inner range of
    /// a flat map, and by the skip scan.
    pub fn group_span(&self, suffix: &[u8]) -> Span {
        let (begin, end) = match suffix.first() {
            None => (self.prefix.clone(), self.key(&[0x00])),
            Some(0xff) => (self.key(&[0xff]), strinc(&self.prefix)),
            Some(group) => (self.key(&[*group]), self.key(&[*group + 1])),
        };
        // Clamped to the table: a group outside of it is an empty span.
        let begin = begin.max(self.span.begin.clone());
        let end = end.min(self.span.end.clone()).max(begin.clone());
        Span { begin, end }
    }

    /// Where the group after the one of `key` starts, `None` after the last
    /// one.
    pub fn next_group_begin(&self, key: &[u8]) -> Option<Vec<u8>> {
        let next = self.group_span(self.suffix(key)).end;
        (next < self.span.end).then_some(next)
    }
}

/// What `amount` a row adds to the ledger of a job: anything that depends on
/// the value, so that a row accounted with the wrong value shows.
pub fn amount(value: &[u8]) -> i64 {
    value.len() as i64 + 1 + i64::from(value.first().copied().unwrap_or(0))
}

/// The limits and options of one page: the per-page swarm knobs.
///
/// A continuation must stay valid whatever the options of the cursor that
/// resumes it, so every page of a scan draws its own plan.
#[derive(Clone, Debug)]
pub struct PagePlan {
    /// In-band row limit of every leaf cursor, 0 for none.
    pub row_limit: usize,
    /// `ClientBudget::max_keys_values_fetched`.
    pub max_kv: Option<u64>,
    /// `ClientBudget::max_bytes_read`.
    pub max_bytes: Option<u64>,
    /// `ClientBudget::time_limit`, measured with the simulator clock.
    pub time: Option<Duration>,
    pub target_bytes: usize,
    pub mode: StreamingMode,
    pub snapshot: bool,
    /// The closure stops reading after this many items, before the cursor
    /// stops by itself.
    pub cap: usize,
    /// `limit_rows` put on top of a combinator pipeline, 0 for none.
    pub wrap_limit: usize,
}

impl PagePlan {
    pub fn unlimited() -> Self {
        Self {
            row_limit: 0,
            max_kv: None,
            max_bytes: None,
            time: None,
            target_bytes: 0,
            mode: StreamingMode::Iterator,
            snapshot: false,
            cap: usize::MAX,
            wrap_limit: 0,
        }
    }

    pub fn options(&self) -> CursorOptions {
        CursorOptions::default()
            .snapshot(self.snapshot)
            .mode(self.mode)
            .row_limit(self.row_limit)
            .target_bytes(self.target_bytes)
    }

    /// The budget of the page. Time is always read from the simulator clock:
    /// with the wall clock, the page a time limit stops at would not be a
    /// function of the seed.
    pub fn budget(&self, clock: &Arc<dyn Clock>) -> ClientBudget {
        ClientBudget {
            time_limit: self.time,
            max_bytes_read: self.max_bytes,
            max_keys_values_fetched: self.max_kv,
            clock: Some(clock.clone()),
            ..ClientBudget::default()
        }
    }

    /// Whether a cursor under this plan may stop for `reason`: a stop reason
    /// must be truthful, a limit that was not set cannot be reached.
    pub fn allows(&self, reason: NoNextReason) -> bool {
        match reason {
            NoNextReason::SourceExhausted => true,
            NoNextReason::ReturnLimitReached => self.row_limit != 0 || self.wrap_limit != 0,
            NoNextReason::TimeLimitReached => self.time.is_some(),
            NoNextReason::ScanLimitReached => self.max_kv.is_some(),
            NoNextReason::ByteLimitReached => self.max_bytes.is_some(),
        }
    }
}

pub fn reason_counter(reason: Option<NoNextReason>) -> &'static str {
    match reason {
        None => "stop_closure_stopped_first",
        Some(NoNextReason::SourceExhausted) => "stop_source_exhausted",
        Some(NoNextReason::ReturnLimitReached) => "stop_return_limit",
        Some(NoNextReason::TimeLimitReached) => "stop_time_limit",
        Some(NoNextReason::ScanLimitReached) => "stop_scan_limit",
        Some(NoNextReason::ByteLimitReached) => "stop_byte_limit",
    }
}

/// How tokens are written: the default codec, or a custom one that binds a
/// token to a query and obfuscates it (the documented use of a custom codec).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Codec {
    Default,
    /// `query id (8 bytes) ++ checksum (1 byte) ++ default token xor 0x5a`.
    Bound(u64),
}

impl ContinuationCodec for Codec {
    type Error = ContinuationError;

    fn encode(&self, continuation: &Continuation) -> Vec<u8> {
        match self {
            Codec::Default => continuation.to_bytes(),
            Codec::Bound(query) => {
                let inner = DefaultCodec.encode(continuation);
                let checksum = inner.iter().fold(0u8, |sum, b| sum.wrapping_add(*b));
                let mut token = query.to_be_bytes().to_vec();
                token.push(checksum);
                token.extend(inner.iter().map(|b| b ^ 0x5a));
                token
            }
        }
    }

    fn decode(&self, token: &[u8]) -> Result<Continuation, ContinuationError> {
        match self {
            Codec::Default => Continuation::from_bytes(token),
            Codec::Bound(query) => {
                let Some((head, body)) = token.split_at_checked(9) else {
                    return Err(ContinuationError::new("token too short"));
                };
                if head[..8] != query.to_be_bytes() {
                    return Err(ContinuationError::new("token of another query"));
                }
                let inner: Vec<u8> = body.iter().map(|b| b ^ 0x5a).collect();
                if inner.iter().fold(0u8, |sum, b| sum.wrapping_add(*b)) != head[8] {
                    return Err(ContinuationError::new("corrupted token"));
                }
                DefaultCodec.decode(&inner)
            }
        }
    }
}

/// Encodes `continuation` and decodes it back, as if the token had left the
/// process between two pages. A token must round-trip to the same value.
pub fn through_token(
    codec: &Codec,
    continuation: &Continuation,
    shared: &Shared,
    what: &str,
) -> Result<Continuation, FdbBindingError> {
    let token = codec.encode(continuation);
    let decoded = codec.decode(&token)?;
    if &decoded != continuation {
        shared.violation(format!(
            "{what}: token did not round-trip through {codec:?}: {continuation:?} became {decoded:?}"
        ));
    }
    Ok(decoded)
}

/// What draining a cursor gave.
pub struct Drained<T> {
    /// The items, each with the continuation it came with.
    pub items: Vec<(T, Continuation)>,
    /// Why the cursor stopped, `None` when the closure stopped first (`cap`).
    pub stop: Option<NoNextReason>,
    /// Where to resume: the continuation of the stop, or of the last item when
    /// the closure stopped first (`start` before any item).
    pub continuation: Continuation,
}

/// Reads `cursor` until it stops or `cap` items were read, checking the
/// protocol of [`Cursor::next`] on the way:
///
/// * an item never carries `Continuation::End`;
/// * a stop carries `Continuation::End` if and only if its reason is
///   `SourceExhausted`;
/// * a stop is sticky: the next call returns the same stop.
pub async fn drain<C: Cursor>(
    cursor: &mut C,
    start: &Continuation,
    cap: usize,
    shared: &Shared,
    what: &str,
) -> Result<Drained<C::Item>, FdbBindingError> {
    let mut items = Vec::new();
    let mut last = start.clone();
    loop {
        if items.len() >= cap {
            return Ok(Drained {
                items,
                stop: None,
                continuation: last,
            });
        }
        match cursor.next().await? {
            CursorResult::Next {
                value,
                continuation,
            } => {
                if continuation.is_end() {
                    shared.violation(format!("{what}: an item came with Continuation::End"));
                }
                last = continuation.clone();
                items.push((value, continuation));
            }
            CursorResult::Stop {
                reason,
                continuation,
            } => {
                if reason.is_source_exhausted() != continuation.is_end() {
                    shared.violation(format!(
                        "{what}: stop {reason:?} with continuation {continuation:?}: End must come with SourceExhausted and only with it"
                    ));
                }
                match cursor.next().await? {
                    CursorResult::Stop {
                        reason: again,
                        continuation: same,
                    } if again == reason && same == continuation => {}
                    other => shared.violation(format!(
                        "{what}: a stop is not sticky: {reason:?}/{continuation:?} then {:?}/{:?}",
                        other.reason(),
                        other.continuation()
                    )),
                }
                return Ok(Drained {
                    items,
                    stop: Some(reason),
                    continuation,
                });
            }
        }
    }
}

/// The checks of one page of a [`KeyValueCursor`], on top of those of
/// [`drain`]:
///
/// * the continuation of an item is its key without the prefix both bounds
///   share, and the cursor reports it as its own continuation;
/// * a stop that is not an exhaustion resumes right after the last item
///   handed out, never after an item that was fetched but not returned;
/// * the free initial pass: a page without item is an exhausted range,
///   whatever the budget, so a scan always progresses;
/// * the reason is truthful ([`PagePlan::allows`]), a return limit stop comes
///   after exactly `row_limit` items, and a page never holds more items than
///   the row limit or than the key-value budget (one at least);
/// * the accessors of the cursor agree with what `next` returned.
pub fn check_kv_page(
    shared: &Shared,
    what: &str,
    span: &Span,
    start: &Continuation,
    drained: &Drained<FdbValue>,
    cursor: &KeyValueCursor<'_>,
    plan: &PagePlan,
) {
    let prefix = span.continuation_prefix();
    for (kv, continuation) in &drained.items {
        let expected = Continuation::At(kv.key()[prefix.len()..].to_vec());
        if !kv.key().starts_with(prefix) || continuation != &expected {
            shared.violation(format!(
                "{what}: item {} came with continuation {continuation:?}, expected {expected:?}",
                hex(kv.key())
            ));
        }
    }
    let last = drained
        .items
        .last()
        .map_or_else(|| start.clone(), |(_, continuation)| continuation.clone());
    let count = drained.items.len();
    match drained.stop {
        Some(NoNextReason::SourceExhausted) => {}
        Some(reason) => {
            if drained.continuation != last {
                shared.violation(format!(
                    "{what}: stop {reason:?} resumes at {:?}, not after the last item handed out {last:?}",
                    drained.continuation
                ));
            }
            if count == 0 {
                shared.violation(format!(
                    "{what}: stop {reason:?} before any item: no free initial pass, plan {plan:?}"
                ));
            }
            if !plan.allows(reason) {
                shared.violation(format!(
                    "{what}: stop {reason:?} for a limit that is not set, plan {plan:?}"
                ));
            }
            if reason == NoNextReason::ReturnLimitReached && count != plan.row_limit {
                shared.violation(format!(
                    "{what}: return limit reached after {count} items, plan {plan:?}"
                ));
            }
        }
        None => {}
    }
    if plan.row_limit != 0 && count > plan.row_limit {
        shared.violation(format!(
            "{what}: {count} items over the row limit, plan {plan:?}"
        ));
    }
    if let Some(max) = plan.max_kv
        && count as u64 > max.max(1)
    {
        shared.violation(format!(
            "{what}: {count} items over the key-value budget, plan {plan:?}"
        ));
    }
    if cursor.stop_reason() != drained.stop || cursor.continuation() != &drained.continuation {
        shared.violation(format!(
            "{what}: the cursor reports {:?}/{:?}, next returned {:?}/{:?}",
            cursor.stop_reason(),
            cursor.continuation(),
            drained.stop,
            drained.continuation
        ));
    }
}

/// What a page read, for [`check_budget`].
#[derive(Clone, Copy, Debug)]
pub struct PageReads {
    /// The usage of the attempt when the page stopped. The budget of a page is
    /// set right before its cursors are built, which starts a new accounting
    /// generation: the usage is what the cursors of the page read.
    pub usage: UsageSnapshot,
    /// How many leaf cursors the page built, `None` when it reads by other
    /// means too (the generator of a chained cursor).
    pub leaves: Option<u64>,
    /// Whether one plain leaf cursor did all the reads of the page.
    pub plain_leaf: bool,
}

impl PageReads {
    /// The reads of a page that one plain leaf cursor did.
    pub fn plain_leaf(trx: &Transaction) -> Self {
        Self {
            usage: trx.attempt_usage(),
            leaves: Some(1),
            plain_leaf: true,
        }
    }

    /// The reads of a pipeline under `limit_rows(plan.wrap_limit)`.
    pub fn pipeline(trx: &Transaction, leaves: Option<u64>) -> Self {
        Self {
            usage: trx.attempt_usage(),
            leaves,
            plain_leaf: false,
        }
    }
}

/// The conservation laws between a page and the budget it ran under. They
/// compare what the cursors say with what the transaction counted, and so do
/// not depend on the shape of the pipeline:
///
/// * a page never holds more items than the `limit_rows` on top of it, and a
///   return limit that only this one can reach is reached after exactly that
///   many items;
/// * a stop is truthful: the limit it names is set, and the transaction did
///   read that much. A cursor that stops before its allowance is spent makes
///   pages of one row and names a limit nobody reached;
/// * the budget is kept: every leaf may read one row over it (the free
///   initial pass), nothing more;
/// * a plain leaf hands out every row it fetched before it stops on the
///   key-value budget: rows fetched and dropped are read twice.
pub fn check_budget(
    shared: &Shared,
    what: &str,
    plan: &PagePlan,
    count: usize,
    stop: Option<NoNextReason>,
    reads: &PageReads,
) {
    let usage = &reads.usage;
    let wrap_limit = if reads.plain_leaf { 0 } else { plan.wrap_limit };
    if wrap_limit != 0 && count > wrap_limit {
        shared.violation(format!(
            "{what}: {count} items over limit_rows, plan {plan:?}"
        ));
    }
    if let Some(reason) = stop {
        let reached = match reason {
            NoNextReason::ReturnLimitReached => {
                plan.row_limit != 0 || (wrap_limit != 0 && count == wrap_limit)
            }
            NoNextReason::ScanLimitReached => plan
                .max_kv
                .is_some_and(|max| usage.keys_values_fetched >= max),
            NoNextReason::ByteLimitReached => {
                plan.max_bytes.is_some_and(|max| usage.bytes_read >= max)
            }
            NoNextReason::TimeLimitReached => plan.time.is_some(),
            NoNextReason::SourceExhausted => true,
        };
        if !reached {
            shared.violation(format!(
                "{what}: stop {reason:?} after {count} items for a limit that is not set or was not reached: {usage:?}, plan {plan:?}"
            ));
        }
    }
    if let (Some(max), Some(leaves)) = (plan.max_kv, reads.leaves)
        && usage.keys_values_fetched > max + leaves
    {
        shared.violation(format!(
            "{what}: {} key-values fetched by {leaves} leaves under a budget of {max}, plan {plan:?}",
            usage.keys_values_fetched
        ));
    }
    if reads.plain_leaf
        && stop == Some(NoNextReason::ScanLimitReached)
        && usage.keys_values_fetched != count as u64
    {
        shared.violation(format!(
            "{what}: stopped on the key-value budget with {count} items handed out of {} fetched, plan {plan:?}",
            usage.keys_values_fetched
        ));
    }
}

/// A [`Page`] must describe what its cursor did.
pub fn check_page(shared: &Shared, what: &str, page: &Page, drained: &Drained<FdbValue>) {
    if page.items() != drained.items.len()
        || page.reason() != drained.stop
        || page.continuation() != &drained.continuation
        || page.is_exhausted() != drained.continuation.is_end()
    {
        shared.violation(format!(
            "{what}: page {page:?} does not match {} items, {:?}, {:?}",
            drained.items.len(),
            drained.stop,
            drained.continuation
        ));
    }
}

/// A leaf cursor over `span` with the options of `plan`.
pub fn leaf<'t>(
    trx: &'t Transaction,
    span: &Span,
    reverse: bool,
    continuation: &Continuation,
    plan: &PagePlan,
) -> Result<KeyValueCursor<'t>, FdbBindingError> {
    Ok(
        KeyValueCursor::builder_range(span.begin.clone(), span.end.clone())
            .reverse(reverse)
            .continuation(continuation.clone())
            .options(plan.options())
            .build(trx)?,
    )
}

/// The reference read: every row of `span` with the plain range read of the
/// binding, which shares no code with the cursors.
pub async fn read_span(
    trx: &Transaction,
    span: &Span,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>, FdbBindingError> {
    let opt = RangeOption::from((span.begin.as_slice(), span.end.as_slice()));
    let rows: Vec<FdbValue> = trx.get_ranges_keyvalues(opt, true).try_collect().await?;
    Ok(rows
        .iter()
        .map(|kv| (kv.key().to_vec(), kv.value().to_vec()))
        .collect())
}

/// What paging a combinator pipeline inside one transaction gave.
#[allow(clippy::struct_field_names)]
pub struct Paged {
    /// The items of every page, in order.
    pub paged: Vec<Vec<u8>>,
    /// The items of one uninterrupted run of the same pipeline.
    pub straight: Vec<Vec<u8>>,
    pub stats: Stats,
}

/// What [`run_paged`] needs besides the pipeline.
pub struct PagedEnv<'a> {
    pub shared: &'a Shared,
    pub clock: &'a Arc<dyn Clock>,
    /// The plans of the pages, cycled through.
    pub plans: &'a [PagePlan],
    /// After this many pages the rest is read in one unlimited page, to bound
    /// the work of the transaction.
    pub page_budget: usize,
    pub codec: &'a Codec,
    pub what: &'static str,
}

/// A pipeline of more pages than this is not terminating.
const MAX_PAGES: usize = 20_000;

/// Reads a pipeline page after page inside one transaction, each page a new
/// cursor built by `build(continuation, plan, first_page)` from the token of
/// the previous one and with its own budget, then reads it once more without
/// any limit. Both reads see the same read version, so they must return the
/// same items: a resume loses nothing, duplicates nothing and keeps the order.
///
/// Checked on every page, on top of [`drain`]: the reason is truthful, and
/// the page progressed. A pipeline may return no item and still not be
/// exhausted (a filter, an intersection skipping, an inner cursor that is
/// empty), but then its continuation must have moved, or the scan would loop
/// forever on the same page.
pub async fn run_paged<C, B>(
    trx: &Transaction,
    env: &PagedEnv<'_>,
    mut build: B,
) -> Result<Paged, FdbBindingError>
where
    C: Cursor<Item = Vec<u8>>,
    B: FnMut(&Continuation, &PagePlan, bool) -> Result<C, FdbBindingError>,
{
    let what = env.what;
    let unlimited = PagePlan::unlimited();
    let mut stats = Stats::new();
    let mut paged = Vec::new();
    let mut continuation = Continuation::Start;
    for page_no in 0.. {
        if page_no >= MAX_PAGES {
            env.shared
                .violation(format!("{what}: no end after {MAX_PAGES} pages"));
            break;
        }
        let plan = if page_no >= env.page_budget {
            &unlimited
        } else {
            &env.plans[page_no % env.plans.len()]
        };
        let resumed = through_token(env.codec, &continuation, env.shared, what)?;
        // A new budget is a new accounting generation: the page starts with
        // its whole allowance, like a page in its own transaction.
        trx.set_client_budget(plan.budget(env.clock));
        let mut cursor = build(&resumed, plan, page_no == 0)?;
        let drained = drain(&mut cursor, &resumed, plan.cap, env.shared, what).await?;
        bump(&mut stats, "pages");
        bump(&mut stats, reason_counter(drained.stop));
        if page_no > 0 {
            bump(&mut stats, "resumes");
        }
        check_budget(
            env.shared,
            what,
            plan,
            drained.items.len(),
            drained.stop,
            &PageReads::pipeline(trx, None),
        );
        if drained.items.is_empty() && !drained.continuation.is_end() {
            bump(&mut stats, "pages_without_item");
            if drained.continuation == continuation {
                env.shared.violation(format!(
                    "{what}: page {page_no} stopped with {:?} without item and without moving from {continuation:?}, plan {plan:?}",
                    drained.stop
                ));
                break;
            }
        }
        paged.extend(drained.items.into_iter().map(|(item, _)| item));
        continuation = drained.continuation;
        if continuation.is_end() {
            break;
        }
    }
    trx.clear_client_budget();

    let mut cursor = build(&Continuation::Start, &unlimited, true)?;
    let drained = drain(
        &mut cursor,
        &Continuation::Start,
        usize::MAX,
        env.shared,
        what,
    )
    .await?;
    if drained.stop != Some(NoNextReason::SourceExhausted) {
        env.shared.violation(format!(
            "{what}: an unlimited run stopped with {:?}",
            drained.stop
        ));
    }
    let straight = drained.items.into_iter().map(|(item, _)| item).collect();
    Ok(Paged {
        paged,
        straight,
        stats,
    })
}

/// The comparison key of an ordered merge: the suffix of the key, in the
/// direction of the scan. Children of a merge must return their items in the
/// order of the comparison key, so a reverse scan compares in reverse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeKey {
    pub suffix: Vec<u8>,
    pub reverse: bool,
}

impl Ord for MergeKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let forward = self.suffix.cmp(&other.suffix);
        if self.reverse {
            forward.reverse()
        } else {
            forward
        }
    }
}

impl PartialOrd for MergeKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
