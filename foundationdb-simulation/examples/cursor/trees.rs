// Copyright 2026 foundationdb-rs developers, https://github.com/foundationdb-rs/foundationdb-rs/graphs/contributors
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! Random cursor trees, checked against a reference evaluator.
//!
//! The other operations of the workload build fixed shapes: a merge of plain
//! leaves, a flat map over a leaf. Every bug an adversarial review found in
//! the combinators needed a shape they never build (a merge over filtered
//! children, a flat map over a union, a skip that a budget interrupts), so
//! here any combinator can be any child, up to [`MAX_DEPTH`] levels.
//!
//! The oracle is never the documentation of the cursors: a tree is evaluated
//! in memory, in one pass, over rows read with the plain range read of the
//! binding. Two modes:
//!
//! * Static: nothing writes the forest of this client during the scan. The
//!   pages, one transaction each, under tiny budgets, must give exactly what
//!   one pass gives; so must a fresh cursor resumed from any item's
//!   continuation.
//! * Moving: rows are inserted and cleared between the pages, right around
//!   the position of the scan (behind it, on the parent being expanded, in
//!   the sibling of a merge). Only rows written in setup, which nothing
//!   changes, have an expected answer: the items made only of them must come
//!   exactly as one pass over them gives, once each, in order. Position
//!   dependent nodes (skip, map-while) are left out of this mode: the rows
//!   that come and go shift what they keep.
//!
//! Each client has its own forest: it is the only writer, so a static scan
//! is static.
//!
//! On top of the two comparisons, laws that hold whatever the tree, checked
//! on every page:
//!
//! * the budget (`support::check_budget`): a stop names a limit that is set
//!   and that the transaction did reach, a page reads at most one row per
//!   leaf over its key budget and holds at most `limit_rows` items;
//! * the free initial pass: no leaf, key-value or chained, stops out-of-band
//!   before its first item ([`Probe`]);
//! * exhaustion is permanent: a leaf that reported its range exhausted is not
//!   read again by the scan, when no cursor above it looks ahead ([`Scope`]);
//!   the nemesis writes rows right there;
//! * a union does not report a child out of budget as a row limit;
//! * a cursor never refuses the token another cursor of the same tree gave.
//!
//! A scan reads one page per transaction, or several (each with its own
//! budget, the rows coming and going between them in the same transaction):
//! when the simulator makes a transaction take seconds, a client runs few of
//! them, and each must check as much as it can. Each scan also draws which
//! limits its pages may use (swarm testing): limits hide one another.

use super::*;
use foundationdb::cursor::{Cursor, CursorResult};
use futures_util::future::BoxFuture;
use std::cmp::Reverse;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use support::Drained;
use support::strinc;

const TREE_TABLES: usize = 3;
const TREE_SLOTS: i64 = 24;
const MAX_DEPTH: u32 = 6;
/// More items than a forest holds in one page: a cursor that never ends.
const MAX_PAGE_ITEMS: usize = 20_000;
/// Volatile rows per slot, table and marker at most: flat maps multiply sizes.
const VOLATILE_PER_SLOT: u32 = 2;
/// Trees whose one pass gives more items are drawn again: a scan reads a
/// page per transaction, and some pages return a single item.
const MAX_TREE_ITEMS: usize = 300;
const STABLE: &str = "S";
/// The rows that come and go sort on both sides of the stable row of their
/// slot: right before the position of a scan, and right after it.
const VOLATILE: [&str; 2] = ["A", "V"];

/// What the cursors of a tree hand out: the key of a row, or for a flat map
/// the keys of the outer and inner items one after the other (tuple packing
/// keeps the order of the concatenation).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Item {
    sort: Vec<u8>,
    /// The slots of the rows the item is made of, outermost first.
    path: Vec<i64>,
    /// The tables of those rows: a merge must hand out the item of its first
    /// child that has the sort key, and children read different tables.
    tables: Vec<usize>,
    /// Made only of rows written in setup.
    stable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dir {
    Asc,
    Desc,
}

/// Where a bound of a leaf falls in its slot. The bounds of a range are where
/// a cursor goes wrong: a row equal to the begin, a row right before the end,
/// a range of one row whose key is the whole prefix both bounds share (its
/// continuation is then the empty position).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edge {
    /// Before every row of the slot: `(slot,)`.
    Slot,
    /// At the stable row of the slot: `(slot, "S", 0)`.
    Row,
    /// Right after the stable row of the slot.
    AfterRow,
}

/// The bound of a leaf, as a key suffix.
fn edge_key(slot: i64, edge: Edge) -> Vec<u8> {
    match edge {
        Edge::Slot => pack(&(slot,)),
        Edge::Row => pack(&(slot, STABLE, 0i64)),
        Edge::AfterRow => {
            let mut key = pack(&(slot, STABLE, 0i64));
            key.push(0x00);
            key
        }
    }
}

#[derive(Clone, Debug)]
enum Tree {
    /// The rows of `table` between the edge of slot `lo` and the edge of slot
    /// `hi`; when `relative`, between the edges of the slots `s` and
    /// `s + width`, from the slot `s` of the enclosing flat map item.
    Leaf {
        table: usize,
        lo: i64,
        hi: i64,
        relative: Option<i64>,
        dir: Dir,
        edges: (Edge, Edge),
        /// The number of the leaf in its tree, see [`Tree::number`].
        id: u32,
        /// The row limit of this leaf on every page, 0 for the one of the
        /// plan: a limit changes where pages stop, never what a scan returns,
        /// and the children of a merge need not stop for the same reason.
        limit: usize,
    },
    /// A skip scan with a chained cursor: the first row of every slot of
    /// `[lo, hi)` that has rows, one read of one row per slot.
    Heads {
        table: usize,
        lo: i64,
        hi: i64,
    },
    /// Keeps the items whose hash is a multiple of `modulo` when `picky`
    /// (few items pass), the others otherwise.
    Filter {
        inner: Box<Tree>,
        modulo: u64,
        picky: bool,
    },
    Skip {
        inner: Box<Tree>,
        count: u64,
    },
    /// Stops at the first item of slot `stop`.
    MapWhile {
        inner: Box<Tree>,
        stop: i64,
    },
    Union {
        children: Vec<Tree>,
        dir: Dir,
    },
    Intersection {
        children: Vec<Tree>,
        dir: Dir,
    },
    FlatMap {
        outer: Box<Tree>,
        inner: Box<Tree>,
    },
    Concat {
        first: Box<Tree>,
        second: Box<Tree>,
    },
}

impl Tree {
    fn depth(&self) -> u32 {
        match self {
            Tree::Leaf { .. } | Tree::Heads { .. } => 0,
            Tree::Filter { inner, .. }
            | Tree::Skip { inner, .. }
            | Tree::MapWhile { inner, .. } => 1 + inner.depth(),
            Tree::Union { children, .. } | Tree::Intersection { children, .. } => {
                1 + children.iter().map(Tree::depth).max().unwrap_or(0)
            }
            Tree::FlatMap { outer, inner } => 1 + outer.depth().max(inner.depth()),
            Tree::Concat { first, second } => 1 + first.depth().max(second.depth()),
        }
    }

    /// The coverage counter of the node kind.
    fn counter(&self) -> &'static str {
        match self {
            Tree::Leaf { .. } => "tree_node_leaf",
            Tree::Heads { .. } => "tree_node_heads",
            Tree::Filter { picky: true, .. } => "tree_node_picky_filter",
            Tree::Filter { .. } => "tree_node_filter",
            Tree::Skip { .. } => "tree_node_skip",
            Tree::MapWhile { .. } => "tree_node_map_while",
            Tree::Union { .. } => "tree_node_union",
            Tree::Intersection { .. } => "tree_node_intersection",
            Tree::FlatMap { .. } => "tree_node_flat_map",
            Tree::Concat { .. } => "tree_node_concat",
        }
    }

    fn visit(&self, f: &mut impl FnMut(&Tree)) {
        f(self);
        match self {
            Tree::Leaf { .. } | Tree::Heads { .. } => {}
            Tree::Filter { inner, .. }
            | Tree::Skip { inner, .. }
            | Tree::MapWhile { inner, .. } => inner.visit(f),
            Tree::Union { children, .. } | Tree::Intersection { children, .. } => {
                for child in children {
                    child.visit(f);
                }
            }
            Tree::FlatMap { outer, inner } => {
                outer.visit(f);
                inner.visit(f);
            }
            Tree::Concat { first, second } => {
                first.visit(f);
                second.visit(f);
            }
        }
    }
}

impl Tree {
    /// The direction the items come in, when the shape of the tree alone says
    /// they are strictly ordered by their sort key, whatever is written
    /// between the pages. Only a range read promises that: a merge resumes
    /// each child after the last item it consumed from it, and a flat map
    /// before its current outer item, so a row written behind the scan may
    /// still come (the open question the commons count as a re-emission).
    fn order(&self) -> Option<Dir> {
        match self {
            Tree::Leaf { dir, .. } => Some(*dir),
            // Rows that come and go change which row is the first of a slot.
            Tree::Heads { .. } => None,
            Tree::Filter { inner, .. }
            | Tree::Skip { inner, .. }
            | Tree::MapWhile { inner, .. } => inner.order(),
            Tree::Union { .. }
            | Tree::Intersection { .. }
            | Tree::FlatMap { .. }
            | Tree::Concat { .. } => None,
        }
    }

    /// How many rows every item is made of, `None` when it depends on the
    /// item, or when a cursor of the tree is given what it cannot take.
    ///
    /// A merge compares sort keys, and a flat map puts the key of the inner
    /// item after the key of the outer one. Keys of as many rows never
    /// extend one another, so the concatenation keeps their order; `(9)` and
    /// `(9)(9)` do not: `(9)(10)` then comes before `(9)(9)(10)`, out of
    /// order. So the children of a merge and the outer cursor of a flat map
    /// only hand out items of one size, as an index scan does.
    fn arity(&self) -> Option<usize> {
        match self {
            Tree::Leaf { .. } | Tree::Heads { .. } => Some(1),
            Tree::Filter { inner, .. }
            | Tree::Skip { inner, .. }
            | Tree::MapWhile { inner, .. } => inner.arity(),
            Tree::Union { children, .. } | Tree::Intersection { children, .. } => {
                // A merge of nothing has no item: any size.
                let Some(first) = children.first() else {
                    return Some(1);
                };
                let first = first.arity()?;
                children
                    .iter()
                    .all(|child| child.arity() == Some(first))
                    .then_some(first)
            }
            Tree::FlatMap { outer, inner } => Some(outer.arity()? + inner.arity()?),
            Tree::Concat { first, second } => {
                let arity = first.arity()?;
                (second.arity() == Some(arity)).then_some(arity)
            }
        }
    }

    /// Whether every merge and every flat map of the tree gets items of one
    /// size, see [`Tree::arity`].
    fn well_formed(&self) -> bool {
        match self {
            Tree::Leaf { .. } | Tree::Heads { .. } => true,
            Tree::Filter { inner, .. }
            | Tree::Skip { inner, .. }
            | Tree::MapWhile { inner, .. } => inner.well_formed(),
            Tree::Union { children, .. } | Tree::Intersection { children, .. } => {
                self.arity().is_some() && children.iter().all(Tree::well_formed)
            }
            Tree::FlatMap { outer, inner } => {
                outer.arity().is_some() && outer.well_formed() && inner.well_formed()
            }
            Tree::Concat { first, second } => first.well_formed() && second.well_formed(),
        }
    }

    /// The leaves of a union of leaves, filtered or not: the tree whose stop
    /// reason the probes can tell.
    fn union_leaves(&self) -> Option<Vec<u32>> {
        let Tree::Union { children, .. } = self else {
            return None;
        };
        children
            .iter()
            .map(|child| {
                let mut node = child;
                while let Tree::Filter { inner, .. } = node {
                    node = inner;
                }
                match node {
                    Tree::Leaf { id, .. } => Some(*id),
                    _ => None,
                }
            })
            .collect()
    }

    /// The table and the slots of the leaves that do not follow a flat map
    /// item, by leaf number.
    fn leaf_ranges(&self) -> LeafRanges {
        let mut ranges = BTreeMap::new();
        self.visit(&mut |node| {
            if let Tree::Leaf {
                table,
                lo,
                hi,
                relative: None,
                id,
                ..
            } = node
            {
                ranges.insert(*id, (*table, *lo, *hi));
            }
        });
        ranges
    }

    /// Numbers the leaves, for the probes. Without `limits`, the leaves lose
    /// their own row limit: a scan of one row per page never ends when rows
    /// keep coming right ahead of it.
    fn number(&mut self, next: &mut u32, limits: bool) {
        match self {
            Tree::Leaf { id, limit, .. } => {
                *id = *next;
                *next += 1;
                if !limits {
                    *limit = 0;
                }
            }
            Tree::Heads { .. } => {}
            Tree::Filter { inner, .. }
            | Tree::Skip { inner, .. }
            | Tree::MapWhile { inner, .. } => inner.number(next, limits),
            Tree::Union { children, .. } | Tree::Intersection { children, .. } => children
                .iter_mut()
                .for_each(|child| child.number(next, limits)),
            Tree::FlatMap { outer, inner } => {
                outer.number(next, limits);
                inner.number(next, limits);
            }
            Tree::Concat { first, second } => {
                first.number(next, limits);
                second.number(next, limits);
            }
        }
    }
}

/// The first item of `items` that does not come strictly after the one
/// before, in `dir`.
fn first_disorder(items: &[Item], dir: Dir) -> Option<usize> {
    items
        .windows(2)
        .position(|pair| match dir {
            Dir::Asc => pair[0].sort >= pair[1].sort,
            Dir::Desc => pair[0].sort <= pair[1].sort,
        })
        .map(|index| index + 1)
}

/// The choices made inside a transaction: seeded from `context.rnd()` before
/// the run, so that an attempt that is retried draws the same ones.
struct Mix(u64);

impl Mix {
    fn next(&mut self) -> u64 {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: u32) -> u32 {
        (self.next() % u64::from(bound)) as u32
    }

    fn chance(&mut self, percent: u32) -> bool {
        self.below(100) < percent
    }
}

/// The prefix of the volatile rows of a slot with `marker`.
fn tree_row_prefix(prefix: &[u8], slot: i64, marker: &str) -> Vec<u8> {
    let mut key = prefix.to_vec();
    key.extend(pack(&(slot, marker)));
    // `pack` of a tuple ends the string with 0x00: the range of the
    // strings that extend it.
    key.pop();
    key
}

/// Rows that come and go around `slots`, the slots the scan is at: in the
/// slot before, in the slot itself on both sides of its stable row, in the
/// slot after.
fn tree_churn(prefixes: &[Vec<u8>], slots: &[i64], mix: &mut Mix) -> Vec<Mutation> {
    let mut mutations = Vec::new();
    let mut slots = slots.to_vec();
    slots.push(i64::from(mix.below(TREE_SLOTS as u32)));
    for slot in slots {
        for near in [slot - 1, slot, slot + 1] {
            if near < 0 || !mix.chance(50) {
                continue;
            }
            // Every table: the siblings of a merge are in the others.
            for (table, prefix) in prefixes.iter().enumerate() {
                if !mix.chance(60) {
                    continue;
                }
                let marker = VOLATILE[mix.below(VOLATILE.len() as u32) as usize];
                if mix.chance(70) {
                    let nonce = i64::from(mix.below(VOLATILE_PER_SLOT));
                    let mut key = prefix.clone();
                    key.extend(pack(&(near, marker, nonce)));
                    let len = [0, 0, 30, 600][mix.below(4) as usize];
                    mutations.push(Mutation::Set(table, key, vec![nonce as u8; len]));
                } else {
                    let begin = tree_row_prefix(prefix, near, marker);
                    let end = strinc(&begin);
                    mutations.push(Mutation::ClearRange(table, begin, end));
                }
            }
        }
    }
    mutations
}

/// The table and the slots of leaves, by leaf number.
type LeafRanges = BTreeMap<u32, (usize, i64, i64)>;

/// Rows written where the scan says it is done: in the range of the leaves
/// that reported it exhausted.
fn finished_churn(
    prefixes: &[Vec<u8>],
    ranges: &LeafRanges,
    finished: &BTreeSet<u32>,
    mix: &mut Mix,
) -> Vec<Mutation> {
    let mut mutations = Vec::new();
    for leaf in finished {
        let Some((table, lo, hi)) = ranges.get(leaf) else {
            continue;
        };
        for _ in 0..mix.below(3) {
            let slot = lo + i64::from(mix.below((hi - lo + 1) as u32));
            let marker = VOLATILE[mix.below(VOLATILE.len() as u32) as usize];
            let nonce = i64::from(mix.below(VOLATILE_PER_SLOT));
            let mut key = prefixes[*table].clone();
            key.extend(pack(&(slot, marker, nonce)));
            mutations.push(Mutation::Set(*table, key, Vec::new()));
        }
    }
    mutations
}

fn apply_mutations(trx: &Transaction, mutations: &[Mutation]) {
    for mutation in mutations {
        match mutation {
            Mutation::Set(_, key, value) => trx.set(key, value),
            Mutation::Clear(_, key) => trx.clear(key),
            Mutation::ClearRange(_, begin, end) => trx.clear_range(begin, end),
        }
    }
}

/// One page of a scan: where it started, under which plan, what it gave.
struct TreePage {
    start: Continuation,
    plan: PagePlan,
    drained: Drained<Item>,
    probes: ProbeLog,
}

/// A transaction of a scan stops reading pages after this long: it has five
/// seconds to live.
const BURST_TIME: Duration = Duration::from_millis(1_500);

fn hash(bytes: &[u8]) -> u64 {
    // FNV-1a: deterministic, no std hasher (randomly seeded).
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn keeps(item: &Item, modulo: u64, picky: bool) -> bool {
    (hash(&item.sort) % modulo == 0) == picky
}

fn leaf_slots(lo: i64, hi: i64, relative: Option<i64>, outer: Option<i64>) -> (i64, i64) {
    match (relative, outer) {
        (Some(width), Some(slot)) => (slot, slot + width),
        _ => (lo, hi),
    }
}

/// The bounds of a leaf, as key suffixes: `begin <= suffix < end`.
fn leaf_bounds(
    lo: i64,
    hi: i64,
    relative: Option<i64>,
    outer: Option<i64>,
    edges: (Edge, Edge),
) -> (Vec<u8>, Vec<u8>) {
    let (lo, hi) = leaf_slots(lo, hi, relative, outer);
    (edge_key(lo, edges.0), edge_key(hi, edges.1))
}

/// The rows of one forest: per table, suffix (the packed `(slot, marker,
/// nonce)`) to slot and stability.
type Forest = Vec<BTreeMap<Vec<u8>, (i64, bool)>>;

/// The reference evaluator: one pass, in memory, no cursor code.
fn eval(tree: &Tree, forest: &Forest, outer: Option<i64>) -> Vec<Item> {
    match tree {
        Tree::Leaf {
            table,
            lo,
            hi,
            relative,
            dir,
            edges,
            ..
        } => {
            // Plain byte comparisons: what a range read means.
            let (begin, end) = leaf_bounds(*lo, *hi, *relative, outer, *edges);
            let mut items: Vec<Item> = forest[*table]
                .iter()
                .filter(|(suffix, _)| begin <= **suffix && **suffix < end)
                .map(|(suffix, (slot, stable))| Item {
                    sort: suffix.clone(),
                    path: vec![*slot],
                    tables: vec![*table],
                    stable: *stable,
                })
                .collect();
            if *dir == Dir::Desc {
                items.reverse();
            }
            items
        }
        Tree::Heads { table, lo, hi } => {
            let mut items: Vec<Item> = Vec::new();
            for (suffix, (slot, stable)) in &forest[*table] {
                let seen = items.last().is_some_and(|item| item.path[0] == *slot);
                if (*lo..*hi).contains(slot) && !seen {
                    items.push(Item {
                        sort: suffix.clone(),
                        path: vec![*slot],
                        tables: vec![*table],
                        stable: *stable,
                    });
                }
            }
            items
        }
        Tree::Filter {
            inner,
            modulo,
            picky,
        } => eval(inner, forest, outer)
            .into_iter()
            .filter(|item| keeps(item, *modulo, *picky))
            .collect(),
        Tree::Skip { inner, count } => eval(inner, forest, outer)
            .into_iter()
            .skip(*count as usize)
            .collect(),
        Tree::MapWhile { inner, stop } => eval(inner, forest, outer)
            .into_iter()
            .take_while(|item| item.path.last() != Some(stop))
            .collect(),
        Tree::Union { children, dir } => {
            // The children are strictly ordered: the union is every sort key
            // once, with the item of the first child that has it.
            let mut all: BTreeMap<Vec<u8>, Item> = BTreeMap::new();
            for child in children {
                for item in eval(child, forest, outer) {
                    all.entry(item.sort.clone()).or_insert(item);
                }
            }
            let mut items: Vec<Item> = all.into_values().collect();
            if *dir == Dir::Desc {
                items.reverse();
            }
            items
        }
        Tree::Intersection { children, .. } => {
            let mut results = children.iter().map(|child| eval(child, forest, outer));
            let first = results.next().unwrap_or_default();
            let others: Vec<BTreeSet<Vec<u8>>> = results
                .map(|items| items.into_iter().map(|item| item.sort).collect())
                .collect();
            first
                .into_iter()
                .filter(|item| others.iter().all(|set| set.contains(&item.sort)))
                .collect()
        }
        Tree::FlatMap {
            outer: outer_tree,
            inner,
        } => eval(outer_tree, forest, outer)
            .into_iter()
            .flat_map(|o| {
                eval(inner, forest, o.path.last().copied())
                    .into_iter()
                    .map(move |i| combine(&o, &i))
            })
            .collect(),
        Tree::Concat { first, second } => {
            let mut items = eval(first, forest, outer);
            items.extend(eval(second, forest, outer));
            items
        }
    }
}

fn combine(outer: &Item, inner: &Item) -> Item {
    let mut sort = outer.sort.clone();
    sort.extend_from_slice(&inner.sort);
    let mut path = outer.path.clone();
    path.extend_from_slice(&inner.path);
    let mut tables = outer.tables.clone();
    tables.extend_from_slice(&inner.tables);
    Item {
        sort,
        path,
        tables,
        stable: outer.stable && inner.stable,
    }
}

type ItemResult = Result<CursorResult<Item>, FdbBindingError>;

/// Object-safe cursors, so that a tree of any shape is one type.
trait DynCursor: Send {
    fn next_dyn(&mut self) -> BoxFuture<'_, ItemResult>;
}

impl<C: Cursor<Item = Item> + Send> DynCursor for C {
    fn next_dyn(&mut self) -> BoxFuture<'_, ItemResult> {
        Box::pin(self.next())
    }
}

struct Dyn<'t>(Box<dyn DynCursor + 't>);

impl Cursor for Dyn<'_> {
    type Item = Item;

    async fn next(&mut self) -> ItemResult {
        self.0.next_dyn().await
    }
}

fn dyn_cursor<'t>(cursor: impl Cursor<Item = Item> + Send + 't) -> Dyn<'t> {
    Dyn(Box::new(cursor))
}

/// What building a tree needs, borrowed for the transaction.
#[derive(Clone, Copy)]
struct Build<'t> {
    trx: &'t Transaction,
    prefixes: &'t [Vec<u8>],
    plan: &'t PagePlan,
    /// Counts the leaf cursors built: each has one free initial pass.
    leaves: &'t AtomicU64,
    probes: &'t Mutex<ProbeLog>,
    scope: Scope,
    shared: &'t Shared,
    /// Whether the leaves keep their own row limit.
    limits: bool,
}

/// What the leaves of one page did, by leaf number.
#[derive(Debug, Default)]
struct ProbeLog {
    yielded: BTreeSet<u32>,
    exhausted: BTreeSet<u32>,
    /// The last thing each leaf told its parent: an item (`None`) or a stop.
    last: BTreeMap<u32, Option<NoNextReason>>,
}

/// Whether what a leaf tells its parent is in the continuation of the page.
///
/// A leaf that reports its range exhausted is never read again by the scan:
/// a union records the child as `End`, a concatenation moves on to its second
/// cursor. That only shows in the token when no cursor above looks ahead: a
/// merge holds the item of each child it did not hand out yet, and resumes the
/// child before it; a flat map resumes its outer cursor before the item it
/// is expanding. Below those, a leaf is rightly read again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    /// No merge and no flat map above.
    Root,
    /// One merge above, and between it and the leaf only cursors that hand
    /// over what they get (filter, skip, map-while).
    Merged,
    /// A cursor above looks ahead.
    Lookahead,
}

impl Scope {
    fn under_merge(self) -> Self {
        match self {
            Scope::Root => Scope::Merged,
            _ => Scope::Lookahead,
        }
    }

    fn under_concat(self) -> Self {
        match self {
            Scope::Root => Scope::Root,
            _ => Scope::Lookahead,
        }
    }
}

/// Watches what a leaf hands to its parent, wherever it is in the tree: the
/// free initial pass is a promise of every leaf, key-value or chained, and
/// what makes every page of any pipeline progress.
struct Probe<'t, C> {
    inner: C,
    /// The number of the leaf, when its scope lets the log tell something.
    id: Option<u32>,
    log: &'t Mutex<ProbeLog>,
    shared: &'t Shared,
    started: bool,
}

impl<C: Cursor<Item = Item> + Send> Cursor for Probe<'_, C> {
    type Item = Item;

    async fn next(&mut self) -> ItemResult {
        let result = self.inner.next().await?;
        if !self.started
            && let CursorResult::Stop { reason, .. } = &result
            && reason.is_out_of_band()
        {
            self.shared.violation(format!(
                "tree: a leaf stopped by {reason:?} before its first item: no free initial pass"
            ));
        }
        self.started = true;
        let Some(id) = self.id else {
            return Ok(result);
        };
        let mut log = self
            .log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &result {
            CursorResult::Next { .. } => {
                log.yielded.insert(id);
                log.last.insert(id, None);
            }
            CursorResult::Stop { reason, .. } => {
                if reason.is_source_exhausted() {
                    log.exhausted.insert(id);
                }
                log.last.insert(id, Some(*reason));
            }
        }
        Ok(result)
    }
}

impl<'t> Build<'t> {
    fn tree(
        &self,
        tree: &'t Tree,
        outer: Option<i64>,
        continuation: &Continuation,
    ) -> Result<Dyn<'t>, FdbBindingError> {
        let this = *self;
        let Build { trx, plan, .. } = this;
        let prefixes = this.prefixes;
        Ok(match tree {
            Tree::Leaf {
                table,
                lo,
                hi,
                relative,
                dir,
                edges,
                id,
                limit,
            } => {
                let (begin, end) = leaf_bounds(*lo, *hi, *relative, outer, *edges);
                let prefix = &prefixes[*table];
                let bound = |suffix: Vec<u8>| {
                    let mut key = prefix.clone();
                    key.extend(suffix);
                    key
                };
                let len = prefix.len();
                this.leaves.fetch_add(1, Ordering::Relaxed);
                let cursor = KeyValueCursor::builder_range(bound(begin), bound(end))
                    .reverse(*dir == Dir::Desc)
                    .continuation(continuation.clone())
                    .options(match *limit {
                        limit if limit != 0 && this.limits => plan.options().row_limit(limit),
                        _ => plan.options(),
                    })
                    .build(trx)?;
                let table = *table;
                let cursor = cursor.map(move |kv: FdbValue| item_of(table, &kv.key()[len..]));
                dyn_cursor(Probe {
                    inner: cursor,
                    id: (this.scope != Scope::Lookahead).then_some(*id),
                    log: this.probes,
                    shared: this.shared,
                    started: false,
                })
            }
            Tree::Heads { table, lo, hi } => {
                let prefix = &prefixes[*table];
                let table = *table;
                let len = prefix.len();
                let bound = move |slot: i64| {
                    let mut key = prefix.clone();
                    key.extend(pack(&(slot,)));
                    key
                };
                let (first, end) = (bound(*lo), bound(*hi));
                let snapshot = plan.snapshot;
                // Like a leaf: the first step is free, the others stop once
                // the budget is spent.
                this.leaves.fetch_add(1, Ordering::Relaxed);
                dyn_cursor(Probe {
                    id: None,
                    log: this.probes,
                    shared: this.shared,
                    started: false,
                    inner: Chained::new(
                        trx,
                        continuation,
                        |position| Ok(item_of(table, position)),
                        |item: &Item| item.sort.clone(),
                        move |previous: Option<Item>| {
                            let begin = match &previous {
                                Some(item) => bound(item.path[0] + 1),
                                None => first.clone(),
                            };
                            let end = end.clone();
                            async move {
                                if begin >= end {
                                    return Ok(None);
                                }
                                let opt = RangeOption {
                                    limit: Some(1),
                                    ..RangeOption::from((begin.as_slice(), end.as_slice()))
                                };
                                let values = trx.get_range(&opt, 1, snapshot).await?;
                                Ok(values.first().map(|kv| item_of(table, &kv.key()[len..])))
                            }
                        },
                    )?,
                })
            }
            Tree::Filter {
                inner,
                modulo,
                picky,
            } => {
                let (modulo, picky) = (*modulo, *picky);
                dyn_cursor(
                    this.tree(inner, outer, continuation)?
                        .filter(move |item: &Item| keeps(item, modulo, picky)),
                )
            }
            Tree::Skip { inner, count } => dyn_cursor(Skip::new(continuation, *count, |c| {
                this.tree(inner, outer, c)
            })?),
            Tree::MapWhile { inner, stop } => {
                let stop = *stop;
                dyn_cursor(
                    this.tree(inner, outer, continuation)?
                        .map_while(move |item: Item| {
                            (item.path.last() != Some(&stop)).then_some(item)
                        }),
                )
            }
            Tree::Union { children, dir } => {
                let below = Build {
                    scope: this.scope.under_merge(),
                    ..this
                };
                let make = |i: usize, c: &Continuation| below.tree(&children[i], outer, c);
                match dir {
                    Dir::Asc => dyn_cursor(Union::new(
                        continuation,
                        children.len(),
                        make,
                        |item: &Item| item.sort.clone(),
                    )?),
                    Dir::Desc => dyn_cursor(Union::new(
                        continuation,
                        children.len(),
                        make,
                        |item: &Item| Reverse(item.sort.clone()),
                    )?),
                }
            }
            Tree::Intersection { children, dir } => {
                let below = Build {
                    scope: this.scope.under_merge(),
                    ..this
                };
                let make = |i: usize, c: &Continuation| below.tree(&children[i], outer, c);
                match dir {
                    Dir::Asc => dyn_cursor(Intersection::new(
                        continuation,
                        children.len(),
                        make,
                        |item: &Item| item.sort.clone(),
                    )?),
                    Dir::Desc => dyn_cursor(Intersection::new(
                        continuation,
                        children.len(),
                        make,
                        |item: &Item| Reverse(item.sort.clone()),
                    )?),
                }
            }
            Tree::FlatMap {
                outer: outer_tree,
                inner,
            } => {
                let inner: &'t Tree = inner;
                let builder = Build {
                    scope: Scope::Lookahead,
                    ..this
                };
                dyn_cursor(FlatMap::new(
                    continuation,
                    |c| builder.tree(outer_tree, outer, c),
                    |item: &Item| item.sort.clone(),
                    move |item: Item, c: &Continuation| {
                        let cursor = builder.tree(inner, item.path.last().copied(), c)?;
                        Ok(cursor.map(move |i: Item| combine(&item, &i)))
                    },
                )?)
            }
            Tree::Concat { first, second } => {
                let below = Build {
                    scope: this.scope.under_concat(),
                    ..this
                };
                dyn_cursor(Concat::new(
                    continuation,
                    |c| below.tree(first, outer, c),
                    move |c| below.tree(second, outer, c),
                )?)
            }
        })
    }
}

/// The item of a row of `table`, from its key suffix `(slot, marker, nonce)`.
fn item_of(table: usize, suffix: &[u8]) -> Item {
    let (slot, marker, _): (i64, String, i64) =
        unpack(suffix).expect("the forest only holds (slot, marker, nonce) keys");
    Item {
        sort: suffix.to_vec(),
        path: vec![slot],
        tables: vec![table],
        stable: marker == STABLE,
    }
}

impl CursorWorkload {
    fn tree_prefixes(&self) -> Vec<Vec<u8>> {
        (0..TREE_TABLES)
            .map(|table| {
                self.root
                    .pack(&("trees", i64::from(self.client_id), table as i64))
            })
            .collect()
    }

    fn tree_row(&self, table: usize, slot: i64, marker: &str, nonce: i64) -> Vec<u8> {
        let mut key = self.tree_prefixes()[table].clone();
        key.extend(pack(&(slot, marker, nonce)));
        key
    }

    fn gen_mix(&self) -> Mix {
        Mix((u64::from(self.context.rnd()) << 32) | u64::from(self.context.rnd()))
    }

    fn gen_tree_dir(&self) -> Dir {
        if self.chance(50) { Dir::Asc } else { Dir::Desc }
    }

    fn gen_leaf(&self, dir: Dir, relative: bool) -> Tree {
        let lo = if self.chance(40) {
            0
        } else {
            i64::from(self.rnd(TREE_SLOTS as u32))
        };
        let hi = if self.chance(40) {
            TREE_SLOTS
        } else {
            lo + 1 + i64::from(self.rnd((TREE_SLOTS - lo) as u32))
        };
        let table = self.rnd(TREE_TABLES as u32) as usize;
        // One row at most, whose key is all both bounds share.
        if self.chance(6) {
            return Tree::Leaf {
                table,
                lo,
                hi: lo,
                relative: relative.then_some(0),
                dir,
                edges: (Edge::Row, Edge::AfterRow),
                id: 0,
                limit: 0,
            };
        }
        let edge = || {
            if self.chance(60) {
                Edge::Slot
            } else {
                self.pick(&[Edge::Row, Edge::AfterRow])
            }
        };
        Tree::Leaf {
            table,
            lo,
            hi,
            relative: relative.then(|| 1 + i64::from(self.rnd(2))),
            dir,
            edges: (edge(), edge()),
            id: 0,
            // Not below a flat map: built again for every outer item, it
            // would stop a page per row it reads, whatever the scan returns.
            limit: if !relative && self.chance(12) {
                self.pick(&[1, 1, 2, 3, 5])
            } else {
                0
            },
        }
    }

    /// A random tree. `need` asks for strictly ordered items in a direction
    /// (children of a merge, outer cursor of a flat map); `relative` for leaves
    /// that follow the item of an enclosing flat map.
    fn gen_tree(&self, depth: u32, need: Option<Dir>, relative: bool, moving: bool) -> Tree {
        if depth == 0 || self.chance(25) {
            if !moving && need != Some(Dir::Desc) && self.chance(20) {
                let lo = i64::from(self.rnd(TREE_SLOTS as u32));
                return Tree::Heads {
                    table: self.rnd(TREE_TABLES as u32) as usize,
                    lo,
                    hi: lo + 1 + i64::from(self.rnd((TREE_SLOTS - lo) as u32)),
                };
            }
            return self.gen_leaf(need.unwrap_or_else(|| self.gen_tree_dir()), relative);
        }
        let child = |need: Option<Dir>| Box::new(self.gen_tree(depth - 1, need, relative, moving));
        loop {
            match self.rnd(8) {
                0 => {
                    return Tree::Filter {
                        inner: child(need),
                        modulo: 2 + u64::from(self.rnd(6)),
                        picky: self.chance(50),
                    };
                }
                1 if !moving => {
                    return Tree::Skip {
                        inner: child(need),
                        count: self.pick(&[0, 1, 2, 3, 5, 8, 13]),
                    };
                }
                2 if !moving => {
                    return Tree::MapWhile {
                        inner: child(need),
                        stop: i64::from(self.rnd(TREE_SLOTS as u32 + 4)),
                    };
                }
                3 | 4 => {
                    let dir = need.unwrap_or_else(|| self.gen_tree_dir());
                    // Two or three children, and the boundaries: one, none.
                    let count = if self.chance(3) {
                        0
                    } else {
                        self.pick(&[1, 2, 2, 2, 3, 3, 4])
                    };
                    let children = (0..count)
                        .map(|_| self.gen_tree(depth - 1, Some(dir), relative, moving))
                        .collect();
                    return if self.chance(50) {
                        Tree::Union { children, dir }
                    } else {
                        Tree::Intersection { children, dir }
                    };
                }
                5 | 6 => {
                    let dir = need.unwrap_or_else(|| self.gen_tree_dir());
                    // Unordered output is fine when nothing needs it ordered.
                    let inner_dir = match need {
                        None if self.chance(30) => self.gen_tree_dir(),
                        _ => dir,
                    };
                    // Often over a merge: its continuation holds the
                    // positions of its other children, no identity.
                    let outer = if self.chance(40) {
                        let children = (0..2)
                            .map(|_| self.gen_tree(depth - 1, Some(dir), relative, moving))
                            .collect();
                        Box::new(Tree::Union { children, dir })
                    } else {
                        child(Some(dir))
                    };
                    return Tree::FlatMap {
                        outer,
                        inner: Box::new(self.gen_tree(depth - 1, Some(inner_dir), true, moving)),
                    };
                }
                7 if need.is_none() => {
                    return Tree::Concat {
                        first: child(None),
                        second: child(None),
                    };
                }
                _ => {}
            }
        }
    }

    /// A merge or a concatenation of leaves, filtered or not: the shapes whose
    /// continuation says everything about each leaf, where the probes see
    /// the most (see [`Scope`]).
    fn gen_flat_tree(&self) -> Tree {
        let dir = self.gen_tree_dir();
        let leaf = |dir: Dir| {
            let leaf = self.gen_leaf(dir, false);
            if self.chance(30) {
                Tree::Filter {
                    inner: Box::new(leaf),
                    modulo: 2 + u64::from(self.rnd(4)),
                    picky: self.chance(30),
                }
            } else {
                leaf
            }
        };
        let merge = |count: u32| {
            let children = (0..count).map(|_| leaf(dir)).collect();
            if self.chance(75) {
                Tree::Union { children, dir }
            } else {
                Tree::Intersection { children, dir }
            }
        };
        match self.rnd(4) {
            0 => Tree::Concat {
                first: Box::new(merge(2)),
                second: Box::new(leaf(self.gen_tree_dir())),
            },
            1 => Tree::Concat {
                first: Box::new(leaf(self.gen_tree_dir())),
                second: Box::new(merge(2)),
            },
            _ => merge(2 + self.rnd(3)),
        }
    }

    /// A chain of up to 80 concatenations: a deep continuation.
    fn gen_concat_chain(&self) -> Tree {
        let mut tree = self.gen_leaf(self.gen_tree_dir(), false);
        for _ in 0..20 + self.rnd(60) {
            tree = Tree::Concat {
                first: Box::new(self.gen_leaf(self.gen_tree_dir(), false)),
                second: Box::new(tree),
            };
        }
        tree
    }

    /// The swarm of one scan: which limits its pages may use. Limits hide one
    /// another (a time budget of zero stops every page after its free pass,
    /// whatever the row limit), so each scan draws its own subset, and some
    /// scans stop for one reason only.
    fn gen_tree_swarm(&self) -> u32 {
        if self.chance(15) {
            u32::MAX
        } else {
            self.context.rnd()
        }
    }

    /// Plans that make children stop often, right after they moved: budgets
    /// of a key or two, time budgets of zero, tiny batches.
    fn gen_tree_plan(&self, swarm: u32) -> PagePlan {
        let on = |bit: u32, percent: u32| swarm & (1 << bit) != 0 && self.chance(percent);
        let mut plan = PagePlan::unlimited();
        if on(0, 60) {
            plan.max_kv = Some(self.pick(&[0, 1, 1, 2, 3, 5, 8, 20]));
        }
        if on(1, 25) {
            plan.time = Some(Duration::ZERO);
        }
        if on(2, 30) {
            plan.max_bytes = Some(self.pick(&[0, 1, 64, 300]));
        }
        if on(3, 40) {
            plan.row_limit = self.pick(&[1, 2, 3]);
        }
        if on(4, 40) {
            plan.target_bytes = self.pick(&[1, 50]);
        }
        plan.mode = self.pick(&[
            StreamingMode::Iterator,
            StreamingMode::WantAll,
            StreamingMode::Small,
            StreamingMode::Exact,
        ]);
        plan.snapshot = self.chance(30);
        if on(5, 35) {
            plan.cap = 1 + self.rnd(4) as usize;
        }
        if on(6, 40) {
            plan.wrap_limit = 1 + self.rnd(4) as usize;
        }
        // A short transaction: see the commons for why a page always has one.
        if plan.time.is_none() {
            plan.time = Some(Duration::from_millis(250));
        }
        plan
    }

    pub(crate) async fn trees_setup(&mut self, db: &SimDatabase) {
        let mut rows = Vec::new();
        for table in 0..TREE_TABLES {
            for slot in 0..TREE_SLOTS {
                if self.chance(60) {
                    // Values of every size: byte budgets stop at other rows
                    // than key budgets do.
                    let len = self.pick(&[0, 0, 1, 40, 400, 1_500]);
                    rows.push((self.tree_row(table, slot, STABLE, 0), vec![slot as u8; len]));
                }
            }
        }
        let result = {
            let rows = &rows;
            self.shared
                .run(db, |trx, _| async move {
                    for (key, value) in rows {
                        trx.set(key, value);
                    }
                    Ok::<_, FdbBindingError>(())
                })
                .await
        };
        if let Err(error) = result {
            self.error("CursorTreesSetupFailed", format!("{error:?}"));
        }
    }

    async fn tree_mutate(&mut self, db: &SimDatabase, mutations: &[Mutation]) -> bool {
        let result = self
            .shared
            .run(db, |trx, _| async move {
                apply_mutations(&trx, mutations);
                Ok::<_, FdbBindingError>(())
            })
            .await;
        match result {
            Ok(()) => {
                self.bump("tree_churn_commits");
                true
            }
            Err(error) => {
                self.run_error("tree_mutate", &error);
                false
            }
        }
    }

    /// Churn between scans: rows that come and go anywhere in the forest.
    pub(crate) async fn op_tree_mutate(&mut self, db: &SimDatabase) {
        let slots: Vec<i64> = (0..=self.rnd(3))
            .map(|_| i64::from(self.rnd(TREE_SLOTS as u32)))
            .collect();
        let mut mix = self.gen_mix();
        let mutations = tree_churn(&self.tree_prefixes(), &slots, &mut mix);
        self.tree_mutate(db, &mutations).await;
    }

    async fn read_forest(&mut self, db: &SimDatabase) -> Option<Forest> {
        let prefixes = self.tree_prefixes();
        let result = {
            let prefixes = &prefixes;
            self.shared
                .run(db, |trx, _| async move {
                    let mut forest = Vec::new();
                    for prefix in prefixes {
                        let span = Span {
                            begin: prefix.clone(),
                            end: strinc(prefix),
                        };
                        forest.push(read_span(&trx, &span).await?);
                    }
                    Ok::<_, FdbBindingError>(forest)
                })
                .await
        };
        match result {
            Ok(tables) => Some(
                tables
                    .into_iter()
                    .zip(&prefixes)
                    .enumerate()
                    .map(|(table, (rows, prefix))| {
                        rows.into_iter()
                            .map(|(key, _)| {
                                let item = item_of(table, &key[prefix.len()..]);
                                (item.sort, (item.path[0], item.stable))
                            })
                            .collect()
                    })
                    .collect(),
            ),
            Err(error) => {
                self.run_error("tree_read_forest", &error);
                None
            }
        }
    }

    /// The next pages of `tree` from `token`, one per plan, in one transaction:
    /// each page is a new cursor built from the token of the page before, with
    /// its own budget (a new budget is a new accounting generation, like a new
    /// transaction). With `churn`, rows come and go between the pages, in the
    /// same transaction: the cursors read its writes.
    ///
    /// One page per transaction is how a scan runs; several is how a workload
    /// gets work done when the simulator makes every transaction take seconds.
    async fn tree_pages(
        &mut self,
        db: &SimDatabase,
        tree: &Tree,
        token: &Continuation,
        plans: &[PagePlan],
        codec: &Codec,
        churn: Option<(u64, Vec<i64>, &LeafRanges, &BTreeSet<u32>)>,
    ) -> Result<Vec<TreePage>, FdbBindingError> {
        let prefixes = self.tree_prefixes();
        let mut leaf_limits = false;
        tree.visit(&mut |node| {
            leaf_limits |= matches!(node, Tree::Leaf { limit, .. } if *limit != 0);
        });
        let (shared, clock, prefixes, churn) = (&self.shared, &self.clock, &prefixes, &churn);
        shared
            .run(db, |trx, _| async move {
                let began = clock.monotonic();
                let mut mix = churn.as_ref().map(|(seed, ..)| Mix(*seed));
                let mut at: Vec<i64> = churn
                    .as_ref()
                    .map(|(_, slots, ..)| slots.clone())
                    .unwrap_or_default();
                // The leaves that reported their range exhausted so far.
                let mut finished: BTreeSet<u32> = churn
                    .as_ref()
                    .map(|(.., finished)| (*finished).clone())
                    .unwrap_or_default();
                let mut token = token.clone();
                let mut pages = Vec::new();
                for (index, plan) in plans.iter().enumerate() {
                    trx.set_client_budget(plan.budget(clock));
                    let leaves = AtomicU64::new(0);
                    // The probes of the attempt: they leave with its result.
                    let probes = Mutex::new(ProbeLog::default());
                    let build = Build {
                        trx: &trx,
                        prefixes,
                        plan,
                        leaves: &leaves,
                        probes: &probes,
                        scope: Scope::Root,
                        shared,
                        limits: true,
                    };
                    let mut cursor = build.tree(tree, None, &token)?.limit_rows(plan.wrap_limit);
                    let drained = drain(
                        &mut cursor,
                        &token,
                        plan.cap.min(MAX_PAGE_ITEMS),
                        shared,
                        "tree",
                    )
                    .await?;
                    drop(cursor);
                    // A leaf with its own row limit can reach it on any page.
                    let checked = PagePlan {
                        row_limit: plan.row_limit.max(usize::from(leaf_limits)),
                        ..plan.clone()
                    };
                    check_budget(
                        shared,
                        "tree",
                        &checked,
                        drained.items.len(),
                        drained.stop,
                        &PageReads::pipeline(&trx, Some(leaves.load(Ordering::Relaxed))),
                    );
                    trx.clear_client_budget();
                    // The token leaves the process and comes back.
                    let next = through_token(codec, &drained.continuation, shared, "tree")?;
                    // A page that neither returns an item nor moves: reported
                    // by the caller, the scan would not end.
                    let stuck = drained.items.is_empty() && next == token;
                    let done = next.is_end() || stuck || drained.items.len() >= MAX_PAGE_ITEMS;
                    if let Some((item, _)) = drained.items.last() {
                        at.clone_from(&item.path);
                    }
                    let probes = probes
                        .into_inner()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    finished.extend(probes.exhausted.iter().copied());
                    pages.push(TreePage {
                        start: std::mem::replace(&mut token, next),
                        plan: plan.clone(),
                        drained,
                        probes,
                    });
                    if done
                        || index + 1 == plans.len()
                        || clock.monotonic().saturating_sub(began) > BURST_TIME
                    {
                        break;
                    }
                    if let (Some(mix), Some((_, _, ranges, _))) = (&mut mix, churn)
                        && mix.chance(70)
                    {
                        apply_mutations(&trx, &tree_churn(prefixes, &at, mix));
                        apply_mutations(&trx, &finished_churn(prefixes, ranges, &finished, mix));
                    }
                }
                Ok::<_, FdbBindingError>(pages)
            })
            .await
    }

    /// In one transaction without budget: a fresh cursor resumed at each of
    /// `starts` returns the rest of the stream.
    async fn tree_resumes(
        &mut self,
        db: &SimDatabase,
        tree: &Tree,
        starts: &[Continuation],
    ) -> Option<Vec<Vec<Item>>> {
        let prefixes = self.tree_prefixes();
        let plan = PagePlan::unlimited();
        let result = {
            let (shared, prefixes, plan) = (&self.shared, &prefixes, &plan);
            shared
                .run(db, |trx, _| async move {
                    let leaves = AtomicU64::new(0);
                    let probes = Mutex::new(ProbeLog::default());
                    let build = Build {
                        trx: &trx,
                        prefixes,
                        plan,
                        leaves: &leaves,
                        probes: &probes,
                        scope: Scope::Root,
                        shared,
                        // One pass: nothing stops it.
                        limits: false,
                    };
                    let mut rests = Vec::new();
                    for start in starts {
                        let mut cursor = build.tree(tree, None, start)?;
                        let drained =
                            drain(&mut cursor, start, MAX_PAGE_ITEMS, shared, "tree").await?;
                        rests.push(drained.items.into_iter().map(|(item, _)| item).collect());
                    }
                    Ok::<_, FdbBindingError>(rests)
                })
                .await
        };
        match result {
            Ok(rests) => Some(rests),
            Err(error) => {
                self.run_error("tree_resumes", &error);
                None
            }
        }
    }

    /// Scans a random tree across transactions and compares with one pass of
    /// the reference evaluator.
    pub(crate) async fn op_tree_scan(&mut self, db: &SimDatabase) {
        let moving = self.chance(50);
        let codec = self.gen_codec();
        let Some(forest) = self.read_forest(db).await else {
            return;
        };
        let full = forest;
        let forest: Forest = if moving {
            full.iter()
                .map(|table| {
                    table
                        .iter()
                        .filter(|(_, (_, stable))| *stable)
                        .map(|(k, v)| (k.clone(), *v))
                        .collect()
                })
                .collect()
        } else {
            full.clone()
        };
        let (tree, expected) = loop {
            let mut tree = if !moving && self.chance(5) {
                self.gen_concat_chain()
            } else if self.chance(20) {
                self.gen_flat_tree()
            } else {
                self.gen_tree(1 + self.rnd(MAX_DEPTH), None, false, moving)
            };
            tree.number(&mut 0, !moving);
            let mut flat_maps = 0;
            tree.visit(&mut |node| flat_maps += usize::from(matches!(node, Tree::FlatMap { .. })));
            // Before any evaluation: every flat map multiplies the items.
            if flat_maps <= 2 && tree.well_formed() {
                let expected = eval(&tree, &forest, None);
                // With the rows that come and go too, for the moving mode.
                if expected.len() <= MAX_TREE_ITEMS
                    && eval(&tree, &full, None).len() <= MAX_TREE_ITEMS
                {
                    break (tree, expected);
                }
            }
            self.bump("tree_redrawn");
        };
        let what = if moving { "moving" } else { "static" };
        let union_leaves = tree.union_leaves();
        let leaf_ranges = tree.leaf_ranges();
        // A page may return one item, or none while it moves (a filter, an
        // intersection skipping rows); rows written between pages add more.
        // A leaf with its own row limit stops every page it is read in.
        let mut limited = 0;
        tree.visit(&mut |node| {
            limited += usize::from(matches!(node, Tree::Leaf { limit, .. } if *limit != 0));
        });
        let max_pages = 8 * (expected.len() + 40) + 150 * limited;

        let mut token = Continuation::Start;
        let mut got: Vec<(Item, Continuation)> = Vec::new();
        // The leaves that reported their range exhausted, see `Scope`.
        let mut finished: BTreeSet<u32> = BTreeSet::new();
        let mut page_no = 0;
        // How many pages a transaction reads: one, as a scan does, or more.
        let burst = self.pick(&[1, 1, 2, 4, 8, 16]);
        let swarm = self.gen_tree_swarm();
        'scan: loop {
            if page_no >= max_pages {
                self.error(
                    "CursorTreeNoProgress",
                    format!("{what}: {max_pages} pages, at {token:?}, tree {tree:?}"),
                );
                return;
            }
            let plans: Vec<PagePlan> = (0..burst).map(|_| self.gen_tree_plan(swarm)).collect();
            let at: Vec<i64> = got
                .last()
                .map(|(item, _)| item.path.clone())
                .unwrap_or_default();
            let churn = moving.then(|| (self.gen_mix().0, at.clone(), &leaf_ranges, &finished));
            let pages = match self
                .tree_pages(db, &tree, &token, &plans, &codec, churn)
                .await
            {
                Ok(pages) => pages,
                // An error of FoundationDB that the runner does not retry says
                // nothing about the cursors. Any other error is a cursor that
                // refused the token another one gave, or failed.
                Err(error) if error.get_fdb_error().is_some() => {
                    self.run_error("tree_pages", &error);
                    return;
                }
                Err(error) => {
                    self.error(
                        "CursorTreeResumeRefused",
                        format!("{what}: {error:?} from {token:?}, tree {tree:?}"),
                    );
                    return;
                }
            };
            self.bump("tree_transactions");
            for TreePage {
                start,
                plan,
                drained,
                probes,
            } in pages
            {
                if let Some(leaf) = probes.yielded.intersection(&finished).next() {
                    self.error(
                        "CursorTreeExhaustedLeafRead",
                        format!(
                            "{what}: page {page_no} read leaf {leaf} again after it reported its range exhausted, from {start:?}, tree {tree:?}"
                        ),
                    );
                    return;
                }
                finished.extend(probes.exhausted);
                // A union stops with the strongest reason of its children: a
                // child out of budget is never reported as a row limit, which
                // tells the caller that the page is complete. Unless the
                // `limit_rows` on top stopped first.
                let wrapped = plan.wrap_limit != 0 && drained.items.len() >= plan.wrap_limit;
                if let (Some(leaves), Some(reason)) = (&union_leaves, drained.stop)
                    && !wrapped
                    && !reason.is_out_of_band()
                    && let Some(child) = leaves.iter().find_map(|leaf| {
                        probes
                            .last
                            .get(leaf)
                            .copied()
                            .flatten()
                            .filter(|r| r.is_out_of_band())
                    })
                {
                    self.error(
                        "CursorTreeStopReason",
                        format!(
                            "{what}: page {page_no} stopped by {reason:?} when a child of the union stopped by {child:?}, plan {plan:?}, tree {tree:?}"
                        ),
                    );
                    return;
                }
                if union_leaves.is_some() {
                    self.bump("tree_union_reasons_checked");
                }
                if drained.items.len() >= MAX_PAGE_ITEMS {
                    let sample: Vec<String> = drained
                        .items
                        .iter()
                        .step_by(MAX_PAGE_ITEMS / 8)
                        .map(|(item, _)| {
                            format!("{}{}", hex(&item.sort), if item.stable { "s" } else { "v" })
                        })
                        .collect();
                    self.error(
                        "CursorTreeEndless",
                        format!(
                            "{what}: page {page_no} gave {MAX_PAGE_ITEMS} items: {sample:?}, tree {tree:?}"
                        ),
                    );
                    return;
                }
                self.bump("tree_pages");
                self.bump(reason_counter(drained.stop));
                if page_no > 0 {
                    self.bump("tree_resumes");
                }
                let exhausted = drained.stop == Some(NoNextReason::SourceExhausted);
                // Every page returns an item or moves: otherwise the scan loops.
                if drained.items.is_empty() && !exhausted {
                    if drained.continuation == start {
                        self.error(
                            "CursorTreeStuck",
                            format!(
                                "{what}: page {page_no} stopped by {:?} without an item, at {start:?}, plan {plan:?}, tree {tree:?}",
                                drained.stop
                            ),
                        );
                        return;
                    }
                    self.bump("tree_pages_moved_without_item");
                }
                token = drained.continuation;
                got.extend(drained.items);
                page_no += 1;
                if exhausted {
                    break 'scan;
                }
            }
            // Between two transactions too, in a transaction of its own.
            if moving && self.chance(70) {
                let at: Vec<i64> = got
                    .last()
                    .map(|(item, _)| item.path.clone())
                    .unwrap_or_default();
                let mut mix = self.gen_mix();
                let mut mutations = tree_churn(&self.tree_prefixes(), &at, &mut mix);
                // Aimed at what the scan says it is done with.
                mutations.extend(finished_churn(
                    &self.tree_prefixes(),
                    &leaf_ranges,
                    &finished,
                    &mut mix,
                ));
                if !self.tree_mutate(db, &mutations).await {
                    return;
                }
            }
        }

        let items: Vec<Item> = got.iter().map(|(item, _)| item.clone()).collect();
        // Whatever was written between the pages, a scan whose shape is
        // ordered never goes back: every item, rows that come and go included.
        if let Some(dir) = tree.order()
            && let Some(index) = first_disorder(&items, dir)
        {
            self.error(
                "CursorTreeOutOfOrder",
                format!(
                    "{what}: item {index} {} does not come after {} going {dir:?}, tree {tree:?}",
                    hex(&items[index].sort),
                    hex(&items[index - 1].sort),
                ),
            );
            return;
        }
        if moving {
            let stable: Vec<Item> = items.into_iter().filter(|item| item.stable).collect();
            if stable != expected {
                self.error(
                    "CursorTreeMovingMismatch",
                    format!(
                        "got {} stable items, expected {}: {}, tree {tree:?}",
                        stable.len(),
                        expected.len(),
                        first_difference(&stable, &expected)
                    ),
                );
                return;
            }
            self.bump("tree_moving_scans");
        } else {
            if items != expected {
                self.error(
                    "CursorTreeStaticMismatch",
                    format!(
                        "got {} items, expected {}: {}, tree {tree:?}",
                        items.len(),
                        expected.len(),
                        first_difference(&items, &expected)
                    ),
                );
                return;
            }
            // Resumes from item continuations, in one transaction.
            let picks: Vec<usize> = if got.is_empty() {
                Vec::new()
            } else {
                (0..3)
                    .map(|_| self.rnd(got.len() as u32) as usize)
                    .collect()
            };
            // And from both ends: everything in one pass, nothing after the end.
            let mut starts: Vec<(Continuation, usize)> = picks
                .iter()
                .map(|index| (got[*index].1.clone(), index + 1))
                .collect();
            starts.push((Continuation::Start, 0));
            starts.push((Continuation::End, expected.len()));
            let tokens: Vec<Continuation> = starts.iter().map(|(token, _)| token.clone()).collect();
            if let Some(rests) = self.tree_resumes(db, &tree, &tokens).await {
                for ((token, from), rest) in starts.iter().zip(rests) {
                    if rest[..] != expected[*from..] {
                        self.error(
                            "CursorTreeResumeMismatch",
                            format!(
                                "resumed at {token:?}, before item {from}: {}, tree {tree:?}",
                                first_difference(&rest, &expected[*from..])
                            ),
                        );
                        return;
                    }
                    self.bump("tree_item_resumes");
                }
            }
            self.bump("tree_static_scans");
        }
        tree.visit(&mut |node| self.bump(node.counter()));
        if tree.depth() >= 4 {
            self.bump("tree_deep_scans");
        }
    }
}

fn first_difference(got: &[Item], expected: &[Item]) -> String {
    let index = got
        .iter()
        .zip(expected)
        .position(|(a, b)| a != b)
        .unwrap_or(got.len().min(expected.len()));
    format!(
        "first difference at {index}: got {:?}, expected {:?}",
        got.get(index).map(|item| (hex(&item.sort), item.stable)),
        expected
            .get(index)
            .map(|item| (hex(&item.sort), item.stable)),
    )
}
