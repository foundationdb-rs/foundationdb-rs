// Copyright 2026 foundationdb-rs developers, https://github.com/foundationdb-rs/foundationdb-rs/graphs/contributors
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! Cursors, combinators and multi-transaction scans, against a live cluster.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use foundationdb::cursor::*;
use foundationdb::future::FdbValue;
use foundationdb::tuple::{Subspace, pack};
use foundationdb::*;

mod common;

/// A fresh subspace holding the keys `(i,)` for `i` in `0..count`.
async fn fill(db: &Database, name: &str, count: i64) -> Result<Subspace, FdbBindingError> {
    let subspace = Subspace::all().subspace(&("test-cursor", name, common::random_str(8)));
    db.run(|trx, _| {
        let subspace = &subspace;
        async move {
            for i in 0..count {
                trx.set(&subspace.pack(&(i,)), &pack(&format!("value-{i}")));
            }
            Ok::<_, FdbBindingError>(())
        }
    })
    .await?;
    Ok(subspace)
}

async fn cleanup(db: &Database, subspace: &Subspace) -> Result<(), FdbBindingError> {
    db.run(|trx, _| async move {
        let (begin, end) = subspace.range();
        trx.clear_range(&begin, &end);
        Ok::<_, FdbBindingError>(())
    })
    .await
}

fn index(subspace: &Subspace, kv: &FdbValue) -> i64 {
    subspace.unpack::<(i64,)>(kv.key()).unwrap().0
}

/// Drains a cursor, returning its items and how it stopped.
async fn drain<C: Cursor>(
    mut cursor: C,
) -> Result<(Vec<C::Item>, NoNextReason, Continuation), FdbBindingError> {
    let mut items = Vec::new();
    loop {
        match cursor.next().await? {
            CursorResult::Next { value, .. } => items.push(value),
            CursorResult::Stop {
                reason,
                continuation,
            } => return Ok((items, reason, continuation)),
        }
    }
}

/// Reads with one transaction per page of `$limit` items, resuming from the
/// serialized continuation, until exhausted. Evaluates to the keys read and the
/// number of pages.
macro_rules! paged {
    ($db:expr, $limit:expr, |$trx:ident, $cont:ident| $build:expr) => {{
        let mut token = Continuation::Start.to_bytes();
        let mut keys: Vec<Vec<u8>> = Vec::new();
        let mut pages = 0;
        loop {
            pages += 1;
            assert!(pages < 1000, "no progress");
            let $trx = $db.create_trx()?;
            let $cont = Continuation::from_bytes(&token)?;
            let cursor = ($build).limit_rows(nz($limit));
            let (items, reason, continuation) = drain(cursor).await?;
            keys.extend(items.iter().map(|kv| kv.key().to_vec()));
            if reason == NoNextReason::SourceExhausted {
                assert!(continuation.is_end());
                break;
            }
            assert_eq!(reason, NoNextReason::ReturnLimitReached);
            token = continuation.to_bytes();
        }
        (keys, pages)
    }};
}

#[tokio::test]
async fn scans_forward_and_reverse() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let subspace = fill(&db, "directions", 25).await?;
    let trx = db.create_trx()?;

    let (items, reason, continuation) =
        drain(KeyValueCursor::builder(&subspace).build(&trx)?).await?;
    assert_eq!(reason, NoNextReason::SourceExhausted);
    assert_eq!(continuation, Continuation::End);
    let forward: Vec<i64> = items.iter().map(|kv| index(&subspace, kv)).collect();
    assert_eq!(forward, (0..25).collect::<Vec<_>>());

    let (items, _, _) = drain(
        KeyValueCursor::builder(&subspace)
            .reverse(true)
            .build(&trx)?,
    )
    .await?;
    let reverse: Vec<i64> = items.iter().map(|kv| index(&subspace, kv)).collect();
    assert_eq!(reverse, (0..25).rev().collect::<Vec<_>>());

    // A stopped cursor keeps returning the same stop.
    let mut cursor = KeyValueCursor::builder(&subspace)
        .row_limit(NonZeroUsize::MIN)
        .build(&trx)?;
    assert!(matches!(cursor.next().await?, CursorResult::Next { .. }));
    let stop = cursor.next().await?;
    assert_eq!(stop.reason(), Some(NoNextReason::ReturnLimitReached));
    assert_eq!(cursor.next().await?, stop);

    cleanup(&db, &subspace).await
}

#[tokio::test]
async fn resumes_from_serialized_continuations() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let subspace = fill(&db, "resume", 23).await?;
    let expected: Vec<Vec<u8>> = (0..23).map(|i| subspace.pack(&(i,))).collect();

    for limit in [1, 5, 23, 50] {
        let (keys, pages) = paged!(db, limit, |trx, cont| KeyValueCursor::builder(&subspace)
            .continuation(cont)
            .build(&trx)?);
        assert_eq!(keys, expected, "forward, pages of {limit}");
        assert_eq!(pages, 23 / limit + 1, "forward, pages of {limit}");

        let (keys, _) = paged!(db, limit, |trx, cont| KeyValueCursor::builder(&subspace)
            .continuation(cont)
            .reverse(true)
            .build(&trx)?);
        let mut reversed = expected.clone();
        reversed.reverse();
        assert_eq!(keys, reversed, "reverse, pages of {limit}");
    }

    cleanup(&db, &subspace).await
}

#[tokio::test]
async fn continuation_hides_the_prefix_and_checks_the_range() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let subspace = fill(&db, "prefix", 3).await?;
    let trx = db.create_trx()?;

    let mut cursor = KeyValueCursor::builder(&subspace).build(&trx)?;
    let CursorResult::Next {
        value,
        continuation,
    } = cursor.next().await?
    else {
        panic!("expected an item");
    };
    let position = continuation.position().unwrap();
    assert!(!position.starts_with(subspace.bytes()));
    assert_eq!([subspace.bytes(), position].concat(), value.key());

    // A position outside of the range is refused. Detection is partial: the
    // continuation only holds the suffix, so a suffix of another cursor that
    // happens to fall inside this range resumes there.
    let foreign = Continuation::At(vec![0xff, 0x01]);
    assert!(
        KeyValueCursor::builder(&subspace)
            .continuation(foreign)
            .build(&trx)
            .is_err()
    );

    // The continuation of a combinator is refused.
    let nested = Continuation::Nested(vec![Continuation::Start]);
    assert!(
        KeyValueCursor::builder(&subspace)
            .continuation(nested)
            .build(&trx)
            .is_err()
    );

    // A cursor built from End is exhausted at once.
    let cursor = KeyValueCursor::builder(&subspace)
        .continuation(Continuation::End)
        .build(&trx)?;
    let (items, reason, _) = drain(cursor).await?;
    assert!(items.is_empty());
    assert_eq!(reason, NoNextReason::SourceExhausted);

    cleanup(&db, &subspace).await
}

/// Two cursors on one transaction draw from one key-value limit, and each gets
/// its free initial pass (`KeyValueCursorTest.sharedLimiter` in the Record
/// Layer).
#[tokio::test]
async fn cursors_share_the_budget_and_get_a_free_pass() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let subspace = fill(&db, "shared", 10).await?;
    let trx = db.create_trx()?;
    trx.set_client_budget(ClientBudget {
        max_keys_values_fetched: Some(4),
        ..ClientBudget::default()
    });

    let (first, reason, continuation) =
        drain(KeyValueCursor::builder(&subspace).build(&trx)?).await?;
    assert_eq!(first.len(), 4);
    assert_eq!(reason, NoNextReason::ScanLimitReached);
    assert_eq!(
        continuation,
        Continuation::At(pack(&(3,))),
        "resumes after the last item returned"
    );

    let (second, reason, _) = drain(
        KeyValueCursor::builder(&subspace)
            .reverse(true)
            .build(&trx)?,
    )
    .await?;
    assert_eq!(second.len(), 1, "the free initial pass");
    assert_eq!(reason, NoNextReason::ScanLimitReached);

    // Failing instead of stopping.
    let failing = KeyValueCursor::builder(&subspace)
        .fail_on_limit(true)
        .build(&trx)?;
    match drain(failing).await {
        Err(FdbBindingError::ClientBudgetExceeded(exceeded)) => {
            assert_eq!(exceeded.kind, BudgetKind::KeysValuesFetched)
        }
        other => panic!("expected a budget error, got {other:?}"),
    }

    cleanup(&db, &subspace).await
}

#[tokio::test]
async fn byte_and_time_limits_stop_out_of_band() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let subspace = fill(&db, "bytes", 50).await?;

    let trx = db.create_trx()?;
    trx.set_client_budget(ClientBudget {
        max_bytes_read: Some(200),
        ..ClientBudget::default()
    });
    let (items, reason, _) = drain(KeyValueCursor::builder(&subspace).build(&trx)?).await?;
    assert_eq!(reason, NoNextReason::ByteLimitReached);
    assert!(!items.is_empty() && items.len() < 50, "{}", items.len());

    #[derive(Debug, Clone, Default)]
    struct FakeClock(Arc<AtomicU64>);
    impl Clock for FakeClock {
        fn monotonic(&self) -> Duration {
            Duration::from_millis(self.0.load(Ordering::Relaxed))
        }
        fn wall(&self) -> Duration {
            self.monotonic()
        }
    }
    let clock = FakeClock::default();
    let trx = db.create_trx()?;
    trx.set_client_budget(
        ClientBudget {
            time_limit: Some(Duration::from_millis(10)),
            ..ClientBudget::default()
        }
        .with_clock(clock.clone()),
    );
    let mut cursor = KeyValueCursor::builder(&subspace).build(&trx)?;
    assert!(matches!(cursor.next().await?, CursorResult::Next { .. }));
    assert!(matches!(cursor.next().await?, CursorResult::Next { .. }));
    clock.0.store(11, Ordering::Relaxed);
    let stop = cursor.next().await?;
    assert_eq!(stop.reason(), Some(NoNextReason::TimeLimitReached));
    assert_eq!(stop.continuation(), &Continuation::At(pack(&(1,))));

    cleanup(&db, &subspace).await
}

#[tokio::test]
async fn simple_combinators_forward_continuations() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let subspace = fill(&db, "simple", 20).await?;
    let trx = db.create_trx()?;

    let cursor = KeyValueCursor::builder(&subspace)
        .build(&trx)?
        .map(|kv| index(&subspace, &kv))
        .filter(|i| i % 3 == 0)
        .map_while(|i| (i < 15).then_some(i * 10));
    let (items, reason, continuation) = drain(cursor).await?;
    assert_eq!(items, vec![0, 30, 60, 90, 120]);
    assert_eq!(reason, NoNextReason::SourceExhausted);
    assert!(continuation.is_end());

    // An out-of-band stop before any item passed the filter still moves the
    // continuation forward.
    let trx = db.create_trx()?;
    trx.set_client_budget(ClientBudget {
        max_keys_values_fetched: Some(5),
        ..ClientBudget::default()
    });
    let cursor = KeyValueCursor::builder(&subspace)
        .build(&trx)?
        .filter(|kv| index(&subspace, kv) >= 10);
    let (items, reason, continuation) = drain(cursor).await?;
    assert!(items.is_empty());
    assert_eq!(reason, NoNextReason::ScanLimitReached);
    assert_eq!(continuation, Continuation::At(pack(&(4,))));

    // The stream adapter drops the continuation.
    use futures::TryStreamExt;
    let trx = db.create_trx()?;
    let all: Vec<FdbValue> = KeyValueCursor::builder(&subspace)
        .build(&trx)?
        .into_stream()
        .try_collect()
        .await?;
    assert_eq!(all.len(), 20);

    cleanup(&db, &subspace).await
}

#[tokio::test]
async fn scan_state_spans_transactions() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let subspace = fill(&db, "scan-state", 30).await?;
    let budget = ClientBudget {
        max_keys_values_fetched: Some(7),
        ..ClientBudget::default()
    };

    let mut scan = ScanState::new(&subspace).reverse(true);
    let mut seen = Vec::new();
    let mut pages = 0;
    while !scan.is_exhausted() {
        let (page, rows) = db
            .run(|trx, _| {
                let (scan, budget, subspace) = (&scan, &budget, &subspace);
                async move {
                    trx.set_client_budget(budget.clone());
                    let mut cursor = scan.cursor(&trx)?;
                    let mut rows = Vec::new();
                    while let Some(kv) = cursor.try_next().await? {
                        rows.push(index(subspace, &kv));
                        trx.clear(kv.key());
                    }
                    Ok::<_, FdbBindingError>((cursor.into_page(), rows))
                }
            })
            .await?;
        pages += 1;
        if !page.is_exhausted() {
            assert_eq!(page.reason(), Some(NoNextReason::ScanLimitReached));
        }
        let stale = page.clone();
        scan.advance(page)?;
        if !scan.is_exhausted() {
            assert_eq!(scan.advance(stale), Err(ScanError::StalePage));
        }
        seen.extend(rows);
    }
    assert_eq!(seen, (0..30).rev().collect::<Vec<_>>());
    assert_eq!(
        pages, 5,
        "7 + 7 + 7 + 7 + 2, the last page proving exhaustion"
    );

    // Everything was cleared, page by page.
    let trx = db.create_trx()?;
    let (items, _, _) = drain(KeyValueCursor::builder(&subspace).build(&trx)?).await?;
    assert!(items.is_empty());

    // A page of another scan is refused, and a token resumes a scan.
    let mut other = ScanState::new(&subspace);
    let page = ScanState::new(&subspace).cursor(&trx)?.into_page();
    assert_eq!(other.advance(page), Err(ScanError::ForeignPage));
    let resumed = ScanState::new(&subspace)
        .with_continuation(Continuation::from_bytes(&scan.continuation().to_bytes())?);
    assert!(resumed.is_exhausted());

    Ok(())
}

/// Two leaves on one transaction share the key-value budget without wasting
/// it: rows a leaf already fetched are handed out even once the other leaf
/// spent the rest.
#[tokio::test]
async fn leaves_sharing_a_budget_do_not_waste_it() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let a = fill(&db, "share-a", 40).await?;
    let b = fill(&db, "share-b", 40).await?;
    let trx = db.create_trx()?;
    trx.set_client_budget(ClientBudget {
        max_keys_values_fetched: Some(20),
        ..ClientBudget::default()
    });
    let mut left = KeyValueCursor::builder(&a).build(&trx)?;
    let mut right = KeyValueCursor::builder(&b).build(&trx)?;
    let (mut delivered, mut left_on, mut right_on) = (0, true, true);
    while left_on || right_on {
        for (cursor, on) in [(&mut left, &mut left_on), (&mut right, &mut right_on)] {
            if *on {
                match cursor.next().await? {
                    CursorResult::Next { .. } => delivered += 1,
                    CursorResult::Stop { reason, .. } => {
                        assert_eq!(reason, NoNextReason::ScanLimitReached);
                        *on = false;
                    }
                }
            }
        }
    }
    let fetched = trx.attempt_usage().keys_values_fetched;
    assert!(
        delivered + 1 >= fetched,
        "{delivered} rows delivered for {fetched} key-values fetched"
    );
    assert!(
        delivered >= 20,
        "{delivered} rows delivered for a budget of 20"
    );

    cleanup(&db, &a).await?;
    cleanup(&db, &b).await
}

/// A continuation of `builder_range` holds the whole key, so a scan whose end
/// moves between pages still resumes at the right row.
#[tokio::test]
async fn a_range_whose_end_moves_resumes_exactly() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let root = Subspace::all().subspace(&("test-cursor", "moving-end", common::random_str(8)));
    let prefix = root.bytes().to_vec();
    let keys: Vec<&[u8]> = vec![b"k1", b"k12", b"k15", b"k17", b"k3", b"k5", b"k7"];
    db.run(|trx, _| {
        let (prefix, keys) = (&prefix, &keys);
        async move {
            for key in keys {
                trx.set(&[&prefix[..], key].concat(), b"");
            }
            Ok::<_, FdbBindingError>(())
        }
    })
    .await?;
    let bound = |suffix: &[u8]| [&prefix[..], suffix].concat();

    let trx = db.create_trx()?;
    let first = KeyValueCursor::builder_range(bound(b"k1"), bound(b"k19"))
        .row_limit(nz(2))
        .build(&trx)?
        .map(|kv: FdbValue| kv.key()[prefix.len()..].to_vec())
        .collect()
        .await?;
    assert_eq!(first.items, vec![b"k1".to_vec(), b"k12".to_vec()]);
    // The end moves: the shared prefix of the bounds is now shorter.
    let rest = KeyValueCursor::builder_range(bound(b"k1"), bound(b"k9"))
        .continuation(first.continuation)
        .build(&trx)?
        .map(|kv: FdbValue| kv.key()[prefix.len()..].to_vec())
        .collect()
        .await?;
    assert_eq!(
        rest.items,
        [b"k15".as_slice(), b"k17", b"k3", b"k5", b"k7"].map(<[u8]>::to_vec)
    );

    // A stripped prefix the bounds do not start with is refused.
    assert!(
        KeyValueCursor::builder_range(bound(b"k1"), bound(b"k9"))
            .strip_prefix(bound(b"k1"))
            .build(&trx)
            .is_err()
    );
    cleanup(&db, &root).await
}

/// `budget_stop`: the rule of the leaves, for leaves of your own.
#[tokio::test]
async fn budget_stop_keeps_the_free_pass() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let subspace = fill(&db, "budget-stop", 5).await?;
    let trx = db.create_trx()?;
    trx.set_client_budget(ClientBudget {
        max_keys_values_fetched: Some(2),
        ..ClientBudget::default()
    });
    assert_eq!(budget_stop(&trx, 0), None, "nothing read yet");
    let opt = RangeOption {
        limit: Some(2),
        ..RangeOption::from(subspace.range())
    };
    trx.get_range(&opt, 1, false).await?;
    assert_eq!(budget_stop(&trx, 0), None, "the free initial pass");
    assert_eq!(
        budget_stop(&trx, 1),
        Some(NoNextReason::ScanLimitReached),
        "the limit is reached: the next read would exceed it"
    );
    let allowance = trx.client_read_allowance();
    assert_eq!(allowance.keys_values_fetched, Some((2, 2)));
    assert_eq!(allowance.bytes_read, None);
    cleanup(&db, &subspace).await
}

/// `ScanState` drives any cursor: a filtered scan across transactions, its
/// pages collected with `collect`, stale and foreign pages refused.
#[tokio::test]
async fn scan_state_tracks_any_cursor() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let subspace = fill(&db, "tracked", 30).await?;
    let budget = ClientBudget {
        max_keys_values_fetched: Some(4),
        ..ClientBudget::default()
    };

    let mut scan = ScanState::from_start();
    assert!(scan.cursor(&db.create_trx()?).is_err(), "no range to scan");
    let mut seen = Vec::new();
    let mut pages = 0;
    while !scan.is_exhausted() {
        pages += 1;
        assert!(pages < 100, "no progress");
        let (page, items) = db
            .run(|trx, _| {
                let (scan, subspace, budget) = (&scan, &subspace, &budget);
                async move {
                    trx.set_client_budget(budget.clone());
                    let multiples = KeyValueCursor::builder(subspace)
                        .continuation(scan.continuation().clone())
                        .build(&trx)?
                        .map(|kv: FdbValue| index(subspace, &kv))
                        .filter(|i| i % 3 == 0);
                    let mut cursor = scan.track(multiples);
                    let mut items = Vec::new();
                    while let Some(i) = cursor.try_next().await? {
                        items.push(i);
                    }
                    Ok::<_, FdbBindingError>((cursor.into_page(), items))
                }
            })
            .await?;
        assert_eq!(page.items(), items.len());
        seen.extend(items);
        let replay = page.clone();
        scan.advance(page)?;
        if !scan.is_exhausted() {
            assert_eq!(scan.advance(replay), Err(ScanError::StalePage));
        }
    }
    assert_eq!(seen, (0..30).filter(|i| i % 3 == 0).collect::<Vec<_>>());
    assert!(pages > 2, "the budget split the scan");

    // A page of another scan is foreign.
    let other = ScanState::from_start();
    let trx = db.create_trx()?;
    let cursor = other.track(KeyValueCursor::builder(&subspace).build(&trx)?);
    let mut fresh = ScanState::from_start();
    assert_eq!(
        fresh.advance(cursor.into_page()),
        Err(ScanError::ForeignPage)
    );

    // `collect`: items, reason and where to resume.
    let collected = KeyValueCursor::builder(&subspace)
        .row_limit(nz(5))
        .build(&trx)?
        .map(|kv: FdbValue| index(&subspace, &kv))
        .collect()
        .await?;
    assert_eq!(collected.items, vec![0, 1, 2, 3, 4]);
    assert_eq!(collected.reason, NoNextReason::ReturnLimitReached);
    assert_eq!(collected.continuation, Continuation::At(pack(&(4,))));

    cleanup(&db, &subspace).await
}

/// Tokens through a codec of the application: the binding check of the
/// relational layer, which refuses the token of another query.
#[tokio::test]
async fn tokens_through_a_custom_codec() -> Result<(), FdbBindingError> {
    struct QueryBound(u64);
    impl ContinuationCodec for QueryBound {
        type Error = ContinuationError;
        fn encode(&self, continuation: &Continuation) -> Vec<u8> {
            [
                self.0.to_be_bytes().to_vec(),
                DefaultCodec.encode(continuation),
            ]
            .concat()
        }
        fn decode(&self, token: &[u8]) -> Result<Continuation, ContinuationError> {
            match token.split_at_checked(8) {
                Some((id, rest)) if id == self.0.to_be_bytes() => DefaultCodec.decode(rest),
                _ => Err(ContinuationError::new("token of another query")),
            }
        }
    }

    let db = common::database().await?;
    let parents = fill(&db, "codec-a", 6).await?;
    let codec = QueryBound(7);

    let mut token = codec.encode(&Continuation::Start);
    let mut count = 0;
    loop {
        let trx = db.create_trx()?;
        let cursor = KeyValueCursor::builder(&parents)
            .continuation(codec.decode(&token)?)
            .build(&trx)?
            .limit_rows(nz(2));
        let (items, reason, continuation) = drain(cursor).await?;
        count += items.len();
        if reason.is_source_exhausted() {
            break;
        }
        token = codec.encode(&continuation);
        assert!(matches!(continuation, Continuation::At(_)));
        assert!(QueryBound(8).decode(&token).is_err());
    }
    assert_eq!(count, 6);

    let scan = ScanState::new(&parents)
        .with_continuation(codec.decode(&codec.encode(&Continuation::End))?);
    assert!(scan.is_exhausted());

    cleanup(&db, &parents).await
}

/// A skip scan: the distinct first elements of `(group, id)` keys, one small
/// read per group, resumed one group per transaction.
#[tokio::test]
async fn chained_cursor_skip_scan() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let subspace = Subspace::all().subspace(&("test-cursor", "chained", common::random_str(8)));
    db.run(|trx, _| {
        let subspace = &subspace;
        async move {
            for (group, size) in [("a", 50), ("b", 1), ("d", 20), ("q", 3)] {
                for id in 0..size {
                    trx.set(&subspace.pack(&(group, id)), b"");
                }
            }
            Ok::<_, FdbBindingError>(())
        }
    })
    .await?;

    async fn next_group(
        trx: &Transaction,
        subspace: &Subspace,
        previous: Option<String>,
    ) -> Result<Option<String>, FdbBindingError> {
        let (begin, end) = subspace.range();
        let begin = match previous {
            // Right after every key of the previous group.
            Some(group) => subspace.subspace(&(group,)).range().1,
            None => begin,
        };
        let opt = RangeOption {
            limit: Some(1),
            ..RangeOption::from((begin, end))
        };
        let values = trx.get_range(&opt, 1, true).await?;
        Ok(match values.first() {
            Some(kv) => Some(
                subspace
                    .unpack::<(String, i64)>(kv.key())
                    .map_err(FdbBindingError::PackError)?
                    .0,
            ),
            None => None,
        })
    }

    let mut token = Continuation::Start.to_bytes();
    let mut groups = Vec::new();
    let mut transactions = 0;
    loop {
        transactions += 1;
        let trx = db.create_trx()?;
        let (trx, subspace) = (&trx, &subspace);
        let cursor = Chained::new(
            trx,
            &Continuation::from_bytes(&token)?,
            |bytes| Ok(String::from_utf8(bytes.to_vec()).unwrap()),
            |group: &String| group.as_bytes().to_vec(),
            move |previous| next_group(trx, subspace, previous),
        )?
        .limit_rows(NonZeroUsize::MIN);
        let (items, reason, continuation) = drain(cursor).await?;
        groups.extend(items);
        if reason.is_source_exhausted() {
            break;
        }
        token = continuation.to_bytes();
    }
    assert_eq!(groups, vec!["a", "b", "d", "q"]);
    assert_eq!(transactions, 5);

    // The budget stops a chain after its free first step.
    let trx = db.create_trx()?;
    trx.set_client_budget(ClientBudget {
        max_keys_values_fetched: Some(1),
        ..ClientBudget::default()
    });
    let (trx, subspace_ref) = (&trx, &subspace);
    let cursor = Chained::new(
        trx,
        &Continuation::Start,
        |bytes| Ok(String::from_utf8(bytes.to_vec()).unwrap()),
        |group: &String| group.as_bytes().to_vec(),
        move |previous| next_group(trx, subspace_ref, previous),
    )?;
    // Like a key-value cursor, it stops once the limit is reached.
    let (items, reason, continuation) = drain(cursor).await?;
    assert_eq!(items, vec!["a"]);
    assert_eq!(reason, NoNextReason::ScanLimitReached);
    assert_eq!(continuation, Continuation::At(b"a".to_vec()));

    cleanup(&db, &subspace).await
}

/// Cursors of different shapes become one type through `boxed`, and still
/// resume from their own continuations.
#[tokio::test]
async fn boxed_cursors_of_different_shapes() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let subspace = fill(&db, "boxed", 6).await?;
    let trx = db.create_trx()?;
    let even = |kv: &FdbValue| {
        subspace
            .unpack::<(i64,)>(kv.key())
            .is_ok_and(|(i,)| i % 2 == 0)
    };
    let cursors: Vec<BoxCursor<'_, FdbValue>> = vec![
        KeyValueCursor::builder(&subspace).build(&trx)?.boxed(),
        KeyValueCursor::builder(&subspace)
            .build(&trx)?
            .filter(even)
            .limit_rows(nz(2))
            .boxed(),
    ];
    let mut counts = Vec::new();
    for cursor in cursors {
        let (items, _, _) = drain(cursor).await?;
        counts.push(items.len());
    }
    assert_eq!(counts, vec![6, 2]);

    let (_, reason, at) = drain(
        KeyValueCursor::builder(&subspace)
            .row_limit(nz(4))
            .build(&trx)?
            .boxed(),
    )
    .await?;
    assert_eq!(reason, NoNextReason::ReturnLimitReached);
    let (rest, reason, _) = drain(
        KeyValueCursor::builder(&subspace)
            .continuation(at)
            .build(&trx)?
            .boxed(),
    )
    .await?;
    assert_eq!((rest.len(), reason), (2, NoNextReason::SourceExhausted));
    cleanup(&db, &subspace).await
}

/// A bad token reaches the caller as its own error variant, not a boxed one.
#[tokio::test]
async fn bad_tokens_are_a_typed_error() -> Result<(), FdbBindingError> {
    let decode = || -> Result<Continuation, FdbBindingError> {
        Ok(Continuation::from_bytes(b"not a token")?)
    };
    assert!(matches!(
        decode(),
        Err(FdbBindingError::ContinuationError(_))
    ));

    let db = common::database().await?;
    let subspace = fill(&db, "bad-token", 1).await?;
    let trx = db.create_trx()?;
    let outside = Continuation::At(b"\xff\xff outside".to_vec());
    let built = KeyValueCursor::builder(&subspace)
        .continuation(outside)
        .build(&trx)
        .map(|_| ())
        .map_err(FdbBindingError::from);
    assert!(matches!(built, Err(FdbBindingError::ContinuationError(_))));

    let mut scan = ScanState::new(&subspace);
    let page = ScanState::new(&subspace).cursor(&trx)?.into_page();
    assert!(matches!(
        scan.advance(page).map_err(FdbBindingError::from),
        Err(FdbBindingError::ScanError(ScanError::ForeignPage))
    ));
    cleanup(&db, &subspace).await
}

/// Rows already read are handed out whatever the read limits say, but the
/// write limit still stops the cursor at once: each row handed out may make
/// the caller write more.
#[tokio::test]
async fn write_budget_stops_buffered_rows() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let subspace = fill(&db, "write-budget", 200).await?;
    for mode in [
        foundationdb::options::StreamingMode::Iterator,
        foundationdb::options::StreamingMode::WantAll,
    ] {
        let trx = db.create_trx()?;
        trx.set_client_budget(ClientBudget {
            max_bytes_written: Some(100),
            ..ClientBudget::default()
        });
        let mut cursor = KeyValueCursor::builder(&subspace).mode(mode).build(&trx)?;
        let mut after_exceeded = 0;
        while let Some(kv) = cursor.try_next().await? {
            if trx.check_client_budget().is_err() {
                after_exceeded += 1;
            }
            trx.clear(kv.key());
        }
        assert_eq!(cursor.stop_reason(), Some(NoNextReason::ByteLimitReached));
        assert!(
            after_exceeded <= 1,
            "{mode:?}: {after_exceeded} rows handed out past the write limit"
        );
        trx.cancel();
    }
    cleanup(&db, &subspace).await
}

/// A cursor that knows its range is exhausted says so, even when another
/// read of the transaction spent the budget.
#[tokio::test]
async fn exhausted_range_wins_over_a_spent_budget() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let subspace = fill(&db, "exhausted-budget", 5).await?;
    let other = fill(&db, "exhausted-budget-other", 20).await?;
    let trx = db.create_trx()?;
    trx.set_client_budget(ClientBudget {
        max_keys_values_fetched: Some(10),
        ..ClientBudget::default()
    });
    let mut cursor = KeyValueCursor::builder(&subspace).build(&trx)?;
    for _ in 0..5 {
        assert!(cursor.try_next().await?.is_some());
    }
    let (begin, end) = other.range();
    let _ = trx
        .get_range(&RangeOption::from((begin, end)), 1, true)
        .await?;
    let stop = cursor.next().await?;
    assert_eq!(stop.reason(), Some(NoNextReason::SourceExhausted));
    cleanup(&db, &subspace).await?;
    cleanup(&db, &other).await
}

/// `[p, strinc(p))` strips `p`: every key of the range starts with it.
#[tokio::test]
async fn strip_prefix_accepts_the_strinc_range() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let subspace = fill(&db, "strinc", 3).await?;
    let prefix = subspace.bytes().to_vec();
    let mut end = prefix.clone();
    *end.last_mut().expect("not empty") += 1;
    let trx = db.create_trx()?;
    let collected = KeyValueCursor::builder_range(prefix.clone(), end.clone())
        .strip_prefix(prefix.clone())
        .row_limit(nz(2))
        .build(&trx)?
        .collect()
        .await?;
    assert_eq!(collected.items.len(), 2);
    let rest = KeyValueCursor::builder_range(prefix.clone(), end)
        .strip_prefix(prefix.clone())
        .continuation(collected.continuation.clone())
        .build(&trx)?
        .collect()
        .await?;
    assert_eq!(rest.items.len(), 1);
    let Continuation::At(position) = &collected.continuation else {
        panic!("{:?}", collected.continuation);
    };
    assert!(!position.starts_with(&prefix));
    cleanup(&db, &subspace).await
}

/// `collect` on `&mut cursor` leaves the cursor for its page, and a range
/// scan with a stripped prefix keeps the prefix out of its tokens.
#[tokio::test]
async fn collect_by_ref_then_page_of_a_stripped_range() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let subspace = fill(&db, "collect-page", 7).await?;
    let (begin, end) = (subspace.pack(&(2,)), subspace.pack(&(6,)));
    let new_scan =
        || ScanState::range(begin.clone(), end.clone()).strip_prefix(subspace.bytes().to_vec());
    let mut scan = new_scan();
    let mut ids = Vec::new();
    while !scan.is_exhausted() {
        let trx = db.create_trx()?;
        let options = CursorOptions::default().row_limit(nz(3));
        let mut cursor = scan.cursor_with(&trx, options)?;
        let collected = (&mut cursor).collect().await?;
        for kv in &collected.items {
            ids.push(
                subspace
                    .unpack::<(i64,)>(kv.key())
                    .expect("a key of the subspace")
                    .0,
            );
        }
        if let Continuation::At(position) = &collected.continuation {
            assert!(!position.starts_with(subspace.bytes()));
        }
        scan.advance(cursor.into_page())?;
        // Resume from the token alone, as a new process would.
        let token = scan.continuation().to_bytes();
        scan = new_scan().with_continuation(Continuation::from_bytes(&token)?);
    }
    assert_eq!(ids, vec![2, 3, 4, 5]);
    cleanup(&db, &subspace).await
}

/// `map_while` ends the scan by itself: tracked, its end is the end of the
/// scan, and nothing past it is read by a later page.
#[tokio::test]
async fn tracked_map_while_ends_the_scan() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let subspace = fill(&db, "tracked-map-while", 10).await?;
    let mut scan = ScanState::from_start();
    let mut ids = Vec::new();
    while !scan.is_exhausted() {
        let trx = db.create_trx()?;
        let rows = KeyValueCursor::builder(&subspace)
            .continuation(scan.continuation().clone())
            .row_limit(nz(2))
            .build(&trx)?
            .map_while(|kv: FdbValue| {
                let (id,) = subspace.unpack::<(i64,)>(kv.key()).ok()?;
                (id != 3).then_some(id)
            });
        let mut cursor = scan.track(rows);
        ids.extend((&mut cursor).collect().await?.items);
        scan.advance(cursor.into_page())?;
    }
    assert_eq!(ids, vec![0, 1, 2]);
    cleanup(&db, &subspace).await
}

fn nz(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).expect("a limit is never zero")
}
