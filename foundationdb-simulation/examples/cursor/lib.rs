//! `CursorWorkload`: the resumable cursors of `foundationdb::cursor` under
//! deterministic simulation (retries, `commit_unknown_result`, clogging,
//! machine kills, buggify).
//!
//! # Shape
//!
//! Every client owns a few *tables* (key ranges) and is their only writer. It
//! runs one operation at a time, so it keeps an exact reference model of its
//! tables (a `BTreeMap` per table) and can say, for every scan, exactly which
//! items must come out and in which order.
//!
//! # Operation alphabet
//!
//! Normal:
//! * `Mutate`: sets and clears in the tables (the "concurrent writer": it runs
//!   between the pages of the multi-transaction job below).
//! * `PagedRead`: a `KeyValueCursor` resumed page after page from its token
//!   inside one transaction, against a plain range read at the same read
//!   version.
//! * `MultiTxnScan`: a read-only `ScanState` scan, one transaction per page.
//! * `JobStep`: a few pages of an exactly-once `ScanState` job whose position
//!   is checkpointed in the transaction of its effects.
//! * `Pipeline`, `Concat`, `Union`, `Intersection`, `FlatMap`, `Chained`: the
//!   combinators, paged from their tokens against one uninterrupted run and
//!   against what the model says.
//! * `SharedBudget`: two cursors drawing from the budget of one transaction.
//! * `CombinatorScan`: a concatenation, a merge or a flat map scanned across
//!   transactions while the tables change between its pages.
//! * `TreeScan`, `TreeMutate`: random trees of cursors against a reference
//!   evaluator, see `trees`. Every client completes a minimum of them before
//!   it ends, however slow the simulator made its transactions.
//!
//! Adversarial inputs: empty suffix (the key equal to the range begin), 0x00
//! and 0xff bytes, long keys, keys right at the bounds of the range and
//! sentinels right outside of it, empty and large values, sub-ranges whose
//! bounds are existing keys, budgets of 0 and 1, a time limit of 0.
//!
//! Nemesis:
//! * clear ranges in the middle of a job, delete the very key the job would
//!   resume after and insert its immediate neighbours;
//! * delete the rows the last item of a combinator scan came from (the outer
//!   row a flat map stopped in);
//! * crash a job (drop its `ScanState`) and resume it from the stored token;
//! * replay a stale page, apply the page of another scan;
//! * `BadTokens`: garbage, truncated, corrupted and foreign tokens, positions
//!   outside of the range, continuations of the wrong shape;
//! * a hot key every mutation writes and every job page reads, for conflicts.
//!
//! # Swarm testing
//!
//! Each client draws a random subset of the knobs of [`knob`] from
//! `context.rnd()`: which operations exist, which limits pages may use, which
//! nemeses run. Client 0 ends `start()` with a short tail where everything is
//! enabled, so that the coverage witnesses of `check()` are deterministic.
//!
//! # Invariants
//!
//! During `start()`, after every operation (`Severity::Error` fails the run):
//! * protocol of `Cursor::next` (see `support::drain`, `support::check_kv_page`
//!   and `support::run_paged`): `End` if and only if `SourceExhausted`, sticky
//!   stops, truthful reasons, continuation of an item = its key without the
//!   shared prefix, the free initial pass, every page progresses;
//! * the budget (`support::check_budget`): a stop names a limit the
//!   transaction did reach, a page keeps its key budget (one row per leaf
//!   over it at most), a plain leaf hands out every row it fetched;
//! * a run never fails with an error that is not an error of `FoundationDB`;
//! * reference model: the pages of a scan, put together, are exactly the rows
//!   of the model, in order, forward and in reverse; tokens round-trip;
//! * combinators: paged = uninterrupted = computed from the model;
//! * `ScanState`: `advance` accepts the page of a committed run and rejects a
//!   stale or foreign page without changing the state;
//! * job pages: each page holds exactly the model rows between the committed
//!   position and its own.
//! * combinator scans under mutation: an item computed from rows nobody
//!   touched during the scan comes exactly once if it belongs to the result
//!   (at least once for a flat map whose outer table changed), never
//!   otherwise, and a resume is never refused.
//!
//! When a job completes and in `check()` (conservation laws, operation log):
//! * every row a job accounted was counted exactly once (`seen` counters and
//!   the ledger are atomic adds: a replayed page would count twice);
//! * the sum of the amounts and the number of rows match the model;
//! * the page log, written with a versionstamped key in the transaction of the
//!   page, is a chain: every page starts where the previous one ended;
//! * final state: tables equal the models, by a plain read and by cursor scans
//!   in both directions; sentinels untouched; the ledger equals the number of
//!   rows every job accounted.
//!
//! # `maybe_committed`
//!
//! Mutations are idempotent sets and clears. A job page is not (atomic adds):
//! it reads the checkpoint in its transaction and does nothing when it is not
//! the continuation of its `ScanState`, which means an earlier attempt of the
//! same run committed (the documented exactly-once pattern). The workload then
//! checks that the runner did flag `maybe_committed`, and rebuilds the state
//! from the stored token.

#![warn(clippy::pedantic)]
// Random draws are bounded far below every integer width they are cast to,
// and the operations are long because each one is a scenario read top to
// bottom; these pedantic lints would only add noise to a test workload.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::match_same_arms,
    clippy::similar_names,
    clippy::wildcard_imports,
    clippy::too_many_lines
)]

mod commons;
mod support;
mod trees;

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use foundationdb::cursor::{
    Chained, Concat, Continuation, ContinuationCodec, CursorExt, FlatMap, Intersection,
    KeyValueCursor, NoNextReason, Page, ScanError, ScanState, Skip, Union,
};
use foundationdb::env::Clock;
use foundationdb::future::FdbValue;
use foundationdb::options::{MutationType, StreamingMode};
use foundationdb::tuple::{Bytes, Element, Subspace, Versionstamp, pack, unpack};
use foundationdb::{BudgetKind, FdbBindingError, RangeOption, Transaction};
use foundationdb_simulation::{
    Metric, Metrics, RustWorkload, Severity, SimDatabase, SingleRustWorkload, WorkloadContext,
    details, register_workload,
};
use futures_util::TryStreamExt;

use support::{
    Codec, MergeKey, PagePlan, PageReads, PagedEnv, Shared, Span, Stats, Table, amount, bump,
    check_budget, check_kv_page, check_page, drain, hex, hex_list, keys_in, leaf, merge, read_span,
    reason_counter, run_paged, through_token,
};

/// The tree scans every client completes at least, see `start`.
const MIN_TREE_SCANS: u64 = 30;
/// Tables per client.
const TABLES: usize = 3;
/// Rows per table after setup.
const INITIAL_ROWS: usize = 18;
/// Above this, mutations mostly clear.
const MAX_ROWS: usize = 40;
/// The first bytes of the suffixes: the groups of the flat map and of the skip
/// scan.
const GROUPS: [u8; 6] = [0x00, 0x01, 0x41, 0x7f, 0xfe, 0xff];

/// The swarm knobs: each client enables a random subset.
mod knob {
    // Operations.
    pub const PAGED_READ: u32 = 1 << 0;
    pub const MULTI_TXN_SCAN: u32 = 1 << 1;
    pub const JOB: u32 = 1 << 2;
    pub const PIPELINE: u32 = 1 << 3;
    pub const CONCAT: u32 = 1 << 4;
    pub const UNION: u32 = 1 << 5;
    pub const INTERSECTION: u32 = 1 << 6;
    pub const FLAT_MAP: u32 = 1 << 7;
    pub const CHAINED: u32 = 1 << 8;
    pub const SHARED_BUDGET: u32 = 1 << 9;
    pub const COMBINATOR_SCAN: u32 = 1 << 29;
    pub const OPERATIONS: u32 = (1 << 10) - 1 + COMBINATOR_SCAN;
    // Adversarial inputs.
    pub const ADVERSARIAL_KEYS: u32 = 1 << 10;
    pub const BIG_VALUES: u32 = 1 << 11;
    pub const SUB_RANGES: u32 = 1 << 12;
    // What a page may use.
    pub const ROW_LIMIT: u32 = 1 << 13;
    pub const KEY_BUDGET: u32 = 1 << 14;
    pub const BYTE_BUDGET: u32 = 1 << 15;
    pub const TIME_BUDGET: u32 = 1 << 16;
    pub const TARGET_BYTES: u32 = 1 << 17;
    pub const EARLY_STOP: u32 = 1 << 18;
    pub const REVERSE: u32 = 1 << 19;
    pub const SNAPSHOT: u32 = 1 << 20;
    pub const MODES: u32 = 1 << 21;
    pub const CUSTOM_CODEC: u32 = 1 << 22;
    // Nemeses.
    pub const CLEAR_RANGE: u32 = 1 << 23;
    pub const RESUME_KEY: u32 = 1 << 24;
    pub const CRASH: u32 = 1 << 25;
    pub const STALE_PAGE: u32 = 1 << 26;
    pub const BAD_TOKENS: u32 = 1 << 27;
    pub const CONFLICTS: u32 = 1 << 28;
    pub const ALL: u32 = (1 << 30) - 1;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Mutate,
    PagedRead,
    MultiTxnScan,
    JobStep,
    Pipeline,
    Concat,
    Union,
    Intersection,
    FlatMap,
    Chained,
    SharedBudget,
    CombinatorScan,
    BadTokens,
    CommonsMutate,
    CommonsScan,
    TreeScan,
    TreeMutate,
}

impl Op {
    /// The knob enabling the operation, its weight, and its coverage counter.
    fn profile(self) -> (u32, u32, &'static str) {
        match self {
            Op::Mutate => (0, 30, "op_mutate"),
            Op::PagedRead => (knob::PAGED_READ, 14, "op_paged_read"),
            Op::MultiTxnScan => (knob::MULTI_TXN_SCAN, 10, "op_multi_txn_scan"),
            Op::JobStep => (knob::JOB, 25, "op_job_step"),
            Op::Pipeline => (knob::PIPELINE, 6, "op_pipeline"),
            Op::Concat => (knob::CONCAT, 6, "op_concat"),
            Op::Union => (knob::UNION, 6, "op_union"),
            Op::Intersection => (knob::INTERSECTION, 6, "op_intersection"),
            Op::FlatMap => (knob::FLAT_MAP, 6, "op_flat_map"),
            Op::Chained => (knob::CHAINED, 6, "op_chained"),
            Op::SharedBudget => (knob::SHARED_BUDGET, 6, "op_shared_budget"),
            Op::CombinatorScan => (knob::COMBINATOR_SCAN, 10, "op_combinator_scan"),
            Op::BadTokens => (knob::BAD_TOKENS, 4, "op_bad_tokens"),
            // Only with the `commons` option, see `pick_op`.
            Op::CommonsMutate => (0, 20, "op_commons_mutate"),
            Op::CommonsScan => (0, 15, "op_commons_scan"),
            // Random cursor trees against a reference evaluator, see `trees`.
            Op::TreeScan => (0, 30, "op_tree_scan"),
            Op::TreeMutate => (0, 6, "op_tree_mutate"),
        }
    }

    const ALL: [Op; 17] = [
        Op::Mutate,
        Op::PagedRead,
        Op::MultiTxnScan,
        Op::JobStep,
        Op::Pipeline,
        Op::Concat,
        Op::Union,
        Op::Intersection,
        Op::FlatMap,
        Op::Chained,
        Op::SharedBudget,
        Op::CombinatorScan,
        Op::BadTokens,
        Op::CommonsMutate,
        Op::CommonsScan,
        Op::TreeScan,
        Op::TreeMutate,
    ];
}

/// Counters that client 0 must have moved by the end of its deterministic
/// tail, when no run failed: they prove the workload did exercise what it
/// claims.
const FORCED_WITNESSES: [&str; 27] = [
    "op_mutate",
    "op_paged_read",
    "op_multi_txn_scan",
    "op_job_step",
    "op_pipeline",
    "op_concat",
    "op_union",
    "op_intersection",
    "op_flat_map",
    "op_chained",
    "op_shared_budget",
    "op_combinator_scan",
    "op_bad_tokens",
    "stop_source_exhausted",
    "stop_return_limit",
    "stop_scan_limit",
    "stop_byte_limit",
    "stop_closure_stopped_first",
    "resumes",
    "reverse_scans",
    "stale_page_rejected",
    "foreign_page_rejected",
    "bad_token_rejected",
    "out_of_range_rejected",
    "fail_on_limit_errors",
    "job_crash_resumes",
    "jobs_verified",
];

/// Counters that depend on the faults the simulator injects: reported, never
/// required.
const PROBABILISTIC_WITNESSES: [&str; 32] = [
    "tree_union_reasons_checked",
    "tree_transactions",
    "tree_pages",
    "tree_node_heads",
    "tree_tail_scans",
    "bad_token_well_formed",
    "tree_static_scans",
    "tree_moving_scans",
    "tree_item_resumes",
    "tree_pages_moved_without_item",
    "tree_deep_scans",
    "tree_node_picky_filter",
    "combinator_scans_completed",
    "flat_map_scans_at_least_once",
    "mutation_current_row",
    "mutation_resume_key",
    "mutation_clear_range",
    "stop_time_limit",
    "pages_without_item",
    "job_replays_detected",
    "retried_attempts",
    "maybe_committed_attempts",
    "run_errors",
    "commons_mutations",
    "commons_pages",
    "commons_resumes",
    "commons_noise_seen",
    "commons_leaf_scans",
    "commons_concat_scans",
    "commons_union_scans",
    "commons_intersection_scans",
    "commons_union_reemits",
];

/// One mutation, in absolute keys.
#[derive(Clone, Debug)]
enum Mutation {
    Set(usize, Vec<u8>, Vec<u8>),
    Clear(usize, Vec<u8>),
    ClearRange(usize, Vec<u8>, Vec<u8>),
}

/// The pipeline of a combinator operation, drawn before the transaction.
enum Shape {
    Pipeline {
        table: usize,
        span: Span,
        reverse: bool,
        skip: usize,
        filter_mod: u8,
        stop_mod: u8,
    },
    Concat {
        first: (usize, Span, bool),
        second: (usize, Span, bool),
    },
    Merge {
        intersection: bool,
        children: Vec<usize>,
        reverse: bool,
    },
    FlatMap {
        outer: usize,
        outer_span: Span,
        outer_reverse: bool,
        inner: usize,
        inner_reverse: bool,
    },
    Chained {
        table: usize,
    },
}

fn checksum(key: &[u8]) -> u8 {
    key.iter().fold(0u8, |sum, b| sum.wrapping_add(*b))
}

/// The filter of a pipeline.
fn keeps(key: &[u8], filter_mod: u8) -> bool {
    filter_mod == 0 || checksum(key) % filter_mod != 0
}

/// Where the `map_while` of a pipeline ends the scan.
fn ends(key: &[u8], stop_mod: u8) -> bool {
    stop_mod != 0 && checksum(key) % stop_mod == 1
}

/// The step of the skip scan: the first key of the group after the one of
/// `previous`, the first key of the table without one.
async fn next_head(
    trx: &Transaction,
    table: &Table,
    previous: Option<Vec<u8>>,
    snapshot: bool,
) -> Result<Option<Vec<u8>>, FdbBindingError> {
    let begin = match previous {
        None => table.span.begin.clone(),
        Some(key) => match table.next_group_begin(&key) {
            Some(begin) => begin,
            None => return Ok(None),
        },
    };
    let opt = RangeOption {
        limit: Some(1),
        ..RangeOption::from((begin.as_slice(), table.span.end.as_slice()))
    };
    let values = trx.get_range(&opt, 1, snapshot).await?;
    Ok(values.first().map(|kv| kv.key().to_vec()))
}

/// What the skip scan must return for these rows.
fn group_heads(table: &Table, rows: &[(Vec<u8>, Vec<u8>)]) -> Vec<Vec<u8>> {
    let mut heads = Vec::new();
    let mut begin = Some(table.span.begin.clone());
    while let Some(from) = begin {
        let Some((key, _)) = rows
            .iter()
            .find(|(key, _)| key >= &from && table.span.contains(key))
        else {
            break;
        };
        heads.push(key.clone());
        begin = table.next_group_begin(key);
    }
    heads
}

impl Shape {
    fn describe(&self) -> String {
        match self {
            Shape::Pipeline { table, reverse, .. } => format!("pipeline({table}, rev {reverse})"),
            Shape::Concat { first, second } => format!(
                "concat({}, rev {}; {}, rev {})",
                first.0, first.2, second.0, second.2
            ),
            Shape::Merge {
                intersection,
                children,
                reverse,
            } => format!("merge(intersection {intersection}, {children:?}, rev {reverse})"),
            Shape::FlatMap {
                outer,
                outer_reverse,
                inner,
                inner_reverse,
                ..
            } => format!("flat_map({outer}, rev {outer_reverse}; {inner}, rev {inner_reverse})"),
            Shape::Chained { table } => format!("chained({table})"),
        }
    }
}

/// What one page of a combinator scan returned: the identities of its items,
/// why it stopped, and where to resume.
type ScanPage = (Vec<Vec<u8>>, Option<NoNextReason>, Continuation);

/// One page of a combinator scan, in its own transaction: the pipeline of
/// `shape` resumed at `continuation`.
///
/// Items are returned as identities: the key for a concatenation, the suffix
/// for a merge (whichever child it came from), `(outer key, inner key)` for a
/// flat map.
async fn scan_page(
    trx: &Transaction,
    tables: &[Table],
    shape: &Shape,
    continuation: &Continuation,
    plan: &PagePlan,
    clock: &Arc<dyn Clock>,
    shared: &Shared,
) -> Result<ScanPage, FdbBindingError> {
    const WHAT: &str = "combinator_scan";
    // `leaves`: how many leaf cursors the pipeline built, when it is known.
    let page = |drained: support::Drained<Vec<u8>>, leaves: Option<u64>| -> ScanPage {
        check_budget(
            shared,
            WHAT,
            plan,
            drained.items.len(),
            drained.stop,
            &PageReads::pipeline(trx, leaves),
        );
        (
            drained.items.into_iter().map(|(id, _)| id).collect(),
            drained.stop,
            drained.continuation,
        )
    };
    trx.set_client_budget(plan.budget(clock));
    Ok(match shape {
        Shape::Concat { first, second } => {
            let mut cursor = Concat::new(
                continuation,
                |c| leaf(trx, &first.1, first.2, c, plan),
                |c| leaf(trx, &second.1, second.2, c, plan),
            )?
            .map(|kv: FdbValue| kv.key().to_vec())
            .limit_rows(plan.wrap_limit);
            page(
                drain(&mut cursor, continuation, plan.cap, shared, WHAT).await?,
                Some(2),
            )
        }
        Shape::Merge {
            intersection,
            children,
            reverse,
        } => {
            let prefix_len = tables[0].prefix.len();
            let merge_key = |kv: &FdbValue| MergeKey {
                suffix: kv.key()[prefix_len..].to_vec(),
                reverse: *reverse,
            };
            let suffix = |kv: FdbValue| kv.key()[prefix_len..].to_vec();
            let child = |i: usize, c: &Continuation| {
                leaf(trx, &tables[children[i]].span, *reverse, c, plan)
            };
            if *intersection {
                let mut cursor = Intersection::new(continuation, children.len(), child, merge_key)?
                    .map(suffix)
                    .limit_rows(plan.wrap_limit);
                page(
                    drain(&mut cursor, continuation, plan.cap, shared, WHAT).await?,
                    Some(children.len() as u64),
                )
            } else {
                let mut cursor = Union::new(continuation, children.len(), child, merge_key)?
                    .map(suffix)
                    .limit_rows(plan.wrap_limit);
                page(
                    drain(&mut cursor, continuation, plan.cap, shared, WHAT).await?,
                    Some(children.len() as u64),
                )
            }
        }
        Shape::FlatMap {
            outer,
            outer_span,
            outer_reverse,
            inner,
            inner_reverse,
        } => {
            let (outer, inner) = (&tables[*outer], &tables[*inner]);
            let mut cursor = FlatMap::new(
                continuation,
                |c| leaf(trx, outer_span, *outer_reverse, c, plan),
                |kv: &FdbValue| kv.key().to_vec(),
                |kv: FdbValue, c: &Continuation| {
                    let outer_key = kv.key().to_vec();
                    let group = inner.group_span(outer.suffix(&outer_key));
                    Ok(leaf(trx, &group, *inner_reverse, c, plan)?
                        .map(move |kv: FdbValue| pack(&(outer_key.clone(), kv.key().to_vec()))))
                },
            )?
            .limit_rows(plan.wrap_limit);
            page(
                drain(&mut cursor, continuation, plan.cap, shared, WHAT).await?,
                None,
            )
        }
        Shape::Pipeline { .. } | Shape::Chained { .. } => {
            unreachable!("not scanned across transactions")
        }
    })
}

fn le_i64(bytes: Option<&[u8]>) -> i64 {
    match bytes.and_then(|b| <[u8; 8]>::try_from(b).ok()) {
        Some(bytes) => i64::from_le_bytes(bytes),
        None => 0,
    }
}

/// An exactly-once job: a `ScanState` scan of a whole table whose effects are
/// not idempotent, with its position checkpointed in the same transaction.
///
/// For every row of a page, in the transaction of the page: `seen/<key> += 1`,
/// `sum += amount(value)`, `ledger += 1` (atomic adds), plus one log entry
/// `(start token, end token, rows)` under a versionstamped key, and the
/// checkpoint. A page applied twice, or a resume that goes back, shows as a
/// counter of 2; a resume that jumps ahead as a missing counter.
struct Job {
    table: usize,
    reverse: bool,
    codec: Codec,
    subspace: Subspace,
    /// `None` after a crash: the state is then rebuilt from the stored token.
    scan: Option<ScanState>,
    /// The committed position, as the workload derived it.
    position: Continuation,
    /// The rows the job must have accounted, with their amount: the rows of
    /// the model between the positions of each committed page, at the time it
    /// committed.
    expected: BTreeMap<Vec<u8>, i64>,
    /// Committed pages, when it is known.
    pages: u64,
    /// A run failed: the page may or may not be committed, the stored
    /// checkpoint says which.
    uncertain: bool,
    /// `pages` is not exact anymore.
    pages_unknown: bool,
}

impl Job {
    fn checkpoint_key(&self) -> Vec<u8> {
        self.subspace.pack(&("ckpt",))
    }

    fn sum_key(&self) -> Vec<u8> {
        self.subspace.pack(&("sum",))
    }

    fn seen(&self) -> Subspace {
        self.subspace.subspace(&("seen",))
    }

    fn log(&self) -> Subspace {
        self.subspace.subspace(&("log",))
    }
}

/// What one transaction of a job did.
enum PageOutcome {
    Applied {
        page: Page,
        rows: Vec<(Vec<u8>, i64)>,
    },
    /// The stored checkpoint is not the continuation of the state: an earlier
    /// attempt committed. Nothing was written.
    AlreadyApplied {
        stored: Option<Vec<u8>>,
        maybe_committed: bool,
    },
}

/// What the deterministic tail of client 0 imposes on the random choices.
struct Forced {
    plans: Vec<PagePlan>,
    reverse: bool,
}

pub struct CursorWorkload {
    context: WorkloadContext,
    client_id: i32,
    /// The simulator clock, for the time budgets.
    clock: Arc<dyn Clock>,
    shared: Shared,
    root: Subspace,
    /// The enabled knobs.
    swarm: u32,
    tables: Vec<Table>,
    job: Option<Job>,
    next_job_id: i64,
    /// How many rows the jobs of this client accounted: what the ledger key
    /// must hold.
    ledger_expected: i64,
    counters: Stats,
    /// `Severity::Error` traces of this client.
    errors: u64,
    /// While a combinator scan runs: the keys the mutations running between
    /// its pages changed.
    touched: Option<BTreeSet<Vec<u8>>>,
    forced: Option<Forced>,
    forced_plan: Cell<usize>,
    /// Simulated seconds of random rounds.
    test_duration: f64,
    max_rounds: usize,
    rounds: usize,
    /// Whether the clients also share the commons (see [`commons`]).
    commons: bool,
}

impl SingleRustWorkload for CursorWorkload {
    fn new(_name: String, context: WorkloadContext) -> Self {
        let client_id = context.client_id();
        let root = Subspace::from_bytes(b"cursor-workload".as_slice());
        // Swarm: every knob is a coin flip, per client and per seed.
        let mut swarm = context.rnd() & knob::ALL;
        if swarm & knob::OPERATIONS == 0 {
            swarm |= knob::OPERATIONS;
        }
        // The style of the ranges is structural, so it is drawn apart.
        let raw_ranges = context.rnd() % 2 == 0;
        let tables = (0..TABLES)
            .map(|index| Table::new(&root, client_id, index, raw_ranges))
            .collect();
        Self {
            client_id,
            clock: context.environment().clock().clone(),
            shared: Shared::default(),
            root,
            swarm,
            tables,
            job: None,
            next_job_id: 0,
            ledger_expected: 0,
            counters: Stats::new(),
            errors: 0,
            touched: None,
            forced: None,
            forced_plan: Cell::new(0),
            test_duration: context.get_option("testDuration").unwrap_or(30.0),
            max_rounds: context.get_option("maxRounds").unwrap_or(400),
            commons: context.get_option("commons").unwrap_or(false),
            rounds: 0,
            context,
        }
    }
}

// Random choices: everything comes from `context.rnd()`.
impl CursorWorkload {
    fn rnd(&self, bound: u32) -> u32 {
        self.context.rnd() % bound
    }

    fn chance(&self, percent: u32) -> bool {
        self.rnd(100) < percent
    }

    fn pick<T: Copy>(&self, choices: &[T]) -> T {
        choices[self.rnd(choices.len() as u32) as usize]
    }

    fn has(&self, knob: u32) -> bool {
        self.swarm & knob != 0
    }

    fn raw_ranges(&self) -> bool {
        !self.tables[0].subspace_range
    }

    /// A key suffix. The universe is small so that tables overlap (unions and
    /// intersections are not trivial) and keys get overwritten and cleared.
    fn gen_suffix(&self) -> Vec<u8> {
        if !self.has(knob::ADVERSARIAL_KEYS) {
            return vec![self.pick(&[0x41, 0x42, 0x43]), self.rnd(16) as u8];
        }
        let raw = self.raw_ranges();
        // The key equal to the begin of the range. It only exists in a raw
        // range: the range of a subspace starts after it.
        if raw && self.chance(4) {
            return Vec::new();
        }
        // A subspace range ends before the suffixes starting with 0xff.
        let groups = if raw { &GROUPS[..] } else { &GROUPS[..5] };
        let mut suffix = vec![self.pick(groups)];
        match self.rnd(10) {
            0 => {}
            1 => suffix.push(0x00),
            2 => suffix.push(0xff),
            3 => suffix.extend_from_slice(&[0x00, 0xff, 0x00]),
            4 => suffix.extend_from_slice(&[0xff, 0xff]),
            5 => {
                // A long key.
                let fill = self.pick(&[0x00, 0x61, 0xff]);
                suffix.extend(std::iter::repeat_n(fill, 200 + self.rnd(600) as usize));
                suffix.push(self.rnd(3) as u8);
            }
            _ => suffix.push(self.rnd(10) as u8),
        }
        suffix
    }

    fn gen_value(&self) -> Vec<u8> {
        let len = match self.rnd(10) {
            0 => 0,
            1..=6 => 1 + self.rnd(32) as usize,
            7 | 8 => 33 + self.rnd(300) as usize,
            _ if self.has(knob::BIG_VALUES) => 1_000 + self.rnd(5_000) as usize,
            _ => 8,
        };
        let seed = self.rnd(256) as u8;
        (0..len).map(|i| seed.wrapping_add(i as u8)).collect()
    }

    fn gen_reverse(&self) -> bool {
        match &self.forced {
            Some(forced) => forced.reverse,
            None => self.has(knob::REVERSE) && self.chance(50),
        }
    }

    fn gen_codec(&self) -> Codec {
        if self.has(knob::CUSTOM_CODEC) && self.chance(50) {
            Codec::Bound(u64::from(self.context.rnd()))
        } else {
            Codec::Default
        }
    }

    /// The whole table, or a sub-range between two points of the key universe.
    fn gen_span(&self, table: usize) -> Span {
        let table = &self.tables[table];
        if self.forced.is_some() || !self.has(knob::SUB_RANGES) || self.chance(60) {
            return table.span.clone();
        }
        let mut bounds = [table.key(&self.gen_suffix()), table.key(&self.gen_suffix())];
        bounds.sort();
        let [begin, end] = bounds;
        let begin = begin.max(table.span.begin.clone());
        let end = end.min(table.span.end.clone());
        if begin >= end {
            return table.span.clone();
        }
        Span { begin, end }
    }

    /// The knobs of one page.
    fn gen_plan(&self) -> PagePlan {
        if let Some(forced) = &self.forced {
            let index = self.forced_plan.get();
            self.forced_plan.set(index + 1);
            return forced.plans[index % forced.plans.len()].clone();
        }
        let mut plan = PagePlan::unlimited();
        if self.has(knob::ROW_LIMIT) && self.chance(50) {
            plan.row_limit = self.pick(&[1, 1, 2, 3, 5, 8, 13]);
        }
        // 0 and 1 are the boundaries: only the free initial pass is left.
        if self.has(knob::KEY_BUDGET) && self.chance(40) {
            plan.max_kv = Some(self.pick(&[0, 1, 2, 3, 5, 8, 20]));
        }
        if self.has(knob::BYTE_BUDGET) && self.chance(35) {
            plan.max_bytes = Some(self.pick(&[0, 1, 64, 300, 2_000, 10_000]));
        }
        if self.has(knob::TIME_BUDGET) && self.chance(30) {
            plan.time = Some(Duration::from_millis(self.pick(&[0, 1, 5, 50])));
        }
        if self.has(knob::TARGET_BYTES) && self.chance(30) {
            plan.target_bytes = self.pick(&[1, 50, 1_000]);
        }
        if self.has(knob::MODES) {
            plan.mode = self.pick(&[
                StreamingMode::Iterator,
                StreamingMode::WantAll,
                StreamingMode::Small,
                StreamingMode::Medium,
                StreamingMode::Large,
                StreamingMode::Serial,
                StreamingMode::Exact,
            ]);
        }
        plan.snapshot = self.has(knob::SNAPSHOT) && self.chance(50);
        if self.has(knob::EARLY_STOP) && self.chance(25) {
            plan.cap = 1 + self.rnd(5) as usize;
        }
        if self.chance(40) {
            plan.wrap_limit = 1 + self.rnd(6) as usize;
        }
        plan
    }

    fn gen_plans(&self) -> Vec<PagePlan> {
        if let Some(forced) = &self.forced {
            return forced.plans.clone();
        }
        (0..3 + self.rnd(6)).map(|_| self.gen_plan()).collect()
    }

    /// After this many pages, an operation reads the rest in one page: a
    /// transaction has five seconds and a scan one page per transaction.
    fn gen_page_budget(&self) -> usize {
        if self.forced.is_some() {
            return 64;
        }
        3 + self.rnd(20) as usize
    }
}

// Reporting.
impl CursorWorkload {
    fn bump(&mut self, name: &'static str) {
        bump(&mut self.counters, name);
    }

    fn count(&self, name: &str) -> u64 {
        self.counters.get(name).copied().unwrap_or(0)
    }

    /// An invariant does not hold: fails the simulation.
    fn error(&mut self, name: &str, detail: impl AsRef<str>) {
        self.errors += 1;
        let detail: String = detail.as_ref().chars().take(1500).collect();
        self.context.trace(
            Severity::Error,
            name,
            details![
                "Layer" => "Rust",
                "Client" => self.client_id,
                "Round" => self.rounds,
                "Detail" => detail,
            ],
        );
    }

    /// A run failed with an error the runner does not retry. Nothing is known
    /// to be wrong, but nothing was checked either: counted and traced.
    fn run_error(&mut self, what: &str, error: &FdbBindingError) {
        // Only an error of FoundationDB says nothing about the cursors: any
        // other one is a cursor that failed, or that refused a continuation
        // the workload got from a cursor.
        if error.get_fdb_error().is_none() {
            self.error("CursorUnexpectedError", format!("{what}: {error:?}"));
            return;
        }
        self.bump("run_errors");
        self.context.trace(
            Severity::Warn,
            "CursorWorkloadRunError",
            details![
                "Layer" => "Rust",
                "Client" => self.client_id,
                "Operation" => what,
                "Error" => format!("{error:?}"),
            ],
        );
    }

    /// Reports what the closures recorded.
    fn flush_violations(&mut self) {
        for violation in self.shared.take_violations() {
            self.error("CursorProtocolViolation", violation);
        }
    }

    /// Two sequences of keys must be the same.
    fn expect_same(&mut self, what: &str, got: &[Vec<u8>], expected: &[Vec<u8>], context: &str) {
        if got == expected {
            return;
        }
        let at = got
            .iter()
            .zip(expected)
            .position(|(a, b)| a != b)
            .unwrap_or(got.len().min(expected.len()));
        self.error(
            "CursorSequenceMismatch",
            format!(
                "{what}: {context}; differs at {at}; got {} expected {}",
                hex_list(&got[at..]),
                hex_list(&expected[at..]),
            ),
        );
    }

    /// The reference read of a transaction must be what the model holds: the
    /// model is exact, or everything derived from it means nothing.
    fn check_reference(&mut self, table: usize, span: &Span, rows: &[(Vec<u8>, Vec<u8>)]) {
        let model: Vec<(Vec<u8>, Vec<u8>)> = self.tables[table]
            .model
            .range(span.begin.clone()..span.end.clone())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if model != rows {
            let got: Vec<Vec<u8>> = rows.iter().map(|(k, _)| k.clone()).collect();
            let expected: Vec<Vec<u8>> = model.iter().map(|(k, _)| k.clone()).collect();
            self.error(
                "CursorReferenceModelMismatch",
                format!(
                    "table {table}: read {} model {}",
                    hex_list(&got),
                    hex_list(&expected)
                ),
            );
        }
    }
}

// Mutations.
impl CursorWorkload {
    fn apply(&mut self, mutations: &[Mutation]) {
        for mutation in mutations {
            let model = &mut self.tables[match mutation {
                Mutation::Set(table, ..)
                | Mutation::Clear(table, _)
                | Mutation::ClearRange(table, ..) => *table,
            }]
            .model;
            let changed: Vec<Vec<u8>> = match mutation {
                Mutation::Set(_, key, value) => {
                    model.insert(key.clone(), value.clone());
                    vec![key.clone()]
                }
                Mutation::Clear(_, key) => {
                    model.remove(key);
                    vec![key.clone()]
                }
                Mutation::ClearRange(_, begin, end) => {
                    let cleared: Vec<Vec<u8>> = model
                        .range(begin.clone()..end.clone())
                        .map(|(key, _)| key.clone())
                        .collect();
                    for key in &cleared {
                        model.remove(key);
                    }
                    cleared
                }
            };
            if let Some(touched) = &mut self.touched {
                touched.extend(changed);
            }
        }
    }

    /// Commits `mutations` (sets and clears: idempotent, so a replay after a
    /// `commit_unknown_result` changes nothing), then applies them to the model.
    async fn commit(&mut self, db: &SimDatabase, what: &str, mutations: &[Mutation]) -> bool {
        let hot = self.has(knob::CONFLICTS).then(|| self.hot_key());
        let stamp = self.context.rnd().to_le_bytes();
        let result = {
            let shared = &self.shared;
            let hot = &hot;
            shared
                .run(db, |trx, _| async move {
                    for mutation in mutations {
                        match mutation {
                            Mutation::Set(_, key, value) => trx.set(key, value),
                            Mutation::Clear(_, key) => trx.clear(key),
                            Mutation::ClearRange(_, begin, end) => trx.clear_range(begin, end),
                        }
                    }
                    if let Some(hot) = hot {
                        trx.set(hot, &stamp);
                    }
                    Ok::<_, FdbBindingError>(())
                })
                .await
        };
        match result {
            Ok(()) => {
                self.apply(mutations);
                true
            }
            Err(error) => {
                self.run_error(what, &error);
                self.resync(db).await;
                false
            }
        }
    }

    /// The key every mutation writes and every job page reads.
    fn hot_key(&self) -> Vec<u8> {
        self.root.pack(&("hot",))
    }

    fn ledger_key(&self) -> Vec<u8> {
        self.root.pack(&("ledger", i64::from(self.client_id)))
    }

    /// After a failed mutation run the model is rebuilt from the database:
    /// never trust local state after an error.
    async fn resync(&mut self, db: &SimDatabase) {
        self.bump("model_resyncs");
        let result = {
            let tables = &self.tables;
            self.shared
                .run(db, |trx, _| async move {
                    let mut rows = Vec::new();
                    for table in tables {
                        rows.push(read_span(&trx, &table.span).await?);
                    }
                    Ok::<_, FdbBindingError>(rows)
                })
                .await
        };
        match result {
            Ok(rows) => {
                for (table, rows) in self.tables.iter_mut().zip(rows) {
                    let model: BTreeMap<Vec<u8>, Vec<u8>> = rows.into_iter().collect();
                    if let Some(touched) = &mut self.touched {
                        // Whatever differs may have been changed.
                        touched.extend(table.model.keys().cloned());
                        touched.extend(model.keys().cloned());
                    }
                    table.model = model;
                }
            }
            Err(error) => self.error("CursorModelLost", format!("{error:?}")),
        }
    }

    async fn op_mutate(&mut self, db: &SimDatabase) {
        let mut mutations = Vec::new();
        for _ in 0..=self.rnd(5) {
            let index = self.rnd(TABLES as u32) as usize;
            let table = &self.tables[index];
            let existing = (!table.model.is_empty()).then(|| {
                let nth = self.rnd(table.model.len() as u32) as usize;
                table.model.keys().nth(nth).expect("in range").clone()
            });
            let crowded = table.model.len() >= MAX_ROWS;
            let roll = self.rnd(100);
            if self.has(knob::CLEAR_RANGE) && roll < if crowded { 30 } else { 6 } {
                // Nemesis: a whole range goes away, possibly under a job.
                let mut bounds = [table.key(&self.gen_suffix()), table.key(&self.gen_suffix())];
                bounds.sort();
                let [begin, end] = bounds;
                let begin = begin.max(table.span.begin.clone());
                let end = end.min(table.span.end.clone());
                if begin < end {
                    self.bump("mutation_clear_range");
                    mutations.push(Mutation::ClearRange(index, begin, end));
                }
            } else if let Some(key) = existing.filter(|_| roll < if crowded { 80 } else { 25 }) {
                mutations.push(Mutation::Clear(index, key));
            } else {
                let key = table.key(&self.gen_suffix());
                mutations.push(Mutation::Set(index, key, self.gen_value()));
            }
        }
        // Nemesis: the key the job resumes after disappears, and its closest
        // neighbours appear. The resume is exclusive on a key that is gone:
        // the neighbour after it (in scan order) must be read, the one before
        // must not.
        if self.has(knob::RESUME_KEY)
            && self.chance(40)
            && let Some(job) = &self.job
            && let Some(position) = job.position.position()
        {
            let table = &self.tables[job.table];
            let key = table.span.absolute(position);
            if key.len() < 1_200 {
                mutations.push(Mutation::Clear(job.table, key.clone()));
                let after = [key.as_slice(), &[0x00]].concat();
                mutations.push(Mutation::Set(job.table, after, self.gen_value()));
                let suffix = table.suffix(&key);
                if let Some(last) = suffix.last().filter(|last| **last > 0) {
                    let mut before = key[..key.len() - 1].to_vec();
                    before.extend_from_slice(&[last - 1, 0xff]);
                    if table.span.contains(&before) {
                        mutations.push(Mutation::Set(job.table, before, self.gen_value()));
                    }
                }
                self.bump("mutation_resume_key");
            }
        }
        self.commit(db, "mutate", &mutations).await;
    }

    /// Makes sure every table holds enough rows for the forced plans of the
    /// tail to reach every stop reason.
    async fn top_up(&mut self, db: &SimDatabase) {
        let mut mutations = Vec::new();
        for (index, table) in self.tables.iter().enumerate() {
            let mut id = 0u8;
            let mut rows = table.model.len();
            while rows < 14 {
                // The same suffixes in every table: the merges have matches.
                let key = table.key(&[0x41, 0x80, id]);
                if !table.model.contains_key(&key) {
                    mutations.push(Mutation::Set(index, key, vec![id; 8]));
                    rows += 1;
                }
                id += 1;
            }
        }
        if !mutations.is_empty() {
            self.commit(db, "top_up", &mutations).await;
        }
    }
}

// Single-transaction operations.
impl CursorWorkload {
    /// A `KeyValueCursor` resumed page after page inside one transaction.
    ///
    /// Every page is a new cursor, built from the token of the previous one,
    /// with its own options and its own budget. The pages put together must be
    /// the plain range read of the same transaction (same read version): no
    /// row lost, none twice, in order. `into_stream` must agree too.
    async fn op_paged_read(&mut self, db: &SimDatabase) {
        const WHAT: &str = "paged_read";
        let table = self.rnd(TABLES as u32) as usize;
        let span = self.gen_span(table);
        let reverse = self.gen_reverse();
        let plans = self.gen_plans();
        let page_budget = self.gen_page_budget();
        let codec = self.gen_codec();
        // Reading the reference first serves the cursor from the
        // read-your-writes cache, reading it last sends the cursor to the
        // storage servers: both give the same rows.
        let reference_first = self.chance(50);
        let result = {
            let (shared, clock) = (&self.shared, &self.clock);
            let (span, plans, codec) = (&span, &plans, &codec);
            shared
                .run(db, |trx, _| async move {
                    let unlimited = PagePlan::unlimited();
                    let mut stats = Stats::new();
                    let mut reference = None;
                    if reference_first {
                        reference = Some(read_span(&trx, span).await?);
                    }
                    let mut continuation = Continuation::Start;
                    let mut paged = Vec::new();
                    for page_no in 0.. {
                        let plan = if page_no >= page_budget {
                            &unlimited
                        } else {
                            &plans[page_no % plans.len()]
                        };
                        let resumed = through_token(codec, &continuation, shared, WHAT)?;
                        trx.set_client_budget(plan.budget(clock));
                        let mut cursor = leaf(&trx, span, reverse, &resumed, plan)?;
                        let drained = drain(&mut cursor, &resumed, plan.cap, shared, WHAT).await?;
                        check_kv_page(shared, WHAT, span, &resumed, &drained, &cursor, plan);
                        check_budget(
                            shared,
                            WHAT,
                            plan,
                            drained.items.len(),
                            drained.stop,
                            &PageReads::plain_leaf(&trx),
                        );
                        check_page(shared, WHAT, &cursor.into_page(), &drained);
                        bump(&mut stats, "pages");
                        bump(&mut stats, reason_counter(drained.stop));
                        if page_no > 0 {
                            bump(&mut stats, "resumes");
                        }
                        if drained.items.is_empty() && !drained.continuation.is_end() {
                            // Reported by check_kv_page; the scan would not end.
                            break;
                        }
                        paged.extend(drained.items.iter().map(|(kv, _)| kv.key().to_vec()));
                        continuation = drained.continuation;
                        if continuation.is_end() {
                            break;
                        }
                    }
                    trx.clear_client_budget();
                    let stream: Vec<Vec<u8>> =
                        leaf(&trx, span, reverse, &Continuation::Start, &unlimited)?
                            .into_stream()
                            .map_ok(|kv| kv.key().to_vec())
                            .try_collect()
                            .await?;
                    let reference = match reference {
                        Some(reference) => reference,
                        None => read_span(&trx, span).await?,
                    };
                    Ok::<_, FdbBindingError>((reference, paged, stream, stats))
                })
                .await
        };
        match result {
            Ok((reference, paged, stream, stats)) => {
                merge(&mut self.counters, &stats);
                if reverse {
                    self.bump("reverse_scans");
                }
                self.check_reference(table, &span, &reference);
                let expected = keys_in(&reference, &span, reverse);
                let context = format!("span {span:?} reverse {reverse} plans {plans:?}");
                self.expect_same("paged_read pages", &paged, &expected, &context);
                self.expect_same("paged_read stream", &stream, &expected, &context);
            }
            Err(error) => self.run_error(WHAT, &error),
        }
    }

    fn gen_shape(&self, op: Op, plans: &mut [PagePlan]) -> Shape {
        let table = self.rnd(TABLES as u32) as usize;
        let other = self.rnd(TABLES as u32) as usize;
        match op {
            Op::Pipeline => {
                let skip = if self.chance(50) {
                    self.rnd(6) as usize
                } else {
                    0
                };
                if skip > 0 {
                    // The skip is not part of the continuation: a page that
                    // stops before it skipped everything cannot be resumed
                    // exactly. So the first page reads without leaf limits;
                    // the row limit on top of the pipeline still applies.
                    plans[0] = PagePlan {
                        cap: plans[0].cap,
                        wrap_limit: plans[0].wrap_limit,
                        ..PagePlan::unlimited()
                    };
                }
                Shape::Pipeline {
                    table,
                    span: self.gen_span(table),
                    reverse: self.gen_reverse(),
                    skip,
                    filter_mod: self.pick(&[0, 2, 3]),
                    stop_mod: self.pick(&[0, 0, 11, 29]),
                }
            }
            Op::Concat => Shape::Concat {
                first: (table, self.gen_span(table), self.gen_reverse()),
                second: (other, self.gen_span(other), self.gen_reverse()),
            },
            Op::Union | Op::Intersection => {
                // Two or three children, in a random order: the item of a
                // match must be the one of the first child.
                let mut children: Vec<usize> = (0..TABLES).collect();
                for i in (1..children.len()).rev() {
                    children.swap(i, self.rnd(i as u32 + 1) as usize);
                }
                if self.chance(50) {
                    children.pop();
                }
                Shape::Merge {
                    intersection: op == Op::Intersection,
                    children,
                    reverse: self.gen_reverse(),
                }
            }
            Op::FlatMap => Shape::FlatMap {
                outer: table,
                outer_span: self.gen_span(table),
                outer_reverse: self.gen_reverse(),
                inner: other,
                inner_reverse: self.gen_reverse(),
            },
            _ => Shape::Chained { table },
        }
    }

    /// What the pipeline of `shape` must return, from the reference rows of
    /// every table.
    fn expected_of(&self, shape: &Shape, rows: &[Vec<(Vec<u8>, Vec<u8>)>]) -> Vec<Vec<u8>> {
        let tables = &self.tables;
        match shape {
            Shape::Pipeline {
                table,
                span,
                reverse,
                skip,
                filter_mod,
                stop_mod,
            } => keys_in(&rows[*table], span, *reverse)
                .into_iter()
                .skip(*skip)
                .filter(|key| keeps(key, *filter_mod))
                .take_while(|key| !ends(key, *stop_mod))
                .collect(),
            Shape::Concat { first, second } => {
                let mut keys = keys_in(&rows[first.0], &first.1, first.2);
                keys.extend(keys_in(&rows[second.0], &second.1, second.2));
                keys
            }
            Shape::Merge {
                intersection,
                children,
                reverse,
            } => {
                // suffix -> (how many children hold it, the key of the first).
                let mut merged: BTreeMap<Vec<u8>, (usize, Vec<u8>)> = BTreeMap::new();
                for child in children {
                    for key in keys_in(&rows[*child], &tables[*child].span, false) {
                        let suffix = tables[*child].suffix(&key).to_vec();
                        merged.entry(suffix).or_insert((0, key)).0 += 1;
                    }
                }
                let needed = if *intersection { children.len() } else { 1 };
                let mut keys: Vec<Vec<u8>> = merged
                    .into_values()
                    .filter(|(count, _)| *count >= needed)
                    .map(|(_, key)| key)
                    .collect();
                if *reverse {
                    keys.reverse();
                }
                keys
            }
            Shape::FlatMap {
                outer,
                outer_span,
                outer_reverse,
                inner,
                inner_reverse,
            } => keys_in(&rows[*outer], outer_span, *outer_reverse)
                .iter()
                .flat_map(|key| {
                    let group = tables[*inner].group_span(tables[*outer].suffix(key));
                    keys_in(&rows[*inner], &group, *inner_reverse)
                })
                .collect(),
            Shape::Chained { table } => group_heads(&tables[*table], &rows[*table]),
        }
    }

    /// A combinator pipeline, paged from its tokens inside one transaction
    /// (see [`run_paged`]). Three sequences must be the same: the pages put
    /// together, one uninterrupted run, and what the model says the pipeline
    /// returns.
    async fn op_combinator(&mut self, db: &SimDatabase, op: Op) {
        let what = op.profile().2;
        let mut plans = self.gen_plans();
        let shape = self.gen_shape(op, &mut plans);
        let page_budget = self.gen_page_budget();
        let codec = self.gen_codec();
        let reference_first = self.chance(50);
        let result = {
            let (shared, clock, tables) = (&self.shared, &self.clock, &self.tables);
            let (shape, plans, codec) = (&shape, &plans, &codec);
            shared
                .run(db, |trx, _| async move {
                    let trx: &Transaction = &trx;
                    let mut rows = Vec::new();
                    if reference_first {
                        for table in tables {
                            rows.push(read_span(trx, &table.span).await?);
                        }
                    }
                    let env = PagedEnv {
                        shared,
                        clock,
                        plans,
                        page_budget,
                        codec,
                        what,
                    };
                    let key_of = |kv: FdbValue| kv.key().to_vec();
                    let paged = match shape {
                        Shape::Pipeline {
                            span,
                            reverse,
                            skip,
                            filter_mod,
                            stop_mod,
                            ..
                        } => {
                            run_paged(trx, &env, |continuation, plan, _| {
                                // The count left to skip is in the continuation.
                                Ok(Skip::new(continuation, *skip as u64, |c| {
                                    leaf(trx, span, *reverse, c, plan)
                                })?
                                .filter(|kv: &FdbValue| keeps(kv.key(), *filter_mod))
                                .map_while(|kv: FdbValue| {
                                    (!ends(kv.key(), *stop_mod)).then(|| kv.key().to_vec())
                                })
                                .limit_rows(plan.wrap_limit))
                            })
                            .await?
                        }
                        Shape::Concat { first, second } => {
                            run_paged(trx, &env, |continuation, plan, _| {
                                // The second cursor is built later, by the
                                // concatenation: it owns its plan.
                                let later = plan.clone();
                                Ok(Concat::new(
                                    continuation,
                                    |c| leaf(trx, &first.1, first.2, c, plan),
                                    move |c| leaf(trx, &second.1, second.2, c, &later),
                                )?
                                .map(key_of)
                                .limit_rows(plan.wrap_limit))
                            })
                            .await?
                        }
                        Shape::Merge {
                            intersection,
                            children,
                            reverse,
                        } => {
                            let prefix_len = tables[0].prefix.len();
                            let merge_key = |kv: &FdbValue| MergeKey {
                                suffix: kv.key()[prefix_len..].to_vec(),
                                reverse: *reverse,
                            };
                            if *intersection {
                                run_paged(trx, &env, |continuation, plan, _| {
                                    Ok(Intersection::new(
                                        continuation,
                                        children.len(),
                                        |i, c| {
                                            leaf(trx, &tables[children[i]].span, *reverse, c, plan)
                                        },
                                        merge_key,
                                    )?
                                    .map(key_of)
                                    .limit_rows(plan.wrap_limit))
                                })
                                .await?
                            } else {
                                run_paged(trx, &env, |continuation, plan, _| {
                                    Ok(Union::new(
                                        continuation,
                                        children.len(),
                                        |i, c| {
                                            leaf(trx, &tables[children[i]].span, *reverse, c, plan)
                                        },
                                        merge_key,
                                    )?
                                    .map(key_of)
                                    .limit_rows(plan.wrap_limit))
                                })
                                .await?
                            }
                        }
                        Shape::FlatMap {
                            outer,
                            outer_span,
                            outer_reverse,
                            inner,
                            inner_reverse,
                        } => {
                            let (outer, inner) = (&tables[*outer], &tables[*inner]);
                            run_paged(trx, &env, |continuation, plan, _| {
                                let later = plan.clone();
                                Ok(FlatMap::new(
                                    continuation,
                                    |c| leaf(trx, outer_span, *outer_reverse, c, plan),
                                    |kv: &FdbValue| kv.key().to_vec(),
                                    move |kv: FdbValue, c: &Continuation| {
                                        // The rows of the inner table in the group
                                        // of the outer key.
                                        let group = inner.group_span(outer.suffix(kv.key()));
                                        leaf(trx, &group, *inner_reverse, c, &later)
                                    },
                                )?
                                .map(key_of)
                                .limit_rows(plan.wrap_limit))
                            })
                            .await?
                        }
                        Shape::Chained { table } => {
                            let table = &tables[*table];
                            run_paged(trx, &env, |continuation, plan, _| {
                                let snapshot = plan.snapshot;
                                Ok(Chained::new(
                                    trx,
                                    continuation,
                                    |position| Ok(table.key(position)),
                                    |key: &Vec<u8>| table.suffix(key).to_vec(),
                                    move |previous| next_head(trx, table, previous, snapshot),
                                )?
                                .limit_rows(plan.wrap_limit))
                            })
                            .await?
                        }
                    };
                    if !reference_first {
                        for table in tables {
                            rows.push(read_span(trx, &table.span).await?);
                        }
                    }
                    Ok::<_, FdbBindingError>((rows, paged))
                })
                .await
        };
        match result {
            Ok((rows, paged)) => {
                merge(&mut self.counters, &paged.stats);
                for (table, rows) in rows.iter().enumerate() {
                    let span = self.tables[table].span.clone();
                    self.check_reference(table, &span, rows);
                }
                let expected = self.expected_of(&shape, &rows);
                let context = format!("plans {plans:?}");
                self.expect_same(&format!("{what} pages"), &paged.paged, &expected, &context);
                self.expect_same(&format!("{what} straight"), &paged.straight, &expected, "");
            }
            Err(error) => self.run_error(what, &error),
        }
    }

    /// Two cursors on one transaction draw from the same key-value budget.
    ///
    /// The first one is drained, then the second one. Once the first one spent
    /// the budget, the second one still returns exactly one row, its free
    /// initial pass, then stops with `ScanLimitReached`.
    async fn op_shared_budget(&mut self, db: &SimDatabase) {
        const WHAT: &str = "shared_budget";
        let (a, b) = (
            self.rnd(TABLES as u32) as usize,
            self.rnd(TABLES as u32) as usize,
        );
        let (span_a, span_b) = (self.gen_span(a), self.gen_span(b));
        let (reverse_a, reverse_b) = (self.gen_reverse(), self.gen_reverse());
        let max = self.pick(&[1u64, 2, 3, 5, 8, 13, 30, 100]);
        let result = {
            let (shared, clock) = (&self.shared, &self.clock);
            let (span_a, span_b) = (&span_a, &span_b);
            shared
                .run(db, |trx, _| async move {
                    let rows_a = read_span(&trx, span_a).await?;
                    let rows_b = read_span(&trx, span_b).await?;
                    let plan = PagePlan {
                        max_kv: Some(max),
                        ..PagePlan::unlimited()
                    };
                    // Set once, before the cursors: a fresh accounting generation.
                    trx.set_client_budget(plan.budget(clock));
                    let start = Continuation::Start;
                    let mut first = leaf(&trx, span_a, reverse_a, &start, &plan)?;
                    let mut second = leaf(&trx, span_b, reverse_b, &start, &plan)?;
                    let first = drain(&mut first, &start, usize::MAX, shared, WHAT).await?;
                    let second = drain(&mut second, &start, usize::MAX, shared, WHAT).await?;
                    trx.clear_client_budget();
                    let keys = |drained: &support::Drained<FdbValue>| -> Vec<Vec<u8>> {
                        drained
                            .items
                            .iter()
                            .map(|(kv, _)| kv.key().to_vec())
                            .collect()
                    };
                    Ok::<_, FdbBindingError>((
                        (rows_a, keys(&first), first.stop),
                        (rows_b, keys(&second), second.stop),
                    ))
                })
                .await
        };
        let ((rows_a, got_a, stop_a), (rows_b, got_b, stop_b)) = match result {
            Ok(result) => result,
            Err(error) => return self.run_error(WHAT, &error),
        };
        self.check_reference(a, &span_a, &rows_a);
        self.check_reference(b, &span_b, &rows_b);
        let expected_a = keys_in(&rows_a, &span_a, reverse_a);
        let expected_b = keys_in(&rows_b, &span_b, reverse_b);
        let mut problems = Vec::new();
        if !expected_a.starts_with(&got_a) || !expected_b.starts_with(&got_b) {
            problems.push("a cursor did not return a prefix of its range");
        }
        if got_a.len() as u64 > max {
            problems.push("the first cursor went over the budget");
        }
        match stop_a {
            Some(NoNextReason::ScanLimitReached) => {
                self.bump("stop_scan_limit");
                // The budget is spent: the second cursor has its free pass
                // and nothing else.
                if got_b.len() != expected_b.len().min(1) {
                    problems.push("the second cursor did not return exactly its free pass");
                }
                let expected_stop = if expected_b.is_empty() {
                    NoNextReason::SourceExhausted
                } else {
                    self.bump("shared_budget_free_pass");
                    NoNextReason::ScanLimitReached
                };
                if stop_b != Some(expected_stop) {
                    problems.push("the second cursor stopped for the wrong reason");
                }
            }
            Some(NoNextReason::SourceExhausted) => {
                if got_a != expected_a {
                    problems.push("the first cursor is exhausted before the end of its range");
                }
                // What the first cursor left, and one row at least.
                let left = max.saturating_sub(got_a.len() as u64).max(1);
                if got_b.len() as u64 > left {
                    problems.push("the second cursor went over what was left of the budget");
                }
                match stop_b {
                    Some(NoNextReason::SourceExhausted) if got_b == expected_b => {}
                    Some(NoNextReason::ScanLimitReached) => {}
                    _ => problems.push("the second cursor stopped for the wrong reason"),
                }
            }
            _ => problems.push("the first cursor stopped for the wrong reason"),
        }
        for problem in problems {
            self.error(
                "CursorSharedBudgetViolation",
                format!(
                    "{problem}: budget {max}; first {} of {} {stop_a:?}; second {} of {} {stop_b:?}",
                    got_a.len(),
                    expected_a.len(),
                    got_b.len(),
                    expected_b.len()
                ),
            );
        }
    }

    /// A random continuation tree.
    fn gen_continuation(&self, depth: u32) -> Continuation {
        match self.rnd(if depth >= 3 { 3 } else { 5 }) {
            0 => Continuation::Start,
            1 => Continuation::End,
            2 => Continuation::At(self.gen_suffix()),
            _ => Continuation::Nested(
                (0..self.rnd(4))
                    .map(|_| self.gen_continuation(depth + 1))
                    .collect(),
            ),
        }
    }

    /// Nemesis: tokens and continuations that must be refused.
    ///
    /// Decoding never panics (a panic is a crash of the simulation), a token
    /// of another query or a corrupted one is an error with the bound codec,
    /// and whatever decodes re-encodes to the same value. A cursor refuses a
    /// position outside of its range and a continuation of the wrong shape,
    /// starts exhausted from `End` without reading, and a page that does not
    /// come from the scan is foreign.
    async fn op_bad_tokens(&mut self, db: &SimDatabase) {
        const WHAT: &str = "bad_tokens";
        let mut problems: Vec<String> = Vec::new();
        let mut rejected = 0;
        let query = u64::from(self.context.rnd());
        let bound = Codec::Bound(query);
        for _ in 0..8 {
            let continuation = self.gen_continuation(0);
            for codec in [&Codec::Default, &bound] {
                let token = codec.encode(&continuation);
                if codec.decode(&token).ok().as_ref() != Some(&continuation) {
                    problems.push(format!(
                        "{continuation:?} does not round-trip with {codec:?}"
                    ));
                }
                // Truncated, corrupted, or plain garbage.
                let mut bad = token.clone();
                match self.rnd(3) {
                    0 => bad.truncate(self.rnd(token.len() as u32) as usize),
                    1 => {
                        let at = self.rnd(token.len() as u32) as usize;
                        bad[at] ^= 1 << self.rnd(8);
                    }
                    _ => bad = (0..self.rnd(24)).map(|_| self.rnd(256) as u8).collect(),
                }
                match codec.decode(&bad) {
                    Err(_) => rejected += 1,
                    Ok(decoded) => {
                        if matches!(codec, Codec::Bound(_)) && bad.len() == token.len() {
                            problems.push(format!(
                                "the bound codec accepted the corrupted token {}",
                                hex(&bad)
                            ));
                        }
                        if codec.decode(&codec.encode(&decoded)).ok().as_ref() != Some(&decoded) {
                            problems.push(format!("{decoded:?} is not stable with {codec:?}"));
                        }
                    }
                }
            }
            // A token is the name of a position: two tokens never decode to
            // the same continuation. Elements added to a valid token, removed
            // from it or changed in it give a well-formed tuple; it is refused,
            // or it is the token of what it decodes to.
            let token = Continuation::to_bytes(&continuation);
            if let Ok(mut elements) = unpack::<Vec<Element>>(&token) {
                let extra = match self.rnd(5) {
                    0 => Element::Nil,
                    1 => Element::Bytes(Bytes::from(self.gen_suffix())),
                    2 => Element::String("a".into()),
                    _ => Element::Int(i64::from(self.rnd(5)) - 1),
                };
                let at = self.rnd(elements.len() as u32) as usize;
                match self.rnd(5) {
                    0 => elements.push(extra),
                    1 => elements.insert(at, extra),
                    2 => drop(elements.remove(at)),
                    3 => elements[at] = extra,
                    _ => elements.insert(at, elements[at].clone()),
                }
                let bad = pack(&Element::Tuple(elements));
                match Continuation::from_bytes(&bad) {
                    Err(_) => rejected += 1,
                    Ok(decoded) => {
                        self.bump("bad_token_well_formed");
                        if decoded.to_bytes() != bad {
                            problems.push(format!(
                                "the token {} decodes to {decoded:?}, whose token is {}",
                                hex(&bad),
                                hex(&decoded.to_bytes())
                            ));
                        }
                    }
                }
            } else {
                problems.push(format!("the token of {continuation:?} is not a tuple"));
            }
            let token = bound.encode(&continuation);
            match Codec::Bound(query.wrapping_add(1)).decode(&token) {
                Err(_) => rejected += 1,
                Ok(_) => problems.push("a token of another query was accepted".to_string()),
            }
        }
        if rejected > 0 {
            self.bump("bad_token_rejected");
        }

        let index = self.rnd(TABLES as u32) as usize;
        let rows = self.tables[index].model.len();
        let result = {
            let (shared, clock) = (&self.shared, &self.clock);
            let table = &self.tables[index];
            shared
                .run(db, |trx, _| async move {
                    let trx: &Transaction = &trx;
                    let span = &table.span;
                    let plan = PagePlan::unlimited();
                    let mut problems: Vec<String> = Vec::new();
                    let mut stats = Stats::new();
                    let start = Continuation::Start;

                    // Positions outside of the range: the sentinels.
                    let prefix = span.continuation_prefix();
                    for sentinel in &table.sentinels {
                        let position = Continuation::At(sentinel[prefix.len()..].to_vec());
                        for reverse in [false, true] {
                            match leaf(trx, span, reverse, &position, &plan) {
                                Err(_) => bump(&mut stats, "out_of_range_rejected"),
                                Ok(_) => problems.push(format!(
                                    "a cursor resumed at {position:?}, outside of its range"
                                )),
                            }
                        }
                    }
                    // Continuations of the wrong shape.
                    let at = Continuation::At(vec![0x41]);
                    let nested = Continuation::Nested(vec![start.clone(), at.clone()]);
                    let three = Continuation::Nested(vec![start.clone(); 3]);
                    let build = |c: &Continuation| leaf(trx, span, false, c, &plan);
                    let mut wrong_shapes = vec![
                        leaf(trx, span, false, &nested, &plan).is_err(),
                        Concat::new(&at, build, build).is_err(),
                        Concat::new(&three, build, build).is_err(),
                        Union::new(&at, 2, |_, c| build(c), |kv: &FdbValue| kv.key().to_vec())
                            .is_err(),
                        Union::new(
                            &three,
                            2,
                            |_, c| build(c),
                            |kv: &FdbValue| kv.key().to_vec(),
                        )
                        .is_err(),
                        Intersection::new(
                            &at,
                            2,
                            |_, c| build(c),
                            |kv: &FdbValue| kv.key().to_vec(),
                        )
                        .is_err(),
                        FlatMap::new(
                            &at,
                            build,
                            |kv: &FdbValue| kv.key().to_vec(),
                            |_: FdbValue, c: &Continuation| build(c),
                        )
                        .is_err(),
                    ];
                    wrong_shapes.push(
                        Chained::new(
                            trx,
                            &nested,
                            |position| Ok(position.to_vec()),
                            |key: &Vec<u8>| key.clone(),
                            move |previous| next_head(trx, table, previous, false),
                        )
                        .is_err(),
                    );
                    if wrong_shapes.iter().all(|refused| *refused) {
                        bump(&mut stats, "wrong_shape_rejected");
                    } else {
                        problems.push(format!(
                            "a continuation of the wrong shape was accepted: {wrong_shapes:?}"
                        ));
                    }

                    // From End, and over an empty range: exhausted at once,
                    // without a read.
                    let reads = trx.attempt_usage().call_get_range;
                    let mut ended = leaf(trx, span, false, &Continuation::End, &plan)?;
                    let empty = Span {
                        begin: span.end.clone(),
                        end: span.begin.clone(),
                    };
                    let mut nothing = leaf(trx, &empty, false, &start, &plan)?;
                    let ended =
                        drain(&mut ended, &Continuation::End, usize::MAX, shared, WHAT).await?;
                    let nothing = drain(&mut nothing, &start, usize::MAX, shared, WHAT).await?;
                    if ended.stop != Some(NoNextReason::SourceExhausted)
                        || nothing.stop != Some(NoNextReason::SourceExhausted)
                        || !ended.items.is_empty()
                        || !nothing.items.is_empty()
                        || trx.attempt_usage().call_get_range != reads
                    {
                        problems.push(
                            "a cursor from End or over an empty range read something".to_string(),
                        );
                    }

                    // The page of a cursor that no ScanState built.
                    let page = build(&start)?.into_page();
                    let mut scan = ScanState::range(span.begin.clone(), span.end.clone());
                    match scan.advance(page) {
                        Err(ScanError::ForeignPage) if scan.continuation().is_start() => {
                            bump(&mut stats, "foreign_page_rejected");
                        }
                        other => problems.push(format!("a page of no scan gave {other:?}")),
                    }

                    // fail_on_limit: the budget is an error instead of a stop.
                    trx.set_client_budget(
                        PagePlan {
                            max_kv: Some(1),
                            ..PagePlan::unlimited()
                        }
                        .budget(clock),
                    );
                    let mut strict =
                        KeyValueCursor::builder_range(span.begin.clone(), span.end.clone())
                            .fail_on_limit(true)
                            .build(trx)?;
                    let mut returned = 0;
                    let outcome = loop {
                        match strict.try_next().await {
                            Ok(Some(_)) => returned += 1,
                            Ok(None) => break strict.stop_reason(),
                            Err(FdbBindingError::ClientBudgetExceeded(exceeded))
                                if exceeded.kind == BudgetKind::KeysValuesFetched =>
                            {
                                bump(&mut stats, "fail_on_limit_errors");
                                break None;
                            }
                            Err(error) => return Err(error),
                        }
                    };
                    trx.clear_client_budget();
                    // One row for the budget (or the free pass), then the error,
                    // unless the range ends there.
                    let fine = match outcome {
                        None => returned == 1,
                        Some(NoNextReason::SourceExhausted) => returned <= 1,
                        Some(_) => false,
                    };
                    if !fine {
                        problems.push(format!(
                            "fail_on_limit: {returned} rows then {outcome:?} with a budget of 1"
                        ));
                    }
                    Ok::<_, FdbBindingError>((problems, stats, outcome.is_none()))
                })
                .await
        };
        match result {
            Ok((more, stats, failed_on_limit)) => {
                merge(&mut self.counters, &stats);
                problems.extend(more);
                if rows >= 2 && !failed_on_limit {
                    problems.push(format!(
                        "fail_on_limit did not fail on a table of {rows} rows"
                    ));
                }
            }
            Err(error) => self.run_error(WHAT, &error),
        }
        for problem in problems {
            self.error("CursorBadTokenViolation", problem);
        }
    }
}

// Multi-transaction operations.
impl CursorWorkload {
    fn make_scan(
        &self,
        table: usize,
        span: &Span,
        reverse: bool,
        token: Option<(&[u8], &Codec)>,
    ) -> Result<ScanState, FdbBindingError> {
        let table = &self.tables[table];
        // The three ways to build a state, so that each one is exercised.
        let scan = if table.subspace_range && span == &table.span {
            match token {
                None => ScanState::new(&table.subspace),
                Some((token, Codec::Default)) => ScanState::resume(&table.subspace, token)?,
                Some((token, codec)) => ScanState::resume_with(&table.subspace, token, codec)?,
            }
        } else {
            let scan = ScanState::range(span.begin.clone(), span.end.clone());
            match token {
                None => scan,
                Some((token, codec)) => scan.with_continuation(codec.decode(token)?),
            }
        };
        Ok(scan.reverse(reverse))
    }

    /// Nemesis: a page applied twice, the page applied to a clone, and the
    /// page of another scan. All must be refused, with the right error, and
    /// leave the state as it was. `scan` was just advanced by `page`.
    fn nemesis_pages(&mut self, scan: &mut ScanState, page: &Page, span: &Span) {
        let before = scan.continuation().clone();
        match scan.advance(page.clone()) {
            Err(ScanError::StalePage) if scan.continuation() == &before => {
                self.bump("stale_page_rejected");
            }
            other => self.error(
                "CursorStalePageAccepted",
                format!("replaying {page:?} on {scan:?} gave {other:?}"),
            ),
        }
        // A clone is another scan: same range, same position, other identity.
        let mut fork = scan.clone();
        match fork.advance(page.clone()) {
            Err(ScanError::ForeignPage) if fork.continuation() == &before => {
                self.bump("foreign_page_rejected");
            }
            result => self.error(
                "CursorForeignPageAccepted",
                format!("applying {page:?} to a clone gave {result:?}"),
            ),
        }
        // A state whose direction or continuation is set again is a new scan,
        // even when set to what it was: the page of the scan before is foreign
        // to it, not stale. The scan goes on with the new state.
        let reverse = scan.is_reverse();
        let placeholder = ScanState::range(span.begin.clone(), span.end.clone());
        let taken = std::mem::replace(scan, placeholder);
        let mut again = if self.chance(50) {
            taken.reverse(reverse)
        } else {
            taken.with_continuation(before.clone())
        };
        match again.advance(page.clone()) {
            Err(ScanError::ForeignPage)
                if again.continuation() == &before && again.is_reverse() == reverse =>
            {
                self.bump("foreign_page_rejected");
            }
            result => self.error(
                "CursorForeignPageAccepted",
                format!("applying {page:?} to the scan set again gave {result:?}"),
            ),
        }
        *scan = again;
        // Same range, at the start of the page: only the identity differs.
        let mut other = ScanState::range(span.begin.clone(), span.end.clone())
            .reverse(scan.is_reverse())
            .with_continuation(Continuation::Start);
        match other.advance(page.clone()) {
            Err(ScanError::ForeignPage) if other.continuation().is_start() => {
                self.bump("foreign_page_rejected");
            }
            result => self.error(
                "CursorForeignPageAccepted",
                format!("applying {page:?} to another scan gave {result:?}"),
            ),
        }
    }

    /// Reads `span` with a `ScanState`, one transaction per page, each page
    /// with its own plan. The rows leave the closure through its return value,
    /// so the rows of an attempt that is retried are dropped with it.
    async fn scan_rows(
        &mut self,
        db: &SimDatabase,
        table: usize,
        span: &Span,
        reverse: bool,
        nemesis: bool,
    ) -> Option<Vec<(Vec<u8>, Vec<u8>)>> {
        const WHAT: &str = "multi_txn_scan";
        let plans = self.gen_plans();
        let page_budget = self.gen_page_budget();
        let codec = self.gen_codec();
        let unlimited = PagePlan::unlimited();
        let mut scan = match self.make_scan(table, span, reverse, None) {
            Ok(scan) => scan,
            Err(error) => {
                self.error("CursorScanStateRefused", format!("{error:?}"));
                return None;
            }
        };
        let mut rows = Vec::new();
        let mut page_no = 0;
        while !scan.is_exhausted() {
            let plan = if page_no >= page_budget {
                &unlimited
            } else {
                &plans[page_no % plans.len()]
            };
            let result = {
                let (shared, clock, scan) = (&self.shared, &self.clock, &scan);
                shared
                    .run(db, |trx, _| async move {
                        trx.set_client_budget(plan.budget(clock));
                        // Every attempt starts from the committed continuation.
                        let start = scan.continuation();
                        let mut cursor = scan.cursor_with(&trx, plan.options())?;
                        let drained = drain(&mut cursor, start, plan.cap, shared, WHAT).await?;
                        check_kv_page(shared, WHAT, span, start, &drained, &cursor, plan);
                        check_budget(
                            shared,
                            WHAT,
                            plan,
                            drained.items.len(),
                            drained.stop,
                            &PageReads::plain_leaf(&trx),
                        );
                        let page = cursor.into_page();
                        check_page(shared, WHAT, &page, &drained);
                        let rows: Vec<(Vec<u8>, Vec<u8>)> = drained
                            .items
                            .iter()
                            .map(|(kv, _)| (kv.key().to_vec(), kv.value().to_vec()))
                            .collect();
                        Ok::<_, FdbBindingError>((page, rows))
                    })
                    .await
            };
            let (page, page_rows) = match result {
                Ok(result) => result,
                Err(error) => {
                    self.run_error(WHAT, &error);
                    return None;
                }
            };
            self.bump("pages");
            self.bump(reason_counter(page.reason()));
            if page_no > 0 {
                self.bump("resumes");
            }
            if page.items() == 0 && !page.is_exhausted() {
                self.error("CursorNoProgress", format!("{WHAT}: {page:?}"));
                return None;
            }
            rows.extend(page_rows);
            // The run returned Ok: the page is committed, the state may move.
            if let Err(error) = scan.advance(page.clone()) {
                self.error(
                    "CursorPageRefused",
                    format!("{error:?}: {page:?} on {scan:?}"),
                );
                return None;
            }
            if nemesis && self.has(knob::STALE_PAGE) {
                self.nemesis_pages(&mut scan, &page, span);
            }
            // The token leaves the process and comes back: a new state, built
            // from the token only.
            if self.chance(30) {
                let token = codec.encode(scan.continuation());
                match self.make_scan(table, span, reverse, Some((&token, &codec))) {
                    Ok(resumed) if resumed.continuation() == scan.continuation() => {
                        scan = resumed;
                        self.bump("scans_resumed_from_token");
                    }
                    other => {
                        self.error(
                            "CursorTokenResumeMismatch",
                            format!("{other:?} from the token of {scan:?}"),
                        );
                        return None;
                    }
                }
            }
            page_no += 1;
        }
        if reverse {
            self.bump("reverse_scans");
        }
        Some(rows)
    }

    /// A read-only `ScanState` scan. Nothing else of this client runs during
    /// the scan, so its rows are exactly the rows of the model, values
    /// included, in scan order.
    async fn op_multi_txn_scan(&mut self, db: &SimDatabase) {
        let table = self.rnd(TABLES as u32) as usize;
        let span = self.gen_span(table);
        let reverse = self.gen_reverse();
        if let Some(rows) = self.scan_rows(db, table, &span, reverse, true).await {
            self.expect_model(table, &span, reverse, &rows, "multi_txn_scan");
        }
    }

    fn expect_model(
        &mut self,
        table: usize,
        span: &Span,
        reverse: bool,
        rows: &[(Vec<u8>, Vec<u8>)],
        what: &str,
    ) {
        let mut expected: Vec<(Vec<u8>, Vec<u8>)> = self.tables[table]
            .model
            .range(span.begin.clone()..span.end.clone())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if reverse {
            expected.reverse();
        }
        let got_keys: Vec<Vec<u8>> = rows.iter().map(|(k, _)| k.clone()).collect();
        let expected_keys: Vec<Vec<u8>> = expected.iter().map(|(k, _)| k.clone()).collect();
        let context = format!("table {table} span {span:?} reverse {reverse}");
        self.expect_same(what, &got_keys, &expected_keys, &context);
        if got_keys == expected_keys && rows != expected.as_slice() {
            self.error(
                "CursorValueMismatch",
                format!("{what}: right keys, wrong values; {context}"),
            );
        }
    }

    /// Draws the pipeline of a combinator scan: a concatenation, a merge or a
    /// flat map.
    fn gen_scan_shape(&self) -> Shape {
        let op = self.pick(&[Op::Concat, Op::Union, Op::Intersection, Op::FlatMap]);
        let mut shape = self.gen_shape(op, &mut []);
        // The two parts of a concatenation must not overlap, or a row would
        // legitimately come twice.
        if let Shape::Concat { first, second } = &mut shape
            && first.0 == second.0
        {
            second.0 = (first.0 + 1) % TABLES;
            second.1 = self.gen_span(second.0);
        }
        shape
    }

    /// What a combinator scan must return for these rows, as identities (see
    /// [`scan_page`]).
    fn expected_ids(&self, shape: &Shape, rows: &[Vec<(Vec<u8>, Vec<u8>)>]) -> Vec<Vec<u8>> {
        let tables = &self.tables;
        match shape {
            Shape::Merge { children, .. } => self
                .expected_of(shape, rows)
                .iter()
                .map(|key| tables[children[0]].suffix(key).to_vec())
                .collect(),
            Shape::FlatMap {
                outer,
                outer_span,
                outer_reverse,
                inner,
                inner_reverse,
            } => keys_in(&rows[*outer], outer_span, *outer_reverse)
                .iter()
                .flat_map(|key| {
                    let group = tables[*inner].group_span(tables[*outer].suffix(key));
                    keys_in(&rows[*inner], &group, *inner_reverse)
                        .into_iter()
                        .map(|inner| pack(&(key.clone(), inner)))
                        .collect::<Vec<_>>()
                })
                .collect(),
            _ => self.expected_of(shape, rows),
        }
    }

    /// The rows an identity was computed from: if none of them changed during
    /// the scan, the scan owes the identity exactly once (or never, if it is
    /// not part of the result).
    fn sources(&self, shape: &Shape, id: &[u8]) -> Vec<Vec<u8>> {
        match shape {
            Shape::Merge { children, .. } => children
                .iter()
                .map(|child| self.tables[*child].key(id))
                .collect(),
            Shape::FlatMap { .. } => match unpack::<(Vec<u8>, Vec<u8>)>(id) {
                Ok((outer, inner)) => vec![outer, inner],
                Err(_) => Vec::new(),
            },
            _ => vec![id.to_vec()],
        }
    }

    /// A combinator pipeline scanned across transactions, one page each,
    /// while the tables change between the pages: random mutations, and the
    /// nemesis that deletes the very rows the last item came from.
    ///
    /// What a scan guarantees then: an item computed from rows that nobody
    /// touched during the scan is returned exactly once if it belongs to the
    /// result, never otherwise. And a resume never fails: the continuation of
    /// a page stays valid whatever happened to the rows it points at.
    async fn op_combinator_scan(&mut self, db: &SimDatabase) {
        const WHAT: &str = "combinator_scan";
        let shape = self.gen_scan_shape();
        let codec = self.gen_codec();
        let page_budget = self.gen_page_budget();
        let unlimited = PagePlan::unlimited();
        self.touched = Some(BTreeSet::new());
        let mut continuation = Continuation::Start;
        let mut ids: Vec<Vec<u8>> = Vec::new();
        let mut complete = false;
        for page_no in 0..10_000 {
            let plan = if page_no >= page_budget {
                unlimited.clone()
            } else {
                self.gen_plan()
            };
            let result = {
                let (shared, clock, tables) = (&self.shared, &self.clock, &self.tables);
                let (shape, plan, continuation) = (&shape, &plan, &continuation);
                shared
                    .run(db, |trx, _| async move {
                        scan_page(&trx, tables, shape, continuation, plan, clock, shared).await
                    })
                    .await
            };
            let (page, stop, next) = match result {
                Ok(result) => result,
                // An error of FoundationDB that the runner does not retry says
                // nothing about the cursors. Any other error is a resume that
                // was refused.
                Err(error) if error.get_fdb_error().is_some() => {
                    self.run_error(WHAT, &error);
                    break;
                }
                Err(error) => {
                    self.error(
                        "CursorResumeRefused",
                        format!(
                            "{error:?} resuming {} at {continuation:?}",
                            shape.describe()
                        ),
                    );
                    break;
                }
            };
            self.bump("pages");
            self.bump(reason_counter(stop));
            if page_no > 0 {
                self.bump("resumes");
            }
            if page.is_empty() && !next.is_end() {
                self.bump("pages_without_item");
                if next == continuation {
                    self.error(
                        "CursorNoProgress",
                        format!("{WHAT}: {stop:?} at {continuation:?} without item, plan {plan:?}"),
                    );
                    break;
                }
            }
            let last = page.last().cloned();
            ids.extend(page);
            continuation = match through_token(&codec, &next, &self.shared, WHAT) {
                Ok(continuation) => continuation,
                Err(error) => {
                    self.error("CursorTokenRefused", format!("{error:?}"));
                    break;
                }
            };
            if continuation.is_end() {
                complete = true;
                break;
            }
            // Between two pages, the tables change.
            if self.has(knob::RESUME_KEY)
                && self.chance(35)
                && let Some(last) = last
            {
                // Nemesis: the rows the scan stopped on disappear.
                let mutations: Vec<Mutation> = self
                    .sources(&shape, &last)
                    .into_iter()
                    .filter_map(|key| {
                        let table = self
                            .tables
                            .iter()
                            .position(|table| table.model.contains_key(&key))?;
                        self.chance(60).then_some(Mutation::Clear(table, key))
                    })
                    .collect();
                if !mutations.is_empty() {
                    self.bump("mutation_current_row");
                    self.commit(db, WHAT, &mutations).await;
                }
            } else if self.chance(50) {
                self.op_mutate(db).await;
            }
        }
        let touched = self.touched.take().unwrap_or_default();
        if !complete {
            return;
        }
        self.bump("combinator_scans_completed");
        // The untouched part of the result: exactly once.
        let rows: Vec<Vec<(Vec<u8>, Vec<u8>)>> = self.tables.iter().map(Table::rows).collect();
        let clean = |id: &Vec<u8>| {
            self.sources(&shape, id)
                .iter()
                .all(|key| !touched.contains(key))
        };
        let mut expected: Vec<Vec<u8>> = self
            .expected_ids(&shape, &rows)
            .into_iter()
            .filter(clean)
            .collect();
        let mut got: Vec<Vec<u8>> = ids.iter().filter(|id| clean(id)).cloned().collect();
        expected.sort();
        got.sort();
        // A flat map only knows the outer item it stopped in by the
        // continuation of the outer cursor. When an outer row is inserted
        // before that item and the next page ends inside the new row, the
        // item restarts from its first inner row: at least once then, never
        // lost. Exactly once as long as the outer table did not change.
        if let Shape::FlatMap { outer, .. } = &shape
            && touched
                .iter()
                .any(|key| key.starts_with(&self.tables[*outer].prefix))
        {
            self.bump("flat_map_scans_at_least_once");
            got.dedup();
        }
        if got != expected {
            let context = format!(
                "{} items, {} rows touched, shape {}",
                ids.len(),
                touched.len(),
                shape.describe()
            );
            self.expect_same(
                "combinator_scan, untouched items, sorted",
                &got,
                &expected,
                &context,
            );
        }
    }

    /// The rows of the model a job reads between two committed positions: after
    /// `from`, up to `to` included, in scan order, with their amount.
    fn model_between(
        &self,
        table: usize,
        reverse: bool,
        from: &Continuation,
        to: &Continuation,
    ) -> Vec<(Vec<u8>, i64)> {
        let table = &self.tables[table];
        let span = &table.span;
        if from.is_end() || to.is_start() {
            return Vec::new();
        }
        let from = from.position().map(|position| span.absolute(position));
        let to = to.position().map(|position| span.absolute(position));
        let mut rows: Vec<(Vec<u8>, i64)> = table
            .model
            .range(span.begin.clone()..span.end.clone())
            .filter(|(key, _)| {
                if reverse {
                    from.as_ref().is_none_or(|from| *key < from)
                        && to.as_ref().is_none_or(|to| *key >= to)
                } else {
                    from.as_ref().is_none_or(|from| *key > from)
                        && to.as_ref().is_none_or(|to| *key <= to)
                }
            })
            .map(|(key, value)| (key.clone(), amount(value)))
            .collect();
        if reverse {
            rows.reverse();
        }
        rows
    }

    /// The job moved to `position`: the rows of the model up to there are now
    /// accounted, once.
    fn account(&mut self, job: &mut Job, position: Continuation) {
        for (key, amount) in self.model_between(job.table, job.reverse, &job.position, &position) {
            self.ledger_expected += 1;
            if job.expected.insert(key.clone(), amount).is_some() {
                self.error(
                    "CursorJobWentBack",
                    format!("{} is accounted twice", hex(&key)),
                );
            }
        }
        job.position = position;
    }

    async fn job_start(&mut self, db: &SimDatabase) {
        let id = self.next_job_id;
        self.next_job_id += 1;
        let table = self.rnd(TABLES as u32) as usize;
        let reverse = self.gen_reverse();
        let codec = self.gen_codec();
        let subspace = self.root.subspace(&("job", i64::from(self.client_id), id));
        let mut job = Job {
            table,
            reverse,
            codec,
            subspace,
            scan: None,
            position: Continuation::Start,
            expected: BTreeMap::new(),
            pages: 0,
            uncertain: false,
            pages_unknown: false,
        };
        let span = self.tables[table].span.clone();
        job.scan = match self.make_scan(table, &span, reverse, None) {
            Ok(scan) => Some(scan),
            Err(error) => return self.error("CursorScanStateRefused", format!("{error:?}")),
        };
        let result = {
            let job = &job;
            self.shared
                .run(db, |trx, _| async move {
                    let (begin, end) = job.subspace.range();
                    trx.clear_range(&begin, &end);
                    trx.set(
                        &job.checkpoint_key(),
                        &job.codec.encode(&Continuation::Start),
                    );
                    Ok::<_, FdbBindingError>(())
                })
                .await
        };
        match result {
            Ok(()) => {
                self.bump("jobs_started");
                self.job = Some(job);
            }
            Err(error) => self.run_error("job_start", &error),
        }
    }

    /// After a crash, or a run that failed: the state is rebuilt from the
    /// stored token, and only from it.
    async fn job_resume(&mut self, db: &SimDatabase, job: &mut Job) -> bool {
        let result = {
            let key = job.checkpoint_key();
            let key = &key;
            self.shared
                .run(db, |trx, _| async move {
                    Ok::<_, FdbBindingError>(trx.get(key, false).await?.map(|v| v.to_vec()))
                })
                .await
        };
        let token = match result {
            Ok(Some(token)) => token,
            Ok(None) => {
                self.error("CursorJobCheckpointLost", String::new());
                return false;
            }
            Err(error) => {
                self.run_error("job_resume", &error);
                return false;
            }
        };
        let span = self.tables[job.table].span.clone();
        let scan = match self.make_scan(job.table, &span, job.reverse, Some((&token, &job.codec))) {
            Ok(scan) => scan,
            Err(error) => {
                self.error("CursorJobTokenRefused", format!("{error:?}"));
                return false;
            }
        };
        if scan.continuation() != &job.position {
            // The stored position can only be ahead of ours if a run failed
            // without telling whether it committed.
            if !job.uncertain {
                self.error(
                    "CursorJobCheckpointMoved",
                    format!(
                        "stored {:?}, expected {:?}",
                        scan.continuation(),
                        job.position
                    ),
                );
            }
            self.bump("job_unknown_pages_adopted");
            self.account(job, scan.continuation().clone());
        }
        job.uncertain = false;
        job.scan = Some(scan);
        self.bump("job_crash_resumes");
        true
    }

    /// One transaction of the job. Returns whether the job is still usable.
    async fn job_page(&mut self, db: &SimDatabase, job: &mut Job) -> bool {
        const WHAT: &str = "job";
        if job.scan.is_none() && !self.job_resume(db, job).await {
            return false;
        }
        if job.position.is_end() {
            return true;
        }
        let plan = self.gen_plan();
        let hot = self.has(knob::CONFLICTS).then(|| self.hot_key());
        let ledger = self.ledger_key();
        let result = {
            let (shared, clock) = (&self.shared, &self.clock);
            let span = &self.tables[job.table].span;
            let scan = job.scan.as_ref().expect("resumed above");
            let (job, plan, hot, ledger) = (&*job, &plan, &hot, &ledger);
            shared
                .run(db, |trx, maybe_committed| async move {
                    // Exactly-once: the checkpoint is read in the transaction that
                    // moves it. If it is not where the state is, an earlier attempt
                    // of this run committed, and this one must not do it again.
                    let start = scan.continuation();
                    let start_token = job.codec.encode(start);
                    let stored = trx.get(&job.checkpoint_key(), false).await?;
                    if stored.as_deref() != Some(start_token.as_slice()) {
                        return Ok(PageOutcome::AlreadyApplied {
                            stored: stored.map(|token| token.to_vec()),
                            maybe_committed,
                        });
                    }
                    // Conflicts with every mutation of every client.
                    if let Some(hot) = hot {
                        trx.get(hot, false).await?;
                    }
                    trx.set_client_budget(plan.budget(clock));
                    let mut cursor = scan.cursor_with(&trx, plan.options())?;
                    let drained = drain(&mut cursor, start, plan.cap, shared, WHAT).await?;
                    check_kv_page(shared, WHAT, span, start, &drained, &cursor, plan);
                    check_budget(
                        shared,
                        WHAT,
                        plan,
                        drained.items.len(),
                        drained.stop,
                        &PageReads::plain_leaf(&trx),
                    );
                    let page = cursor.into_page();
                    check_page(shared, WHAT, &page, &drained);
                    trx.clear_client_budget();

                    // The effects, none of them idempotent, the log entry and the
                    // checkpoint: one transaction.
                    let seen = job.seen();
                    let mut rows = Vec::new();
                    let mut sum = 0;
                    for (kv, _) in &drained.items {
                        let amount = amount(kv.value());
                        trx.atomic_op(
                            &seen.pack(&(kv.key(),)),
                            &1i64.to_le_bytes(),
                            MutationType::Add,
                        );
                        sum += amount;
                        rows.push((kv.key().to_vec(), amount));
                    }
                    trx.atomic_op(&job.sum_key(), &sum.to_le_bytes(), MutationType::Add);
                    trx.atomic_op(
                        ledger,
                        &(rows.len() as i64).to_le_bytes(),
                        MutationType::Add,
                    );
                    let end_token = job.codec.encode(page.continuation());
                    trx.set(&job.checkpoint_key(), &end_token);
                    trx.atomic_op(
                        &job.log()
                            .pack_with_versionstamp(&(Versionstamp::incomplete(0),)),
                        &pack(&(start_token, end_token, rows.len() as i64)),
                        MutationType::SetVersionstampedKey,
                    );
                    Ok::<_, FdbBindingError>(PageOutcome::Applied { page, rows })
                })
                .await
        };
        match result {
            Ok(PageOutcome::Applied { page, rows }) => {
                self.bump("pages");
                self.bump("job_pages");
                self.bump(reason_counter(page.reason()));
                if job.pages > 0 || job.pages_unknown {
                    self.bump("resumes");
                }
                job.pages += 1;
                // The page holds exactly the rows of the model between the
                // committed position and its own: rows that were there when it
                // ran are read once, rows cleared before are not, rows added
                // behind the position are not.
                let expected =
                    self.model_between(job.table, job.reverse, &job.position, page.continuation());
                if rows != expected {
                    let got: Vec<Vec<u8>> = rows.iter().map(|(k, _)| k.clone()).collect();
                    let wanted: Vec<Vec<u8>> = expected.iter().map(|(k, _)| k.clone()).collect();
                    self.error(
                        "CursorJobPageMismatch",
                        format!(
                            "from {:?} to {:?} reverse {}: got {} expected {} (or other amounts), plan {plan:?}",
                            job.position,
                            page.continuation(),
                            job.reverse,
                            hex_list(&got),
                            hex_list(&wanted)
                        ),
                    );
                }
                self.account(job, page.continuation().clone());
                let scan = job.scan.as_mut().expect("resumed above");
                if let Err(error) = scan.advance(page.clone()) {
                    self.error("CursorPageRefused", format!("{error:?}: {page:?}"));
                    return false;
                }
                if self.has(knob::STALE_PAGE) {
                    let span = self.tables[job.table].span.clone();
                    let mut scan = job.scan.take().expect("resumed above");
                    self.nemesis_pages(&mut scan, &page, &span);
                    job.scan = Some(scan);
                }
                true
            }
            Ok(PageOutcome::AlreadyApplied {
                stored,
                maybe_committed,
            }) => {
                // Only this client moves the checkpoint, and it only runs one
                // page at a time: the runner must have seen an unknown commit.
                if !maybe_committed {
                    self.error(
                        "CursorJobCheckpointMoved",
                        format!(
                            "the checkpoint is not at {:?} and no attempt may have committed",
                            job.position
                        ),
                    );
                }
                self.bump("job_replays_detected");
                job.pages_unknown = true;
                let position = stored.and_then(|token| job.codec.decode(&token).ok());
                if let Some(position) = position {
                    self.account(job, position);
                    // Rebuilt from the stored token on the next page.
                    job.scan = None;
                    true
                } else {
                    self.error("CursorJobCheckpointLost", String::new());
                    false
                }
            }
            Err(error) => {
                self.run_error(WHAT, &error);
                job.uncertain = true;
                job.pages_unknown = true;
                job.scan = None;
                true
            }
        }
    }

    /// The conservation laws of a finished job. Returns `false` when the
    /// verification could not run.
    async fn job_verify(&mut self, db: &SimDatabase, job: &Job) -> bool {
        let result = {
            self.shared
                .run(db, |trx, _| async move {
                    let (begin, end) = job.seen().range();
                    let seen: Vec<FdbValue> = trx
                        .get_ranges_keyvalues(RangeOption::from((begin, end)), false)
                        .try_collect()
                        .await?;
                    let (begin, end) = job.log().range();
                    let log: Vec<FdbValue> = trx
                        .get_ranges_keyvalues(RangeOption::from((begin, end)), false)
                        .try_collect()
                        .await?;
                    let sum = trx.get(&job.sum_key(), false).await?;
                    let checkpoint = trx.get(&job.checkpoint_key(), false).await?;
                    let seen: Vec<(Vec<u8>, i64)> = seen
                        .iter()
                        .map(|kv| (kv.key().to_vec(), le_i64(Some(kv.value()))))
                        .collect();
                    let log: Vec<Vec<u8>> = log.iter().map(|kv| kv.value().to_vec()).collect();
                    Ok::<_, FdbBindingError>((
                        seen,
                        log,
                        le_i64(sum.as_deref()),
                        checkpoint.map(|token| token.to_vec()),
                    ))
                })
                .await
        };
        let (seen, log, sum, checkpoint) = match result {
            Ok(result) => result,
            Err(error) => {
                self.run_error("job_verify", &error);
                return false;
            }
        };
        let mut problems = Vec::new();

        // Exactly once: one counter per accounted row, each at 1.
        let seen_subspace = job.seen();
        let mut counted = Vec::new();
        for (key, count) in &seen {
            match seen_subspace.unpack::<(Vec<u8>,)>(key) {
                Ok((key,)) => {
                    if *count != 1 {
                        problems.push(format!("{} was accounted {count} times", hex(&key)));
                    }
                    counted.push(key);
                }
                Err(error) => problems.push(format!("unreadable seen key: {error:?}")),
            }
        }
        let expected: Vec<Vec<u8>> = job.expected.keys().cloned().collect();
        if counted != expected {
            problems.push(format!(
                "accounted rows {} expected {}",
                hex_list(&counted),
                hex_list(&expected)
            ));
        }
        // Conservation of the amounts.
        let expected_sum: i64 = job.expected.values().sum();
        if sum != expected_sum {
            problems.push(format!("sum {sum}, expected {expected_sum}"));
        }
        // The log is a chain from Start to End, in commit order.
        let mut position = Continuation::Start;
        let mut logged = 0;
        for entry in &log {
            let decoded =
                unpack::<(Vec<u8>, Vec<u8>, i64)>(entry)
                    .ok()
                    .and_then(|(start, end, rows)| {
                        Some((
                            job.codec.decode(&start).ok()?,
                            job.codec.decode(&end).ok()?,
                            rows,
                        ))
                    });
            let Some((start, end, rows)) = decoded else {
                problems.push("unreadable log entry".to_string());
                break;
            };
            if start != position {
                problems.push(format!(
                    "a page started at {start:?}, the previous one ended at {position:?}"
                ));
            }
            position = end;
            logged += rows;
        }
        if !position.is_end() {
            problems.push(format!("the log ends at {position:?}"));
        }
        if logged != expected.len() as i64 {
            problems.push(format!(
                "the log holds {logged} rows, expected {}",
                expected.len()
            ));
        }
        if !job.pages_unknown && log.len() as u64 != job.pages {
            problems.push(format!(
                "{} pages logged, {} committed",
                log.len(),
                job.pages
            ));
        }
        if checkpoint
            .and_then(|token| job.codec.decode(&token).ok())
            .is_none_or(|position| !position.is_end())
        {
            problems.push("the checkpoint of a finished job is not End".to_string());
        }
        for problem in problems {
            self.error("CursorJobConservationViolation", problem);
        }
        self.bump("jobs_verified");
        true
    }

    /// A few pages of the current job, starting one if there is none, and its
    /// verification when it reaches the end. Mutations run between two steps,
    /// so the table changes between the pages of a job.
    async fn op_job_step(&mut self, db: &SimDatabase) {
        let Some(mut job) = self.job.take() else {
            return self.job_start(db).await;
        };
        for _ in 0..=self.rnd(3) {
            if job.position.is_end() || !self.job_page(db, &mut job).await {
                break;
            }
            // Nemesis: the process running the job dies between two pages.
            // In the forced tail, once, after the second page.
            let crash = match &self.forced {
                Some(_) => job.pages == 2 && job.scan.is_some(),
                None => self.has(knob::CRASH) && self.chance(20),
            };
            if crash {
                job.scan = None;
                self.bump("job_crashes");
            }
        }
        if job.position.is_end() && self.job_verify(db, &job).await {
            return;
        }
        self.job = Some(job);
    }

    /// Runs the current job to its end and verifies it.
    async fn job_finish(&mut self, db: &SimDatabase) {
        let Some(mut job) = self.job.take() else {
            return;
        };
        for _ in 0..10_000 {
            if job.position.is_end() {
                if self.job_verify(db, &job).await {
                    return;
                }
            } else if !self.job_page(db, &mut job).await {
                break;
            }
        }
        self.error(
            "CursorJobStuck",
            format!("at {:?} after {} pages", job.position, job.pages),
        );
    }
}

// Lifecycle.
impl CursorWorkload {
    async fn run_op(&mut self, db: &SimDatabase, op: Op) {
        self.bump(op.profile().2);
        match op {
            Op::Mutate => self.op_mutate(db).await,
            Op::PagedRead => self.op_paged_read(db).await,
            Op::MultiTxnScan => self.op_multi_txn_scan(db).await,
            Op::JobStep => self.op_job_step(db).await,
            Op::SharedBudget => self.op_shared_budget(db).await,
            Op::CombinatorScan => self.op_combinator_scan(db).await,
            Op::BadTokens => self.op_bad_tokens(db).await,
            Op::CommonsMutate => self.op_commons_mutate(db).await,
            Op::CommonsScan => self.op_commons_scan(db).await,
            Op::TreeScan => self.op_tree_scan(db).await,
            Op::TreeMutate => self.op_tree_mutate(db).await,
            Op::Pipeline
            | Op::Concat
            | Op::Union
            | Op::Intersection
            | Op::FlatMap
            | Op::Chained => self.op_combinator(db, op).await,
        }
        self.flush_violations();
    }

    /// A weighted choice among the operations this client has.
    fn pick_op(&self) -> Op {
        let enabled: Vec<(Op, u32)> = Op::ALL
            .iter()
            .map(|op| (*op, op.profile()))
            .filter(|(_, (knob, _, _))| *knob == 0 || self.has(*knob))
            .filter(|(op, _)| self.commons || !matches!(op, Op::CommonsMutate | Op::CommonsScan))
            .map(|(op, (_, weight, _))| (op, weight))
            .collect();
        let total: u32 = enabled.iter().map(|(_, weight)| weight).sum();
        let mut roll = self.rnd(total);
        for (op, weight) in &enabled {
            if roll < *weight {
                return *op;
            }
            roll -= weight;
        }
        Op::Mutate
    }

    /// The deterministic tail of client 0: every knob on, every operation, in
    /// both directions, with plans that reach each stop reason that does not
    /// depend on the simulator. `check()` requires the witnesses it leaves.
    async fn forced_tail(&mut self, db: &SimDatabase) {
        self.swarm = knob::ALL;
        self.job_finish(db).await;
        let plan = PagePlan::unlimited;
        let plans = vec![
            PagePlan {
                row_limit: 2,
                ..plan()
            },
            PagePlan {
                max_kv: Some(3),
                ..plan()
            },
            PagePlan {
                max_bytes: Some(1),
                ..plan()
            },
            PagePlan { cap: 1, ..plan() },
            PagePlan {
                time: Some(Duration::ZERO),
                ..plan()
            },
            PagePlan {
                row_limit: 1,
                max_kv: Some(0),
                wrap_limit: 1,
                ..plan()
            },
        ];
        for reverse in [false, true] {
            self.top_up(db).await;
            self.forced = Some(Forced {
                plans: plans.clone(),
                reverse,
            });
            for op in Op::ALL {
                let commons_op = matches!(op, Op::CommonsMutate | Op::CommonsScan);
                if op != Op::JobStep && (self.commons || !commons_op) {
                    self.forced_plan.set(0);
                    self.run_op(db, op).await;
                }
            }
            // A whole job, with a crash in the middle. The mutations above
            // may have cleared most of a table: the crash comes after the
            // second page, the job needs a third one.
            self.top_up(db).await;
            self.forced_plan.set(0);
            let verified = self.count("jobs_verified");
            for _ in 0..200 {
                if self.count("jobs_verified") > verified {
                    break;
                }
                self.run_op(db, Op::JobStep).await;
            }
        }
        self.forced = None;
    }

    /// The final state: the tables are the models, by a plain read and by
    /// cursor scans in both directions, and the sentinels around every range
    /// are untouched.
    async fn check_tables(&mut self, db: &SimDatabase) {
        let result = {
            let tables = &self.tables;
            self.shared
                .run(db, |trx, _| async move {
                    let mut rows = Vec::new();
                    let mut sentinels = 0;
                    for table in tables {
                        rows.push(read_span(&trx, &table.span).await?);
                        for sentinel in &table.sentinels {
                            if trx.get(sentinel, false).await?.as_deref() == Some(b"sentinel") {
                                sentinels += 1;
                            }
                        }
                    }
                    Ok::<_, FdbBindingError>((rows, sentinels))
                })
                .await
        };
        match result {
            Ok((rows, sentinels)) => {
                let expected: usize = self.tables.iter().map(|table| table.sentinels.len()).sum();
                if sentinels != expected {
                    self.error(
                        "CursorSentinelLost",
                        format!("{sentinels} of {expected} sentinels left"),
                    );
                }
                for (table, rows) in rows.iter().enumerate() {
                    let span = self.tables[table].span.clone();
                    self.check_reference(table, &span, rows);
                }
            }
            Err(error) => self.error("CursorCheckRunFailed", format!("{error:?}")),
        }
        for table in 0..TABLES {
            let span = self.tables[table].span.clone();
            for reverse in [false, true] {
                match self.scan_rows(db, table, &span, reverse, false).await {
                    Some(rows) => self.expect_model(table, &span, reverse, &rows, "final scan"),
                    None => self.error("CursorCheckRunFailed", "final scan"),
                }
            }
        }
    }

    /// Conservation across every job of the client: the ledger, an atomic add
    /// in the transaction of every page, holds the number of rows accounted.
    async fn check_ledger(&mut self, db: &SimDatabase) {
        let key = self.ledger_key();
        let result = {
            let key = &key;
            self.shared
                .run(db, |trx, _| async move {
                    Ok::<_, FdbBindingError>(le_i64(trx.get(key, false).await?.as_deref()))
                })
                .await
        };
        match result {
            Ok(ledger) if ledger == self.ledger_expected => {}
            Ok(ledger) => self.error(
                "CursorLedgerViolation",
                format!(
                    "the ledger holds {ledger}, the jobs accounted {} rows",
                    self.ledger_expected
                ),
            ),
            Err(error) => self.error("CursorCheckRunFailed", format!("{error:?}")),
        }
    }
}

impl RustWorkload for CursorWorkload {
    async fn setup(&mut self, db: SimDatabase) {
        // Every client fills its own tables, and plants the sentinels around
        // them.
        let mut mutations = Vec::new();
        for (index, table) in self.tables.iter().enumerate() {
            for _ in 0..INITIAL_ROWS {
                let key = table.key(&self.gen_suffix());
                mutations.push(Mutation::Set(index, key, self.gen_value()));
            }
        }
        let sentinels: Vec<Vec<u8>> = self
            .tables
            .iter()
            .flat_map(|table| table.sentinels.clone())
            .collect();
        let result = {
            let (mutations, sentinels) = (&mutations, &sentinels);
            self.shared
                .run(&db, |trx, _| async move {
                    for mutation in mutations {
                        if let Mutation::Set(_, key, value) = mutation {
                            trx.set(key, value);
                        }
                    }
                    for sentinel in sentinels {
                        trx.set(sentinel, b"sentinel");
                    }
                    Ok::<_, FdbBindingError>(())
                })
                .await
        };
        match result {
            Ok(()) => self.apply(&mutations),
            Err(error) => self.error("CursorSetupFailed", format!("{error:?}")),
        }
        self.commons_setup(&db).await;
        self.trees_setup(&db).await;
        self.context.trace(
            Severity::Info,
            "CursorWorkloadSwarm",
            details![
                "Layer" => "Rust",
                "Client" => self.client_id,
                "Swarm" => format!("{:#032b}", self.swarm),
                "RawRanges" => self.raw_ranges(),
            ],
        );
    }

    async fn start(&mut self, db: SimDatabase) {
        // Simulated time: the rounds spread over the faults the other
        // workloads of the test inject.
        let deadline = self.context.now() + self.test_duration;
        while self.rounds < self.max_rounds && self.context.now() < deadline {
            let op = self.pick_op();
            self.run_op(&db, op).await;
            self.rounds += 1;
            // Every round waits on simulated time, whatever its operation did.
            let pause = Duration::from_millis(1 + u64::from(self.rnd(50)));
            if let Err(error) = self.context.delay(pause).await {
                self.error("CursorDelayFailed", format!("{error:?}"));
                break;
            }
        }
        // The simulator can make every transaction take seconds: a client
        // then runs a handful of rounds in its whole duration. Whatever
        // happened, every client scans some trees before it ends.
        let scans = |this: &Self| this.count("tree_static_scans") + this.count("tree_moving_scans");
        for _ in 0..2 * MIN_TREE_SCANS {
            if scans(self) >= MIN_TREE_SCANS {
                break;
            }
            self.bump("tree_tail_scans");
            self.run_op(&db, Op::TreeScan).await;
        }
        if self.client_id == 0 {
            self.forced_tail(&db).await;
        }
    }

    async fn check(&mut self, db: SimDatabase) {
        // Each client checks what it owns: the models live in its memory.
        self.job_finish(&db).await;
        self.flush_violations();
        self.check_tables(&db).await;
        self.flush_violations();
        self.check_ledger(&db).await;
        self.check_commons(&db).await;

        let attempts = self.shared.attempts();
        let run_errors = self.count("run_errors");
        if self.client_id == 0 && run_errors == 0 {
            let missing: Vec<&str> = FORCED_WITNESSES
                .iter()
                .copied()
                .filter(|witness| self.count(witness) == 0)
                .collect();
            if !missing.is_empty() {
                self.error("CursorCoverageMissing", missing.join(","));
            }
        }
        // One detail per witness: a trace field is cut after a few hundred bytes.
        let mut details: Vec<(String, String)> = vec![
            ("Layer".to_string(), "Rust".to_string()),
            ("Client".to_string(), self.client_id.to_string()),
            ("Errors".to_string(), self.errors.to_string()),
            ("Rounds".to_string(), self.rounds.to_string()),
            ("Attempts".to_string(), attempts.to_string()),
            ("LedgerRows".to_string(), self.ledger_expected.to_string()),
            ("Swarm".to_string(), format!("{:#032b}", self.swarm)),
            ("RawRanges".to_string(), self.raw_ranges().to_string()),
        ];
        self.counters
            .insert("retried_attempts", self.shared.retries());
        self.counters
            .insert("maybe_committed_attempts", self.shared.maybe_committed());
        for witness in FORCED_WITNESSES.iter().chain(&PROBABILISTIC_WITNESSES) {
            details.push(((*witness).to_string(), self.count(witness).to_string()));
        }
        let (severity, name) = if self.errors == 0 {
            (Severity::Info, "CursorCheckPassed")
        } else {
            (Severity::Error, "CursorCheckFailed")
        };
        self.context.trace(severity, name, &details);
    }

    fn get_metrics(&self, mut out: Metrics<'_>) {
        out.extend(
            self.counters
                .iter()
                .map(|(name, count)| Metric::val(name, *count as f64)),
        );
        out.extend([
            Metric::val("rounds", self.rounds as f64),
            Metric::val("errors", self.errors as f64),
            Metric::val("attempts", self.shared.attempts() as f64),
            Metric::val("ledger_rows", self.ledger_expected as f64),
        ]);
    }

    fn get_check_timeout(&self) -> f64 {
        5000.0
    }
}

register_workload!(CursorWorkload);
