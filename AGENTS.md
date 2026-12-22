# AGENTS.md

This file provides guidance to coding agents (Claude Code, etc.) when working with code in
this repository. Claude Code loads it via `@AGENTS.md` from `CLAUDE.md`.

## What this is

`foundationdb-rs` is a futures-based Rust client for FoundationDB layered over the FDB C API.
It is a Cargo workspace (resolver 2, Rust edition 2024, MSRV 1.89.0). Like the official
bindings, there is a single build: it embeds the headers of the newest supported FDB release
(7.4) and the API version is selected at runtime.

## Build / test / lint

The FDB headers are embedded and there is no feature to select, so plain cargo commands
work as soon as `libfdb_c` is available to link (works under Nix):

```bash
cargo build -p foundationdb
cargo test -p foundationdb
cargo clippy-all           # alias: whole-workspace clippy, all features, -D warnings (run before pushing)
```

Always run `cargo fmt --all` and `cargo clippy-all` before committing (CI gates on both;
`cargo clippy-all` is exactly what CI runs).

Other crates:
```bash
cargo test -p foundationdb-tuple --all-features
```

Run a single test: `cargo test -p foundationdb <test_name>` (append filters after `--`). Most
`foundationdb` integration tests need a reachable FDB cluster.

### Running tests against a real cluster

Unit tests in `foundationdb` talk to a live cluster. Agents may reuse an
existing configured local Docker cluster, or start and configure one with
these commands when tests need it, without additional confirmation:
```bash
docker run -p 4500:4500 --name fdb --rm -d foundationdb/foundationdb:7.4.6
docker exec fdb fdbcli --exec "configure new single memory"
```
The cluster file must point at it (e.g. `/etc/foundationdb/fdb.cluster`).

### Nix

`nix develop` provides the toolchain, clang/bindgen, `fdbserver74`/`libfdb74`, the Python
venv for the bindingtester, and release tooling. Env vars (LIBCLANG_PATH, FDB_CLIENT_LIB_PATH,
etc.) are set by `flake.nix`.

The Rust toolchain is pinned to the workspace MSRV (`1.89.0`) via `rust-toolchain.toml`, which
`flake.nix` reads (`fromRustupToolchainFile`). So `nix develop` (and any local rustup) builds
at MSRV, catching features stabilized after the MSRV before CI does.

## FDB versions and feature flags

There are no per-version cargo features. The rules, the same as for the official bindings:

- `foundationdb-sys` and `foundationdb-gen` embed one `fdb_c.h` / `fdb.options`, those of the
  newest supported release. `foundationdb_sys::FDB_API_VERSION` is that header version.
- The API version is a runtime choice (`FdbApiBuilder::set_runtime_version`). The default is
  `api::get_default_api_version()`: the header version capped by what the loaded `libfdb_c`
  supports, which is also passed as header version to `fdb_select_api_version_impl`.
- The oldest supported `libfdb_c` is 6.1. A normal reference to a C function makes the binary
  fail to link or load next to a library that lacks it, so **a C function newer than 6.1 must
  never be linked**: list it in `LATE_FUNCTIONS` (`foundationdb-sys/build.rs`), declare it in
  `foundationdb_sys::late`, and return `error::unsupported_operation()` (2108) when the
  accessor gives `None` (`future::maybe_unsupported` for futures). Update the README table.
- Tests of such an operation return early with `common::fdb_at_least(<api version>)`: CI runs
  the same build against a real library and cluster of every supported line (6.1 to 7.4).
- Clusters of another version are reached through the multi-version client, not through
  another build.

Features of `foundationdb`: `uuid` + `recipes` (defaults), `num-bigint`, `trace`.

## Architecture

Layered, bottom to top:

- **foundationdb-sys** - raw `bindgen` FFI to `libfdb_c`. The embedded headers of the newest
  supported release live in `foundationdb-sys/include/`.
- **foundationdb-gen** - parses `fdb.options` XML and emits type-safe option enums
  (`DatabaseOption`/`TransactionOption`/`NetworkOption`) with `code()` + unsafe `apply()`.
  Invoked from `foundationdb/build.rs` at build time; output lands in `OUT_DIR/options.rs`.
- **foundationdb-tuple** - the FDB tuple layer (pack/unpack with type codes), `Subspace`,
  `Versionstamp`. Re-exported from the main crate.
- **foundationdb** - the public async API. Key files in `foundationdb/src/`:
  - `api.rs` - process-global `NetworkLifecycle` state machine managing the C API and the
    network event-loop: safe idempotent `boot()`, lazy start from `Database` constructors,
    automatic stop + join at process exit (main-thread TLS guard armed by `#[ctor]`, atexit
    hook as fallback; see the "Stopping the network at process exit" comment), explicit
    `stop_network()`.
  - `database.rs` - `Database` and the entry points of the retry runner: `run()`,
    `runner()` (builder), `run_with_hooks()`, `instrumented_run()`.
  - `runner.rs` - the retry runner itself: one attempt (closure + commit), the retry loop
    on top of it (classification, `on_error`, backoff), the observational `RunnerHooks`
    trait with its `()`/`&H`/`Option<H>`/`(A, B)` impls, `MetricsHooks`, and the typed
    `RetryPolicy` (`NativeRetryPolicy` by default).
  - `transaction.rs` - `Transaction` (get/set/clear/atomic_op), commit/retry error types.
  - `future.rs` - `FdbFuture<T>`: non-blocking poll of `FDBFuture` + waker callback, the
    bridge to async/await across the network thread.
  - `directory/` - `Directory` trait + `DirectoryLayer` (hierarchical tuple-prefixed paths).
  - `keyselector.rs`, `tuple.rs`, `error.rs` (`FdbError`/`FdbBindingError`), `metrics.rs`,
    `recipes/`.

What is generated vs hand-written: options and their apply methods are **generated**; retry
loop, transaction lifecycle, directory/tuple layers are **hand-written**.

### Other workspace crates

- **foundationdb-bindingtester** - implements Apple's official bindingtester protocol; how we
  prove spec compliance against the Python bindings.
- **foundationdb-simulation** - load Rust workloads (`RustWorkload` trait) into FDB's
  deterministic simulator as a cdylib. Only the C workload ABI is supported
  (`useCAPI = true`): it needs `fdbserver` >= 7.4.6 (7.4.3/.4/.5 have an incompatible ABI).
  The workload shares C++ objects with `fdbserver` through `libfdb_c`, so the `libfdb_c` it
  loads must be the one of the `fdbserver` release running it.
- **foundationdb-sims** - the simulation workloads that verify the main crates (cursors,
  leader election, ...), all in one cdylib that picks the workload by `workloadName`. Test
  files in `foundationdb-sims/test_files/`. Unpublished.
- **foundationdb-profiling** - decodes FDB client transaction profiling data; does no I/O
  and has no fdb-rs runtime dependency, the caller reads the rows with its own bindings.

## Correctness testing (bindingtester)

The bindingtester runs our implementation against the official spec and compares with the
Python bindings. It needs a running cluster and the Python venv:
```bash
cargo build -p bindingtester
./scripts/setup_bindingtester.sh target/debug/bindingtester   # one-time
./scripts/run_bindingtester.sh 1000                            # N iterations
```
CI runs this hourly and on PRs labelled `correctness`.

## Conventions

- Commit messages follow Conventional Commits (`feat`, `fix`, `docs`, `chore`, ...).
- `CHANGELOG.md` files are generated by release-plz / git-cliff. Do not hand-edit them.
- Never gate code on an FDB version at compile time. Behaviour that depends on the API
  version must branch on the version selected at runtime.
- `boot()` is safe and idempotent; tests can boot (or just create a `Database`) in any order,
  in parallel. Never call `api::stop_network()` in tests except the dedicated lifecycle test
  (`foundationdb/tests/api.rs`): it is terminal for the process.
- Control flow must never depend on wall-clock time (`Instant::now()`, `SystemTime`): it is
  not reproducible under FDB's deterministic simulator (simulated time comes from
  `WorkloadContext::now()`, which `Instant` knows nothing about). Any time that influences
  behavior must come from a caller-pluggable source (see the `Clock` trait in
  `foundationdb/src/env.rs`; measure with `monotonic()`, persist with `wall()`).
  Wall-clock is acceptable only for observational output
  (metrics durations, logs) that nothing branches on.
