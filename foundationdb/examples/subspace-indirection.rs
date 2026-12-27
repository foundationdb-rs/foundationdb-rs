//! The [Subspace Indirection design recipe](https://apple.github.io/foundationdb/subspace-indirection.html):
//! replace a whole data set at once, even when writing the replacement takes
//! more than one transaction.
//!
//! A transaction can last at most five seconds, so a bulk load or a rebuild of
//! a large data set spans many transactions, and readers must not see it half
//! done. So the data does not live at a fixed prefix: a [`Workspace`] keeps it
//! in the directory `current` under its own directory, and builds the
//! replacement in a sibling directory `new`. Once `new` is complete, one
//! transaction removes `current` and moves `new` in its place. A move only
//! rewrites the directory layer's metadata, so the swap is small however large
//! the data set is, and a reader who opens `current` sees the old data or the
//! new data, never a mix.
//!
//! The directories are `(.., "current")` and `(.., "new")`, as in the official
//! Python and Java recipes, so a workspace made by one of them opens here.
//! Python swaps when a `with` block ends; here [`Workspace::rebuild`] takes the
//! filling as an async closure, and [`Workspace::start`] and
//! [`Workspace::swap`] do the same in steps.
//!
//! Two additions over the official recipes, for the "multiple clients"
//! extension they describe:
//!
//! - `start` removes a `new` left by an earlier replacement, so each
//!   replacement gets a fresh prefix: a writer of an abandoned replacement
//!   that is still running writes where nobody reads.
//! - `swap` checks that `new` is still the replacement it was given, and fails
//!   with [`Superseded`] otherwise, instead of swapping in someone else's
//!   half-written data.
//!
//! Readers open `current` again in every transaction ([`Workspace::current`]):
//! a prefix kept from an earlier transaction may belong to a directory that a
//! swap has removed since.

use foundationdb::directory::{
    Directory, DirectoryError, DirectoryLayer, DirectoryOutput, DirectorySubspace,
};
use foundationdb::tuple::Subspace;
use foundationdb::{Database, FdbBindingError, RangeOption, Transaction};
use futures::TryStreamExt;
use std::fmt;

const CURRENT: &str = "current";
const NEW: &str = "new";

/// `swap` was given a replacement that is no longer the pending one: another
/// replacement started since, or this one was already swapped in.
#[derive(Debug)]
struct Superseded;

impl fmt::Display for Superseded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the replacement was superseded")
    }
}

impl std::error::Error for Superseded {}

/// A data set under one directory that can be replaced at once. It owns the
/// directories `current` and `new` under that directory.
struct Workspace {
    dir: DirectoryOutput,
}

impl Workspace {
    /// A workspace in the directory `dir`.
    fn new(dir: DirectoryOutput) -> Self {
        Self { dir }
    }

    /// The directory that holds the data, created empty the first time.
    async fn current(&self, trx: &Transaction) -> Result<DirectorySubspace, FdbBindingError> {
        let current = self
            .dir
            .create_or_open(trx, &[CURRENT.to_string()], None, None)
            .await?;
        as_subspace(current)
    }

    /// Start a replacement: an empty `new` directory to fill, in as many
    /// transactions as it takes. A `new` left by an earlier replacement,
    /// finished or not, is removed first.
    async fn start(&self, trx: &Transaction) -> Result<DirectorySubspace, FdbBindingError> {
        let path = [NEW.to_string()];
        self.dir.remove_if_exists(trx, &path).await?;
        let next = self.dir.create(trx, &path, None, None).await?;
        as_subspace(next)
    }

    /// Put the replacement `next`, which [`start`](Self::start) returned, in
    /// place of the data: remove `current` and its contents, and move `new` to
    /// `current`. Returns the new `current`, which has the prefix of `next`.
    ///
    /// Fails with [`Superseded`], and changes nothing, when `new` is no longer
    /// `next`.
    async fn swap(
        &self,
        trx: &Transaction,
        next: &DirectorySubspace,
    ) -> Result<DirectorySubspace, FdbBindingError> {
        let new_path = [NEW.to_string()];
        let current_path = [CURRENT.to_string()];
        let pending = match self.dir.open(trx, &new_path, None, false).await {
            Ok(pending) => pending,
            Err(DirectoryError::DirectoryDoesNotExists) => return Err(superseded()),
            Err(e) => return Err(e.into()),
        };
        if pending.bytes()? != next.bytes() {
            return Err(superseded());
        }
        self.dir.remove_if_exists(trx, &current_path).await?;
        let current = self.dir.move_to(trx, &new_path, &current_path).await?;
        as_subspace(current)
    }

    /// Replace the data with what `fill` writes: `start` in one transaction,
    /// `fill(next)`, then `swap` in another. `fill` runs its own transactions,
    /// as many as it needs. When it fails, nothing is swapped and the data
    /// stays as it was. Returns the new `current`.
    async fn rebuild<F>(&self, db: &Database, fill: F) -> Result<DirectorySubspace, FdbBindingError>
    where
        F: AsyncFnOnce(&DirectorySubspace) -> Result<(), FdbBindingError>,
    {
        let next = db
            .run(|trx, _maybe_committed| async move { self.start(&trx).await })
            .await?;
        fill(&next).await?;
        let next = &next;
        db.run(|trx, _maybe_committed| async move { self.swap(&trx, next).await })
            .await
    }
}

fn as_subspace(dir: DirectoryOutput) -> Result<DirectorySubspace, FdbBindingError> {
    match dir {
        DirectoryOutput::DirectorySubspace(subspace) => Ok(subspace),
        DirectoryOutput::DirectoryPartition(_) => {
            Err(DirectoryError::CannotOpenDirectoryPartition.into())
        }
    }
}

fn superseded() -> FdbBindingError {
    FdbBindingError::CustomError(Box::new(Superseded))
}

/// Every `(id, name)` row of `subspace`.
async fn read_rows(
    trx: &Transaction,
    subspace: &DirectorySubspace,
) -> Result<Vec<(i64, String)>, FdbBindingError> {
    let kvs: Vec<_> = trx
        .get_ranges_keyvalues(RangeOption::from(subspace.range()), false)
        .try_collect()
        .await?;
    kvs.iter()
        .map(|kv| {
            let id: i64 = subspace
                .unpack(kv.key())
                .map_err(FdbBindingError::PackError)?;
            Ok((id, String::from_utf8_lossy(kv.value()).into_owned()))
        })
        .collect()
}

/// What a reader sees: the rows of `current`, opened in this transaction.
async fn read_current(
    db: &Database,
    workspace: &Workspace,
) -> Result<Vec<(i64, String)>, FdbBindingError> {
    db.run(|trx, _maybe_committed| async move {
        let current = workspace.current(&trx).await?;
        read_rows(&trx, &current).await
    })
    .await
}

#[tokio::main]
async fn main() -> Result<(), FdbBindingError> {
    foundationdb::boot().expect("failed to initialize FoundationDB");
    let db = Database::new(None)?;
    let db = &db;

    // A product catalog, kept in the directory ("subspace-indirection-example",).
    let root = DirectoryLayer::default();
    let root = &root;
    let path = ["subspace-indirection-example".to_string()];
    let path = &path;
    let workspace = db
        .run(|trx, _maybe_committed| async move {
            root.remove_if_exists(&trx, path).await?;
            Ok::<_, FdbBindingError>(Workspace::new(
                root.create_or_open(&trx, path, None, None).await?,
            ))
        })
        .await?;
    let workspace = &workspace;

    db.run(|trx, _maybe_committed| async move {
        let current = workspace.current(&trx).await?;
        trx.set(&current.pack(&1), b"teapot");
        trx.set(&current.pack(&2), b"kettle");
        Ok::<_, FdbBindingError>(())
    })
    .await?;
    let old = read_current(db, workspace).await?;
    println!("catalog: {old:?}");

    // Rebuild the catalog in batches, one transaction per batch, as a bulk
    // load too large for one transaction would. Readers see the old catalog
    // until the swap.
    let current = workspace
        .rebuild(db, async |next: &DirectorySubspace| {
            for batch in 0..5i64 {
                db.run(|trx, _maybe_committed| async move {
                    for id in batch * 10..(batch + 1) * 10 {
                        trx.set(&next.pack(&id), format!("product {id}").as_bytes());
                    }
                    Ok::<_, FdbBindingError>(())
                })
                .await?;
                assert_eq!(read_current(db, workspace).await?, old);
            }
            Ok(())
        })
        .await?;
    let rows = read_current(db, workspace).await?;
    println!(
        "catalog after the rebuild: {} products, from {:?} to {:?}",
        rows.len(),
        rows.first(),
        rows.last()
    );
    assert_eq!(rows.len(), 50);
    assert_eq!(rows[0], (0, "product 0".to_string()));

    // The old catalog's data went with its directory.
    let current = &current;
    let leftovers = db
        .run(|trx, _maybe_committed| async move {
            let everything = Subspace::from_bytes(workspace.dir.bytes()?.to_vec());
            let all: Vec<_> = trx
                .get_ranges_keyvalues(RangeOption::from(everything.range()), false)
                .try_collect()
                .await?;
            Ok::<_, FdbBindingError>(
                all.iter()
                    .filter(|kv| !current.is_start_of(kv.key()))
                    .count(),
            )
        })
        .await?;
    assert_eq!(leftovers, 0);

    // Two clients start a replacement: the second start removes the first
    // one's `new`, so the first can no longer swap its data in.
    let first = db
        .run(|trx, _maybe_committed| async move { workspace.start(&trx).await })
        .await?;
    let second = db
        .run(|trx, _maybe_committed| async move { workspace.start(&trx).await })
        .await?;
    let first = &first;
    let refused = db
        .run(|trx, _maybe_committed| async move { workspace.swap(&trx, first).await })
        .await;
    match refused {
        Err(FdbBindingError::CustomError(e)) if e.is::<Superseded>() => {
            println!("the first replacement was refused: {e}")
        }
        other => panic!("expected Superseded, got {other:?}"),
    }
    let second = &second;
    db.run(|trx, _maybe_committed| async move { workspace.swap(&trx, second).await })
        .await?;
    assert_eq!(read_current(db, workspace).await?, vec![]);
    println!("the second replacement, empty, is now the catalog");

    db.run(|trx, _maybe_committed| async move {
        root.remove(&trx, path).await?;
        Ok::<_, FdbBindingError>(())
    })
    .await?;
    Ok(())
}
