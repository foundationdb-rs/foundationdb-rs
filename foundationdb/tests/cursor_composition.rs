// Copyright 2026 foundationdb-rs developers, https://github.com/foundationdb-rs/foundationdb-rs/graphs/contributors
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! Compositions of cursors (`combinators.rs`, `ordered.rs`) against a live
//! cluster: resumes from every continuation, budgets, data changing between
//! pages. The regressions reproduce bugs an adversarial review found.

use std::cmp::Reverse;

use foundationdb::cursor::*;
use foundationdb::future::FdbValue;
use foundationdb::tuple::{Subspace, unpack};
use foundationdb::*;

mod common;

const MAX_STEPS: usize = 10_000;
const MAX_PAGES: usize = 500;

/// A fresh root subspace for one test.
fn root(name: &str) -> Subspace {
    Subspace::all().subspace(&("test-cursor-composition", name, common::random_str(8)))
}

/// Writes the keys `(name, i)` under `root` for every `i` of `values`.
async fn put(
    db: &Database,
    root: &Subspace,
    name: &str,
    values: &[i64],
) -> Result<(), FdbBindingError> {
    db.run(|trx, _| async move {
        for i in values {
            trx.set(&root.pack(&(name, *i)), b"");
        }
        Ok::<_, FdbBindingError>(())
    })
    .await
}

async fn cleanup(db: &Database, subspace: &Subspace) -> Result<(), FdbBindingError> {
    db.run(|trx, _| async move {
        let (begin, end) = subspace.range();
        trx.clear_range(&begin, &end);
        Ok::<_, FdbBindingError>(())
    })
    .await
}

/// The `i` of a key `(name, i)` under `root`.
fn val(root: &Subspace, kv: &FdbValue) -> i64 {
    unpack::<(String, i64)>(&kv.key()[root.bytes().len()..])
        .unwrap()
        .1
}

/// Drains a cursor, panicking instead of hanging.
async fn drain<C: Cursor>(
    mut cursor: C,
) -> Result<(Vec<(C::Item, Continuation)>, NoNextReason, Continuation), FdbBindingError> {
    let mut items = Vec::new();
    for _ in 0..MAX_STEPS {
        match cursor.next().await? {
            CursorResult::Next {
                value,
                continuation,
            } => items.push((value, continuation)),
            CursorResult::Stop {
                reason,
                continuation,
            } => return Ok((items, reason, continuation)),
        }
    }
    panic!("cursor did not stop after {MAX_STEPS} steps");
}

/// Pages of at most `$limit` items, one transaction per page with the given
/// optional budget, resuming from the serialized continuation, until
/// exhausted. Panics when a page makes no progress at all (same continuation,
/// no item), or after too many pages. Evaluates to the extracted items.
macro_rules! paged {
    ($db:expr, $limit:expr, $budget:expr, $extract:expr, |$trx:ident, $cont:ident| $build:expr) => {{
        let mut token = Continuation::Start;
        let mut out = Vec::new();
        let mut pages = 0usize;
        loop {
            pages += 1;
            assert!(
                pages < MAX_PAGES,
                "no end after {pages} pages; so far {out:?}"
            );
            let $trx = $db.create_trx()?;
            let budget: Option<ClientBudget> = $budget;
            if let Some(budget) = budget {
                $trx.set_client_budget(budget);
            }
            let $cont = Continuation::from_bytes(&token.to_bytes())?;
            let cursor = ($build).limit_rows($limit);
            let (items, reason, next) = drain(cursor).await?;
            let n = items.len();
            out.extend(items.iter().map(|(v, _)| ($extract)(v)));
            if reason == NoNextReason::SourceExhausted {
                assert!(next.is_end());
                break;
            }
            assert!(
                n > 0 || next != token,
                "infinite loop: page {pages} stopped with {reason:?}, no item, \
                 and the same continuation {next:?}; so far {out:?}"
            );
            token = next;
        }
        out
    }};
}

/// Drains the cursor from the start, then resumes a fresh cursor from the
/// continuation of every item (and from the final stop), checking it yields
/// exactly the rest.
macro_rules! every_resume {
    ($db:expr, $extract:expr, |$trx:ident, $cont:ident| $build:expr) => {{
        let $trx = $db.create_trx()?;
        let all = {
            let $cont = Continuation::Start;
            let (items, reason, _) = drain($build).await?;
            assert_eq!(reason, NoNextReason::SourceExhausted);
            items
                .into_iter()
                .map(|(v, c)| (($extract)(&v), c))
                .collect::<Vec<_>>()
        };
        let values: Vec<_> = all.iter().map(|(v, _)| v.clone()).collect();
        for (i, (_, c)) in all.iter().enumerate() {
            let $cont = Continuation::from_bytes(&c.to_bytes())?;
            let (rest, reason, _) = drain($build).await?;
            assert_eq!(reason, NoNextReason::SourceExhausted);
            let rest: Vec<_> = rest.iter().map(|(v, _)| ($extract)(v)).collect();
            assert_eq!(
                rest,
                values[i + 1..].to_vec(),
                "resumed after item {i} ({:?}) of {values:?}",
                values[i]
            );
        }
        values
    }};
}

fn kv_budget(n: u64) -> Option<ClientBudget> {
    Some(ClientBudget {
        max_keys_values_fetched: Some(n),
        ..ClientBudget::default()
    })
}

fn sorted_union(sets: &[&[i64]]) -> Vec<i64> {
    let mut all: Vec<i64> = sets.iter().flat_map(|s| s.iter().copied()).collect();
    all.sort();
    all.dedup();
    all
}

// ---------------------------------------------------------------------------
// Regression 1: Union / Intersection ignore the stop continuation of a stopped child.
// ---------------------------------------------------------------------------

/// REGRESSION (was a bug): a union child that stops out-of-band after moving its position
/// (here a filter that rejected its free item) has its position thrown away:
/// the union nests the position of the last item it *consumed* from it, so
/// every page restarts the child at the same place. Infinite loop.
#[tokio::test]
async fn union_of_filtered_children_loops_under_budget() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let root = root("union-filter");
    let a: Vec<i64> = (0..20).collect();
    let b: Vec<i64> = (0..20).map(|i| i * 3).collect();
    put(&db, &root, "a", &a).await?;
    put(&db, &root, "b", &b).await?;
    let names = ["a", "b"];
    let thresholds = [15i64, 0];

    let got = paged!(db, 100, kv_budget(1), |kv| val(&root, kv), |trx, cont| {
        let (trx, root) = (&trx, &root);
        Union::new(
            &cont,
            2,
            |i, c| {
                Ok(KeyValueCursor::builder(&root.subspace(&(names[i],)))
                    .continuation(c.clone())
                    .build(trx)?
                    .filter(move |kv| val(root, kv) >= thresholds[i]))
            },
            |kv| val(root, kv),
        )?
    });
    let a_kept: Vec<i64> = a.iter().copied().filter(|i| *i >= 15).collect();
    assert_eq!(got, sorted_union(&[&a_kept, &b]));
    cleanup(&db, &root).await
}

/// REGRESSION (was a bug): same as above for an intersection.
#[tokio::test]
async fn intersection_of_filtered_children_loops_under_budget() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let root = root("inter-filter");
    let a: Vec<i64> = (0..30).collect();
    let b: Vec<i64> = (0..10).map(|i| i * 3).collect();
    put(&db, &root, "a", &a).await?;
    put(&db, &root, "b", &b).await?;
    let names = ["a", "b"];
    let thresholds = [10i64, 0];

    let got = paged!(db, 100, kv_budget(1), |kv| val(&root, kv), |trx, cont| {
        let (trx, root) = (&trx, &root);
        Intersection::new(
            &cont,
            2,
            |i, c| {
                Ok(KeyValueCursor::builder(&root.subspace(&(names[i],)))
                    .continuation(c.clone())
                    .build(trx)?
                    .filter(move |kv| val(root, kv) >= thresholds[i]))
            },
            |kv| val(root, kv),
        )?
    });
    assert_eq!(got, vec![12, 15, 18, 21, 24, 27]);
    cleanup(&db, &root).await
}

/// REGRESSION (was a bug): no filter at all, only built-in combinators: a union of two
/// intersections of plain key-value cursors. The inner intersection skips
/// items (moving its position), then stops out-of-band; the outer union
/// drops that position. Infinite loop.
#[tokio::test]
async fn union_of_intersections_loops_under_budget() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let root = root("union-inter");
    // Intersection 0: a ∩ b = {10, 20}; intersection 1: c ∩ d = {5, 25}.
    let a: Vec<i64> = (0..30).collect();
    let b = vec![10, 20];
    let c: Vec<i64> = (0..30).collect();
    let d = vec![5, 25];
    put(&db, &root, "a", &a).await?;
    put(&db, &root, "b", &b).await?;
    put(&db, &root, "c", &c).await?;
    put(&db, &root, "d", &d).await?;
    let pairs = [["a", "b"], ["c", "d"]];

    let got = paged!(db, 100, kv_budget(1), |kv| val(&root, kv), |trx, cont| {
        let (trx, root) = (&trx, &root);
        Union::new(
            &cont,
            2,
            |u, c| {
                Intersection::new(
                    c,
                    2,
                    |i, c| {
                        Ok(KeyValueCursor::builder(&root.subspace(&(pairs[u][i],)))
                            .continuation(c.clone())
                            .build(trx)?)
                    },
                    |kv| val(root, kv),
                )
            },
            |kv| val(root, kv),
        )?
    });
    assert_eq!(got, vec![5, 10, 20, 25]);
    cleanup(&db, &root).await
}

// ---------------------------------------------------------------------------
// Regression 2: FlatMap forgets its pending inner position.
// ---------------------------------------------------------------------------

/// Builds parents `(p,)` and children `(p, c)` and pages through a flat map.
struct Tree {
    parents: Subspace,
    children: Subspace,
}

impl Tree {
    async fn page(
        &self,
        db: &Database,
        continuation: &Continuation,
        limit: usize,
    ) -> Result<(Vec<(i64, i64)>, Continuation), FdbBindingError> {
        let trx = db.create_trx()?;
        let trx = &trx;
        let cursor = FlatMap::new(
            continuation,
            |outer| {
                Ok(KeyValueCursor::builder(&self.parents)
                    .continuation(outer.clone())
                    .build(trx)?)
            },
            |kv: &FdbValue| kv.key().to_vec(),
            |parent, inner| {
                let parent = self.parents.unpack::<(i64,)>(parent.key()).unwrap().0;
                Ok(KeyValueCursor::builder(&self.children.subspace(&(parent,)))
                    .continuation(inner.clone())
                    .build(trx)?)
            },
        )?
        .limit_rows(limit);
        let (items, _, continuation) = drain(cursor).await?;
        let pairs = items
            .iter()
            .map(|(kv, _)| self.children.unpack::<(i64, i64)>(kv.key()).unwrap())
            .collect();
        Ok((pairs, continuation))
    }
}

/// Regression (duplicates): the flat map stops inside parent 1, then parent 0 is
/// inserted before it. The next page stops *inside parent 0*: its
/// continuation no longer carries the pending position of parent 1, so the
/// page after re-reads parent 1 from its first child.
///
/// Expected: (1,0) (1,1) | (0,0) (0,1) | (0,2) (1,2) (2,0) ...
/// Before the fix:   (1,0) (1,1) | (0,0) (0,1) | (0,2) (1,0) (1,1) ...
#[tokio::test]
async fn flat_map_duplicates_after_stopping_inside_an_inserted_parent()
-> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let root = root("fm-pending");
    let tree = Tree {
        parents: root.subspace(&("p",)),
        children: root.subspace(&("c",)),
    };
    db.run(|trx, _| {
        let tree = &tree;
        async move {
            for parent in 1..3i64 {
                trx.set(&tree.parents.pack(&(parent,)), b"");
            }
            for parent in 0..3i64 {
                for child in 0..3i64 {
                    trx.set(&tree.children.pack(&(parent, child)), b"");
                }
            }
            Ok::<_, FdbBindingError>(())
        }
    })
    .await?;

    let (first, cont) = tree.page(&db, &Continuation::Start, 2).await?;
    assert_eq!(first, vec![(1, 0), (1, 1)]);
    put_parent(&db, &tree.parents, 0).await?;
    let (second, cont) = tree.page(&db, &cont, 2).await?;
    assert_eq!(second, vec![(0, 0), (0, 1)]);
    let (third, cont) = tree.page(&db, &cont, 100).await?;
    assert!(cont.is_end());
    let mut all = first;
    all.extend(second);
    all.extend(third);
    let mut expected = vec![(1, 0), (1, 1), (0, 0), (0, 1), (0, 2), (1, 2)];
    expected.extend((0..3).map(|c| (2, c)));
    assert_eq!(all, expected);
    cleanup(&db, &root).await
}

async fn put_parent(db: &Database, parents: &Subspace, p: i64) -> Result<(), FdbBindingError> {
    db.run(|trx, _| async move {
        trx.set(&parents.pack(&(p,)), b"");
        Ok::<_, FdbBindingError>(())
    })
    .await
}

/// Regression (duplicates): the identity of the outer item is the whole continuation
/// of the outer cursor. When the outer cursor is a union, that continuation
/// also holds the positions of the *other* children, so a key inserted in
/// another child before the current item changes the identity of the
/// unchanged current item: it is re-expanded from its first child.
///
/// Outer = union of parents in `pa` = {1, 3} and `pb` = {0, 5} (then {0, 2, 5}).
/// Stop inside parent 3 after (3,0); insert parent 2 in `pb`.
/// Expected rest: (2,0) (2,1) (2,2) (3,1) (3,2) (5,..). Before the fix: (3,0) is
/// returned again.
#[tokio::test]
async fn flat_map_over_union_duplicates_when_another_child_changes() -> Result<(), FdbBindingError>
{
    let db = common::database().await?;
    let root = root("fm-union");
    let pa = root.subspace(&("pa",));
    let pb = root.subspace(&("pb",));
    let children = root.subspace(&("c",));
    db.run(|trx, _| {
        let (pa, pb, children) = (&pa, &pb, &children);
        async move {
            for parent in [1i64, 3] {
                trx.set(&pa.pack(&(parent,)), b"");
            }
            for parent in [0i64, 5] {
                trx.set(&pb.pack(&(parent,)), b"");
            }
            for parent in 0..6i64 {
                for child in 0..3i64 {
                    trx.set(&children.pack(&(parent, child)), b"");
                }
            }
            Ok::<_, FdbBindingError>(())
        }
    })
    .await?;
    let outers = [pa.clone(), pb.clone()];
    let parent_of = |kv: &FdbValue| -> i64 {
        unpack::<(String, i64)>(&kv.key()[root.bytes().len()..])
            .unwrap()
            .1
    };

    async fn page(
        db: &Database,
        outers: &[Subspace; 2],
        children: &Subspace,
        parent_of: &(impl Fn(&FdbValue) -> i64 + Sync),
        continuation: &Continuation,
        limit: usize,
    ) -> Result<(Vec<(i64, i64)>, Continuation), FdbBindingError> {
        let trx = db.create_trx()?;
        let trx = &trx;
        let cursor = FlatMap::new(
            continuation,
            |outer| {
                Union::new(
                    outer,
                    2,
                    |i, c| {
                        Ok(KeyValueCursor::builder(&outers[i])
                            .continuation(c.clone())
                            .build(trx)?)
                    },
                    parent_of,
                )
            },
            |kv: &FdbValue| kv.key().to_vec(),
            |parent, inner| {
                let parent = parent_of(&parent);
                Ok(KeyValueCursor::builder(&children.subspace(&(parent,)))
                    .continuation(inner.clone())
                    .build(trx)?)
            },
        )?
        .limit_rows(limit);
        let (items, _, continuation) = drain(cursor).await?;
        let pairs = items
            .iter()
            .map(|(kv, _)| children.unpack::<(i64, i64)>(kv.key()).unwrap())
            .collect();
        Ok((pairs, continuation))
    }

    let (first, cont) = page(&db, &outers, &children, &parent_of, &Continuation::Start, 7).await?;
    assert_eq!(
        first,
        vec![(0, 0), (0, 1), (0, 2), (1, 0), (1, 1), (1, 2), (3, 0)]
    );
    put_parent(&db, &pb, 2).await?;
    let (rest, cont) = page(&db, &outers, &children, &parent_of, &cont, 100).await?;
    assert!(cont.is_end());
    assert_eq!(
        rest,
        vec![
            (2, 0),
            (2, 1),
            (2, 2),
            (3, 1),
            (3, 2),
            (5, 0),
            (5, 1),
            (5, 2)
        ]
    );
    cleanup(&db, &root).await
}

/// Documented limit, as in the Record Layer: a union child seen exhausted is
/// persisted as `End`, so a key inserted later in that child is not returned.
/// Resuming the child from its start instead could return keys behind the
/// union's position, out of order.
///
/// a = {1, 3, 5}, b = {}. Page 1 (limit 1): [1], continuation (At(1), End).
/// Insert 0 and 2 in b. The rest is 3, 5: never 0, which is behind.
#[tokio::test]
async fn union_keeps_an_exhausted_child_exhausted() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let root = root("union-exhausted");
    put(&db, &root, "a", &[1, 3, 5]).await?;
    let names = ["a", "b"];
    async fn page(
        db: &Database,
        root: &Subspace,
        names: &[&str; 2],
        cont: &Continuation,
        limit: usize,
    ) -> Result<(Vec<i64>, Continuation), FdbBindingError> {
        let trx = db.create_trx()?;
        let union = Union::new(
            cont,
            2,
            |i, c| {
                Ok(KeyValueCursor::builder(&root.subspace(&(names[i],)))
                    .continuation(c.clone())
                    .build(&trx)?)
            },
            |kv| val(root, kv),
        )?
        .limit_rows(limit);
        let (items, _, cont) = drain(union).await?;
        Ok((items.iter().map(|(kv, _)| val(root, kv)).collect(), cont))
    }
    let (first, cont) = page(&db, &root, &names, &Continuation::Start, 1).await?;
    assert_eq!(first, vec![1]);
    put(&db, &root, "b", &[0, 2]).await?;
    let (rest, _) = page(&db, &root, &names, &cont, 100).await?;
    assert_eq!(rest, vec![3, 5], "continuation was {cont:?}");
    cleanup(&db, &root).await
}

// ---------------------------------------------------------------------------
// Regression 3: Skip loses the rest of the skip on a stop.
// ---------------------------------------------------------------------------

/// REGRESSION (was a bug): `skip(n)` documents "when resuming, do not skip again". When the
/// inner cursor stops out-of-band in the middle of the skip, the stop
/// continuation is after the last *skipped* item and the remaining skip
/// count is not carried, so the resumed page returns items that should have
/// been skipped.
///
/// 20 keys, skip(10), budget of 3 key-values per transaction.
/// Expected: 10..20. Before the fix: starts at 3 (only the first page's skips stick).
#[tokio::test]
async fn skip_is_lost_when_the_inner_cursor_stops_out_of_band() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let root = root("skip-oob");
    put(&db, &root, "a", &(0..20).collect::<Vec<_>>()).await?;
    let sub = root.subspace(&("a",));

    let mut token = Continuation::Start;
    let mut out = Vec::new();
    for _ in 0..MAX_PAGES {
        let trx = db.create_trx()?;
        trx.set_client_budget(kv_budget(3).unwrap());
        // The count left to skip travels in the continuation.
        let cursor = Skip::new(&token, 10, |c| {
            Ok(KeyValueCursor::builder(&sub)
                .continuation(c.clone())
                .build(&trx)?)
        })?;
        let (items, reason, next) = drain(cursor).await?;
        out.extend(items.iter().map(|(kv, _)| val(&root, kv)));
        if reason.is_source_exhausted() {
            break;
        }
        token = next;
    }
    assert_eq!(out, (10..20).collect::<Vec<_>>());
    cleanup(&db, &root).await
}

/// REGRESSION (was a bug): the same loss with an in-band stop: skip over a cursor that hits its
/// own row limit during the skip.
#[tokio::test]
async fn skip_is_lost_when_the_inner_cursor_hits_its_row_limit() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let root = root("skip-rows");
    put(&db, &root, "a", &(0..20).collect::<Vec<_>>()).await?;
    let sub = root.subspace(&("a",));

    let trx = db.create_trx()?;
    let cursor = Skip::new(&Continuation::Start, 6, |c| {
        Ok(KeyValueCursor::builder(&sub)
            .continuation(c.clone())
            .row_limit(4)
            .build(&trx)?)
    })?;
    let (items, reason, next) = drain(cursor).await?;
    assert!(items.is_empty());
    assert_eq!(reason, NoNextReason::ReturnLimitReached);
    // Resume: items 4 and 5 are still skipped.
    let cursor = Skip::new(&next, 6, |c| {
        Ok(KeyValueCursor::builder(&sub)
            .continuation(c.clone())
            .build(&trx)?)
    })?;
    let (items, _, _) = drain(cursor).await?;
    let got: Vec<i64> = items.iter().map(|(kv, _)| val(&root, kv)).collect();
    assert_eq!(got, (6..20).collect::<Vec<_>>());
    cleanup(&db, &root).await
}

// ---------------------------------------------------------------------------
// Passing: tricky compositions, resumed from every continuation.
// ---------------------------------------------------------------------------

/// Union with duplicates across children, an empty child, and a child with
/// all the keys; resumed from every single continuation; then paged under a
/// tight budget with plain key-value children (no filter), which progresses.
#[tokio::test]
async fn union_with_empty_child_and_duplicates_resumes_everywhere() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let root = root("union-every");
    let a: Vec<i64> = (0..15).map(|i| i * 2).collect();
    let b: Vec<i64> = vec![];
    let c: Vec<i64> = (0..10).map(|i| i * 3).collect();
    put(&db, &root, "a", &a).await?;
    put(&db, &root, "c", &c).await?;
    let names = ["a", "b", "c"];
    let expected = sorted_union(&[&a, &b, &c]);

    let got = every_resume!(db, |kv: &FdbValue| val(&root, kv), |trx, cont| {
        Union::new(
            &cont,
            3,
            |i, c| {
                Ok(KeyValueCursor::builder(&root.subspace(&(names[i],)))
                    .continuation(c.clone())
                    .build(&trx)?)
            },
            |kv| val(&root, kv),
        )?
    });
    assert_eq!(got, expected);

    for budget in [1, 2, 5] {
        let got = paged!(
            db,
            7,
            kv_budget(budget),
            |kv| val(&root, kv),
            |trx, cont| {
                let (trx, root) = (&trx, &root);
                Union::new(
                    &cont,
                    3,
                    |i, c| {
                        Ok(KeyValueCursor::builder(&root.subspace(&(names[i],)))
                            .continuation(c.clone())
                            .build(trx)?)
                    },
                    |kv| val(root, kv),
                )?
            }
        );
        assert_eq!(got, expected, "budget {budget}");
    }
    cleanup(&db, &root).await
}

/// Reverse scans merged with a reversed key, intersected, resumed from every
/// continuation, and paged under a tight budget.
#[tokio::test]
async fn reverse_union_and_intersection_resume_everywhere() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let root = root("reverse");
    let a: Vec<i64> = (0..15).map(|i| i * 2).collect();
    let c: Vec<i64> = (0..10).map(|i| i * 3).collect();
    put(&db, &root, "a", &a).await?;
    put(&db, &root, "c", &c).await?;
    let names = ["a", "c"];
    let mut expected = sorted_union(&[&a, &c]);
    expected.reverse();

    let got = every_resume!(db, |kv: &FdbValue| val(&root, kv), |trx, cont| {
        Union::new(
            &cont,
            2,
            |i, c| {
                Ok(KeyValueCursor::builder(&root.subspace(&(names[i],)))
                    .continuation(c.clone())
                    .reverse(true)
                    .build(&trx)?)
            },
            |kv| Reverse(val(&root, kv)),
        )?
    });
    assert_eq!(got, expected);

    let got = every_resume!(db, |kv: &FdbValue| val(&root, kv), |trx, cont| {
        Intersection::new(
            &cont,
            2,
            |i, c| {
                Ok(KeyValueCursor::builder(&root.subspace(&(names[i],)))
                    .continuation(c.clone())
                    .reverse(true)
                    .build(&trx)?)
            },
            |kv| Reverse(val(&root, kv)),
        )?
    });
    assert_eq!(got, vec![24, 18, 12, 6, 0]);

    for budget in [1, 3] {
        let got = paged!(
            db,
            100,
            kv_budget(budget),
            |kv| val(&root, kv),
            |trx, cont| {
                let (trx, root) = (&trx, &root);
                Intersection::new(
                    &cont,
                    2,
                    |i, c| {
                        Ok(KeyValueCursor::builder(&root.subspace(&(names[i],)))
                            .continuation(c.clone())
                            .reverse(true)
                            .build(trx)?)
                    },
                    |kv| Reverse(val(root, kv)),
                )?
            }
        );
        assert_eq!(got, vec![24, 18, 12, 6, 0], "budget {budget}");
    }
    cleanup(&db, &root).await
}

/// A flat map whose inner cursor is a union (two child ranges per parent,
/// one of them sometimes empty), resumed from every continuation, and paged
/// under a tight budget. Also a concat with an empty first range.
#[tokio::test]
async fn flat_map_of_unions_and_concat_resume_everywhere() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let root = root("fm-inner-union");
    let parents = root.subspace(&("p",));
    let left = root.subspace(&("l",));
    let right = root.subspace(&("r",));
    db.run(|trx, _| {
        let (parents, left, right) = (&parents, &left, &right);
        async move {
            for p in 0..4i64 {
                trx.set(&parents.pack(&(p,)), b"");
                for c in 0..p {
                    trx.set(&left.pack(&(p, c * 2)), b"");
                }
                for c in 0..3 {
                    if p != 2 {
                        trx.set(&right.pack(&(p, c * 3)), b"");
                    }
                }
            }
            Ok::<_, FdbBindingError>(())
        }
    })
    .await?;
    let sides = [left.clone(), right.clone()];
    let pair = |kv: &FdbValue| -> (i64, i64) {
        unpack::<(String, i64, i64)>(&kv.key()[root.bytes().len()..])
            .map(|(_, p, c)| (p, c))
            .unwrap()
    };
    let mut expected = Vec::new();
    for p in 0..4i64 {
        let mut s: Vec<i64> = (0..p).map(|c| c * 2).collect();
        if p != 2 {
            s.extend((0..3).map(|c| c * 3));
        }
        s.sort();
        s.dedup();
        expected.extend(s.into_iter().map(|c| (p, c)));
    }

    macro_rules! build {
        ($trx:expr, $cont:expr) => {
            FlatMap::new(
                &$cont,
                |outer| {
                    Ok(KeyValueCursor::builder(&parents)
                        .continuation(outer.clone())
                        .build($trx)?)
                },
                |kv: &FdbValue| kv.key().to_vec(),
                |parent, inner| {
                    let p = parents.unpack::<(i64,)>(parent.key()).unwrap().0;
                    Union::new(
                        inner,
                        2,
                        |i, c| {
                            Ok(KeyValueCursor::builder(&sides[i].subspace(&(p,)))
                                .continuation(c.clone())
                                .build($trx)?)
                        },
                        move |kv: &FdbValue| pair(kv).1,
                    )
                },
            )?
        };
    }

    let got = every_resume!(db, pair, |trx, cont| build!(&trx, cont));
    assert_eq!(got, expected);
    for budget in [1, 2] {
        let got = paged!(db, 3, kv_budget(budget), pair, |trx, cont| build!(
            &trx, cont
        ));
        assert_eq!(got, expected, "budget {budget}");
    }

    let got = every_resume!(db, pair, |trx, cont| {
        Concat::new(
            &cont,
            |c| {
                Ok(KeyValueCursor::builder(&root.subspace(&("empty",)))
                    .continuation(c.clone())
                    .build(&trx)?)
            },
            |c| {
                Ok(KeyValueCursor::builder(&right)
                    .continuation(c.clone())
                    .build(&trx)?)
            },
        )?
    });
    assert_eq!(got.len(), 9);
    cleanup(&db, &root).await
}
