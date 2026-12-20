// Copyright 2026 foundationdb-rs developers, https://github.com/foundationdb-rs/foundationdb-rs/graphs/contributors
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! Cursors, combinators and multi-transaction scans, against a live cluster.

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
            let cursor = ($build).limit_rows($limit);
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
        .row_limit(1)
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
    let resumed = ScanState::resume(&subspace, &scan.continuation().to_bytes())?;
    assert!(resumed.is_exhausted());

    Ok(())
}

/// Tokens through a codec of the application: the binding check of the
/// relational layer, which refuses the token of another query.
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
        .row_limit(5)
        .build(&trx)?
        .map(|kv: FdbValue| index(&subspace, &kv))
        .collect()
        .await?;
    assert_eq!(collected.items, vec![0, 1, 2, 3, 4]);
    assert_eq!(collected.reason, NoNextReason::ReturnLimitReached);
    assert_eq!(collected.continuation, Continuation::At(pack(&(4,))));

    cleanup(&db, &subspace).await
}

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
            .limit_rows(2);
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

    let scan = ScanState::resume_with(&parents, &codec.encode(&Continuation::End), &codec)?;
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
        .limit_rows(1);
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
