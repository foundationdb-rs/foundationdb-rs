// Copyright 2022 foundationdb-rs developers, https://github.com/Clikengo/foundationdb-rs/graphs/contributors
// Copyright 2013-2018 Apple, Inc and the FoundationDB project authors.
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! Definitions of FDBKeys, used in api version 700 and more.

use crate::error;
use crate::from_raw_fdb_slice;
use crate::future::FdbFutureHandle;
use crate::{FdbError, FdbResult};
use foundationdb_sys as fdb_sys;
use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

/// An slice of keys owned by a FoundationDB future
pub struct FdbKeys {
    _f: FdbFutureHandle,
    keys: *const FdbKey,
    len: i32,
}
unsafe impl Sync for FdbKeys {}
unsafe impl Send for FdbKeys {}

impl fmt::Debug for FdbKeys {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl TryFrom<FdbFutureHandle> for FdbKeys {
    type Error = FdbError;

    fn try_from(f: FdbFutureHandle) -> FdbResult<Self> {
        let mut keys = std::ptr::null();
        let mut len = 0;

        let get_key_array =
            fdb_sys::late::fdb_future_get_key_array().ok_or_else(error::unsupported_operation)?;
        error::eval(unsafe { get_key_array(f.as_ptr(), &mut keys, &mut len) })?;

        Ok(FdbKeys {
            _f: f,
            keys: keys as *const FdbKey,
            len,
        })
    }
}

impl Deref for FdbKeys {
    type Target = [FdbKey];
    fn deref(&self) -> &Self::Target {
        assert_eq_size!(FdbKey, fdb_sys::FDBKey);
        assert_eq_align!(FdbKey, u8);
        from_raw_fdb_slice(self.keys, self.len as usize)
    }
}

impl AsRef<[FdbKey]> for FdbKeys {
    fn as_ref(&self) -> &[FdbKey] {
        self.deref()
    }
}

impl<'a> IntoIterator for &'a FdbKeys {
    type Item = &'a FdbKey;
    type IntoIter = std::slice::Iter<'a, FdbKey>;

    fn into_iter(self) -> Self::IntoIter {
        self.deref().iter()
    }
}

/// An iterator of keys owned by a FoundationDB future
pub struct FdbKeysIter {
    f: Arc<FdbFutureHandle>,
    keys: *const FdbKey,
    len: i32,
    pos: i32,
}

// Safe because the keys point to memory owned by the future, which is immutable once the
// future is ready, and `FdbFutureHandle` is `Send + Sync`.
unsafe impl Send for FdbKeysIter {}
unsafe impl Sync for FdbKeysIter {}

impl FdbKeysIter {
    fn remaining(&self) -> &[FdbKey] {
        &from_raw_fdb_slice(self.keys, self.len as usize)[self.pos as usize..]
    }
}

impl fmt::Debug for FdbKeysIter {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_list().entries(self.remaining()).finish()
    }
}

impl Iterator for FdbKeysIter {
    type Item = FdbRowKey;
    fn next(&mut self) -> Option<Self::Item> {
        #[allow(clippy::iter_nth_zero)]
        self.nth(0)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = (self.len - self.pos) as usize;
        (rem, Some(rem))
    }

    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        let pos = (self.pos as usize).checked_add(n);
        match pos {
            Some(pos) if pos < self.len as usize => {
                // safe because pos < self.len
                let row_key = unsafe { self.keys.add(pos) };
                self.pos = pos as i32 + 1;

                Some(FdbRowKey {
                    _f: self.f.clone(),
                    row_key,
                })
            }
            _ => {
                self.pos = self.len;
                None
            }
        }
    }
}

impl ExactSizeIterator for FdbKeysIter {
    #[inline]
    fn len(&self) -> usize {
        (self.len - self.pos) as usize
    }
}

impl DoubleEndedIterator for FdbKeysIter {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.nth_back(0)
    }

    fn nth_back(&mut self, n: usize) -> Option<Self::Item> {
        if n < self.len() {
            self.len -= 1 + n as i32;
            // safe because len < original len
            let row_key = unsafe { self.keys.add(self.len as usize) };
            Some(FdbRowKey {
                _f: self.f.clone(),
                row_key,
            })
        } else {
            self.pos = self.len;
            None
        }
    }
}

impl IntoIterator for FdbKeys {
    type Item = FdbRowKey;
    type IntoIter = FdbKeysIter;

    fn into_iter(self) -> Self::IntoIter {
        FdbKeysIter {
            f: Arc::new(self._f),
            keys: self.keys,
            len: self.len,
            pos: 0,
        }
    }
}
/// A row key you can own
///
/// Until dropped, this might prevent multiple key/values from beeing freed.
/// (i.e. the future that own the data is dropped once all data it provided is dropped)
pub struct FdbRowKey {
    _f: Arc<FdbFutureHandle>,
    row_key: *const FdbKey,
}

// Safe for the same reason as `FdbKeysIter`.
unsafe impl Send for FdbRowKey {}
unsafe impl Sync for FdbRowKey {}

impl Deref for FdbRowKey {
    type Target = FdbKey;
    fn deref(&self) -> &Self::Target {
        assert_eq_size!(FdbKey, fdb_sys::FDBKey);
        assert_eq_align!(FdbKey, u8);
        unsafe { &*(self.row_key) }
    }
}
impl AsRef<FdbKey> for FdbRowKey {
    fn as_ref(&self) -> &FdbKey {
        self.deref()
    }
}
impl PartialEq for FdbRowKey {
    fn eq(&self, other: &Self) -> bool {
        self.deref() == other.deref()
    }
}

impl Eq for FdbRowKey {}
impl fmt::Debug for FdbRowKey {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.deref().fmt(f)
    }
}

#[repr(C, packed)]
/// An FdbKey, owned by a FoundationDB Future
pub struct FdbKey(fdb_sys::FDBKey);

// Only ever reached by reference, through the type owning the future. Safe because the data
// points to memory owned by the future, which is immutable once the future is ready.
unsafe impl Sync for FdbKey {}

impl FdbKey {
    /// retrieves the associated key
    pub fn key(&self) -> &[u8] {
        from_raw_fdb_slice(self.0.key, self.0.key_length as usize)
    }
}

impl PartialEq for FdbKey {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for FdbKey {}

impl fmt::Debug for FdbKey {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "({:?})", crate::tuple::Bytes::from(self.key()),)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::future::{
        FdbAddress, FdbAddresses, FdbKeyValue, FdbSlice, FdbValue, FdbValues, FdbValuesIter,
    };
    use crate::mapped_key_values::{
        FdbMappedKeyValue, FdbMappedValue, FdbMappedValuesIter, MappedKeyValues,
    };

    fn assert_send_sync<T: Send + Sync>() {}
    fn assert_sync<T: Sync>() {}

    // Every type exposing memory owned by an FDB future is `Send + Sync` (element types, only
    // reachable by reference, are `Sync`), so results can be held across an `.await` in a
    // future given to a multi-threaded executor.
    #[test]
    fn future_result_types_are_send_and_sync() {
        assert_send_sync::<FdbKeys>();
        assert_send_sync::<FdbKeysIter>();
        assert_send_sync::<FdbRowKey>();
        assert_sync::<FdbKey>();
        assert_send_sync::<FdbSlice>();
        assert_send_sync::<FdbAddresses>();
        assert_sync::<FdbAddress>();
        assert_send_sync::<FdbValues>();
        assert_send_sync::<FdbValuesIter>();
        assert_send_sync::<FdbValue>();
        assert_sync::<FdbKeyValue>();
        assert_send_sync::<MappedKeyValues>();
        assert_send_sync::<FdbMappedValuesIter>();
        assert_send_sync::<FdbMappedValue>();
        assert_sync::<FdbMappedKeyValue>();
    }

    fn require_send<F: std::future::Future + Send>(_: F) {}

    // Iterating by value or by reference across an `.await` keeps the future `Send`.
    #[allow(dead_code)]
    fn iterating_keys_across_await_is_send(owned: FdbKeys, borrowed: FdbKeys) {
        async fn consume(keys: FdbKeys) {
            for key in keys {
                std::future::ready(key.key().len()).await;
            }
        }
        async fn borrow(keys: FdbKeys) {
            for key in &keys {
                std::future::ready(key.key().len()).await;
            }
        }
        require_send(consume(owned));
        require_send(borrow(borrowed));
    }
}
