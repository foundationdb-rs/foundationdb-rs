//! An application can select an API version older than its `libfdb_c`, to keep
//! the behavior it was written for. API selection is process-global, so this
//! has its own test binary.
use foundationdb::api::{self, FdbApiBuilder};
use foundationdb::metrics::ConflictKeys;
use foundationdb::{Database, FdbBindingError, FdbError};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const API_VERSION: i32 = 620;
const KEY_OUTSIDE_LEGAL_RANGE: i32 = 2004;

#[tokio::test]
async fn pinned_api_version_below_the_library() {
    if api::get_max_api_version() < API_VERSION {
        return;
    }
    FdbApiBuilder::default()
        .set_runtime_version(API_VERSION)
        .build()
        .expect("select API 620");
    assert_eq!(api::get_selected_api_version(), Some(API_VERSION));

    let db = Database::new(None).expect("open database");

    let trx = db.create_trx().expect("create transaction");
    trx.get_read_version().await.expect("read version");

    // The special keyspace is only served from API version 630.
    let code = |result: Result<Vec<_>, FdbError>| result.map(|_| ()).map_err(|e| e.code());
    assert_eq!(
        code(trx.read_conflict_ranges().await),
        Err(KEY_OUTSIDE_LEGAL_RANGE)
    );
    assert_eq!(
        code(trx.write_conflict_ranges().await),
        Err(KEY_OUTSIDE_LEGAL_RANGE)
    );
    assert_eq!(
        code(trx.conflicting_keys().await),
        Err(KEY_OUTSIDE_LEGAL_RANGE)
    );
    // The refused reads left the transaction usable.
    trx.set(b"test-api-620", b"value");
    trx.commit().await.expect("commit");

    // A commit conflict is retried, although the conflicting keys cannot be
    // read at this API version.
    let attempt = Arc::new(AtomicU64::new(0));
    let (_, metrics) = db
        .instrumented_run(|trx, _| {
            let attempt = attempt.clone();
            async move {
                let current = attempt.fetch_add(1, Ordering::SeqCst);
                let _ = trx.get(b"test-api-620-conflict", false).await?;
                if current == 0 {
                    let other = Database::new(None)?.create_trx()?;
                    other.set(b"test-api-620-conflict", b"other");
                    other
                        .commit()
                        .await
                        .map_err(|e| FdbBindingError::NonRetryableFdbError(FdbError::from(e)))?;
                }
                trx.set(b"test-api-620-conflict", b"mine");
                Ok::<_, FdbBindingError>(())
            }
        })
        .await
        .expect("the conflict is retried");
    assert!(metrics.transaction.retries >= 1);
    assert!(metrics.transaction.conflict_count >= 1);
    // The read is skipped below 630, not attempted and reported as failed.
    assert!(
        metrics
            .attempts
            .iter()
            .all(|attempt| matches!(attempt.conflicting_keys, ConflictKeys::NotRequested))
    );
}
