// Copyright 2018 foundationdb-rs developers, https://github.com/Clikengo/foundationdb-rs/graphs/contributors
// Copyright 2013-2018 Apple, Inc and the FoundationDB project authors.
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! Implementations of the FDBDatabase C API
//!
//! <https://apple.github.io/foundationdb/api-c.html#database>

use std::convert::TryInto;
use std::marker::PhantomData;
use std::pin::Pin;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use foundationdb_sys as fdb_sys;

use crate::metrics::{MetricsReport, TransactionMetrics};
use crate::options;
use crate::runner::{MetricsHooks, RunnerHooks, TransactionRunner};
use crate::transaction::*;
use crate::{FdbError, FdbResult, error};

use crate::error::RetryableError;
use futures::prelude::*;

/// FoundationDB error `connection_string_invalid`.
const ERR_CONNECTION_STRING_INVALID: i32 = 2104;

/// Whether any earlier attempt in this run may have committed.
///
/// Once true, this remains true for every subsequent attempt, even if later
/// attempts fail with errors that are known not to have committed.
/// Convert it to a boolean with `bool::from` when checking the flag.
#[derive(Debug, Clone, Copy)]
pub struct MaybeCommitted(bool);

impl MaybeCommitted {
    pub(crate) fn new(maybe_committed: bool) -> Self {
        Self(maybe_committed)
    }
}

impl From<MaybeCommitted> for bool {
    fn from(value: MaybeCommitted) -> Self {
        value.0
    }
}

/// Represents a FoundationDB database
///
/// A mutable, lexicographically ordered mapping from binary keys to binary values.
///
/// Modifications to a database are performed via transactions.
pub struct Database {
    pub(crate) inner: NonNull<fdb_sys::FDBDatabase>,
}
impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database").finish_non_exhaustive()
    }
}
unsafe impl Send for Database {}
unsafe impl Sync for Database {}
impl Drop for Database {
    fn drop(&mut self) {
        unsafe {
            fdb_sys::fdb_database_destroy(self.inner.as_ptr());
        }
    }
}

impl Database {
    /// Create a database for the given configuration path if any, or the default one.
    ///
    /// If the client was not initialized yet, the network is started with the
    /// default API version, like [`crate::boot`] would.
    pub fn new(path: Option<&str>) -> FdbResult<Database> {
        crate::api::ensure_network_started()?;
        let path_str =
            path.map(|path| std::ffi::CString::new(path).expect("path to be convertible to CStr"));
        let path_ptr = path_str
            .as_ref()
            .map(|path| path.as_ptr())
            .unwrap_or(std::ptr::null());
        let mut v: *mut fdb_sys::FDBDatabase = std::ptr::null_mut();
        let err = unsafe { fdb_sys::fdb_create_database(path_ptr, &mut v) };
        drop(path_str); // path_str own the CString that we are getting the ptr from
        error::eval(err)?;
        let ptr =
            NonNull::new(v).expect("fdb_create_database to not return null if there is no error");
        // Safe because the database is constructed in this scope and we know it's
        // a valid pointer.
        Ok(unsafe { Self::new_from_pointer(ptr) })
    }

    /// Create a database from a cluster connection string
    /// (`description:id@host:port,...`, the content of a cluster file) instead
    /// of the path of a cluster file.
    ///
    /// This avoids writing a cluster file to disk, which is convenient in
    /// containers, in tests that start a cluster on a random port, or when the
    /// string comes from a secret store or service discovery. A database opened
    /// this way has no cluster file to update when the coordinators change: an
    /// application that keeps it open across such a change must reconnect with
    /// the new connection string.
    ///
    /// If the client was not initialized yet, the network is started with the
    /// default API version, like [`crate::boot`] would.
    ///
    /// The underlying C function exists from FoundationDB 7.3. With an older
    /// `libfdb_c` installed, this fails with error 2108 (`unsupported_operation`).
    /// A connection string containing a NUL byte fails with error 2104
    /// (`connection_string_invalid`).
    pub fn from_connection_string(connection_string: &str) -> FdbResult<Database> {
        crate::api::ensure_network_started()?;
        let create = fdb_sys::late::fdb_create_database_from_connection_string()
            .ok_or_else(error::unsupported_operation)?;
        let connection_string = std::ffi::CString::new(connection_string)
            .map_err(|_| FdbError::from_code(ERR_CONNECTION_STRING_INVALID))?;
        let mut v: *mut fdb_sys::FDBDatabase = std::ptr::null_mut();
        // SAFETY: `connection_string` is a valid NUL-terminated string that
        // outlives the call, and `v` a valid out pointer.
        error::eval(unsafe { create(connection_string.as_ptr(), &mut v) })?;
        let ptr = NonNull::new(v).expect(
            "fdb_create_database_from_connection_string to not return null if there is no error",
        );
        // Safe because the database is constructed in this scope and we know it's
        // a valid pointer.
        Ok(unsafe { Self::new_from_pointer(ptr) })
    }

    /// Create a new FDBDatabase from a raw pointer. Users are expected to use the `new` method.
    ///
    /// # Safety
    ///
    /// `ptr` must identify a live `FDBDatabase` obtained from the FoundationDB C API.
    /// Dropping the returned wrapper releases that native reference with
    /// `fdb_database_destroy`; the caller must not release the same reference separately.
    /// A borrowed reference may be wrapped only if the caller keeps it alive for
    /// every use and prevents `Database::drop` from running, for example with
    /// [`std::mem::ManuallyDrop`].
    pub unsafe fn new_from_pointer(ptr: NonNull<fdb_sys::FDBDatabase>) -> Self {
        Self { inner: ptr }
    }

    /// Create a database for the given configuration path
    pub fn from_path(path: &str) -> FdbResult<Database> {
        Self::new(Some(path))
    }

    /// Create a database for the default configuration path
    #[allow(clippy::should_implement_trait)]
    pub fn default() -> FdbResult<Database> {
        Self::new(None)
    }
}

impl Database {
    /// Retrieve a client-side status information in a JSON format.
    ///
    /// The underlying C function exists from FoundationDB 7.3. With an older
    /// `libfdb_c` installed, the returned future fails with error 2108
    /// (`unsupported_operation`).
    pub fn get_client_status(
        &self,
    ) -> impl Future<Output = FdbResult<crate::future::FdbSlice>> + Send + Sync + Unpin + use<>
    {
        // SAFETY: The C API returns a fresh, owned future containing a byte string.
        unsafe {
            crate::future::maybe_unsupported(
                fdb_sys::late::fdb_database_get_client_status()
                    .map(|get_client_status| get_client_status(self.inner.as_ptr())),
            )
        }
    }

    /// Returns the protocol version of the cluster, as a `u64` (for instance
    /// `0x0FDB00B074000000` for FoundationDB 7.4).
    ///
    /// The future resolves once the cluster's protocol version differs from
    /// `expected_version`. With `None`, it resolves as soon as the version is
    /// known. Passing the version returned by a previous call waits for the
    /// cluster to be upgraded (or downgraded), which lets an application detect
    /// a client/server mismatch, or wait for an upgrade to finish.
    ///
    /// The underlying C function exists from FoundationDB 7.0. With an older
    /// `libfdb_c` installed, the returned future fails with error 2108
    /// (`unsupported_operation`).
    pub fn get_server_protocol(
        &self,
        expected_version: Option<u64>,
    ) -> impl Future<Output = FdbResult<u64>> + Send + Sync + Unpin + use<> {
        // SAFETY: The C API returns a fresh, owned future containing a uint64.
        unsafe {
            crate::future::maybe_unsupported(fdb_sys::late::fdb_database_get_server_protocol().map(
                |get_server_protocol| {
                    // 0 asks the C API to resolve immediately.
                    get_server_protocol(self.inner.as_ptr(), expected_version.unwrap_or(0))
                },
            ))
        }
    }
}

impl Database {
    /// Called to set an option an on `Database`.
    pub fn set_option(&self, opt: options::DatabaseOption) -> FdbResult<()> {
        unsafe { opt.apply(self.inner.as_ptr()) }
    }

    /// Creates a new transaction on the given database.
    #[cfg_attr(feature = "trace", tracing::instrument(level = "debug", skip(self)))]
    pub fn create_trx(&self) -> FdbResult<Transaction> {
        let mut trx: *mut fdb_sys::FDBTransaction = std::ptr::null_mut();
        let err =
            unsafe { fdb_sys::fdb_database_create_transaction(self.inner.as_ptr(), &mut trx) };
        error::eval(err)?;
        Ok(Transaction::new(NonNull::new(trx).expect(
            "fdb_database_create_transaction to not return null if there is no error",
        )))
    }

    #[cfg_attr(feature = "trace", tracing::instrument(level = "debug", skip(self)))]
    pub(crate) fn create_retryable_trx(&self) -> FdbResult<RetryableTransaction> {
        Ok(RetryableTransaction::new(self.create_trx()?))
    }

    /// `transact` returns a future which retries on error. It tries to resolve a future created by
    /// caller-provided function `f` inside a retry loop, providing it with a newly created
    /// transaction. After caller-provided future resolves, the transaction will be committed
    /// automatically.
    ///
    /// # Warning: Hanging on Network/DNS failures
    ///
    /// By default, the FoundationDB C API will retry indefinitely if it cannot reach the cluster
    /// or if DNS resolution fails. This can cause `transact` to hang forever.
    /// To prevent this, you should set [`options::DatabaseOption::TransactionTimeout`] or
    /// [`options::DatabaseOption::TransactionRetryLimit`] on the [`Database`] object, or
    /// [`options::TransactionOption::Timeout`] or [`options::TransactionOption::RetryLimit`] on the transaction
    /// itself.
    ///
    /// Note that `TransactOption` also provides `retry_limit` and `time_out`, but these are
    /// Rust-side budgets that are only checked *between* retries. If the C API hangs during a call
    /// like `commit()` or `on_error()`, these budgets will not be reached.
    ///
    /// Once [Generic Associated Types](https://github.com/rust-lang/rfcs/blob/master/text/1598-generic_associated_types.md)
    /// lands in stable rust, the returned future of f won't need to be boxed anymore, also the
    /// lifetime limitations around f might be lowered.
    ///
    /// # Deprecated: migrating to [`Database::run`]
    ///
    /// `transact`, [`transact_boxed`](Self::transact_boxed),
    /// [`transact_boxed_local`](Self::transact_boxed_local), [`DatabaseTransact`],
    /// [`TransactError`] and [`TransactOption`] are an older retry loop, kept for compatibility
    /// and to be removed in the release after 0.13. Use [`Database::run`], or
    /// [`Database::runner()`] to plug [`RunnerHooks`] or a
    /// [`RetryPolicy`](crate::runner::RetryPolicy):
    ///
    /// ```no_run
    /// # use foundationdb::*;
    /// # async fn example(db: &Database) -> Result<(), FdbBindingError> {
    /// // Before:
    /// // db.transact_boxed((), |trx, ()| async move { trx.set(b"k", b"v"); Ok(()) }.boxed(),
    /// //     TransactOption::default()).await?;
    /// db.run(|trx, _maybe_committed| async move {
    ///     trx.set(b"k", b"v");
    ///     Ok::<_, FdbBindingError>(())
    /// })
    /// .await
    /// # }
    /// ```
    ///
    /// - `is_idempotent`: `run` always retries, including after a `commit_unknown_result`. The
    ///   closure receives a [`MaybeCommitted`] flag that is set once an earlier attempt may have
    ///   committed, so it can handle that case itself (for example by checking whether its
    ///   writes landed, or by returning a non-retryable error).
    /// - `retry_limit` / `time_out`: set [`options::TransactionOption::RetryLimit`] /
    ///   [`options::TransactionOption::Timeout`] on the transaction (or their `Database`
    ///   counterparts), which the C client enforces, or cap attempts with a
    ///   [`RetryPolicy`](crate::runner::RetryPolicy). Unlike `time_out`, these do not read the
    ///   wall clock, so they also behave deterministically under the simulator.
    /// - Errors: the closure error must implement [`RetryableError`](crate::RetryableError),
    ///   as [`FdbBindingError`](crate::FdbBindingError) does, instead of [`TransactError`].
    #[deprecated(
        since = "0.13.0",
        note = "use `Database::run` or `Database::runner()` instead; see the `Database::transact` docs for a migration guide"
    )]
    #[allow(deprecated)]
    pub async fn transact<F>(&self, mut f: F, options: TransactOption) -> Result<F::Item, F::Error>
    where
        F: DatabaseTransact,
    {
        let is_idempotent = options.is_idempotent;
        let time_out = options.time_out.map(|d| Instant::now() + d);
        let retry_limit = options.retry_limit;
        let mut tries: u32 = 0;
        let mut trx = self.create_trx()?;
        let mut can_retry = move || {
            tries += 1;
            retry_limit.map(|limit| tries < limit).unwrap_or(true)
                && time_out.map(|t| Instant::now() < t).unwrap_or(true)
        };
        loop {
            let r = f.transact(trx).await;
            f = r.0;
            trx = r.1;
            trx = match r.2 {
                Ok(item) => match trx.commit().await {
                    Ok(_) => break Ok(item),
                    Err(e) => {
                        if (is_idempotent || !e.is_maybe_committed()) && can_retry() {
                            e.on_error().await?
                        } else {
                            break Err(F::Error::from(e.into()));
                        }
                    }
                },
                Err(user_err) => match user_err.try_into_fdb_error() {
                    Ok(e) => {
                        if (is_idempotent || !e.is_maybe_committed()) && can_retry() {
                            trx.on_error(e).await?
                        } else {
                            break Err(F::Error::from(e));
                        }
                    }
                    Err(user_err) => break Err(user_err),
                },
            };
        }
    }

    /// `transact_boxed` is a version of [`Database::transact`] that accepts a closure returning a
    /// pinned, boxed future.
    ///
    /// # Warning: Hanging on Network/DNS failures
    ///
    /// By default, the FoundationDB C API will retry indefinitely if it cannot reach the cluster
    /// or if DNS resolution fails. This can cause `transact_boxed` to hang forever.
    /// To prevent this, you should set [`options::DatabaseOption::TransactionTimeout`] or
    /// [`options::DatabaseOption::TransactionRetryLimit`] on the [`Database`] object, or
    /// [`options::TransactionOption::Timeout`] or [`options::TransactionOption::RetryLimit`] on the transaction
    /// itself.
    ///
    /// Note that `TransactOption` also provides `retry_limit` and `time_out`, but these are
    /// Rust-side budgets that are only checked *between* retries. If the C API hangs during a call
    /// like `commit()` or `on_error()`, these budgets will not be reached.
    #[deprecated(
        since = "0.13.0",
        note = "use `Database::run` or `Database::runner()` instead; see the `Database::transact` docs for a migration guide"
    )]
    #[allow(deprecated)]
    pub fn transact_boxed<'trx, F, D, T, E>(
        &'trx self,
        data: D,
        f: F,
        options: TransactOption,
    ) -> impl Future<Output = Result<T, E>> + Send + 'trx
    where
        for<'a> F: FnMut(
            &'a Transaction,
            &'a mut D,
        ) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>,
        E: TransactError,
        F: Send + 'trx,
        T: Send + 'trx,
        E: Send + 'trx,
        D: Send + 'trx,
    {
        self.transact(
            boxed::FnMutBoxed {
                f,
                d: data,
                m: PhantomData,
            },
            options,
        )
    }

    /// `transact_boxed_local` is a version of [`Database::transact`] that accepts a closure returning a
    /// pinned, boxed future that is not `Send`.
    ///
    /// # Warning: Hanging on Network/DNS failures
    ///
    /// By default, the FoundationDB C API will retry indefinitely if it cannot reach the cluster
    /// or if DNS resolution fails. This can cause `transact_boxed_local` to hang forever.
    /// To prevent this, you should set [`options::DatabaseOption::TransactionTimeout`] or
    /// [`options::DatabaseOption::TransactionRetryLimit`] on the [`Database`] object, or
    /// [`options::TransactionOption::Timeout`] or [`options::TransactionOption::RetryLimit`] on the transaction
    /// itself.
    ///
    /// Note that `TransactOption` also provides `retry_limit` and `time_out`, but these are
    /// Rust-side budgets that are only checked *between* retries. If the C API hangs during a call
    /// like `commit()` or `on_error()`, these budgets will not be reached.
    #[deprecated(
        since = "0.13.0",
        note = "use `Database::run` or `Database::runner()` instead; see the `Database::transact` docs for a migration guide"
    )]
    #[allow(deprecated)]
    pub fn transact_boxed_local<'trx, F, D, T, E>(
        &'trx self,
        data: D,
        f: F,
        options: TransactOption,
    ) -> impl Future<Output = Result<T, E>> + 'trx
    where
        for<'a> F:
            FnMut(&'a Transaction, &'a mut D) -> Pin<Box<dyn Future<Output = Result<T, E>> + 'a>>,
        E: TransactError,
        F: 'trx,
        T: 'trx,
        E: 'trx,
        D: 'trx,
    {
        self.transact(
            boxed_local::FnMutBoxedLocal {
                f,
                d: data,
                m: PhantomData,
            },
            options,
        )
    }

    /// Runs a transactional function against this Database with retry logic.
    /// The associated closure will be called until a non-retryable FDBError
    /// is thrown or commit(), returns success.
    ///
    /// Users are **not** expected to keep reference to the `RetryableTransaction`. If a weak or strong
    /// reference is kept by the user, the binding will throw an error.
    ///
    /// # Warning: retry
    ///
    /// It might retry indefinitely if the transaction is highly contentious. It is recommended to
    /// set [`options::TransactionOption::RetryLimit`] or [`options::TransactionOption::Timeout`] on the transaction
    /// if the task needs to be guaranteed to finish. These options can be safely set on every iteration of the closure.
    ///
    /// # Warning: Hanging on Network/DNS failures
    ///
    /// By default, the FoundationDB C API will retry indefinitely if it cannot reach the cluster
    /// or if DNS resolution fails. This can cause `run` to hang forever.
    /// To prevent this, you should set [`options::DatabaseOption::TransactionTimeout`] or
    /// [`options::DatabaseOption::TransactionRetryLimit`] on the [`Database`] object, or
    /// [`options::TransactionOption::Timeout`] or [`options::TransactionOption::RetryLimit`] on the transaction
    /// itself.
    ///
    /// # Warning: Maybe committed transactions
    ///
    /// As with other client/server databases, in some failure scenarios a client may be unable to determine
    /// whether a transaction succeeded. You should make sure your closure is idempotent.
    ///
    /// The closure receives a [`MaybeCommitted`] flag indicating whether any earlier attempt
    /// in this run may have committed. Once true, it stays true for all subsequent attempts.
    ///
    /// This one can be used as boolean with
    /// ```ignore
    /// db.run(|trx, maybe_committed| async {
    ///     if maybe_committed.into() {
    ///         // Handle the problem if needed
    ///     }
    ///     Ok::<_, FdbBindingError>(())
    /// }).await;
    ///```
    ///
    /// # Typed closure errors
    ///
    /// The closure error type `E` is generic: any type implementing
    /// [`RetryableError`](crate::RetryableError) works, and the caller gets it
    /// back typed. Errors are classified through
    /// [`RetryableError::retry_decision`](crate::RetryableError::retry_decision):
    /// by default any error that is, or wraps (through `source()`), an
    /// [`FdbError`] is handed to `on_error`, which judges retryability and
    /// applies backoff; [`RetryDecision::Retry`](crate::RetryDecision::Retry)
    /// is routed through `on_error` with code 1020 (not_committed), so backoff
    /// and [`options::TransactionOption::RetryLimit`] apply uniformly and
    /// `MaybeCommitted` is left untouched. When retries are exhausted or the
    /// error is not retryable, the original closure error is returned as-is.
    ///
    /// A closure that never names an error type is ambiguous; pin it on the
    /// tail expression, for example `Ok::<_, FdbBindingError>(value)`.
    ///
    /// # Hooks and retry policy
    ///
    /// This is [`runner()`](Self::runner) with its defaults: no hooks and the
    /// native retry policy. Use the builder to observe the run with
    /// [`RunnerHooks`] or to decide the retries with a
    /// [`RetryPolicy`](crate::runner::RetryPolicy).
    #[cfg_attr(
        feature = "trace",
        tracing::instrument(level = "debug", skip(self, closure))
    )]
    pub async fn run<F, Fut, T, E>(&self, closure: F) -> Result<T, E>
    where
        F: Fn(RetryableTransaction, MaybeCommitted) -> Fut,
        Fut: Future<Output = Result<T, E>>,
        E: RetryableError,
    {
        self.runner().run(closure).await
    }

    /// A builder for a transactional run, to plug [`RunnerHooks`] and a
    /// [`RetryPolicy`](crate::runner::RetryPolicy) into it.
    ///
    /// ```no_run
    /// # use foundationdb::*;
    /// # use foundationdb::runner::MetricsHooks;
    /// # async fn example(db: &Database) -> Result<(), FdbBindingError> {
    /// let metrics = TransactionMetrics::new();
    /// db.runner()
    ///     .hooks(&MetricsHooks::new(&metrics))
    ///     .run(|trx, _| async move {
    ///         trx.set(b"key", b"value");
    ///         Ok::<_, FdbBindingError>(())
    ///     })
    ///     .await
    /// # }
    /// ```
    pub fn runner(&self) -> TransactionRunner<'_> {
        TransactionRunner::new(self)
    }

    /// Runs a transactional function against this Database with retry logic and custom hooks.
    ///
    /// Sugar for `db.runner().hooks(hooks).run(closure)`. Stack several hooks
    /// with a tuple: `db.run_with_hooks(&(first, second), closure)`.
    ///
    /// See [`RunnerHooks`] for what each hook observes and in which order.
    #[cfg_attr(
        feature = "trace",
        tracing::instrument(level = "debug", skip(self, hooks, closure))
    )]
    pub async fn run_with_hooks<'a, F, Fut, T, E, H: RunnerHooks>(
        &'a self,
        hooks: &'a H,
        closure: F,
    ) -> Result<T, E>
    where
        F: Fn(RetryableTransaction, MaybeCommitted) -> Fut,
        Fut: Future<Output = Result<T, E>>,
        E: RetryableError,
    {
        self.runner().hooks(hooks).run(closure).await
    }

    /// Runs a transactional function against this Database with retry logic and metrics collection.
    /// The associated closure will be called until a non-retryable FDBError
    /// is thrown or commit() returns success.
    ///
    /// This method is similar to `run()` but additionally collects and returns metrics about
    /// the transaction execution, including operation counts, bytes read/written, and retry counts.
    /// It is [`MetricsHooks`] plugged into [`runner()`](Self::runner): stack them
    /// on your own hooks with `db.run_with_hooks(&(MetricsHooks::new(&metrics), my_hooks), closure)`
    /// to get the same report out of a run you observe yourself.
    ///
    /// # Arguments
    /// * `closure` - A function that takes a RetryableTransaction and MaybeCommitted flag and returns a Future
    ///
    /// # Returns
    /// * `Result<(T, Metrics), (FdbBindingError, Metrics)>` - On success, returns the result of the transaction and collected metrics.
    ///   On failure, returns the error and the metrics collected up to the point of failure.
    ///
    /// # Warning: retry
    ///
    /// It might retry indefinitely if the transaction is highly contentious. It is recommended to
    /// set [`options::TransactionOption::RetryLimit`] or [`options::TransactionOption::Timeout`] on the transaction
    /// if the task needs to be guaranteed to finish.
    ///
    /// # Warning: Maybe committed transactions
    ///
    /// As with other client/server databases, in some failure scenarios a client may be unable to determine
    /// whether a transaction succeeded. The closure receives a [`MaybeCommitted`] flag indicating
    /// whether any earlier attempt in this run may have committed. Once true, it stays true for
    /// all subsequent attempts.
    #[cfg_attr(
        feature = "trace",
        tracing::instrument(level = "debug", skip(self, closure))
    )]
    pub async fn instrumented_run<F, Fut, T, E>(
        &self,
        closure: F,
    ) -> Result<(T, MetricsReport), (E, MetricsReport)>
    where
        F: Fn(RetryableTransaction, MaybeCommitted) -> Fut,
        Fut: Future<Output = Result<T, E>>,
        E: RetryableError,
    {
        let metrics = TransactionMetrics::new();
        let hooks = MetricsHooks::new(&metrics);

        match self.runner().hooks(&hooks).run(closure).await {
            Ok(value) => Ok((value, metrics.get_metrics_data())),
            Err(err) => Err((err, metrics.get_metrics_data())),
        }
    }

    /// Perform a no-op against FDB to check network thread liveness. This operation will not change the underlying data
    /// in any way, nor will it perform any I/O against the FDB cluster. However, it will schedule some amount of work
    /// onto the FDB client and wait for it to complete. The FoundationDB client operates by scheduling onto an event
    /// queue that is then processed by a single thread (the "network thread"). This method can be used to determine if
    /// the network thread has entered a state where it is no longer processing requests or if its time to process
    /// requests has increased. If the network thread is busy, this operation may take some amount of time to complete,
    /// which is why this operation returns a future.
    pub async fn perform_no_op(&self) -> FdbResult<()> {
        let trx = self.create_trx()?;

        // Set the read version of the transaction, then read it back. This requires no I/O, but it does
        // require the network thread be running. The exact value used for the read version is unimportant.
        trx.set_read_version(42);
        trx.get_read_version().await?;
        Ok(())
    }

    /// Returns a value where 0 indicates that the client is idle and 1 (or larger) indicates that the client is saturated.
    /// By default, this value is updated every second.
    ///
    /// The underlying C function exists from FoundationDB 7.0. With an older
    /// `libfdb_c` installed, this fails with error 2108 (`unsupported_operation`).
    pub async fn get_main_thread_busyness(&self) -> FdbResult<f64> {
        let get_main_thread_busyness = fdb_sys::late::fdb_database_get_main_thread_busyness()
            .ok_or_else(error::unsupported_operation)?;
        let busyness = unsafe { get_main_thread_busyness(self.inner.as_ptr()) };
        Ok(busyness)
    }
}
/// The closure type driven by the deprecated [`Database::transact`] retry loop.
#[deprecated(
    since = "0.13.0",
    note = "use `Database::run` or `Database::runner()` instead; see the `Database::transact` docs for a migration guide"
)]
#[allow(deprecated)]
pub trait DatabaseTransact: Sized {
    type Item;
    type Error: TransactError;
    type Future: Future<Output = (Self, Transaction, Result<Self::Item, Self::Error>)>;
    fn transact(self, trx: Transaction) -> Self::Future;
}

#[allow(deprecated)]
#[allow(clippy::needless_lifetimes)]
#[allow(clippy::type_complexity)]
mod boxed {
    use super::*;

    async fn boxed_data_fut<'t, F, T, E, D>(
        mut f: FnMutBoxed<'t, F, D>,
        trx: Transaction,
    ) -> (FnMutBoxed<'t, F, D>, Transaction, Result<T, E>)
    where
        F: for<'a> FnMut(
            &'a Transaction,
            &'a mut D,
        ) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>,
        E: TransactError,
    {
        let r = (f.f)(&trx, &mut f.d).await;
        (f, trx, r)
    }

    pub struct FnMutBoxed<'t, F, D> {
        pub f: F,
        pub d: D,
        pub m: PhantomData<&'t ()>,
    }
    impl<'t, F, T, E, D> DatabaseTransact for FnMutBoxed<'t, F, D>
    where
        F: for<'a> FnMut(
            &'a Transaction,
            &'a mut D,
        ) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>,
        F: 't + Send,
        T: 't,
        E: 't,
        D: 't + Send,
        E: TransactError,
    {
        type Item = T;
        type Error = E;
        type Future = Pin<
            Box<
                dyn Future<Output = (Self, Transaction, Result<Self::Item, Self::Error>)>
                    + Send
                    + 't,
            >,
        >;

        fn transact(self, trx: Transaction) -> Self::Future {
            boxed_data_fut(self, trx).boxed()
        }
    }
}

#[allow(deprecated)]
#[allow(clippy::needless_lifetimes)]
#[allow(clippy::type_complexity)]
mod boxed_local {
    use super::*;

    async fn boxed_local_data_fut<'t, F, T, E, D>(
        mut f: FnMutBoxedLocal<'t, F, D>,
        trx: Transaction,
    ) -> (FnMutBoxedLocal<'t, F, D>, Transaction, Result<T, E>)
    where
        F: for<'a> FnMut(
            &'a Transaction,
            &'a mut D,
        ) -> Pin<Box<dyn Future<Output = Result<T, E>> + 'a>>,
        E: TransactError,
    {
        let r = (f.f)(&trx, &mut f.d).await;
        (f, trx, r)
    }

    pub struct FnMutBoxedLocal<'t, F, D> {
        pub f: F,
        pub d: D,
        pub m: PhantomData<&'t ()>,
    }
    impl<'t, F, T, E, D> DatabaseTransact for FnMutBoxedLocal<'t, F, D>
    where
        F: for<'a> FnMut(
            &'a Transaction,
            &'a mut D,
        ) -> Pin<Box<dyn Future<Output = Result<T, E>> + 'a>>,
        F: 't,
        T: 't,
        E: 't,
        D: 't,
        E: TransactError,
    {
        type Item = T;
        type Error = E;
        type Future = Pin<
            Box<dyn Future<Output = (Self, Transaction, Result<Self::Item, Self::Error>)> + 't>,
        >;

        fn transact(self, trx: Transaction) -> Self::Future {
            boxed_local_data_fut(self, trx).boxed_local()
        }
    }
}

/// A trait that must be implemented to use `Database::transact` this application error types.
#[deprecated(
    since = "0.13.0",
    note = "use `Database::run` or `Database::runner()` instead; see the `Database::transact` docs for a migration guide"
)]
pub trait TransactError: From<FdbError> {
    fn try_into_fdb_error(self) -> Result<FdbError, Self>;
}
#[allow(deprecated)]
impl<T> TransactError for T
where
    T: From<FdbError> + TryInto<FdbError, Error = T>,
{
    fn try_into_fdb_error(self) -> Result<FdbError, Self> {
        self.try_into()
    }
}
#[allow(deprecated)]
impl TransactError for FdbError {
    fn try_into_fdb_error(self) -> Result<FdbError, Self> {
        Ok(self)
    }
}

/// A set of options that controls the behavior of `Database::transact`.
#[deprecated(
    since = "0.13.0",
    note = "use `Database::run` or `Database::runner()` instead; see the `Database::transact` docs for a migration guide"
)]
#[derive(Default, Clone, Debug)]
pub struct TransactOption {
    pub retry_limit: Option<u32>,
    pub time_out: Option<Duration>,
    pub is_idempotent: bool,
}

#[allow(deprecated)]
impl TransactOption {
    /// An idempotent TransactOption
    pub fn idempotent() -> Self {
        Self {
            is_idempotent: true,
            ..TransactOption::default()
        }
    }
}
