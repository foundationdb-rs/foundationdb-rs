use foundationdb as fdb;
use rand::RngExt;
use rand::distr::Alphanumeric;

/// generate random string. Foundationdb watch only fires when value changed, so updating with same
/// value twice will not fire watches. To make examples work over multiple run, we use random
/// string as a value.
#[allow(unused)]
pub fn random_str(len: usize) -> String {
    rand::rng()
        .sample_iter(&Alphanumeric)
        .take(len)
        .map(char::from)
        .collect()
}

#[allow(unused)]
pub async fn database() -> fdb::FdbResult<fdb::Database> {
    fdb::Database::new_compat(None).await
}

/// Whether the installed `libfdb_c` is at least the release with this API
/// version (630 for 6.3, 710 for 7.1, ...). Tests of an operation that an
/// older release lacks return early when this is false: the crate is a single
/// build, tested in CI against every supported release with a matching cluster.
#[allow(unused)]
pub fn fdb_at_least(api_version: i32) -> bool {
    fdb::api::get_max_api_version() >= api_version
}
