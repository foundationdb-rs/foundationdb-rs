//! [`FlatMap`]: for every item of an outer cursor, the items of an inner
//! cursor built from it, like a nested loop join.
//!
//! The continuation holds the position in the outer cursor and in the inner
//! one, so a page can stop in the middle of the inner rows of an outer item.
//! The `identity` closure names an outer item in the token: on resume, the
//! flat map finds the outer item again and continues its inner cursor, even if
//! rows were added or removed in between.
//!
//! The data: customers `customers/(id) = name` and their orders
//! `orders/(customer, order) = amount`. The query: every order of every
//! customer, 3 orders per page.

use foundationdb::cursor::*;
use foundationdb::future::FdbValue;
use foundationdb::tuple::{Subspace, pack, unpack};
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
    let root = Subspace::from("cursor_flat_map_example");
    let (customers, orders) = (root.subspace(&("customers",)), root.subspace(&("orders",)));
    db.run(|trx, _| {
        let (root, customers, orders) = (&root, &customers, &orders);
        async move {
            let (begin, end) = root.range();
            trx.clear_range(&begin, &end);
            for (id, name) in [(1i64, "Ada"), (2, "Grace"), (3, "Linus")] {
                trx.set(&customers.pack(&(id,)), name.as_bytes());
                // Grace has no order: an outer item with an empty inner cursor.
                let count = if id == 2 { 0 } else { id + 2 };
                for order in 0..count {
                    trx.set(&orders.pack(&(id, order)), &pack(&(order * 10 + id)));
                }
            }
            Ok::<_, FdbBindingError>(())
        }
    })
    .await?;

    println!("Every order of every customer, 3 per page:");
    let mut token = Continuation::Start.to_bytes();
    loop {
        let (rows, reason, next) = db
            .run(|trx, _| {
                let (token, customers, orders) = (&token, &customers, &orders);
                async move {
                    let trx = &*trx;
                    let mut cursor = FlatMap::new(
                        &Continuation::from_bytes(token)?,
                        |c| {
                            Ok(KeyValueCursor::builder(customers)
                                .continuation(c.clone())
                                .build(trx)?)
                        },
                        // The outer key names the customer in the token.
                        |customer: &FdbValue| customer.key().to_vec(),
                        |customer: FdbValue, c: &Continuation| {
                            let (id,): (i64,) = customers
                                .unpack(customer.key())
                                .map_err(FdbBindingError::PackError)?;
                            let name = String::from_utf8_lossy(customer.value()).into_owned();
                            Ok(KeyValueCursor::builder(&orders.subspace(&(id,)))
                                .continuation(c.clone())
                                .build(trx)?
                                .map(move |order: FdbValue| {
                                    let amount = unpack::<i64>(order.value()).unwrap_or(-1);
                                    (name.clone(), amount)
                                }))
                        },
                    )?
                    .limit_rows(3);
                    drain(&mut cursor).await
                }
            })
            .await?;
        println!(
            "  {rows:?}, stopped by {reason:?}, token of {} bytes",
            next.to_bytes().len()
        );
        if reason.is_source_exhausted() {
            break;
        }
        token = next.to_bytes();
    }

    clear(&db, &root).await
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
