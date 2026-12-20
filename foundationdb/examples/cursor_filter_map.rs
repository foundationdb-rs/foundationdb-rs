//! The adapters of [`CursorExt`] on a [`KeyValueCursor`]: `filter`, `map`,
//! `map_while`, `limit_rows` and `into_stream`.
//!
//! The adapters forward the continuation of the cursor below them, so a
//! resume rebuilds the same pipeline over a cursor resumed from the token.
//!
//! * `filter` still moves the continuation past the rows it drops: a page can
//!   return nothing and yet make progress.
//! * `map_while` ends the scan as `SourceExhausted` at the first `None`: the
//!   logical end of the data was found before the end of the range.
//! * `limit_rows` stops a page as `ReturnLimitReached`. The limit is not in
//!   the token: every page chooses its own.
//! * `into_stream` drops the continuations, for a read that never resumes.
//!
//! The data: log lines `(seq) = level`. The query: the errors and warnings,
//! up to the first `STOP` marker, three per page.

use foundationdb::cursor::*;
use foundationdb::future::FdbValue;
use foundationdb::tuple::Subspace;
use foundationdb::*;
use futures::TryStreamExt;
use std::num::NonZeroUsize;

/// Drains `cursor`: its items, why it stopped, and where to resume.
async fn drain<C: Cursor>(
    cursor: &mut C,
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

/// Errors and warnings until the `STOP` marker, `rows` per page, resumed at
/// `continuation`.
async fn page(
    db: &Database,
    log: &Subspace,
    continuation: &Continuation,
    rows: NonZeroUsize,
) -> Result<(Vec<(i64, String)>, NoNextReason, Continuation), FdbBindingError> {
    db.run(|trx, _| async move {
        let mut cursor = KeyValueCursor::builder(log)
            .continuation(continuation.clone())
            .build(&trx)?
            .filter(|kv: &FdbValue| kv.value() != b"INFO")
            .map_while(|kv: FdbValue| {
                let level = String::from_utf8_lossy(kv.value()).into_owned();
                if level == "STOP" {
                    return None;
                }
                let (seq,): (i64,) = log.unpack(kv.key()).ok()?;
                Some((seq, level))
            })
            .limit_rows(rows);
        drain(&mut cursor).await
    })
    .await
}

async fn run_example() -> Result<(), FdbBindingError> {
    let db = Database::default()?;
    let log = Subspace::from("cursor_filter_map_example");
    let levels = ["INFO", "WARN", "INFO", "ERROR", "INFO", "INFO", "WARN"];
    db.run(|trx, _| {
        let log = &log;
        async move {
            let (begin, end) = log.range();
            trx.clear_range(&begin, &end);
            for seq in 0..30i64 {
                let level = if seq == 24 {
                    "STOP"
                } else {
                    levels[seq as usize % levels.len()]
                };
                trx.set(&log.pack(&(seq,)), level.as_bytes());
            }
            Ok::<_, FdbBindingError>(())
        }
    })
    .await?;

    println!("Errors and warnings before the STOP marker, 3 per page:");
    let mut continuation = Continuation::Start;
    loop {
        let (rows, reason, next) = page(
            &db,
            &log,
            &continuation,
            NonZeroUsize::new(3).expect("not zero"),
        )
        .await?;
        println!("  {rows:?}, stopped by {reason:?}");
        if reason.is_source_exhausted() {
            break;
        }
        continuation = next;
    }

    println!("The same query in one go, as a stream:");
    let all: Vec<i64> = db
        .run(|trx, _| {
            let log = &log;
            async move {
                let stream = KeyValueCursor::builder(log)
                    .build(&trx)?
                    .filter(|kv: &FdbValue| kv.value() != b"INFO")
                    .map_while(|kv: FdbValue| {
                        (kv.value() != b"STOP")
                            .then(|| log.unpack::<(i64,)>(kv.key()).ok().map(|(s,)| s))
                            .flatten()
                    })
                    .into_stream();
                stream.try_collect::<Vec<i64>>().await
            }
        })
        .await?;
    println!("  {all:?}");

    clear(&db, &log).await
}

async fn clear(db: &Database, root: &Subspace) -> Result<(), FdbBindingError> {
    db.run(|trx, _| async move {
        let (begin, end) = root.range();
        trx.clear_range(&begin, &end);
        Ok::<_, FdbBindingError>(())
    })
    .await
}

#[tokio::main]
async fn main() {
    foundationdb::boot().expect("failed to initialize FoundationDB");
    if let Err(e) = run_example().await {
        eprintln!("Error: {e:?}");
        std::process::exit(1);
    }
}
