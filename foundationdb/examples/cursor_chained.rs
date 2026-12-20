//! [`Chained`]: a cursor over a generator, each step computed from the
//! previous item. The classic use is a skip scan.
//!
//! `Chained::new(trx, continuation, decode, encode, generator)`:
//!
//! * `generator(previous)` returns the next item, `None` at the end,
//! * `encode` turns an item into the position stored in the continuation,
//!   `decode` turns it back into the previous item on resume.
//!
//! It checks the [`ClientBudget`] of the transaction before every step but
//! the first, like a [`KeyValueCursor`], so a long chain splits across
//! transactions.
//!
//! The data: an index `by_country/(country, user)`, with many users per
//! country. The query: the distinct countries, with one read of one key per
//! country instead of a read of the whole index, two countries per
//! transaction.

use foundationdb::cursor::*;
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
    let by_country = Subspace::from("cursor_chained_example");
    let countries = ["Brazil", "France", "Japan", "Kenya", "Norway"];
    db.run(|trx, _| {
        let by_country = &by_country;
        async move {
            let (begin, end) = by_country.range();
            trx.clear_range(&begin, &end);
            for user in 0..500i64 {
                let country = countries[(user % 5) as usize];
                trx.set(&by_country.pack(&(country, user)), b"");
            }
            Ok::<_, FdbBindingError>(())
        }
    })
    .await?;

    println!("Distinct countries, 2 per transaction:");
    let budget = ClientBudget {
        max_keys_values_fetched: Some(2),
        ..ClientBudget::default()
    };
    let mut token = Continuation::Start.to_bytes();
    loop {
        let (found, reason, next) = db
            .run(|trx, _| {
                let (token, by_country, budget) = (&token, &by_country, &budget);
                async move {
                    trx.set_client_budget(budget.clone());
                    let trx = &*trx;
                    let mut cursor = Chained::new(
                        trx,
                        &Continuation::from_bytes(token)?,
                        |position| Ok(String::from_utf8_lossy(position).into_owned()),
                        |country: &String| country.as_bytes().to_vec(),
                        // The first key after every key of the previous
                        // country: one read of one key per step.
                        move |previous: Option<String>| async move {
                            let begin = match previous {
                                Some(country) => by_country.subspace(&(country,)).range().1,
                                None => by_country.range().0,
                            };
                            let opt = RangeOption {
                                limit: Some(1),
                                ..RangeOption::from((begin, by_country.range().1))
                            };
                            let first = trx.get_range(&opt, 1, false).await?;
                            match first.first() {
                                Some(kv) => {
                                    let (country, _): (String, i64) =
                                        by_country
                                            .unpack(kv.key())
                                            .map_err(FdbBindingError::PackError)?;
                                    Ok(Some(country))
                                }
                                None => Ok(None),
                            }
                        },
                    )?;
                    drain(&mut cursor).await
                }
            })
            .await?;
        println!("  {found:?}, stopped by {reason:?}");
        if reason.is_source_exhausted() {
            break;
        }
        token = next.to_bytes();
    }

    clear(&db, &by_country).await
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
