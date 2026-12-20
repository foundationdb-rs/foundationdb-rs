//! [`KeyValueCursor`]: the leaf of every cursor, a range read that can stop
//! and resume.
//!
//! Each page is one transaction. A page stops for one of these reasons:
//!
//! * `ReturnLimitReached`: the row limit of the page was reached,
//! * `ScanLimitReached`: the key-value budget of the transaction is spent
//!   ([`ClientBudget::max_keys_values_fetched`]),
//! * `SourceExhausted`: the range has no more rows; the continuation is `End`.
//!
//! Whatever the reason, the continuation resumes right after the last row
//! returned, in both directions. The token (`Continuation::to_bytes`) holds no
//! key prefix: the range comes from the code, never from the token.

use foundationdb::cursor::*;
use foundationdb::tuple::Subspace;
use foundationdb::*;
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

/// Reads `readings` page after page, one transaction per page.
async fn read_pages(
    db: &Database,
    readings: &Subspace,
    reverse: bool,
    budget: ClientBudget,
    row_limit: Option<NonZeroUsize>,
) -> Result<(), FdbBindingError> {
    let mut token = Continuation::Start.to_bytes();
    loop {
        let (rows, reason, next) = db
            .run(|trx, _| {
                let (token, budget) = (&token, &budget);
                async move {
                    trx.set_client_budget(budget.clone());
                    let builder = KeyValueCursor::builder(readings)
                        .continuation(Continuation::from_bytes(token)?)
                        .reverse(reverse);
                    let builder = match row_limit {
                        Some(limit) => builder.row_limit(limit),
                        None => builder,
                    };
                    let mut cursor = builder.build(&trx)?;
                    let (rows, reason, next) = drain(&mut cursor).await?;
                    let rows: Vec<i64> = rows
                        .iter()
                        .map(|kv| readings.unpack::<(i64,)>(kv.key()).map(|(t,)| t))
                        .collect::<Result<_, _>>()
                        .map_err(FdbBindingError::PackError)?;
                    Ok::<_, FdbBindingError>((rows, reason, next))
                }
            })
            .await?;
        println!("  {rows:?}, stopped by {reason:?}");
        if reason.is_source_exhausted() {
            return Ok(());
        }
        token = next.to_bytes();
    }
}

async fn run_example() -> Result<(), FdbBindingError> {
    let db = Database::default()?;
    let readings = Subspace::from("cursor_key_value_example");
    db.run(|trx, _| {
        let readings = &readings;
        async move {
            let (begin, end) = readings.range();
            trx.clear_range(&begin, &end);
            for t in 0..12i64 {
                trx.set(&readings.pack(&(t,)), &(t * 10).to_le_bytes());
            }
            Ok::<_, FdbBindingError>(())
        }
    })
    .await?;

    println!("Forward, 5 rows per page:");
    read_pages(
        &db,
        &readings,
        false,
        ClientBudget::default(),
        NonZeroUsize::new(5),
    )
    .await?;

    println!("Reverse, 4 key-values per transaction, no row limit:");
    let budget = ClientBudget {
        max_keys_values_fetched: Some(4),
        ..ClientBudget::default()
    };
    read_pages(&db, &readings, true, budget, None).await?;

    db.run(|trx, _| {
        let readings = &readings;
        async move {
            let (begin, end) = readings.range();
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
