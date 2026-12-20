//! [`Skip`]: offset pagination that survives a page boundary.
//!
//! `Skip::new(continuation, count, make)` drops the first `count` items of
//! the cursor built by `make`. The count still to skip is part of the
//! continuation: a page that stops before it skipped everything (here, a
//! key-value budget of 3 per transaction) resumes with the rest of the count,
//! so the offset is applied exactly once.
//!
//! The data: a leaderboard `(score, player)`, read from the best score. The
//! query: ranks 8 to 12, as the second page of a "5 per page" listing would.

use foundationdb::cursor::*;
use foundationdb::future::FdbValue;
use foundationdb::tuple::Subspace;
use foundationdb::*;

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

async fn run_example() -> Result<(), FdbBindingError> {
    let db = Database::default()?;
    let board = Subspace::from("cursor_skip_example");
    db.run(|trx, _| {
        let board = &board;
        async move {
            let (begin, end) = board.range();
            trx.clear_range(&begin, &end);
            for player in 0..20i64 {
                let score = (player * 37) % 101;
                trx.set(&board.pack(&(score, format!("player {player}"))), b"");
            }
            Ok::<_, FdbBindingError>(())
        }
    })
    .await?;

    println!("Ranks 8 to 12, at most 3 key-values read per transaction:");
    let budget = ClientBudget {
        max_keys_values_fetched: Some(3),
        ..ClientBudget::default()
    };
    let (offset, rows) = (7, 5);
    let mut token = Continuation::Start.to_bytes();
    let mut ranked = Vec::new();
    loop {
        let left = rows - ranked.len();
        let (page, reason, next) = db
            .run(|trx, _| {
                let (board, token, budget) = (&board, &token, &budget);
                async move {
                    trx.set_client_budget(budget.clone());
                    let trx = &*trx;
                    let continuation = Continuation::from_bytes(token)?;
                    let mut cursor = Skip::new(&continuation, offset, |c| {
                        Ok(KeyValueCursor::builder(board)
                            .continuation(c.clone())
                            .reverse(true)
                            .build(trx)?)
                    })?
                    .map(|kv: FdbValue| board.unpack::<(i64, String)>(kv.key()))
                    // The row limit applies after the skip; it is not in the
                    // token, so every page passes what is left of it.
                    .limit_rows(left);
                    drain(&mut cursor).await
                }
            })
            .await?;
        let page: Vec<(i64, String)> = page
            .into_iter()
            .collect::<Result<_, _>>()
            .map_err(FdbBindingError::PackError)?;
        // The first pages only skip: they return nothing, and their token
        // carries the count still to skip.
        println!(
            "  {page:?}, stopped by {reason:?}, token of {} bytes",
            next.to_bytes().len()
        );
        ranked.extend(page);
        if reason != NoNextReason::ScanLimitReached {
            break;
        }
        token = next.to_bytes();
    }
    for (rank, (score, player)) in ranked.iter().enumerate() {
        println!("  #{}: {player} ({score})", rank + 1 + offset as usize);
    }

    clear(&db, &board).await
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
