#![allow(non_upper_case_globals)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]
#![allow(clippy::unreadable_literal)]
include!(concat!(env!("OUT_DIR"), "/bindings.rs"));

// `FDB_API_VERSION`, the API version of the embedded `fdb_c.h` (also known as
// the header version), is part of the generated bindings: `build.rs` makes the
// header define it as `FDB_LATEST_API_VERSION`. It is the newest API version
// these bindings know about. The API version an application runs with is
// selected at runtime and can be any version up to this one that the loaded
// `libfdb_c` supports.

/// Functions that the oldest supported `libfdb_c` (6.1) does not provide.
///
/// A normal reference to a C function makes a binary fail to link, or to load,
/// next to a library that lacks it, even when the call is never reached. The
/// functions below are therefore not declared `extern`: each accessor looks
/// its function up in the `libfdb_c` loaded in the process, the first time it
/// is called, and returns `None` when that library is too old to have it.
///
/// Adding a function here also requires listing it in `LATE_FUNCTIONS` of
/// `build.rs`, which removes it from the generated bindings.
pub mod late {
    use super::{
        FDBDatabase, FDBFuture, FDBKey, FDBMappedKeyValue, FDBStreamingMode, FDBTransaction,
        fdb_bool_t, fdb_error_t,
    };
    use std::ffi::{CStr, c_void};
    use std::sync::OnceLock;

    /// Finds `name` in the already loaded `libfdb_c`, null if it is absent.
    #[cfg(unix)]
    fn lookup(name: &CStr) -> *mut c_void {
        // SAFETY: `dladdr` and `dlopen` only read the given pointers.
        // `RTLD_NOLOAD` never loads anything: it returns a handle on the
        // library that provides `fdb_get_max_api_version`, which is linked
        // normally and thus loaded. Searching that handle, rather than
        // `RTLD_DEFAULT`, also works when the bindings live in a shared object
        // loaded with `RTLD_LOCAL`, such as a simulation workload.
        unsafe {
            let mut info: libc::Dl_info = std::mem::zeroed();
            let anchor = super::fdb_get_max_api_version as *const c_void;
            if libc::dladdr(anchor, &mut info) == 0 || info.dli_fname.is_null() {
                return std::ptr::null_mut();
            }
            let handle = libc::dlopen(info.dli_fname, libc::RTLD_LAZY | libc::RTLD_NOLOAD);
            if handle.is_null() {
                return std::ptr::null_mut();
            }
            let symbol = libc::dlsym(handle, name.as_ptr());
            // Only drops the reference taken by `dlopen` above.
            libc::dlclose(handle);
            symbol
        }
    }

    /// Finds `name` in the already loaded `fdb_c.dll`, null if it is absent.
    #[cfg(windows)]
    fn lookup(name: &CStr) -> *mut c_void {
        use std::ffi::c_char;
        unsafe extern "system" {
            fn GetModuleHandleA(module_name: *const c_char) -> *mut c_void;
            fn GetProcAddress(module: *mut c_void, proc_name: *const c_char) -> *mut c_void;
        }
        // SAFETY: both calls only read the given NUL-terminated strings.
        unsafe {
            let module = GetModuleHandleA(c"fdb_c.dll".as_ptr());
            if module.is_null() {
                return std::ptr::null_mut();
            }
            GetProcAddress(module, name.as_ptr())
        }
    }

    macro_rules! late_functions {
        ($(
            $(#[$meta:meta])*
            fn $name:ident($($arg:ident: $ty:ty),* $(,)?) -> $ret:ty;
        )*) => {$(
            $(#[$meta])*
            pub fn $name() -> Option<unsafe extern "C" fn($($arg: $ty),*) -> $ret> {
                static ADDRESS: OnceLock<usize> = OnceLock::new();
                let address = *ADDRESS.get_or_init(|| {
                    let name = concat!(stringify!($name), "\0");
                    let name = CStr::from_bytes_with_nul(name.as_bytes())
                        .expect("a function name has no interior NUL");
                    lookup(name) as usize
                });
                if address == 0 {
                    return None;
                }
                // SAFETY: a non-null address is the one of the C function
                // `$name` of the loaded libfdb_c, whose signature is the one
                // declared here, copied from `fdb_c.h`.
                Some(unsafe {
                    std::mem::transmute::<usize, unsafe extern "C" fn($($ty),*) -> $ret>(address)
                })
            }
        )*};
    }

    late_functions! {
        /// `fdb_future_get_version`, provided by every `libfdb_c` but usable
        /// only below API version 620: it is what `fdb_future_get_int64`
        /// replaced, and the fallback when that one is absent (6.1).
        fn fdb_future_get_version(f: *mut FDBFuture, out_version: *mut i64) -> fdb_error_t;

        /// `fdb_future_get_int64`, provided by `libfdb_c` 6.2 and newer.
        fn fdb_future_get_int64(f: *mut FDBFuture, out: *mut i64) -> fdb_error_t;

        /// `fdb_transaction_get_approximate_size`, provided by `libfdb_c` 6.2 and newer.
        fn fdb_transaction_get_approximate_size(tr: *mut FDBTransaction) -> *mut FDBFuture;

        /// `fdb_transaction_get_estimated_range_size_bytes`, provided by `libfdb_c` 6.3 and newer.
        fn fdb_transaction_get_estimated_range_size_bytes(
            tr: *mut FDBTransaction,
            begin_key_name: *const u8,
            begin_key_name_length: i32,
            end_key_name: *const u8,
            end_key_name_length: i32,
        ) -> *mut FDBFuture;

        /// `fdb_database_get_main_thread_busyness`, provided by `libfdb_c` 7.0 and newer.
        fn fdb_database_get_main_thread_busyness(db: *mut FDBDatabase) -> f64;

        /// `fdb_future_get_uint64`, provided by `libfdb_c` 7.0 and newer.
        fn fdb_future_get_uint64(f: *mut FDBFuture, out: *mut u64) -> fdb_error_t;

        /// `fdb_database_get_server_protocol`, provided by `libfdb_c` 7.0 and newer.
        fn fdb_database_get_server_protocol(
            db: *mut FDBDatabase,
            expected_version: u64,
        ) -> *mut FDBFuture;

        /// `fdb_future_get_key_array`, provided by `libfdb_c` 7.0 and newer.
        fn fdb_future_get_key_array(
            f: *mut FDBFuture,
            out_key_array: *mut *const FDBKey,
            out_count: *mut i32,
        ) -> fdb_error_t;

        /// `fdb_transaction_get_range_split_points`, provided by `libfdb_c` 7.0 and newer.
        fn fdb_transaction_get_range_split_points(
            tr: *mut FDBTransaction,
            begin_key_name: *const u8,
            begin_key_name_length: i32,
            end_key_name: *const u8,
            end_key_name_length: i32,
            chunk_size: i64,
        ) -> *mut FDBFuture;

        /// `fdb_future_get_mappedkeyvalue_array`, provided by `libfdb_c` 7.1 and newer.
        fn fdb_future_get_mappedkeyvalue_array(
            f: *mut FDBFuture,
            out_kv: *mut *const FDBMappedKeyValue,
            out_count: *mut i32,
            out_more: *mut fdb_bool_t,
        ) -> fdb_error_t;

        /// `fdb_transaction_get_mapped_range`, provided by `libfdb_c` 7.1 and newer.
        fn fdb_transaction_get_mapped_range(
            tr: *mut FDBTransaction,
            begin_key_name: *const u8,
            begin_key_name_length: i32,
            begin_or_equal: fdb_bool_t,
            begin_offset: i32,
            end_key_name: *const u8,
            end_key_name_length: i32,
            end_or_equal: fdb_bool_t,
            end_offset: i32,
            mapper_name: *const u8,
            mapper_name_length: i32,
            limit: i32,
            target_bytes: i32,
            mode: FDBStreamingMode,
            iteration: i32,
            snapshot: fdb_bool_t,
            reverse: fdb_bool_t,
        ) -> *mut FDBFuture;

        /// `fdb_database_get_client_status`, provided by `libfdb_c` 7.3 and newer.
        fn fdb_database_get_client_status(db: *mut FDBDatabase) -> *mut FDBFuture;

        /// `fdb_create_database_from_connection_string`, provided by `libfdb_c` 7.3 and newer.
        fn fdb_create_database_from_connection_string(
            connection_string: *const std::ffi::c_char,
            out_database: *mut *mut FDBDatabase,
        ) -> fdb_error_t;

        /// `fdb_future_get_double`, provided by `libfdb_c` 7.3 and newer.
        fn fdb_future_get_double(f: *mut FDBFuture, out: *mut f64) -> fdb_error_t;

        /// `fdb_transaction_get_tag_throttled_duration`, provided by `libfdb_c` 7.3 and newer.
        fn fdb_transaction_get_tag_throttled_duration(tr: *mut FDBTransaction) -> *mut FDBFuture;

        /// `fdb_transaction_get_total_cost`, provided by `libfdb_c` 7.3 and newer.
        fn fdb_transaction_get_total_cost(tr: *mut FDBTransaction) -> *mut FDBFuture;
    }
}
