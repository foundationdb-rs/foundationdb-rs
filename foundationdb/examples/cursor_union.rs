//! [`Union`]: the ordered merge of several cursors, each key once.
//!
//! The children must return their items in the order of the merge key. The
//! union returns every key once, with the item of the first child that has
//! it. Its continuation holds the position of every child, so a page can stop
//! anywhere (here, after 4 ids) and the next one resumes every child exactly.
//!
//! The data: a tag index `by_tag/(tag, id) = pack(id)`. The query: the
//! articles tagged `rust` OR `database` OR `async`, in id order.

use foundationdb::cursor::*;
use foundationdb::future::FdbValue;
use foundationdb::tuple::{Subspace, pack, unpack};
use foundationdb::*;

/// The tags, and which article ids carry them.
const TAGS: [(&str, i64); 3] = [("rust", 2), ("database", 3), ("async", 5)];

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

/// One page of the articles tagged with every tag of `tags` (Union),
/// resumed at `token`.
async fn page(
    db: &Database,
    by_tag: &Subspace,
    tags: &[&str],
    token: &[u8],
) -> Result<(Vec<i64>, NoNextReason, Continuation), FdbBindingError> {
    db.run(|trx, _| async move {
        let trx = &*trx;
        let mut cursor = Union::new(
            &Continuation::from_bytes(token)?,
            tags.len(),
            // Child `i` reads the index of tag `i`, from its own continuation.
            |i, c| {
                Ok(KeyValueCursor::builder(&by_tag.subspace(&(tags[i],)))
                    .continuation(c.clone())
                    .build(trx)?)
            },
            // The children are ordered by this key, and so is the result.
            |kv: &FdbValue| kv.value().to_vec(),
        )?
        .map(|kv: FdbValue| unpack::<i64>(kv.value()))
        .limit_rows(4);
        let (ids, reason, next) = drain(&mut cursor).await?;
        let ids = ids
            .into_iter()
            .collect::<Result<_, _>>()
            .map_err(FdbBindingError::PackError)?;
        Ok::<_, FdbBindingError>((ids, reason, next))
    })
    .await
}

async fn run_example() -> Result<(), FdbBindingError> {
    let db = Database::default()?;
    let root = Subspace::from("cursor_union_example");
    let by_tag = root.subspace(&("by_tag",));
    db.run(|trx, _| {
        let (root, by_tag) = (&root, &by_tag);
        async move {
            let (begin, end) = root.range();
            trx.clear_range(&begin, &end);
            for id in 0..30i64 {
                for tag in TAGS {
                    if id % tag.1 == 0 {
                        // The value is the packed id: it sorts like the id.
                        trx.set(&by_tag.pack(&(tag.0, id)), &pack(&id));
                    }
                }
            }
            Ok::<_, FdbBindingError>(())
        }
    })
    .await?;

    let tags = ["rust", "database", "async"];
    println!("Articles tagged rust, database or async, 4 per page:");
    let mut token = Continuation::Start.to_bytes();
    loop {
        let (ids, reason, next) = page(&db, &by_tag, &tags, &token).await?;
        println!("  {ids:?}, stopped by {reason:?}");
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
