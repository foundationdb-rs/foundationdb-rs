//! The [Vector design recipe](https://apple.github.io/foundationdb/vector.html):
//! an array stored one element per key, with efficient random reads and
//! writes, appends, scans and truncation.
//!
//! Element `i` is the FoundationDB key `subspace / i` (tuple-encoded), whose
//! value is the element packed as a one-element tuple. Tuple integers sort
//! numerically, so the elements sit in index order: reading one element is one
//! read, scanning the vector is one range read and truncating it is one range
//! clear.
//!
//! The vector is sparse, like the Python vector layer
//! (`layers/containers/vector.py` in apple/foundationdb) whose operations it
//! follows: an element that holds the vector's default value may have no key
//! at all, and reads give the default for it. The size is the index of the
//! last key plus one, so the last element always has a key, even when it holds
//! the default. Growing the vector by a million elements writes one key.
//!
//! - `set` only writes, so concurrent sets never conflict.
//! - `push`, `pop`, `resize` and `swap` read the end of the vector, so two of
//!   them running at once conflict and the retry loop of `Database::run`
//!   serializes them.

use std::fmt;
use std::ops::Range;

use foundationdb::tuple::{Subspace, TuplePack, TupleUnpack, pack, unpack};
use foundationdb::{Database, FdbBindingError, RangeOption, Transaction};
use futures::TryStreamExt;

/// The error of an operation given an index outside the vector.
#[derive(Debug)]
struct OutOfRange {
    index: u64,
}

impl fmt::Display for OutOfRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "index {} is out of range", self.index)
    }
}

impl std::error::Error for OutOfRange {}

fn out_of_range(index: u64) -> FdbBindingError {
    FdbBindingError::CustomError(Box::new(OutOfRange { index }))
}

/// A vector stored in its own subspace, which nothing else should write to.
struct Vector<T> {
    subspace: Subspace,
    default: T,
}

impl<T> Vector<T>
where
    T: TuplePack + for<'de> TupleUnpack<'de> + Clone,
{
    /// A vector whose missing elements read as `default`.
    fn new(subspace: Subspace, default: T) -> Self {
        Self { subspace, default }
    }

    /// The number of elements, sparse ones included. Reads one key.
    async fn size(&self, trx: &Transaction) -> Result<u64, FdbBindingError> {
        match self.last_keys(trx, 1).await?.first() {
            None => Ok(0),
            // `set` refuses `u64::MAX`, so this cannot overflow.
            Some((index, _)) => Ok(index + 1),
        }
    }

    /// Whether the vector has no elements.
    async fn is_empty(&self, trx: &Transaction) -> Result<bool, FdbBindingError> {
        Ok(self.size(trx).await? == 0)
    }

    /// The element at `index`, the default when it has no key. Fails with
    /// [`OutOfRange`] when `index` is not below the size. One range read of
    /// one key.
    async fn get(&self, trx: &Transaction, index: u64) -> Result<T, FdbBindingError> {
        // The first key at or after `index`: `index` itself, or a later
        // element, which means `index` is inside the vector but sparse. No key
        // at all means `index` is past the end.
        let (_, end) = self.subspace.range();
        let opt = RangeOption {
            limit: Some(1),
            ..RangeOption::from(self.key(index)..end)
        };
        let kvs = trx.get_range(&opt, 1, false).await?;
        match kvs.first() {
            None => Err(out_of_range(index)),
            Some(kv) if self.index_of(kv.key())? == index => self.value_of(kv.value()),
            Some(_) => Ok(self.default.clone()),
        }
    }

    /// The first element, or `None` when the vector is empty.
    async fn front(&self, trx: &Transaction) -> Result<Option<T>, FdbBindingError> {
        if self.is_empty(trx).await? {
            return Ok(None);
        }
        self.get(trx, 0).await.map(Some)
    }

    /// The last element, or `None` when the vector is empty. The last element
    /// always has a key.
    async fn back(&self, trx: &Transaction) -> Result<Option<T>, FdbBindingError> {
        match self.last_keys(trx, 1).await?.into_iter().next() {
            None => Ok(None),
            Some((_, value)) => self.value_of(&value).map(Some),
        }
    }

    /// The elements at `indices`, defaults filled in, cut at the size: a range
    /// ending past it (`0..u64::MAX`) reads to the end. One range read.
    async fn get_range(
        &self,
        trx: &Transaction,
        indices: Range<u64>,
    ) -> Result<Vec<T>, FdbBindingError> {
        let stop = indices.end.min(self.size(trx).await?);
        if indices.start >= stop {
            return Ok(Vec::new());
        }
        let kvs: Vec<_> = trx
            .get_ranges_keyvalues(
                RangeOption::from(self.key(indices.start)..self.key(stop)),
                false,
            )
            .try_collect()
            .await?;
        let mut out = Vec::new();
        let mut next = indices.start;
        for kv in &kvs {
            let index = self.index_of(kv.key())?;
            for _ in next..index {
                out.push(self.default.clone());
            }
            out.push(self.value_of(kv.value())?);
            next = index + 1;
        }
        for _ in next..stop {
            out.push(self.default.clone());
        }
        Ok(out)
    }

    /// Set the element at `index`, growing the vector when `index` is at or
    /// past the size: the elements in between read as the default. Only
    /// writes. Fails with [`OutOfRange`] for `u64::MAX`, whose size would not
    /// fit in a `u64`.
    fn set(&self, trx: &Transaction, index: u64, value: &T) -> Result<(), FdbBindingError> {
        if index == u64::MAX {
            return Err(out_of_range(index));
        }
        trx.set(&self.key(index), &pack(&(value,)));
        Ok(())
    }

    /// Add `value` at the end.
    async fn push(&self, trx: &Transaction, value: &T) -> Result<(), FdbBindingError> {
        let size = self.size(trx).await?;
        self.set(trx, size, value)
    }

    /// Remove the last element and return it, or `None` when the vector is
    /// empty. When the element before it has no key, it gets one holding the
    /// default, so that the size shrinks by exactly one.
    async fn pop(&self, trx: &Transaction) -> Result<Option<T>, FdbBindingError> {
        let last_two = self.last_keys(trx, 2).await?;
        let Some((last, value)) = last_two.first() else {
            return Ok(None);
        };
        let previous_has_key = last_two.get(1).is_some_and(|(i, _)| i + 1 == *last);
        if *last > 0 && !previous_has_key {
            trx.set(&self.key(last - 1), &self.packed_default());
        }
        trx.clear(&self.key(*last));
        self.value_of(value).map(Some)
    }

    /// Exchange the elements at `i` and `j`. Fails with [`OutOfRange`] when
    /// either is not below the size. The last element keeps a key, holding
    /// the default when a sparse element moves there.
    async fn swap(&self, trx: &Transaction, i: u64, j: u64) -> Result<(), FdbBindingError> {
        let size = self.size(trx).await?;
        if let Some(index) = [i, j].into_iter().find(|&index| index >= size) {
            return Err(out_of_range(index));
        }
        if i == j {
            return Ok(());
        }
        let (key_i, key_j) = (self.key(i), self.key(j));
        let (value_i, value_j) =
            futures::try_join!(trx.get(&key_i, false), trx.get(&key_j, false))?;
        let is_last = |index: u64| index + 1 == size;
        self.put_or_drop(trx, &key_i, value_j.as_deref(), is_last(i));
        self.put_or_drop(trx, &key_j, value_i.as_deref(), is_last(j));
        Ok(())
    }

    /// Grow or shrink the vector to `len` elements. New elements read as the
    /// default: growing writes one key, shrinking clears one range.
    async fn resize(&self, trx: &Transaction, len: u64) -> Result<(), FdbBindingError> {
        let size = self.size(trx).await?;
        if len == size {
            return Ok(());
        }
        if len == 0 {
            self.clear(trx);
            return Ok(());
        }
        let last_key = self.key(len - 1);
        if len < size {
            // Clear from the new end, then make sure the new last element has
            // a key.
            let (_, end) = self.subspace.range();
            trx.clear_range(&self.key(len), &end);
            if trx.get(&last_key, false).await?.is_none() {
                trx.set(&last_key, &self.packed_default());
            }
        } else {
            trx.set(&last_key, &self.packed_default());
        }
        Ok(())
    }

    /// Remove every element.
    fn clear(&self, trx: &Transaction) {
        trx.clear_subspace_range(&self.subspace);
    }

    /// Write `value` at `key`. When there is none, the element becomes
    /// sparse, unless it is the last one, which must keep a key: it then holds
    /// the default.
    fn put_or_drop(&self, trx: &Transaction, key: &[u8], value: Option<&[u8]>, is_last: bool) {
        match value {
            Some(value) => trx.set(key, value),
            None if is_last => trx.set(key, &self.packed_default()),
            None => trx.clear(key),
        }
    }

    /// Up to `n` keys from the end of the vector, last first, as (index,
    /// value) pairs.
    async fn last_keys(
        &self,
        trx: &Transaction,
        n: usize,
    ) -> Result<Vec<(u64, Vec<u8>)>, FdbBindingError> {
        let opt = RangeOption {
            limit: Some(n),
            reverse: true,
            ..RangeOption::from(self.subspace.range())
        };
        let kvs = trx.get_range(&opt, 1, false).await?;
        kvs.iter()
            .map(|kv| Ok((self.index_of(kv.key())?, kv.value().to_vec())))
            .collect()
    }

    fn key(&self, index: u64) -> Vec<u8> {
        self.subspace.pack(&index)
    }

    /// The index of a key of the vector, failing when the key is not
    /// `subspace / i` with `i` a non-negative integer.
    fn index_of(&self, key: &[u8]) -> Result<u64, FdbBindingError> {
        self.subspace
            .unpack(key)
            .map_err(FdbBindingError::PackError)
    }

    /// The element of a value packed as a one-element tuple.
    fn value_of(&self, value: &[u8]) -> Result<T, FdbBindingError> {
        let (element,) = unpack::<(T,)>(value).map_err(FdbBindingError::PackError)?;
        Ok(element)
    }

    fn packed_default(&self) -> Vec<u8> {
        pack(&(&self.default,))
    }
}

#[tokio::main]
async fn main() -> Result<(), FdbBindingError> {
    foundationdb::boot().expect("failed to initialize FoundationDB");
    let db = Database::new(None)?;

    // A vector of strings whose missing elements read as "".
    let vector = Vector::new(Subspace::all().subspace(&"vector-example"), String::new());
    let v = &vector;

    // Push three elements, then set one far past the end: the elements in
    // between are sparse and read as the default.
    db.run(|trx, _maybe_committed| async move {
        v.clear(&trx);
        for word in ["zero", "one", "two"] {
            v.push(&trx, &word.to_string()).await?;
        }
        v.set(&trx, 5, &"five".to_string())?;
        Ok::<_, FdbBindingError>(())
    })
    .await?;

    let (size, all, sparse, past_end) = db
        .run(|trx, _maybe_committed| async move {
            let past_end = matches!(
                v.get(&trx, 6).await,
                Err(FdbBindingError::CustomError(e)) if e.is::<OutOfRange>()
            );
            Ok::<_, FdbBindingError>((
                v.size(&trx).await?,
                v.get_range(&trx, 0..u64::MAX).await?,
                v.get(&trx, 4).await?,
                past_end,
            ))
        })
        .await?;
    println!("size {size}: {all:?}");
    assert_eq!(size, 6);
    assert_eq!(all, ["zero", "one", "two", "", "", "five"]);
    assert_eq!(sparse, "");
    assert!(past_end, "reading past the end is an error");

    // Pop the last element: the sparse element before it becomes the last
    // one, so it gets a key and the size shrinks by exactly one.
    let popped = db
        .run(|trx, _maybe_committed| async move { v.pop(&trx).await })
        .await?;
    assert_eq!(popped.as_deref(), Some("five"));

    // Swap the first and the last elements, then shrink to three elements.
    db.run(|trx, _maybe_committed| async move { v.swap(&trx, 0, 4).await })
        .await?;
    let (after_swap, front, back) = db
        .run(|trx, _maybe_committed| async move {
            Ok::<_, FdbBindingError>((
                v.get_range(&trx, 0..u64::MAX).await?,
                v.front(&trx).await?,
                v.back(&trx).await?,
            ))
        })
        .await?;
    println!("after pop and swap: {after_swap:?}");
    assert_eq!(after_swap, ["", "one", "two", "", "zero"]);
    assert_eq!(
        (front.as_deref(), back.as_deref()),
        (Some(""), Some("zero"))
    );

    db.run(|trx, _maybe_committed| async move { v.resize(&trx, 3).await })
        .await?;
    let truncated = db
        .run(|trx, _maybe_committed| async move { v.get_range(&trx, 0..u64::MAX).await })
        .await?;
    println!("after resize(3): {truncated:?}");
    assert_eq!(truncated, ["", "one", "two"]);

    // Growing writes a single key, however many elements it adds.
    let grown = db
        .run(|trx, _maybe_committed| async move {
            v.resize(&trx, 1_000_000).await?;
            Ok::<_, FdbBindingError>((v.size(&trx).await?, v.back(&trx).await?))
        })
        .await?;
    assert_eq!(grown, (1_000_000, Some(String::new())));

    db.run(|trx, _maybe_committed| async move {
        v.clear(&trx);
        Ok::<_, FdbBindingError>(())
    })
    .await?;
    let empty = db
        .run(|trx, _maybe_committed| async move { v.is_empty(&trx).await })
        .await?;
    assert!(empty);
    println!("cleared");

    Ok(())
}
