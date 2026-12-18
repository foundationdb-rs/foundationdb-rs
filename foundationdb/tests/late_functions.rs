//! Methods backed by a C function newer than libfdb_c 6.1 are resolved at
//! runtime: against a library that has the function they work, against an
//! older one they fail with `unsupported_operation`, without ever linking the
//! missing symbol. CI runs this against every supported release.
use foundationdb::tuple::pack;
use foundationdb::{FdbResult, RangeOption};

mod common;

const UNSUPPORTED_OPERATION: i32 = 2108;

/// `result` comes from a method that needs the release with `api_version`.
fn check<T>(name: &str, api_version: i32, result: FdbResult<T>) {
    let code = result.map(|_| ()).map_err(|e| e.code());
    if common::fdb_at_least(api_version) {
        assert_eq!(code, Ok(()), "{name} must work from {api_version}");
    } else {
        assert_eq!(
            code,
            Err(UNSUPPORTED_OPERATION),
            "{name} must be unsupported below {api_version}"
        );
    }
}

#[tokio::test]
async fn late_functions_work_or_are_unsupported() -> FdbResult<()> {
    let db = common::database().await?;
    let trx = db.create_trx()?;
    trx.set(b"test-late-functions", b"value");

    check(
        "get_approximate_size",
        620,
        trx.get_approximate_size().await,
    );
    check(
        "get_estimated_range_size_bytes",
        630,
        trx.get_estimated_range_size_bytes(b"test-late-a", b"test-late-z")
            .await,
    );
    check(
        "get_range_split_points",
        700,
        trx.get_range_split_points(b"test-late-a", b"test-late-z", 1_000_000)
            .await,
    );
    check(
        "get_main_thread_busyness",
        700,
        db.get_main_thread_busyness().await,
    );

    check(
        "get_tag_throttled_duration",
        730,
        trx.get_tag_throttled_duration().await,
    );
    check("get_total_cost", 730, trx.get_total_cost().await);
    check(
        "get_server_protocol",
        700,
        db.get_server_protocol(None).await,
    );

    // A mapped range has requirements of its own where it exists (see
    // tests/range.rs), so only the unsupported side is checked here.
    if !common::fdb_at_least(710) {
        let range = RangeOption::from((&b"test-late-a"[..], &b"test-late-z"[..]));
        let mapper = pack(&("test-late", "{K[1]}", "{...}"));
        check(
            "get_mapped_range",
            710,
            trx.get_mapped_range(&range, &mapper, 1, false).await,
        );
    }

    Ok(())
}
