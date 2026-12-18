//! Combining cursors: an index intersection followed by a record lookup,
//! served as pages with resume tokens.
//!
//! The data model:
//!
//! * `users/(id, field) = value`: a record spread over several keys,
//! * `by_city/(city, id) = pack(id)` and `by_decade/(decade, id) = pack(id)`:
//!   two indexes, each ordered by `id` within one value.
//!
//! The query "users of Paris in their thirties" is the ordered
//! [`Intersection`] of two index ranges, on the id; every match is then
//! expanded into the fields of its record with a [`FlatMap`]. The result is
//! served the way an API would: pages of a few rows, one transaction per page,
//! and an opaque token to get the next page. A page can end in the middle of a
//! record: the token holds the position in both indexes *and* in the record.

use foundationdb::cursor::*;
use foundationdb::tuple::{Subspace, pack, unpack};
use foundationdb::*;

struct Model {
    root: Subspace,
    users: Subspace,
    by_city: Subspace,
    by_decade: Subspace,
}

const CITIES: [&str; 3] = ["Paris", "Lyon", "Nantes"];

async fn setup(db: &Database, m: &Model) -> Result<(), FdbBindingError> {
    db.run(|trx, _| async move {
        let (begin, end) = m.root.range();
        trx.clear_range(&begin, &end);
        for id in 0..60i64 {
            let city = CITIES[(id % 3) as usize];
            let age = 20 + (id * 7) % 40;
            trx.set(
                &m.users.pack(&(id, "name")),
                format!("user {id}").as_bytes(),
            );
            trx.set(&m.users.pack(&(id, "city")), city.as_bytes());
            trx.set(&m.users.pack(&(id, "age")), age.to_string().as_bytes());
            trx.set(&m.by_city.pack(&(city, id)), &pack(&id));
            trx.set(&m.by_decade.pack(&(age / 10, id)), &pack(&id));
        }
        Ok::<_, FdbBindingError>(())
    })
    .await
}

/// One page of the query, starting at `token`.
async fn page(
    db: &Database,
    m: &Model,
    token: &[u8],
    rows: usize,
) -> Result<(Vec<(i64, String, String)>, Option<Vec<u8>>), FdbBindingError> {
    db.run(|trx, _| async move {
        let trx = &*trx;
        let continuation = Continuation::from_bytes(token)?;
        let indexes = [m.by_city.subspace(&("Paris",)), m.by_decade.subspace(&(3,))];

        let matches = |c: &Continuation| {
            Intersection::new(
                c,
                indexes.len(),
                |i, c| {
                    Ok(KeyValueCursor::builder(&indexes[i])
                        .continuation(c.clone())
                        .snapshot(true)
                        .build(trx)?)
                },
                // Both indexes store the packed id as value, which sorts like
                // the id.
                |kv| kv.value().to_vec(),
            )
        };
        let fields = |entry: future::FdbValue, c: &Continuation| {
            let id: i64 = unpack(entry.value()).map_err(FdbBindingError::PackError)?;
            Ok(KeyValueCursor::builder(&m.users.subspace(&(id,)))
                .continuation(c.clone())
                .build(trx)?)
        };
        let mut cursor = FlatMap::new(&continuation, matches, fields)?.limit_rows(rows);

        let mut out = Vec::new();
        loop {
            match cursor.next().await? {
                CursorResult::Next { value, .. } => {
                    let (id, field): (i64, String) = m
                        .users
                        .unpack(value.key())
                        .map_err(FdbBindingError::PackError)?;
                    out.push((id, field, String::from_utf8_lossy(value.value()).into()));
                }
                CursorResult::Stop {
                    reason,
                    continuation,
                } => {
                    let next = match reason {
                        NoNextReason::SourceExhausted => None,
                        _ => Some(continuation.to_bytes()),
                    };
                    return Ok::<_, FdbBindingError>((out, next));
                }
            }
        }
    })
    .await
}

async fn run_example() -> Result<(), FdbBindingError> {
    let db = Database::default()?;
    let root = Subspace::from("cursor_index_example");
    let m = Model {
        users: root.subspace(&("users",)),
        by_city: root.subspace(&("by_city",)),
        by_decade: root.subspace(&("by_decade",)),
        root,
    };
    setup(&db, &m).await?;

    println!("Users of Paris in their thirties, 4 fields per page:");
    let mut token = Some(Continuation::Start.to_bytes());
    let mut pages = 0;
    while let Some(current) = token {
        let (rows, next) = page(&db, &m, &current, 4).await?;
        pages += 1;
        println!(
            "  page {pages} (token of {} bytes): {rows:?}",
            current.len()
        );
        token = next;
    }

    db.run(|trx, _| {
        let root = &m.root;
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
