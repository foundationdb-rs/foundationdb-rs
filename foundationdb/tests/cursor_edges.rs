// Copyright 2026 foundationdb-rs developers, https://github.com/foundationdb-rs/foundationdb-rs/graphs/contributors
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! Edge cases of the cursor module against a live cluster: KeyValueCursor
//! paging against a model, budgets, ScanState, Chained, the codec and the
//! result invariants. The regressions reproduce bugs an adversarial review
//! found.

use foundationdb::cursor::*;
use foundationdb::future::FdbValue;
use foundationdb::options::StreamingMode;
use foundationdb::*;

mod common;

const MAX_STEPS: usize = 10_000;

/// Deterministic xorshift, so failures replay.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn chance(&mut self, pct: u64) -> bool {
        self.below(100) < pct
    }
}

fn root() -> Vec<u8> {
    let mut p = b"adv_b/".to_vec();
    p.extend(common::random_str(10).into_bytes());
    p.push(b'/');
    p
}

async fn write_keys(db: &Database, kvs: &[(Vec<u8>, Vec<u8>)]) -> Result<(), FdbBindingError> {
    for chunk in kvs.chunks(50) {
        db.run(|trx, _| async move {
            for (k, v) in chunk {
                trx.set(k, v);
            }
            Ok::<_, FdbBindingError>(())
        })
        .await?;
    }
    Ok(())
}

async fn clear_prefix(db: &Database, prefix: &[u8]) -> Result<(), FdbBindingError> {
    db.run(|trx, _| async move {
        let mut end = prefix.to_vec();
        end.push(0xff);
        trx.clear_range(prefix, &end);
        Ok::<_, FdbBindingError>(())
    })
    .await
}

fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

/// Drains a cursor checking the invariants on the way: a stop carries End iff
/// exhausted, and a stop is sticky.
async fn drain<C: Cursor>(
    mut cursor: C,
) -> Result<(Vec<(C::Item, Continuation)>, NoNextReason, Continuation), FdbBindingError>
where
    C::Item: std::fmt::Debug,
{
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
            } => {
                assert_eq!(
                    reason.is_source_exhausted(),
                    continuation.is_end(),
                    "End iff SourceExhausted: {reason:?} {continuation:?}"
                );
                for _ in 0..2 {
                    match cursor.next().await? {
                        CursorResult::Stop {
                            reason: r,
                            continuation: c,
                        } => {
                            assert_eq!((r, &c), (reason, &continuation), "sticky stop");
                        }
                        CursorResult::Next { value, .. } => {
                            panic!("item {value:?} after a stop {reason:?}")
                        }
                    }
                }
                return Ok((items, reason, continuation));
            }
        }
    }
    panic!("cursor did not stop after {MAX_STEPS} steps");
}

// ---------------------------------------------------------------------------
// Codec
// ---------------------------------------------------------------------------

fn nested_chain(depth: usize) -> Continuation {
    let mut c = Continuation::At(vec![1, 0xff, 0]);
    for _ in 0..depth {
        c = Continuation::Nested(vec![c, Continuation::End]);
    }
    c
}

/// Regression: `to_bytes` encodes any depth, but `from_bytes` goes through the tuple
/// layer, which refuses nesting deeper than `MAX_TUPLE_DEPTH` (128). Each
/// `Nested` level costs two tuple levels, so a combinator tree ~63 deep makes
/// a token that its own codec cannot read back.
#[test]
fn default_codec_does_not_round_trip_deep_nesting() {
    let mut first_failure = None;
    for depth in [1, 10, 32, 62, 63, 64, 70, 100] {
        let c = nested_chain(depth);
        let token = c.to_bytes();
        match Continuation::from_bytes(&token) {
            Ok(back) => assert_eq!(back, c, "depth {depth}"),
            Err(e) => {
                first_failure.get_or_insert((depth, e.to_string()));
            }
        }
    }
    assert_eq!(
        first_failure, None,
        "a continuation encoded by DefaultCodec must decode with DefaultCodec"
    );
}

/// Wide trees, empty At vs Start vs empty Nested: all distinct and round-trip.
#[test]
fn codec_round_trips_tricky_shapes() {
    let shapes = vec![
        Continuation::Start,
        Continuation::End,
        Continuation::At(vec![]),
        Continuation::At(vec![0x00]),
        Continuation::At(vec![0xff; 300]),
        Continuation::At(vec![0x00, 0xff, 0x00, 0xff]),
        Continuation::Nested(vec![]),
        Continuation::Nested(vec![Continuation::Nested(vec![])]),
        Continuation::Nested(vec![Continuation::At(vec![]); 1000]),
        Continuation::Nested(vec![
            Continuation::Start,
            Continuation::End,
            Continuation::At(vec![0]),
        ]),
    ];
    let tokens: Vec<_> = shapes.iter().map(|c| c.to_bytes()).collect();
    for (c, t) in shapes.iter().zip(&tokens) {
        assert_eq!(&Continuation::from_bytes(t).unwrap(), c);
    }
    for i in 0..tokens.len() {
        for j in 0..i {
            assert_ne!(tokens[i], tokens[j], "{:?} vs {:?}", shapes[i], shapes[j]);
        }
    }
}

/// Malformed tokens error, never panic: random bytes, every truncation and
/// single-byte mutation of valid tokens, trailing garbage, wrong versions.
#[test]
fn codec_never_panics_on_malformed_tokens() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let valid = [
        Continuation::Start,
        Continuation::At(vec![0, 0xff, 1]),
        nested_chain(5),
        Continuation::Nested(vec![Continuation::At(vec![7]); 4]),
    ];
    let mut inputs: Vec<Vec<u8>> = Vec::new();
    for c in &valid {
        let t = c.to_bytes();
        for n in 0..t.len() {
            inputs.push(t[..n].to_vec());
        }
        for i in 0..t.len() {
            for b in [0x00, 0x01, 0x02, 0x05, 0x14, 0x15, 0x16, 0x0c, 0xff, 0x33] {
                let mut m = t.clone();
                m[i] = b;
                inputs.push(m);
            }
        }
        let mut trailing = t.clone();
        trailing.extend([0x15, 0x01]);
        inputs.push(trailing);
    }
    for _ in 0..200_000 {
        let len = rng.below(24) as usize;
        inputs.push((0..len).map(|_| rng.next() as u8).collect());
    }
    inputs.push(vec![0x05; 100_000]);
    for input in inputs {
        let input2 = input.clone();
        let result = std::panic::catch_unwind(move || Continuation::from_bytes(&input2));
        assert!(result.is_ok(), "decode panicked on {input:02x?}");
    }
    // Trailing elements and other versions are refused.
    let t = foundationdb::tuple::pack(&(1i64, (0i64,), 5i64));
    assert!(
        Continuation::from_bytes(&t).is_err(),
        "trailing element accepted"
    );
    let t = foundationdb::tuple::pack(&(0i64, (0i64,)));
    assert!(Continuation::from_bytes(&t).is_err());
    let t = foundationdb::tuple::pack(&(1i64, (1i64, "text")));
    assert!(
        Continuation::from_bytes(&t).is_err(),
        "a string position is not a byte position"
    );
}

// ---------------------------------------------------------------------------
// KeyValueCursor: randomized paging against a model
// ---------------------------------------------------------------------------

fn random_suffix(rng: &mut Rng) -> Vec<u8> {
    let len = rng.below(6) as usize;
    (0..len)
        .map(|_| match rng.below(6) {
            0 => 0x00,
            1 => 0xff,
            2 => 0x01,
            3 => 0xfe,
            _ => b'a' + rng.below(4) as u8,
        })
        .collect()
}

fn random_mode(rng: &mut Rng, row_limit: usize) -> StreamingMode {
    match rng.below(if row_limit > 0 { 7 } else { 6 }) {
        0 => StreamingMode::Iterator,
        1 => StreamingMode::WantAll,
        2 => StreamingMode::Small,
        3 => StreamingMode::Medium,
        4 => StreamingMode::Large,
        5 => StreamingMode::Serial,
        _ => StreamingMode::Exact,
    }
}

fn random_budget(rng: &mut Rng) -> Option<ClientBudget> {
    match rng.below(5) {
        0 => None,
        1 => Some(ClientBudget {
            max_keys_values_fetched: Some(rng.below(5)),
            ..ClientBudget::default()
        }),
        2 => Some(ClientBudget {
            max_bytes_read: Some(rng.below(4000)),
            ..ClientBudget::default()
        }),
        3 => Some(ClientBudget {
            max_keys_values_fetched: Some(rng.below(8)),
            max_bytes_read: Some(rng.below(6000)),
            ..ClientBudget::default()
        }),
        _ => Some(ClientBudget {
            max_keys_values_fetched: Some(0),
            max_bytes_read: Some(0),
            ..ClientBudget::default()
        }),
    }
}

/// Random keys (with 0x00/0xff bytes, keys equal to the bounds), random ranges
/// (empty prefix, begin == end, begin a prefix of end), random direction,
/// budgets (zero included), row limits, modes, target bytes, snapshot. Pages
/// through with one transaction per page resuming from the serialized stop
/// continuation; checks each page against the model, and resumes a fresh
/// cursor from a random item continuation to check the rest of the stream.
#[tokio::test]
async fn kv_random_paging_matches_model() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let seed = std::env::var("CURSOR_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0x1234_5678_9abc_def1u64);
    let mut rng = Rng(seed);
    for case in 0..60 {
        let prefix = root();
        let mut keys: Vec<Vec<u8>> = Vec::new();
        let n = rng.below(80) as usize;
        for _ in 0..n {
            let mut k = prefix.clone();
            k.extend(random_suffix(&mut rng));
            keys.push(k);
        }
        keys.push(prefix.clone());
        keys.sort();
        keys.dedup();
        let kvs: Vec<(Vec<u8>, Vec<u8>)> = keys
            .iter()
            .map(|k| {
                let len = if rng.chance(5) {
                    30_000
                } else {
                    rng.below(300) as usize
                };
                (k.clone(), vec![0xab; len])
            })
            .collect();
        write_keys(&db, &kvs).await?;

        // The range.
        let pick = |rng: &mut Rng| -> Vec<u8> {
            if !keys.is_empty() && rng.chance(50) {
                keys[rng.below(keys.len() as u64) as usize].clone()
            } else {
                let mut k = prefix.clone();
                k.extend(random_suffix(rng));
                k
            }
        };
        let (begin, end) = match rng.below(6) {
            0 | 4 | 5 => {
                let mut e = prefix.clone();
                e.push(0xff);
                (prefix.clone(), e)
            }
            1 => {
                let b = pick(&mut rng);
                (b.clone(), b)
            }
            2 => {
                let b = pick(&mut rng);
                let mut e = b.clone();
                e.extend(random_suffix(&mut rng));
                e.push(0x01);
                (b, e)
            }
            _ => {
                let mut a = pick(&mut rng);
                let mut b = pick(&mut rng);
                if a > b {
                    std::mem::swap(&mut a, &mut b);
                }
                (a, b)
            }
        };
        let reverse = rng.chance(40);
        let strip = common_prefix(&begin, &end);
        let mut expected: Vec<Vec<u8>> = keys
            .iter()
            .filter(|k| **k >= begin && **k < end)
            .cloned()
            .collect();
        if reverse {
            expected.reverse();
        }

        let mut token = Continuation::Start.to_bytes();
        let mut seen: Vec<Vec<u8>> = Vec::new();
        let mut pages = 0;
        loop {
            pages += 1;
            assert!(pages < 2_000, "case {case}: no progress");
            let trx = db.create_trx()?;
            let budget = random_budget(&mut rng);
            if let Some(b) = &budget {
                trx.set_client_budget(b.clone());
            }
            // Sometimes a second cursor of the same transaction eats the
            // shared budget first.
            if rng.chance(20) {
                let burner =
                    KeyValueCursor::builder_range(begin.clone(), end.clone()).build(&trx)?;
                let _ = drain(burner).await?;
            }
            let row_limit = rng.below(4) as usize;
            let mode = random_mode(&mut rng, row_limit);
            let target_bytes = if rng.chance(30) {
                rng.below(2000) as usize
            } else {
                0
            };
            let snapshot = rng.chance(50);
            let start = Continuation::from_bytes(&token)?;
            let cursor = KeyValueCursor::builder_range(begin.clone(), end.clone())
                .reverse(reverse)
                .continuation(start.clone())
                .row_limit(row_limit)
                .mode(mode)
                .target_bytes(target_bytes)
                .snapshot(snapshot)
                .build(&trx)?;
            let ctx = format!(
                "case {case} page {pages}: begin {begin:02x?} end {end:02x?} reverse {reverse} \
                 budget {budget:?} row_limit {row_limit} mode {mode:?} tb {target_bytes} start {start:?}"
            );
            let (items, reason, stop) = drain(cursor).await?;
            for (kv, c) in &items {
                assert!(kv.key() >= &begin[..] && kv.key() < &end[..], "{ctx}");
                assert_eq!(c, &Continuation::At(kv.key()[strip..].to_vec()), "{ctx}");
            }
            if !reason.is_source_exhausted() {
                assert!(
                    !items.is_empty(),
                    "{ctx}: a page without progress ({reason:?})"
                );
            }
            if row_limit > 0 {
                assert!(items.len() <= row_limit, "{ctx}");
            }
            if reason == NoNextReason::ReturnLimitReached {
                assert_eq!(items.len(), row_limit, "{ctx}");
            }
            if let Some(b) = &budget
                && let Some(max) = b.max_keys_values_fetched
                && reason == NoNextReason::ScanLimitReached
            {
                // `>` semantics: up to max + 1 items, at least the free one.
                assert!(
                    items.len() as u64 <= max + 1,
                    "{ctx}: {} items",
                    items.len()
                );
            }
            // Stop continuation is the last item's (or the start).
            if !reason.is_source_exhausted() {
                let last = items
                    .last()
                    .map(|(_, c)| c.clone())
                    .unwrap_or(start.clone());
                assert_eq!(stop, last, "{ctx}");
            }
            // Resume from a random item continuation: the rest of the stream.
            if !items.is_empty() && rng.chance(30) {
                let i = rng.below(items.len() as u64) as usize;
                let trx2 = db.create_trx()?;
                let resumed = KeyValueCursor::builder_range(begin.clone(), end.clone())
                    .reverse(reverse)
                    .continuation(items[i].1.clone())
                    .build(&trx2)?;
                let (rest, r, _) = drain(resumed).await?;
                assert_eq!(r, NoNextReason::SourceExhausted);
                let rest: Vec<Vec<u8>> = rest.iter().map(|(kv, _)| kv.key().to_vec()).collect();
                let pos = seen.len() + i + 1;
                assert_eq!(
                    rest,
                    expected[pos..].to_vec(),
                    "{ctx}: resume from item {i}"
                );
            }
            seen.extend(items.iter().map(|(kv, _)| kv.key().to_vec()));
            assert_eq!(
                seen,
                expected[..seen.len().min(expected.len())].to_vec(),
                "{ctx}"
            );
            if reason.is_source_exhausted() {
                break;
            }
            token = stop.to_bytes();
        }
        assert_eq!(seen, expected, "case {case}");
        if std::env::var("CURSOR_VERBOSE").is_ok() {
            eprintln!(
                "case {case}: {} rows, {pages} pages, reverse {reverse}",
                expected.len()
            );
        }
        clear_prefix(&db, &prefix).await?;
    }
    Ok(())
}

/// Resume at the last key of the range, and from a continuation at the begin
/// bound in reverse: both exhaust at once.
#[tokio::test]
async fn kv_resume_at_the_edges() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let prefix = root();
    let keys: Vec<Vec<u8>> = (0u8..5).map(|i| [&prefix[..], &[i]].concat()).collect();
    write_keys(
        &db,
        &keys.iter().map(|k| (k.clone(), vec![])).collect::<Vec<_>>(),
    )
    .await?;
    let (begin, end) = (keys[0].clone(), [&prefix[..], &[0xff]].concat());
    let strip = common_prefix(&begin, &end);
    let trx = db.create_trx()?;
    let last = Continuation::At(keys[4][strip..].to_vec());
    let (items, r, _) = drain(
        KeyValueCursor::builder_range(begin.clone(), end.clone())
            .continuation(last)
            .build(&trx)?,
    )
    .await?;
    assert!(items.is_empty());
    assert_eq!(r, NoNextReason::SourceExhausted);
    let first = Continuation::At(keys[0][strip..].to_vec());
    let (items, r, _) = drain(
        KeyValueCursor::builder_range(begin.clone(), end.clone())
            .reverse(true)
            .continuation(first)
            .build(&trx)?,
    )
    .await?;
    assert!(items.is_empty());
    assert_eq!(r, NoNextReason::SourceExhausted);
    clear_prefix(&db, &prefix).await
}

/// Regression (minor): `CursorOptions::mode` claims any streaming mode can be chosen
/// per cursor, but `StreamingMode::Exact` without a row limit (and without a
/// budget) makes every fetch fail with `exact_mode_without_limits` (2210):
/// the cursor passes `limit: Some(0)`.
#[tokio::test]
async fn exact_mode_without_row_limit_fails() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let prefix = root();
    write_keys(&db, &[([&prefix[..], b"k"].concat(), vec![])]).await?;
    let trx = db.create_trx()?;
    let cursor = KeyValueCursor::builder_range(prefix.clone(), [&prefix[..], &[0xff]].concat())
        .mode(StreamingMode::Exact)
        .build(&trx)?;
    let result = drain(cursor).await;
    clear_prefix(&db, &prefix).await?;
    let (items, reason, _) = result.expect("Exact mode without a row limit should still scan");
    assert_eq!(items.len(), 1);
    assert_eq!(reason, NoNextReason::SourceExhausted);
    Ok(())
}

// ---------------------------------------------------------------------------
// ScanState
// ---------------------------------------------------------------------------

/// Regression: the doc of `ScanState` says "Range and direction live here, so a
/// continuation cannot be resumed over another range or in the other
/// direction by mistake", and `advance` "rejects a page of another scan". But
/// `Clone` keeps the scan id and `reverse()` / `with_continuation()` are
/// builder methods on a value: `scan.clone().reverse(true)` is another scan
/// (other direction) sharing the id, and its page advances the forward scan,
/// which then silently skips every row.
#[tokio::test]
async fn scan_state_page_of_reversed_clone_is_accepted() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let prefix = root();
    let keys: Vec<Vec<u8>> = (0u8..10)
        .map(|i| [&prefix[..], &[b'a' + i]].concat())
        .collect();
    write_keys(
        &db,
        &keys.iter().map(|k| (k.clone(), vec![])).collect::<Vec<_>>(),
    )
    .await?;
    let end = [&prefix[..], &[0xff]].concat();

    let mut forward = ScanState::range(prefix.clone(), end.clone());
    let backward = forward.clone().reverse(true);
    let trx = db.create_trx()?;
    let mut cursor = backward.cursor_with(&trx, CursorOptions::default().row_limit(1))?;
    assert!(cursor.try_next().await?.is_some());
    let page = cursor.into_page();
    let accepted = forward.advance(page);

    // What the forward scan reads now.
    let trx = db.create_trx()?;
    let (items, _, _) = drain(forward.cursor(&trx)?).await?;
    clear_prefix(&db, &prefix).await?;
    assert!(
        accepted.is_err(),
        "a page of a reversed scan advanced a forward scan; it then reads {} of 10 rows",
        items.len()
    );
    Ok(())
}

/// Advance edge cases that must hold: a page of a fresh scan over the same
/// range is foreign, a stale page is refused, an exhausted scan stays
/// exhausted, a resumed token keeps working.
#[tokio::test]
async fn scan_state_edge_cases() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let prefix = root();
    let keys: Vec<Vec<u8>> = (0u8..6).map(|i| [&prefix[..], &[i]].concat()).collect();
    write_keys(
        &db,
        &keys
            .iter()
            .map(|k| (k.clone(), vec![1; 10]))
            .collect::<Vec<_>>(),
    )
    .await?;
    let end = [&prefix[..], &[0xff]].concat();
    let mut scan = ScanState::range(prefix.clone(), end.clone()).reverse(true);
    let mut seen = Vec::new();
    for _ in 0..MAX_STEPS {
        if scan.is_exhausted() {
            break;
        }
        let trx = db.create_trx()?;
        trx.set_client_budget(ClientBudget {
            max_keys_values_fetched: Some(0),
            ..ClientBudget::default()
        });
        let mut cursor = scan.cursor(&trx)?;
        while let Some(kv) = cursor.try_next().await? {
            seen.push(kv.key().to_vec());
        }
        let page = cursor.into_page();
        let dup = page.clone();
        scan.advance(page)?;
        if !dup.is_exhausted() || dup.items() > 0 {
            // the same page twice is stale unless it was a no-op
            if dup.continuation() != &Continuation::Start {
                assert_eq!(scan.advance(dup), Err(ScanError::StalePage));
            }
        }
        // Persist and resume through a token.
        let token = scan.continuation().to_bytes();
        scan = ScanState::range(prefix.clone(), end.clone())
            .reverse(true)
            .with_continuation(Continuation::from_bytes(&token)?);
    }
    let mut expected = keys.clone();
    expected.reverse();
    assert_eq!(seen, expected);
    clear_prefix(&db, &prefix).await
}

// ---------------------------------------------------------------------------
// Chained and single-child combinators
// ---------------------------------------------------------------------------

/// A counting chain 0..N, resumed from every stop under a zero budget: one
/// free step plus one per page, never stuck, no duplicates.
#[tokio::test]
async fn chained_pages_under_zero_budget() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let mut token = Continuation::Start;
    let mut seen = Vec::new();
    for _ in 0..MAX_STEPS {
        let trx = db.create_trx()?;
        trx.set_client_budget(ClientBudget {
            max_keys_values_fetched: Some(0),
            ..ClientBudget::default()
        });
        // Make usage non-zero so every check after the first step fails.
        let _ = trx.get(b"adv_b_probe", true).await?;
        let cursor = Chained::new(
            &trx,
            &token,
            |b| Ok(u32::from_be_bytes(b.try_into().unwrap())),
            |v: &u32| v.to_be_bytes().to_vec(),
            |prev: Option<u32>| async move {
                Ok(match prev {
                    None => Some(0),
                    Some(v) if v < 9 => Some(v + 1),
                    Some(_) => None,
                })
            },
        )?;
        let (items, reason, stop) = drain(cursor).await?;
        seen.extend(items.into_iter().map(|(v, _)| v));
        if reason.is_source_exhausted() {
            break;
        }
        token = stop;
    }
    assert_eq!(seen, (0..10).collect::<Vec<_>>());
    Ok(())
}

/// LimitRows, MapWhile and Filter over a KV cursor resume exactly.
#[tokio::test]
async fn single_child_combinators_resume() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let prefix = root();
    let keys: Vec<Vec<u8>> = (0u8..30).map(|i| [&prefix[..], &[i]].concat()).collect();
    write_keys(
        &db,
        &keys.iter().map(|k| (k.clone(), vec![])).collect::<Vec<_>>(),
    )
    .await?;
    let end = [&prefix[..], &[0xff]].concat();
    let plen = prefix.len();
    let mut token = Continuation::Start;
    let mut seen = Vec::new();
    for _ in 0..MAX_STEPS {
        let trx = db.create_trx()?;
        trx.set_client_budget(ClientBudget {
            max_keys_values_fetched: Some(1),
            ..ClientBudget::default()
        });
        let cursor = KeyValueCursor::builder_range(prefix.clone(), end.clone())
            .continuation(token.clone())
            .build(&trx)?
            .map(move |kv: FdbValue| kv.key()[plen])
            .filter(|i| i % 2 == 0)
            .map_while(|i| (i < 25).then_some(i))
            .limit_rows(2);
        let (items, reason, stop) = drain(cursor).await?;
        seen.extend(items.into_iter().map(|(v, _)| v));
        if reason.is_source_exhausted() {
            break;
        }
        token = stop;
    }
    assert_eq!(seen, (0u8..25).filter(|i| i % 2 == 0).collect::<Vec<_>>());
    clear_prefix(&db, &prefix).await
}

/// Budget accounting: a key-value budget of N lets a cursor return N items in
/// one transaction (not fewer) even across several small batches, and a
/// byte budget does not collapse pages to one item.
#[tokio::test]
async fn budget_pages_are_not_starved() -> Result<(), FdbBindingError> {
    let db = common::database().await?;
    let prefix = root();
    let keys: Vec<Vec<u8>> = (0u8..200).map(|i| [&prefix[..], &[i]].concat()).collect();
    write_keys(
        &db,
        &keys
            .iter()
            .map(|k| (k.clone(), vec![7; 100]))
            .collect::<Vec<_>>(),
    )
    .await?;
    let end = [&prefix[..], &[0xff]].concat();
    for mode in [
        StreamingMode::Iterator,
        StreamingMode::Small,
        StreamingMode::Serial,
    ] {
        let trx = db.create_trx()?;
        trx.set_client_budget(ClientBudget {
            max_keys_values_fetched: Some(37),
            ..ClientBudget::default()
        });
        let (items, reason, _) = drain(
            KeyValueCursor::builder_range(prefix.clone(), end.clone())
                .mode(mode)
                .target_bytes(300)
                .build(&trx)?,
        )
        .await?;
        assert_eq!(reason, NoNextReason::ScanLimitReached);
        assert_eq!(items.len(), 37, "{mode:?}");
    }
    let row = (prefix.len() + 1 + 100) as u64;
    let trx = db.create_trx()?;
    trx.set_client_budget(ClientBudget {
        max_bytes_read: Some(row * 20),
        ..ClientBudget::default()
    });
    let (items, reason, _) =
        drain(KeyValueCursor::builder_range(prefix.clone(), end.clone()).build(&trx)?).await?;
    assert_eq!(reason, NoNextReason::ByteLimitReached);
    assert!(
        items.len() >= 19,
        "byte budget of 20 rows returned {}",
        items.len()
    );
    clear_prefix(&db, &prefix).await
}
