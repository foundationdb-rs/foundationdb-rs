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

use super::*;
use foundationdb::cursor::{Cursor, CursorResult};
use futures_util::future::BoxFuture;
use std::cmp::Reverse;
use support::Drained;
use support::strinc;

const TREE_TABLES: usize = 3;
const TREE_SLOTS: i64 = 24;
const MAX_DEPTH: u32 = 6;
/// More items than a forest holds in one page: a cursor that never ends.
const MAX_PAGE_ITEMS: usize = 20_000;
/// Volatile rows per slot and table at most: flat maps multiply sizes.
const VOLATILE_PER_SLOT: u32 = 3;
/// Trees whose one pass gives more items are drawn again: a scan reads a
/// page per transaction, and some pages return a single item.
const MAX_TREE_ITEMS: usize = 300;
const STABLE: &str = "S";
const VOLATILE: &str = "V";

/// What the cursors of a tree hand out: the key of a row, or for a flat map
/// the keys of the outer and inner items one after the other (tuple packing
/// keeps the order of the concatenation).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Item {
    sort: Vec<u8>,
    /// The slots of the rows the item is made of, outermost first.
    path: Vec<i64>,
    /// Made only of rows written in setup.
    stable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dir {
    Asc,
    Desc,
}

#[derive(Clone, Debug)]
enum Tree {
    /// The rows of `table` in the slots `[lo, hi)`; when `relative`, in the
    /// slots `[s, s + width)` from the slot `s` of the enclosing flat map item.
    Leaf {
        table: usize,
        lo: i64,
        hi: i64,
        relative: Option<i64>,
        dir: Dir,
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
            Tree::Leaf { .. } => 0,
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
            Tree::Leaf { .. } => {}
            Tree::Filter { inner, .. }
            | Tree::Skip { inner, .. }
            | Tree::MapWhile { inner, .. } => inner.visit(f),
            Tree::Union { children, .. } | Tree::Intersection { children, .. } => {
                children.iter().for_each(|child| child.visit(f))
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

fn hash(bytes: &[u8]) -> u64 {
    // FNV-1a: deterministic, no std hasher (randomly seeded).
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3)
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
        } => {
            let (lo, hi) = leaf_slots(*lo, *hi, *relative, outer);
            let mut items: Vec<Item> = forest[*table]
                .iter()
                .filter(|(_, (slot, _))| (lo..hi).contains(slot))
                .map(|(suffix, (slot, stable))| Item {
                    sort: suffix.clone(),
                    path: vec![*slot],
                    stable: *stable,
                })
                .collect();
            if *dir == Dir::Desc {
                items.reverse();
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
                    .map(move |i| combine(&o, i))
            })
            .collect(),
        Tree::Concat { first, second } => {
            let mut items = eval(first, forest, outer);
            items.extend(eval(second, forest, outer));
            items
        }
    }
}

fn combine(outer: &Item, inner: Item) -> Item {
    let mut sort = outer.sort.clone();
    sort.extend_from_slice(&inner.sort);
    let mut path = outer.path.clone();
    path.extend_from_slice(&inner.path);
    Item {
        sort,
        path,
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
            } => {
                let (lo, hi) = leaf_slots(*lo, *hi, *relative, outer);
                let prefix = &prefixes[*table];
                let bound = |slot: i64| {
                    let mut key = prefix.clone();
                    key.extend(pack(&(slot,)));
                    key
                };
                let len = prefix.len();
                let cursor = KeyValueCursor::builder_range(bound(lo), bound(hi))
                    .reverse(*dir == Dir::Desc)
                    .continuation(continuation.clone())
                    .options(plan.options())
                    .build(trx)?;
                dyn_cursor(cursor.map(move |kv: FdbValue| item_of(&kv.key()[len..])))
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
                let make = |i: usize, c: &Continuation| this.tree(&children[i], outer, c);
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
                let make = |i: usize, c: &Continuation| this.tree(&children[i], outer, c);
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
                let builder = this;
                dyn_cursor(FlatMap::new(
                    continuation,
                    |c| this.tree(outer_tree, outer, c),
                    |item: &Item| item.sort.clone(),
                    move |item: Item, c: &Continuation| {
                        let cursor = builder.tree(inner, item.path.last().copied(), c)?;
                        Ok(cursor.map(move |i: Item| combine(&item, i)))
                    },
                )?)
            }
            Tree::Concat { first, second } => dyn_cursor(Concat::new(
                continuation,
                |c| this.tree(first, outer, c),
                move |c| this.tree(second, outer, c),
            )?),
        })
    }
}

/// The item of a row, from its key suffix `(slot, marker, nonce)`.
fn item_of(suffix: &[u8]) -> Item {
    let (slot, marker, _): (i64, String, i64) =
        unpack(suffix).expect("the forest only holds (slot, marker, nonce) keys");
    Item {
        sort: suffix.to_vec(),
        path: vec![slot],
        stable: marker == STABLE,
    }
}

impl CursorWorkload {
    fn tree_prefixes(&self) -> Vec<Vec<u8>> {
        (0..TREE_TABLES)
            .map(|table| {
                self.root
                    .pack(&("trees", self.client_id as i64, table as i64))
            })
            .collect()
    }

    fn tree_row(&self, table: usize, slot: i64, marker: &str, nonce: i64) -> Vec<u8> {
        let mut key = self.tree_prefixes()[table].clone();
        key.extend(pack(&(slot, marker, nonce)));
        key
    }

    fn gen_tree_dir(&self) -> Dir {
        if self.chance(50) { Dir::Asc } else { Dir::Desc }
    }

    fn gen_leaf(&self, dir: Dir, relative: bool) -> Tree {
        let lo = if self.chance(40) {
            0
        } else {
            self.rnd(TREE_SLOTS as u32) as i64
        };
        let hi = if self.chance(40) {
            TREE_SLOTS
        } else {
            lo + 1 + self.rnd((TREE_SLOTS - lo) as u32) as i64
        };
        Tree::Leaf {
            table: self.rnd(TREE_TABLES as u32) as usize,
            lo,
            hi,
            relative: relative.then(|| 1 + self.rnd(2) as i64),
            dir,
        }
    }

    /// A random tree. `need` asks for strictly ordered items in a direction
    /// (children of a merge, outer cursor of a flat map); `relative` for leaves
    /// that follow the item of an enclosing flat map.
    fn gen_tree(&self, depth: u32, need: Option<Dir>, relative: bool, moving: bool) -> Tree {
        if depth == 0 || self.chance(25) {
            return self.gen_leaf(need.unwrap_or_else(|| self.gen_tree_dir()), relative);
        }
        let child = |need: Option<Dir>| Box::new(self.gen_tree(depth - 1, need, relative, moving));
        loop {
            match self.rnd(8) {
                0 => {
                    return Tree::Filter {
                        inner: child(need),
                        modulo: 2 + self.rnd(6) as u64,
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
                        stop: self.rnd(TREE_SLOTS as u32 + 4) as i64,
                    };
                }
                3 | 4 => {
                    let dir = need.unwrap_or_else(|| self.gen_tree_dir());
                    let children = (0..2 + self.rnd(2))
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

    /// Plans that make children stop often, right after they moved: budgets
    /// of a key or two, time budgets of zero, tiny batches.
    fn gen_tree_plan(&self) -> PagePlan {
        let mut plan = PagePlan::unlimited();
        plan.max_kv = match self.rnd(10) {
            0..=3 => Some(self.pick(&[1, 1, 2, 3])),
            4..=5 => Some(self.pick(&[5, 8, 20])),
            _ => None,
        };
        if self.chance(15) {
            plan.time = Some(Duration::ZERO);
        }
        if self.chance(15) {
            plan.max_bytes = Some(self.pick(&[1, 64, 300]));
        }
        if self.chance(20) {
            plan.row_limit = self.pick(&[1, 2, 3]);
        }
        if self.chance(30) {
            plan.target_bytes = self.pick(&[1, 50]);
        }
        plan.mode = self.pick(&[
            StreamingMode::Iterator,
            StreamingMode::WantAll,
            StreamingMode::Small,
            StreamingMode::Exact,
        ]);
        plan.snapshot = self.chance(30);
        if self.chance(20) {
            plan.cap = 1 + self.rnd(4) as usize;
        }
        if self.chance(30) {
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
                    rows.push(self.tree_row(table, slot, STABLE, 0));
                }
            }
        }
        let result = {
            let rows = &rows;
            self.shared
                .run(db, |trx, _| async move {
                    for key in rows {
                        trx.set(key, b"");
                    }
                    Ok::<_, FdbBindingError>(())
                })
                .await
        };
        if let Err(error) = result {
            self.error("CursorTreesSetupFailed", format!("{error:?}"));
        }
    }

    /// Rows that come and go around `paths`, the slots the scan is at.
    fn gen_tree_churn(&self, paths: &[Vec<i64>]) -> Vec<Mutation> {
        let mut mutations = Vec::new();
        let mut slots: Vec<i64> = paths.iter().flatten().copied().collect();
        slots.push(self.rnd(TREE_SLOTS as u32) as i64);
        for slot in slots {
            for near in [slot - 1, slot, slot + 1] {
                if near < 0 || !self.chance(50) {
                    continue;
                }
                // Every table: the siblings of a merge are in the others.
                for table in 0..TREE_TABLES {
                    if !self.chance(60) {
                        continue;
                    }
                    if self.chance(70) {
                        let nonce = self.rnd(VOLATILE_PER_SLOT) as i64;
                        let key = self.tree_row(table, near, VOLATILE, nonce);
                        mutations.push(Mutation::Set(table, key, Vec::new()));
                    } else {
                        let begin = self.tree_row_prefix(table, near);
                        let end = strinc(&begin);
                        mutations.push(Mutation::ClearRange(table, begin, end));
                    }
                }
            }
        }
        mutations
    }

    /// The prefix of the volatile rows of a slot.
    fn tree_row_prefix(&self, table: usize, slot: i64) -> Vec<u8> {
        let mut key = self.tree_prefixes()[table].clone();
        key.extend(pack(&(slot, VOLATILE)));
        // `pack` of a tuple ends the string with 0x00: the range of the
        // strings that extend it.
        key.pop();
        key
    }

    async fn tree_mutate(&mut self, db: &SimDatabase, mutations: &[Mutation]) -> bool {
        let result = self
            .shared
            .run(db, |trx, _| async move {
                for mutation in mutations {
                    match mutation {
                        Mutation::Set(_, key, value) => trx.set(key, value),
                        Mutation::Clear(_, key) => trx.clear(key),
                        Mutation::ClearRange(_, begin, end) => trx.clear_range(begin, end),
                    }
                }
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
        let paths: Vec<Vec<i64>> = (0..1 + self.rnd(3))
            .map(|_| vec![self.rnd(TREE_SLOTS as u32) as i64])
            .collect();
        let mutations = self.gen_tree_churn(&paths);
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
                    .map(|(rows, prefix)| {
                        rows.into_iter()
                            .map(|(key, _)| {
                                let item = item_of(&key[prefix.len()..]);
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

    /// One page of `tree` from `token`, in its own transaction.
    async fn tree_page(
        &mut self,
        db: &SimDatabase,
        tree: &Tree,
        token: &Continuation,
        plan: &PagePlan,
    ) -> Option<Drained<Item>> {
        let prefixes = self.tree_prefixes();
        let result = {
            let (shared, clock, prefixes) = (&self.shared, &self.clock, &prefixes);
            shared
                .run(db, |trx, _| async move {
                    trx.set_client_budget(plan.budget(clock));
                    let build = Build {
                        trx: &trx,
                        prefixes,
                        plan,
                    };
                    let mut cursor = build.tree(tree, None, token)?.limit_rows(plan.wrap_limit);
                    drain(
                        &mut cursor,
                        token,
                        plan.cap.min(MAX_PAGE_ITEMS),
                        shared,
                        "tree",
                    )
                    .await
                })
                .await
        };
        match result {
            Ok(drained) => Some(drained),
            Err(error) => {
                self.run_error("tree_page", &error);
                None
            }
        }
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
                    let build = Build {
                        trx: &trx,
                        prefixes,
                        plan,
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
            let tree = if !moving && self.chance(5) {
                self.gen_concat_chain()
            } else {
                self.gen_tree(1 + self.rnd(MAX_DEPTH), None, false, moving)
            };
            let mut flat_maps = 0;
            tree.visit(&mut |node| flat_maps += matches!(node, Tree::FlatMap { .. }) as usize);
            let expected = eval(&tree, &forest, None);
            // With the rows that come and go too, for the moving mode.
            if flat_maps <= 2
                && expected.len() <= MAX_TREE_ITEMS
                && eval(&tree, &full, None).len() <= MAX_TREE_ITEMS
            {
                break (tree, expected);
            }
            self.bump("tree_redrawn");
        };
        let what = if moving { "moving" } else { "static" };
        // A page may return one item, or none while it moves (a filter, an
        // intersection skipping rows); rows written between pages add more.
        let max_pages = 8 * (expected.len() + 40);

        let mut token = Continuation::Start;
        let mut got: Vec<(Item, Continuation)> = Vec::new();
        let mut page_no = 0;
        loop {
            if page_no >= max_pages {
                self.error(
                    "CursorTreeNoProgress",
                    format!("{what}: {max_pages} pages, at {token:?}, tree {tree:?}"),
                );
                return;
            }
            let plan = self.gen_tree_plan();
            let Some(drained) = self.tree_page(db, &tree, &token, &plan).await else {
                return;
            };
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
                    format!("{what}: page {page_no} gave {MAX_PAGE_ITEMS} items: {sample:?}, tree {tree:?}"),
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
                if drained.continuation == token {
                    self.error(
                        "CursorTreeStuck",
                        format!(
                            "{what}: page {page_no} stopped by {:?} without an item, at {token:?}, plan {plan:?}, tree {tree:?}",
                            drained.stop
                        ),
                    );
                    return;
                }
                self.bump("tree_pages_moved_without_item");
            }
            // The token leaves the process and comes back.
            let decoded = codec.decode(&codec.encode(&drained.continuation));
            match decoded {
                Ok(decoded) if decoded == drained.continuation => token = decoded,
                other => {
                    self.error(
                        "CursorTreeTokenMismatch",
                        format!("{:?} gave {other:?}", drained.continuation),
                    );
                    return;
                }
            }
            let paths: Vec<Vec<i64>> = drained
                .items
                .last()
                .map(|(item, _)| vec![item.path.clone()])
                .unwrap_or_default();
            got.extend(drained.items);
            if exhausted {
                break;
            }
            if moving && self.chance(70) {
                let paths = if paths.is_empty() {
                    got.last()
                        .map(|(item, _)| vec![item.path.clone()])
                        .unwrap_or_default()
                } else {
                    paths
                };
                let mutations = self.gen_tree_churn(&paths);
                if !self.tree_mutate(db, &mutations).await {
                    return;
                }
            }
            page_no += 1;
        }

        let items: Vec<Item> = got.iter().map(|(item, _)| item.clone()).collect();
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
            let starts: Vec<Continuation> = picks.iter().map(|i| got[*i].1.clone()).collect();
            if let Some(rests) = self.tree_resumes(db, &tree, &starts).await {
                for (index, rest) in picks.iter().zip(rests) {
                    if rest[..] != expected[index + 1..] {
                        self.error(
                            "CursorTreeResumeMismatch",
                            format!(
                                "resumed after item {index}: {}, tree {tree:?}",
                                first_difference(&rest, &expected[index + 1..])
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
