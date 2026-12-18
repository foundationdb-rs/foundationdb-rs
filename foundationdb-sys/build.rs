extern crate bindgen;

use std::env;
use std::path::PathBuf;

/// The embedded `fdb_c.h`, always the newest supported FoundationDB release.
///
/// The header only bounds what the crate can declare. Which API version is
/// used is selected at runtime (`fdb_select_api_version_impl`), and the loaded
/// `libfdb_c` has to provide every function the bindings link against, that is
/// every function of the header except `LATE_FUNCTIONS`.
const INCLUDE_PATH: &str = "./include";

/// Functions of the embedded header that the oldest supported `libfdb_c`
/// (6.1) does not provide. A binary that references one of them fails to link
/// or to load next to such a library, even if it never calls it. They are
/// left out of the generated bindings and resolved at runtime instead, by
/// `foundationdb_sys::late`, which must declare each of them.
const LATE_FUNCTIONS: &[&str] = &[
    // FoundationDB 6.2
    "fdb_future_get_int64",
    "fdb_transaction_get_approximate_size",
    // FoundationDB 6.3
    "fdb_transaction_get_estimated_range_size_bytes",
    // FoundationDB 7.0
    "fdb_database_get_main_thread_busyness",
    "fdb_database_get_server_protocol",
    "fdb_future_get_key_array",
    "fdb_future_get_uint64",
    "fdb_transaction_get_range_split_points",
    // FoundationDB 7.1
    "fdb_future_get_mappedkeyvalue_array",
    "fdb_transaction_get_mapped_range",
    // FoundationDB 7.3
    "fdb_create_database_from_connection_string",
    "fdb_database_get_client_status",
    "fdb_future_get_double",
    "fdb_transaction_get_tag_throttled_duration",
    "fdb_transaction_get_total_cost",
];

fn main() {
    // Link against fdb_c.
    println!("cargo:rustc-link-lib=fdb_c");

    println!("cargo:rerun-if-changed={INCLUDE_PATH}");
    println!("cargo:rerun-if-env-changed=FDB_CLIENT_LIB_PATH");
    if let Ok(lib_path) = env::var("FDB_CLIENT_LIB_PATH") {
        println!("cargo:rustc-link-search=native={lib_path}");
    }

    // Include the link directory for macOS.
    // Since Rust 1.91, /usr/local/lib is no longer searched automatically on macOS.
    // See: https://github.com/rust-lang/rust/pull/131477
    // See: https://github.com/rust-lang/rust/issues/147010
    #[cfg(target_os = "macos")]
    println!("cargo:rustc-link-search=/usr/local/lib");

    // Include the link directory for the .lib file on windows (which will resolve to
    // the shared library, at runtime)
    #[cfg(target_os = "windows")]
    println!("cargo:rustc-link-search=C:/Program Files/foundationdb/lib/foundationdb");

    let out_path = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is not defined!"));

    // `FDB_USE_LATEST_API_VERSION` makes `fdb_c.h` define `FDB_API_VERSION` as
    // `FDB_LATEST_API_VERSION`, which bindgen exports as a constant.
    let mut builder = bindgen::Builder::default();
    // No `extern` declaration for the functions resolved at runtime: nothing
    // can link against them by mistake (see `LATE_FUNCTIONS`).
    for function in LATE_FUNCTIONS {
        builder = builder.blocklist_function(function);
    }
    let bindings = builder
        .clang_arg(format!("-I{INCLUDE_PATH}"))
        .clang_arg("-DFDB_USE_LATEST_API_VERSION")
        .header(format!("{INCLUDE_PATH}/fdb_c.h"))
        .generate_comments(true)
        .layout_tests(false)
        .generate()
        .expect("Unable to generate FoundationDB bindings");
    bindings
        .write_to_file(out_path.join("bindings.rs"))
        .expect("Couldn't write bindings!");
}
