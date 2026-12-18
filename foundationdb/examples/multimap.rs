//! The [Multimaps design recipe](https://apple.github.io/foundationdb/multimaps.html):
//! each key maps to a multiset of values, so a value can be added to a key
//! more than once and the multimap remembers how many times.
//!
//! Each `(key, value)` pair is one FoundationDB key, `subspace / key / value`
//! (tuple-encoded), whose FoundationDB value is how many times the value was
//! added, a 64-bit little-endian integer. This is the layout of the official
//! Python recipe.
//!
//! - `add` is an atomic `Add` mutation: it reads nothing, so concurrent adds,
//!   even of the same pair, never conflict.
//! - `remove` reads the count, then decrements it, or clears the pair when it
//!   reaches zero, so no pair is ever stored with a zero count.
//! - The values of one key are contiguous: listing them is one range read.

use foundationdb::options::MutationType;
use foundationdb::tuple::{Subspace, TuplePack, TupleUnpack};
use foundationdb::{Database, FdbBindingError, RangeOption, Transaction};
use futures::TryStreamExt;

/// A multimap stored in its own subspace.
struct Multimap {
    subspace: Subspace,
}

impl Multimap {
    fn new(subspace: Subspace) -> Self {
        Self { subspace }
    }

    fn pair_key<K: TuplePack, V: TuplePack>(&self, key: &K, value: &V) -> Vec<u8> {
        self.subspace.subspace(key).pack(value)
    }

    /// Add `value` once to the values of `key`. Reads nothing.
    fn add<K: TuplePack, V: TuplePack>(&self, trx: &Transaction, key: &K, value: &V) {
        trx.atomic_op(
            &self.pair_key(key, value),
            &1i64.to_le_bytes(),
            MutationType::Add,
        );
    }

    /// Remove `value` once from the values of `key`, returning whether it was
    /// present. The pair is cleared when its count reaches zero.
    async fn remove<K: TuplePack, V: TuplePack>(
        &self,
        trx: &Transaction,
        key: &K,
        value: &V,
    ) -> Result<bool, FdbBindingError> {
        let pair_key = self.pair_key(key, value);
        match trx.get(&pair_key, false).await? {
            None => Ok(false),
            Some(count) => {
                if decode_count(&count) > 1 {
                    trx.atomic_op(&pair_key, &(-1i64).to_le_bytes(), MutationType::Add);
                } else {
                    trx.clear(&pair_key);
                }
                Ok(true)
            }
        }
    }

    /// Whether `value` is among the values of `key`.
    async fn contains<K: TuplePack, V: TuplePack>(
        &self,
        trx: &Transaction,
        key: &K,
        value: &V,
    ) -> Result<bool, FdbBindingError> {
        Ok(trx.get(&self.pair_key(key, value), false).await?.is_some())
    }

    /// The distinct values of `key`, in tuple order, each with its count.
    async fn get_counts<K, V>(
        &self,
        trx: &Transaction,
        key: &K,
    ) -> Result<Vec<(V, i64)>, FdbBindingError>
    where
        K: TuplePack,
        V: for<'de> TupleUnpack<'de>,
    {
        let key_subspace = self.subspace.subspace(key);
        let kvs: Vec<_> = trx
            .get_ranges_keyvalues(RangeOption::from(key_subspace.range()), false)
            .try_collect()
            .await?;
        kvs.iter()
            .map(|kv| {
                let value = key_subspace
                    .unpack::<V>(kv.key())
                    .map_err(FdbBindingError::PackError)?;
                Ok((value, decode_count(kv.value())))
            })
            .collect()
    }
}

/// Decode a count written by atomic adds: a little-endian integer of at most
/// 8 bytes (atomic add zero-extends shorter operands).
fn decode_count(bytes: &[u8]) -> i64 {
    let mut buf = [0u8; 8];
    let len = bytes.len().min(8);
    buf[..len].copy_from_slice(&bytes[..len]);
    i64::from_le_bytes(buf)
}

#[tokio::main]
async fn main() -> Result<(), FdbBindingError> {
    foundationdb::boot().expect("failed to initialize FoundationDB");
    let db = Database::new(None)?;

    // Tags of each article: the key is an article id, the values are tags.
    let tags = Multimap::new(Subspace::all().subspace(&"multimap-example"));
    let tags = &tags;

    db.run(|trx, _maybe_committed| async move {
        trx.clear_subspace_range(&tags.subspace);
        tags.add(&trx, &42, &"rust");
        tags.add(&trx, &42, &"database");
        tags.add(&trx, &42, &"rust");
        tags.add(&trx, &7, &"cooking");
        Ok::<_, FdbBindingError>(())
    })
    .await?;

    let counts: Vec<(String, i64)> = db
        .run(|trx, _maybe_committed| async move { tags.get_counts(&trx, &42).await })
        .await?;
    println!("tags of article 42: {counts:?}");
    assert_eq!(
        counts,
        vec![("database".to_string(), 1), ("rust".to_string(), 2)]
    );

    // Removing "rust" once decrements it, removing it again clears the pair.
    let (first, second, third, still_there) = db
        .run(|trx, _maybe_committed| async move {
            Ok::<_, FdbBindingError>((
                tags.remove(&trx, &42, &"rust").await?,
                tags.remove(&trx, &42, &"rust").await?,
                tags.remove(&trx, &42, &"rust").await?,
                tags.contains(&trx, &42, &"rust").await?,
            ))
        })
        .await?;
    assert_eq!(
        (first, second, third, still_there),
        (true, true, false, false)
    );

    let counts: Vec<(String, i64)> = db
        .run(|trx, _maybe_committed| async move { tags.get_counts(&trx, &42).await })
        .await?;
    println!("tags of article 42 after removing \"rust\" twice: {counts:?}");
    assert_eq!(counts, vec![("database".to_string(), 1)]);

    Ok(())
}
