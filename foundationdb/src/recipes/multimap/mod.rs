// Copyright 2024 foundationdb-rs developers
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! # Multimap for FoundationDB
//!
//! A multimap associates each key with a multiset of values: a value can be
//! added to the same key more than once, and the multimap keeps how many times.
//! This is the [Multimaps design recipe](https://apple.github.io/foundationdb/multimaps.html)
//! of the official documentation.
//!
//! ## Data model
//!
//! Each `(key, value)` pair is stored in one FoundationDB key,
//! `subspace / key / value`, tuple-encoded. Its FoundationDB value is the
//! number of times the value was added, a 64-bit little-endian integer.
//!
//! - [`add`](Multimap::add) increments the count with an atomic
//!   [`Add`](crate::options::MutationType::Add) mutation: it reads nothing, so
//!   concurrent adds, even of the same pair, never conflict.
//! - [`remove`](Multimap::remove) reads the count, then decrements it, or
//!   clears the pair when its count reaches zero, so no pair is ever stored with
//!   a zero count.
//! - The values of one key are contiguous, so [`get`](Multimap::get) and
//!   [`get_counts`](Multimap::get_counts) are one range read.
//!
//! The layout is the one of the official recipe, so a multimap written by this
//! recipe is readable by the Python recipe on the same subspace, and the other
//! way around, as long as both encode keys and values the same way.
//!
//! ## Example
//!
//! ```rust,no_run
//! # async fn example(db: &foundationdb::Database) -> Result<(), foundationdb::recipes::multimap::MultimapError> {
//! use foundationdb::{recipes::multimap::{Multimap, MultimapError}, tuple::Subspace};
//!
//! // Tags of each article: the key is an article id, the values are tags.
//! let tags: Multimap<u64, String> = Multimap::new(Subspace::all().subspace(&"tags"));
//!
//! let tags_ref = &tags;
//! let article_tags = db
//!     .run(|txn, _| async move {
//!         tags_ref.add(&txn, &42, &"rust".to_string());
//!         tags_ref.add(&txn, &42, &"database".to_string());
//!         tags_ref.add(&txn, &42, &"rust".to_string());
//!         // Values come back in tuple order, each with its count.
//!         tags_ref.get_counts(&txn, &42).await
//!     })
//!     .await?;
//! assert_eq!(
//!     article_tags,
//!     vec![("database".to_string(), 1), ("rust".to_string(), 2)]
//! );
//! # Ok(())
//! # }
//! ```

mod errors;

pub use errors::{MultimapError, Result};

use crate::{
    RangeOption, Transaction,
    options::MutationType,
    tuple::{Subspace, TuplePack, TupleUnpack},
};
use futures::TryStreamExt;
use std::{fmt, marker::PhantomData};

/// A multimap backed by FoundationDB, from keys `K` to multisets of values `V`
///
/// Keys and values are tuple-encoded. `K` can be any [`TuplePack`] type,
/// tuples included. `V` is decoded back by [`get`](Multimap::get) and
/// [`get_counts`](Multimap::get_counts).
///
/// Every operation takes a [`Transaction`], so it composes with other reads
/// and writes in the same transaction, and with the retry loop of
/// [`Database::run`](crate::Database::run).
///
/// No initialization is needed: an empty subspace is an empty multimap.
pub struct Multimap<K, V> {
    subspace: Subspace,
    _types: PhantomData<fn(K, V) -> V>,
}

impl<K, V> Clone for Multimap<K, V> {
    fn clone(&self) -> Self {
        Self {
            subspace: self.subspace.clone(),
            _types: PhantomData,
        }
    }
}

impl<K, V> fmt::Debug for Multimap<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Multimap")
            .field("subspace", &self.subspace)
            .finish()
    }
}

impl<K, V> Multimap<K, V>
where
    K: TuplePack,
    V: TuplePack + for<'de> TupleUnpack<'de>,
{
    /// Create a multimap stored in `subspace`
    ///
    /// The multimap owns the whole subspace: do not store anything else in it.
    pub fn new(subspace: Subspace) -> Self {
        Self {
            subspace,
            _types: PhantomData,
        }
    }

    /// The subspace holding this multimap
    pub fn subspace(&self) -> &Subspace {
        &self.subspace
    }

    fn key_subspace(&self, key: &K) -> Subspace {
        self.subspace.subspace(key)
    }

    fn pair_key(&self, key: &K, value: &V) -> Vec<u8> {
        self.key_subspace(key).pack(value)
    }

    /// Add `value` once to the values of `key`
    ///
    /// This is an atomic increment: it reads nothing, so it never conflicts
    /// with other adds, including adds of the same pair.
    pub fn add(&self, txn: &Transaction, key: &K, value: &V) {
        self.add_many(txn, key, value, 1);
    }

    /// Add `value` `times` times to the values of `key`
    ///
    /// Like [`add`](Multimap::add), this reads nothing. Adding zero times does
    /// nothing.
    pub fn add_many(&self, txn: &Transaction, key: &K, value: &V, times: u64) {
        if times == 0 {
            return;
        }
        txn.atomic_op(
            &self.pair_key(key, value),
            &times.to_le_bytes(),
            MutationType::Add,
        );
    }

    /// Remove `value` once from the values of `key`
    ///
    /// Returns whether `value` was present. The pair is cleared when its count
    /// reaches zero. This reads the pair's count, so it conflicts with
    /// concurrent writes to the same pair.
    pub async fn remove(&self, txn: &Transaction, key: &K, value: &V) -> Result<bool> {
        let pair_key = self.pair_key(key, value);
        match txn.get(&pair_key, false).await? {
            None => Ok(false),
            Some(count) => {
                if decode_count(&count)? > 1 {
                    txn.atomic_op(&pair_key, &(-1i64).to_le_bytes(), MutationType::Add);
                } else {
                    txn.clear(&pair_key);
                }
                Ok(true)
            }
        }
    }

    /// Remove every occurrence of `value` from the values of `key`
    ///
    /// This is a blind clear: it reads nothing.
    pub fn remove_all(&self, txn: &Transaction, key: &K, value: &V) {
        txn.clear(&self.pair_key(key, value));
    }

    /// Remove `key` and all of its values
    ///
    /// This is a blind range clear: it reads nothing.
    pub fn clear(&self, txn: &Transaction, key: &K) {
        let (begin, end) = self.key_subspace(key).range();
        txn.clear_range(&begin, &end);
    }

    /// Whether `value` is among the values of `key`
    pub async fn contains(&self, txn: &Transaction, key: &K, value: &V) -> Result<bool> {
        Ok(txn.get(&self.pair_key(key, value), false).await?.is_some())
    }

    /// How many times `value` was added to `key`, 0 when absent
    pub async fn count(&self, txn: &Transaction, key: &K, value: &V) -> Result<u64> {
        match txn.get(&self.pair_key(key, value), false).await? {
            None => Ok(0),
            Some(count) => decode_count(&count),
        }
    }

    /// The distinct values of `key`, in tuple order
    pub async fn get(&self, txn: &Transaction, key: &K) -> Result<Vec<V>> {
        let key_subspace = self.key_subspace(key);
        txn.get_ranges_keyvalues(RangeOption::from(key_subspace.range()), false)
            .map_err(MultimapError::from)
            .and_then(|kv| {
                let value = key_subspace
                    .unpack::<V>(kv.key())
                    .map_err(MultimapError::from);
                futures::future::ready(value)
            })
            .try_collect()
            .await
    }

    /// The distinct values of `key`, in tuple order, each with its count
    pub async fn get_counts(&self, txn: &Transaction, key: &K) -> Result<Vec<(V, u64)>> {
        let key_subspace = self.key_subspace(key);
        txn.get_ranges_keyvalues(RangeOption::from(key_subspace.range()), false)
            .map_err(MultimapError::from)
            .and_then(|kv| {
                let entry = key_subspace
                    .unpack::<V>(kv.key())
                    .map_err(MultimapError::from)
                    .and_then(|value| Ok((value, decode_count(kv.value())?)));
                futures::future::ready(entry)
            })
            .try_collect()
            .await
    }
}

/// Decode a count written by atomic adds: a little-endian integer of at most
/// 8 bytes (atomic add zero-extends shorter operands), which must be positive.
fn decode_count(bytes: &[u8]) -> Result<u64> {
    if bytes.len() > 8 {
        return Err(MultimapError::InvalidCount(bytes.to_vec()));
    }
    let mut buf = [0u8; 8];
    buf[..bytes.len()].copy_from_slice(bytes);
    match i64::from_le_bytes(buf) {
        count if count > 0 => Ok(count as u64),
        _ => Err(MultimapError::InvalidCount(bytes.to_vec())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_count_values() {
        assert_eq!(decode_count(&1u64.to_le_bytes()).unwrap(), 1);
        assert_eq!(decode_count(&[2]).unwrap(), 2);
        assert_eq!(decode_count(&[1, 1]).unwrap(), 257);
        assert!(decode_count(&[]).is_err());
        assert!(decode_count(&0u64.to_le_bytes()).is_err());
        assert!(decode_count(&(-1i64).to_le_bytes()).is_err());
        assert!(decode_count(&[0; 9]).is_err());
    }
}
