//! [`Concat`]: one cursor, then another.
//!
//! The continuation says which half the scan is in, and the position in it.
//! The second cursor is only built once the first one is exhausted, from the
//! builder given to [`Concat::new`].
//!
//! The data: a feed where pinned posts `pinned/(id)` come before the recent
//! ones `recent/(time)`, newest first. Four posts per page.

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
    let root = Subspace::from("cursor_concat_example");
    let (pinned, recent) = (root.subspace(&("pinned",)), root.subspace(&("recent",)));
    db.run(|trx, _| {
        let (root, pinned, recent) = (&root, &pinned, &recent);
        async move {
            let (begin, end) = root.range();
            trx.clear_range(&begin, &end);
            for id in [3i64, 17] {
                trx.set(&pinned.pack(&(id,)), format!("pinned post {id}").as_bytes());
            }
            for time in 100..110i64 {
                trx.set(&recent.pack(&(time,)), format!("post at {time}").as_bytes());
            }
            Ok::<_, FdbBindingError>(())
        }
    })
    .await?;

    println!("The feed, 4 posts per page:");
    let mut token = Continuation::Start.to_bytes();
    loop {
        let (posts, reason, next) = db
            .run(|trx, _| {
                let (token, pinned, recent) = (&token, &pinned, &recent);
                async move {
                    let trx = &*trx;
                    let mut cursor = Concat::new(
                        &Continuation::from_bytes(token)?,
                        |c| {
                            Ok(KeyValueCursor::builder(pinned)
                                .continuation(c.clone())
                                .build(trx)?)
                        },
                        |c| {
                            Ok(KeyValueCursor::builder(recent)
                                .continuation(c.clone())
                                .reverse(true)
                                .build(trx)?)
                        },
                    )?
                    .map(|kv: FdbValue| String::from_utf8_lossy(kv.value()).into_owned())
                    .limit_rows(4);
                    drain(&mut cursor).await
                }
            })
            .await?;
        println!("  {posts:?}, stopped by {reason:?}");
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
