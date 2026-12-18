// Copyright 2018 foundationdb-rs developers, https://github.com/Clikengo/foundationdb-rs/graphs/contributors
// Copyright 2013-2018 Apple, Inc and the FoundationDB project authors.
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! Most functions in the FoundationDB API are asynchronous, meaning that they
//! may return to the caller before actually delivering their Fdbresult.
//!
//! These functions always return FDBFuture*. An FDBFuture object represents a
//! Fdbresult value or error to be delivered at some future time. You can wait for
//! a Future to be “ready” – to have a value or error delivered – by setting a
//! callback function, or by blocking a thread, or by polling. Once a Future is
//! ready, you can extract either an error code or a value of the appropriate
//! type (the documentation for the original function will tell you which
//! fdb_future_get_*() function you should call).
//!
//! Futures make it easy to do multiple operations in parallel, by calling several
//! asynchronous functions before waiting for any of the Fdbresults. This can be
//! important for reducing the latency of transactions.
//!

use std::convert::TryFrom;
use std::ffi::CStr;
use std::fmt;
use std::ops::Deref;
use std::os::raw::c_char;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::Arc;

pub use crate::fdb_keys::FdbKeys;
use crate::from_raw_fdb_slice;
pub use crate::mapped_key_values::MappedKeyValues;
use foundationdb_sys as fdb_sys;
use futures::prelude::*;
use futures::task::{AtomicWaker, Context, Poll};

use crate::{FdbError, FdbResult, error};

/// An opaque type that represents a Future in the FoundationDB C API.
pub struct FdbFutureHandle(NonNull<fdb_sys::FDBFuture>);

impl FdbFutureHandle {
    pub const fn as_ptr(&self) -> *mut fdb_sys::FDBFuture {
        self.0.as_ptr()
    }
}
unsafe impl Sync for FdbFutureHandle {}
unsafe impl Send for FdbFutureHandle {}
impl Drop for FdbFutureHandle {
    fn drop(&mut self) {
        // `fdb_future_destroy` cancels the future, so we don't need to call
        // `fdb_future_cancel` explicitly.
        unsafe { fdb_sys::fdb_future_destroy(self.as_ptr()) }
    }
}

/// An opaque type that represents a pending Future that will be converted to a
/// predefined result type.
///
/// Non owned result type (Fdb
pub struct FdbFuture<T> {
    f: Option<FdbFutureHandle>,
    waker: Option<Arc<AtomicWaker>>,
    phantom: std::marker::PhantomData<T>,
}

impl<T> FdbFuture<T>
where
    T: TryFrom<FdbFutureHandle, Error = FdbError> + Unpin,
{
    /// Takes ownership of a future returned by the FoundationDB C API.
    ///
    /// # Safety
    ///
    /// `f` must be a non-null, valid `FDBFuture` whose result can be extracted by
    /// `T::try_from`. Ownership of the future is transferred to this wrapper:
    /// no other owner may destroy it or release its result memory. In particular,
    /// the same pointer must not be passed to this constructor more than once.
    ///
    /// Constructing an owning wrapper requires an explicit unsafe call:
    ///
    /// ```compile_fail,E0133
    /// use foundationdb::future::FdbFuture;
    ///
    /// let future = FdbFuture::<()>::new(std::ptr::null_mut());
    /// ```
    pub unsafe fn new(f: *mut fdb_sys::FDBFuture) -> Self {
        Self {
            f: Some(FdbFutureHandle(
                NonNull::new(f).expect("FDBFuture to not be null"),
            )),
            waker: None,
            phantom: std::marker::PhantomData,
        }
    }
}

impl<T> Future for FdbFuture<T>
where
    T: TryFrom<FdbFutureHandle, Error = FdbError> + Unpin,
{
    type Output = FdbResult<T>;

    #[cfg_attr(
        feature = "trace",
        tracing::instrument(level = "debug", skip(self, cx))
    )]
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<FdbResult<T>> {
        let f_ptr = self.f.as_ref().expect("cannot poll after resolve").as_ptr();
        if poll_ready(
            &mut self.waker,
            cx,
            || unsafe { fdb_sys::fdb_future_is_ready(f_ptr) != 0 },
            |network_waker| {
                let network_waker_ptr = Arc::into_raw(network_waker);
                unsafe {
                    fdb_sys::fdb_future_set_callback(
                        f_ptr,
                        Some(fdb_future_callback),
                        network_waker_ptr as *mut _,
                    );
                }
            },
        )
        .is_pending()
        {
            return Poll::Pending;
        }
        Poll::Ready(
            error::eval(unsafe { fdb_sys::fdb_future_get_error(f_ptr) })
                .and_then(|()| T::try_from(self.f.take().expect("self.f.is_some()"))),
        )
    }
}

fn poll_ready(
    waker: &mut Option<Arc<AtomicWaker>>,
    cx: &Context<'_>,
    mut is_ready: impl FnMut() -> bool,
    set_callback: impl FnOnce(Arc<AtomicWaker>),
) -> Poll<()> {
    if is_ready() {
        return Poll::Ready(());
    }
    let mut register = false;
    let waker = waker.get_or_insert_with(|| {
        register = true;
        Arc::new(AtomicWaker::new())
    });
    waker.register(cx.waker());
    if register {
        set_callback(Arc::clone(waker));
    }
    // Completion may have consumed the previous task's waker before registration.
    // Recheck readiness so the one-shot callback cannot leave this task pending.
    if is_ready() {
        Poll::Ready(())
    } else {
        Poll::Pending
    }
}

pub static CUSTOM_EXECUTOR_HOOK: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

// The callback from fdb C API can be called from multiple threads. so this callback should be
// thread-safe.
extern "C" fn fdb_future_callback(
    _f: *mut fdb_sys::FDBFuture,
    callback_parameter: *mut ::std::os::raw::c_void,
) {
    // resolve all wakeup chain
    let network_waker: Arc<AtomicWaker> = unsafe { Arc::from_raw(callback_parameter as *const _) };
    network_waker.wake();

    // polling phase for a custom executor (e.g. the simulation)
    if let Some(poll_pending_tasks) = CUSTOM_EXECUTOR_HOOK.get() {
        poll_pending_tasks();
    }
}

/// A slice of bytes owned by a foundationDB future
pub struct FdbSlice {
    _f: FdbFutureHandle,
    value: *const u8,
    len: i32,
}
unsafe impl Sync for FdbSlice {}
unsafe impl Send for FdbSlice {}

impl fmt::Debug for FdbSlice {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        crate::tuple::Bytes::from(self.deref()).fmt(f)
    }
}

impl Deref for FdbSlice {
    type Target = [u8];
    fn deref(&self) -> &Self::Target {
        from_raw_fdb_slice(self.value, self.len as usize)
    }
}
impl AsRef<[u8]> for FdbSlice {
    fn as_ref(&self) -> &[u8] {
        self.deref()
    }
}

impl TryFrom<FdbFutureHandle> for FdbSlice {
    type Error = FdbError;

    fn try_from(f: FdbFutureHandle) -> FdbResult<Self> {
        let mut value = std::ptr::null();
        let mut len = 0;

        error::eval(unsafe { fdb_sys::fdb_future_get_key(f.as_ptr(), &mut value, &mut len) })?;

        Ok(FdbSlice { _f: f, value, len })
    }
}

impl TryFrom<FdbFutureHandle> for Option<FdbSlice> {
    type Error = FdbError;

    fn try_from(f: FdbFutureHandle) -> FdbResult<Self> {
        let mut present = 0;
        let mut value = std::ptr::null();
        let mut len = 0;

        error::eval(unsafe {
            fdb_sys::fdb_future_get_value(f.as_ptr(), &mut present, &mut value, &mut len)
        })?;

        Ok(if present == 0 {
            None
        } else {
            Some(FdbSlice { _f: f, value, len })
        })
    }
}

/// A slice of addresses owned by a foundationDB future
pub struct FdbAddresses {
    _f: FdbFutureHandle,
    strings: *const FdbAddress,
    len: i32,
}
unsafe impl Sync for FdbAddresses {}
unsafe impl Send for FdbAddresses {}

impl fmt::Debug for FdbAddresses {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl TryFrom<FdbFutureHandle> for FdbAddresses {
    type Error = FdbError;

    fn try_from(f: FdbFutureHandle) -> FdbResult<Self> {
        let mut strings: *mut *const c_char = std::ptr::null_mut();
        let mut len = 0;

        error::eval(unsafe {
            fdb_sys::fdb_future_get_string_array(f.as_ptr(), &mut strings, &mut len)
        })?;

        Ok(FdbAddresses {
            _f: f,
            strings: strings as *const FdbAddress,
            len,
        })
    }
}

impl Deref for FdbAddresses {
    type Target = [FdbAddress];

    fn deref(&self) -> &Self::Target {
        assert_eq_size!(FdbAddress, *const c_char);
        assert_eq_align!(FdbAddress, u8);
        from_raw_fdb_slice(self.strings, self.len as usize)
    }
}
impl AsRef<[FdbAddress]> for FdbAddresses {
    fn as_ref(&self) -> &[FdbAddress] {
        self.deref()
    }
}

/// An address owned by a foundationDB future
///
/// Because the data it represent is owned by the future in FdbAddresses, you
/// can never own a FdbAddress directly, you can only have references to it.
/// This way, you can never obtain a lifetime greater than the lifetime of the
/// slice that gave you access to it.
#[repr(C, packed)]
pub struct FdbAddress {
    c_str: *const c_char,
}

// Only ever reached by reference, through the type owning the future. Safe because the data
// points to memory owned by the future, which is immutable once the future is ready.
unsafe impl Sync for FdbAddress {}

impl fmt::Debug for FdbAddress {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.deref().fmt(f)
    }
}

impl Deref for FdbAddress {
    type Target = CStr;

    fn deref(&self) -> &CStr {
        unsafe { std::ffi::CStr::from_ptr(self.c_str) }
    }
}
impl AsRef<CStr> for FdbAddress {
    fn as_ref(&self) -> &CStr {
        self.deref()
    }
}

/// An slice of keyvalues owned by a foundationDB future
pub struct FdbValues {
    _f: FdbFutureHandle,
    keyvalues: *const FdbKeyValue,
    len: i32,
    more: bool,
}
unsafe impl Sync for FdbValues {}
unsafe impl Send for FdbValues {}

impl fmt::Debug for FdbValues {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl FdbValues {
    /// `true` if there is another range after this one
    pub fn more(&self) -> bool {
        self.more
    }
}

impl TryFrom<FdbFutureHandle> for FdbValues {
    type Error = FdbError;
    fn try_from(f: FdbFutureHandle) -> FdbResult<Self> {
        let mut keyvalues = std::ptr::null();
        let mut len = 0;
        let mut more = 0;

        unsafe {
            error::eval(fdb_sys::fdb_future_get_keyvalue_array(
                f.as_ptr(),
                &mut keyvalues,
                &mut len,
                &mut more,
            ))?
        }

        Ok(FdbValues {
            _f: f,
            keyvalues: keyvalues as *const FdbKeyValue,
            len,
            more: more != 0,
        })
    }
}

impl Deref for FdbValues {
    type Target = [FdbKeyValue];
    fn deref(&self) -> &Self::Target {
        assert_eq_size!(FdbKeyValue, fdb_sys::FDBKeyValue);
        assert_eq_align!(FdbKeyValue, u8);

        from_raw_fdb_slice(self.keyvalues, self.len as usize)
    }
}
impl AsRef<[FdbKeyValue]> for FdbValues {
    fn as_ref(&self) -> &[FdbKeyValue] {
        self.deref()
    }
}

impl<'a> IntoIterator for &'a FdbValues {
    type Item = &'a FdbKeyValue;
    type IntoIter = std::slice::Iter<'a, FdbKeyValue>;

    fn into_iter(self) -> Self::IntoIter {
        self.deref().iter()
    }
}
impl IntoIterator for FdbValues {
    type Item = FdbValue;
    type IntoIter = FdbValuesIter;

    fn into_iter(self) -> Self::IntoIter {
        FdbValuesIter {
            f: Arc::new(self._f),
            keyvalues: self.keyvalues,
            len: self.len,
            pos: 0,
        }
    }
}

/// An iterator of keyvalues owned by a foundationDB future
pub struct FdbValuesIter {
    f: Arc<FdbFutureHandle>,
    keyvalues: *const FdbKeyValue,
    len: i32,
    pos: i32,
}

unsafe impl Send for FdbValuesIter {}
unsafe impl Sync for FdbValuesIter {}

impl fmt::Debug for FdbValuesIter {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let remaining = &from_raw_fdb_slice(self.keyvalues, self.len as usize)[self.pos as usize..];
        f.debug_list().entries(remaining).finish()
    }
}

impl Iterator for FdbValuesIter {
    type Item = FdbValue;
    fn next(&mut self) -> Option<Self::Item> {
        #[allow(clippy::iter_nth_zero)]
        self.nth(0)
    }

    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        let pos = (self.pos as usize).checked_add(n);
        match pos {
            Some(pos) if pos < self.len as usize => {
                // safe because pos < self.len
                let keyvalue = unsafe { self.keyvalues.add(pos) };
                self.pos = pos as i32 + 1;

                Some(FdbValue {
                    _f: self.f.clone(),
                    keyvalue,
                })
            }
            _ => {
                self.pos = self.len;
                None
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = (self.len - self.pos) as usize;
        (rem, Some(rem))
    }
}
impl ExactSizeIterator for FdbValuesIter {
    #[inline]
    fn len(&self) -> usize {
        (self.len - self.pos) as usize
    }
}
impl DoubleEndedIterator for FdbValuesIter {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.nth_back(0)
    }

    fn nth_back(&mut self, n: usize) -> Option<Self::Item> {
        if n < self.len() {
            self.len -= 1 + n as i32;
            // safe because len < original len
            let keyvalue = unsafe { self.keyvalues.add(self.len as usize) };
            Some(FdbValue {
                _f: self.f.clone(),
                keyvalue,
            })
        } else {
            self.pos = self.len;
            None
        }
    }
}

/// A keyvalue you can own
///
/// Until dropped, this might prevent multiple key/values from beeing freed.
/// (i.e. the future that own the data is dropped once all data it provided is dropped)
pub struct FdbValue {
    _f: Arc<FdbFutureHandle>,
    keyvalue: *const FdbKeyValue,
}

unsafe impl Send for FdbValue {}
unsafe impl Sync for FdbValue {}

impl Deref for FdbValue {
    type Target = FdbKeyValue;
    fn deref(&self) -> &Self::Target {
        assert_eq_size!(FdbKeyValue, fdb_sys::FDBKeyValue);
        assert_eq_align!(FdbKeyValue, u8);
        unsafe { &*self.keyvalue }
    }
}
impl AsRef<FdbKeyValue> for FdbValue {
    fn as_ref(&self) -> &FdbKeyValue {
        self.deref()
    }
}
impl PartialEq for FdbValue {
    fn eq(&self, other: &Self) -> bool {
        self.deref() == other.deref()
    }
}
impl Eq for FdbValue {}
impl fmt::Debug for FdbValue {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.deref().fmt(f)
    }
}

/// A keyvalue owned by a foundationDB future
///
/// Because the data it represent is owned by the future in FdbValues, you
/// can never own a FdbKeyValue directly, you can only have references to it.
/// This way, you can never obtain a lifetime greater than the lifetime of the
/// slice that gave you access to it.
#[repr(C, packed)]
pub struct FdbKeyValue(fdb_sys::FDBKeyValue);

// Only ever reached by reference, through the type owning the future. Safe because the data
// points to memory owned by the future, which is immutable once the future is ready.
unsafe impl Sync for FdbKeyValue {}

impl FdbKeyValue {
    /// key
    pub fn key(&self) -> &[u8] {
        // This cast to `*const u8` isn't unnecessary in all configurations.
        #[allow(clippy::unnecessary_cast)]
        from_raw_fdb_slice(self.0.key as *const u8, self.0.key_length as usize)
    }

    /// value
    pub fn value(&self) -> &[u8] {
        // This cast to `*const u8` isn't unnecessary in all configurations.
        #[allow(clippy::unnecessary_cast)]
        from_raw_fdb_slice(self.0.value as *const u8, self.0.value_length as usize)
    }
}

impl PartialEq for FdbKeyValue {
    fn eq(&self, other: &Self) -> bool {
        (self.key(), self.value()) == (other.key(), other.value())
    }
}
impl Eq for FdbKeyValue {}
impl fmt::Debug for FdbKeyValue {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "({:?}, {:?})",
            crate::tuple::Bytes::from(self.key()),
            crate::tuple::Bytes::from(self.value())
        )
    }
}

impl TryFrom<FdbFutureHandle> for i64 {
    type Error = FdbError;

    fn try_from(f: FdbFutureHandle) -> FdbResult<Self> {
        let mut version: i64 = 0;
        // fdb_future_get_int64 replaced fdb_future_get_version in 6.2; a 6.1
        // library only has the latter, and only runs below API version 620,
        // where it is still usable.
        let get_int64 = fdb_sys::late::fdb_future_get_int64()
            .or_else(fdb_sys::late::fdb_future_get_version)
            .ok_or_else(error::unsupported_operation)?;
        error::eval(unsafe { get_int64(f.as_ptr(), &mut version) })?;
        Ok(version)
    }
}

impl TryFrom<FdbFutureHandle> for u64 {
    type Error = FdbError;

    fn try_from(f: FdbFutureHandle) -> FdbResult<Self> {
        let mut value: u64 = 0;
        // Provided by libfdb_c 7.0 and newer, like every C function returning
        // such a future.
        let get_uint64 =
            fdb_sys::late::fdb_future_get_uint64().ok_or_else(error::unsupported_operation)?;
        error::eval(unsafe { get_uint64(f.as_ptr(), &mut value) })?;
        Ok(value)
    }
}

impl TryFrom<FdbFutureHandle> for f64 {
    type Error = FdbError;

    fn try_from(f: FdbFutureHandle) -> FdbResult<Self> {
        let mut value: f64 = 0.0;
        // Provided by libfdb_c 7.3 and newer, like every C function returning
        // such a future.
        let get_double =
            fdb_sys::late::fdb_future_get_double().ok_or_else(error::unsupported_operation)?;
        error::eval(unsafe { get_double(f.as_ptr(), &mut value) })?;
        Ok(value)
    }
}

impl TryFrom<FdbFutureHandle> for () {
    type Error = FdbError;
    fn try_from(_f: FdbFutureHandle) -> FdbResult<Self> {
        Ok(())
    }
}

/// The future of an operation backed by a C function that the loaded
/// `libfdb_c` may be too old to provide (see `foundationdb_sys::late`): the
/// regular [`FdbFuture`], or an immediate `unsupported_operation` (2108) error.
pub(crate) type MaybeUnsupported<T> =
    futures::future::Either<FdbFuture<T>, futures::future::Ready<FdbResult<T>>>;

/// Builds a [`MaybeUnsupported`] from the future returned by a late C
/// function, `None` when the loaded `libfdb_c` does not provide that function.
///
/// # Safety
///
/// Same contract as [`FdbFuture::new`] for a `Some` pointer.
pub(crate) unsafe fn maybe_unsupported<T>(f: Option<*mut fdb_sys::FDBFuture>) -> MaybeUnsupported<T>
where
    T: TryFrom<FdbFutureHandle, Error = FdbError> + Unpin,
{
    match f {
        Some(f) => futures::future::Either::Left(unsafe { FdbFuture::new(f) }),
        None => futures::future::Either::Right(futures::future::ready(Err(
            error::unsupported_operation(),
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::{Wake, Waker};

    struct Task;

    impl Wake for Task {
        fn wake(self: Arc<Self>) {}
    }

    #[test]
    fn completion_before_registering_a_new_task_is_ready() {
        let old_waker = Waker::from(Arc::new(Task));
        let new_waker = Waker::from(Arc::new(Task));
        let mut registration = None;
        let mut callback = None;

        assert!(
            poll_ready(
                &mut registration,
                &Context::from_waker(&old_waker),
                || false,
                |waker| callback = Some(waker),
            )
            .is_pending()
        );

        let callback = callback.unwrap();
        let mut ready = false;
        assert!(
            poll_ready(
                &mut registration,
                &Context::from_waker(&new_waker),
                || {
                    let was_ready = ready;
                    if !ready {
                        // Complete after observing not-ready, before registering
                        // the new task. The one-shot callback wakes the old task.
                        ready = true;
                        callback.wake();
                    }
                    was_ready
                },
                |_| {},
            )
            .is_ready()
        );
    }
}
