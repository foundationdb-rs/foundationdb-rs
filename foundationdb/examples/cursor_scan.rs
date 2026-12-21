//! A scan across many transactions with [`ScanState`], the cursor version of
//! `budgeted_scan.rs`.
//!
//! The loop stays in your code. What the cursor takes off your hands is the
//! bookkeeping: exclusive resume (forward and reverse), telling "range
//! exhausted" from "stopped by the budget", the page that read nothing, and
//! keeping retries on the committed position.
//!
//! Two scans are shown:
//!
//! 1. A read-only scan, rows leaving each transaction through its return
//!    value, with a key-value budget forcing several pages.
//! 2. A purge that clears what it reads and checkpoints its position in the
//!    same transaction, so that another process can resume it from the stored
//!    token. Replaying a page is harmless here because clears are idempotent;
//!    see the comment in `purge` for effects that are not.

use foundationdb::cursor::{Continuation, NoNextReason, ScanState};
use foundationdb::tuple::Subspace;
use foundationdb::*;
use std::num::NonZeroUsize;

const ROWS: i64 = 1000;

async fn setup(db: &Database, events: &Subspace) -> Result<(), FdbBindingError> {
    db.run(|trx, _| async move {
        let (begin, end) = events.range();
        trx.clear_range(&begin, &end);
        for id in 0..ROWS {
            trx.set(&events.pack(&(id,)), format!("event {id}").as_bytes());
        }
        Ok::<_, FdbBindingError>(())
    })
    .await
}

/// Reads every event, newest first, at most 150 key-values per transaction.
async fn read_all(db: &Database, events: &Subspace) -> Result<(), FdbBindingError> {
    let budget = ClientBudget {
        max_keys_values_fetched: Some(150),
        ..ClientBudget::default()
    };

    let mut scan = ScanState::new(events).reverse(true);
    let mut total = 0;
    let mut transactions = 0;
    while !scan.is_exhausted() {
        let (page, rows) = db
            .run(|trx, _| {
                // Shared borrows only: every attempt starts from the committed
                // position, and the closure stays `Fn`.
                let (scan, budget) = (&scan, &budget);
                async move {
                    trx.set_client_budget(budget.clone());
                    let mut cursor = scan.cursor(&trx)?;
                    let mut rows = Vec::new();
                    while let Some(kv) = cursor.try_next().await? {
                        rows.push(
                            events
                                .unpack::<(i64,)>(kv.key())
                                .map_err(FdbBindingError::PackError)?
                                .0,
                        );
                    }
                    // Rows go out through the return value, never into outer
                    // state that a retry would fill twice.
                    Ok::<_, FdbBindingError>((cursor.into_page(), rows))
                }
            })
            .await?;
        transactions += 1;
        total += rows.len();
        println!(
            "  transaction {transactions}: {} row(s) ({:?} .. {:?}), stopped by {:?}",
            rows.len(),
            rows.first(),
            rows.last(),
            page.reason()
        );
        // Applied only now that the transaction committed.
        scan.advance(page)?;
    }
    println!("  {total} row(s) in {transactions} transaction(s)");
    Ok(())
}

/// Clears events 100 rows at a time, storing the position next to the data.
///
/// Stops after `max_pages` pages to show a resume from the stored token.
async fn purge(
    db: &Database,
    events: &Subspace,
    checkpoint: &[u8],
    max_pages: usize,
) -> Result<bool, FdbBindingError> {
    // Resume from the stored token if there is one. Only the token is stored,
    // never the range: it holds no key prefix.
    let token = db
        .run(|trx, _| async move { Ok::<_, FdbBindingError>(trx.get(checkpoint, false).await?) })
        .await?;
    let mut scan = match token {
        Some(token) => {
            println!("  resuming from a stored token of {} bytes", token.len());
            ScanState::new(events).with_continuation(Continuation::from_bytes(&token)?)
        }
        None => ScanState::new(events),
    };

    let options =
        cursor::CursorOptions::default().row_limit(NonZeroUsize::new(100).expect("not zero"));
    for _ in 0..max_pages {
        if scan.is_exhausted() {
            break;
        }
        let page = db
            .run(|trx, _| {
                let (scan, options) = (&scan, &options);
                async move {
                    let mut cursor = scan.cursor_with(&trx, options.clone())?;
                    while let Some(kv) = cursor.try_next().await? {
                        trx.clear(kv.key());
                    }
                    // The position commits with the clears: the stored token
                    // never runs ahead of the work, nor behind it.
                    //
                    // The runner may still replay this closure after a
                    // `commit_unknown_result` that did commit. Clearing twice
                    // is harmless. An effect that is not idempotent (a counter,
                    // an append) must also read the checkpoint in this
                    // transaction, and start from it instead of `scan`.
                    trx.set(checkpoint, &cursor.continuation().to_bytes());
                    Ok::<_, FdbBindingError>(cursor.into_page())
                }
            })
            .await?;
        println!(
            "  cleared {} row(s), stopped by {:?}",
            page.items(),
            page.reason()
        );
        debug_assert!(matches!(
            page.reason(),
            Some(NoNextReason::ReturnLimitReached | NoNextReason::SourceExhausted)
        ));
        scan.advance(page)?;
    }
    Ok(scan.is_exhausted())
}

async fn run_example() -> Result<(), FdbBindingError> {
    let db = Database::default()?;
    let root = Subspace::from("cursor_scan_example");
    let events = root.subspace(&("events",));
    let checkpoint = root.pack(&("checkpoint",));

    println!("Writing {ROWS} events...");
    setup(&db, &events).await?;
    db.run(|trx, _| {
        let checkpoint = &checkpoint;
        async move {
            trx.clear(checkpoint);
            Ok::<_, FdbBindingError>(())
        }
    })
    .await?;

    println!("Reading them back, newest first, 150 key-values per transaction:");
    read_all(&db, &events).await?;

    println!("Purging, interrupted after 4 pages:");
    let done = purge(&db, &events, &checkpoint, 4).await?;
    assert!(!done);
    println!("Purging again, from the stored token:");
    let done = purge(&db, &events, &checkpoint, usize::MAX).await?;
    assert!(done);

    db.run(|trx, _| {
        let root = &root;
        async move {
            let (begin, end) = root.range();
            trx.clear_range(&begin, &end);
            Ok::<_, FdbBindingError>(())
        }
    })
    .await?;
    Ok(())
}

#[tokio::main]
async fn main() {
    foundationdb::boot().expect("failed to initialize FoundationDB");
    if let Err(e) = run_example().await {
        eprintln!("Error: {e:?}");
        std::process::exit(1);
    }
}
