# Guide: API version and `libfdb_c` version

This guide explains which versions are involved when an application uses this
crate, what each of them controls, and how to set them up. It is written against
the FoundationDB source code: the statements about the client library come from
`bindings/c/fdb_c.cpp`, `fdbclient/ReadYourWrites.cpp`,
`fdbclient/NativeAPI.cpp`, `fdbclient/MultiVersionTransaction.cpp` and the
upstream [API version upgrade guide].

## The four versions

| Version | Example | Who chooses it | What it controls |
|---|---|---|---|
| Cluster version | 7.3.69 | Whoever operates the cluster | The network protocol the `fdbserver` processes speak. |
| Client library version | 7.3.69 | Whoever installs `libfdb_c` on the machine of the application | Which clusters the application can talk to, and which C functions exist. |
| API version | 730 | The application, once per process, at startup | The behavior of the client library. |
| Header version of the crate | 740 | This crate (fixed for a crate release) | The newest API version the crate knows. |

The names are close, the roles are not:

- The **client library** is what connects to a cluster. A client library only
  talks to clusters of its own release line (same `major.minor`: a 7.3 library
  talks to any 7.3.x cluster, not to a 7.1 or a 7.4 one).
- The **API version** is not a network or cluster property. It never decides
  which cluster can be reached. It is a contract between the application and
  the client library: "behave as FoundationDB did at version N".

## Why the API version exists

FoundationDB sometimes changes what an existing call does. An application
written for the old behavior would silently break the day the client library is
upgraded. To prevent that, every client library still implements the old
behaviors and asks the application which one it was written for. That answer
is the API version.

Changes that depend on the API version, as examples:

| From API version | Change |
|---|---|
| 510 | The atomic operations `AND` and `MIN` treat a missing key differently. |
| 520 | Versionstamped keys and values carry a 4-byte offset instead of a 2-byte one. |
| 610 | `on_error` with a non-retryable error puts the transaction in an error state instead of partially resetting it. The timeout and retry options are no longer reset by `on_error`. |
| 630 | Reads in `\xff\xff` are served by the special key space (conflicting keys, conflict ranges, and more). |
| 700 | Committing a transaction no longer partially resets it. |
| 730 | With the multi-version client, an external client library that fails to load is an error instead of being ignored. |

So selecting API version 710 on a 7.4 library gives the behavior of 7.1, and
upgrading `libfdb_c` does not change what the application observes. The
complete list is in the upstream [API version upgrade guide].

The API version does not hide functions: a method of this crate works at any
API version as long as the installed library has the C function behind it (see
[Methods that need a recent library](#methods-that-need-a-recent-library)).

## The rules

1. **Library and cluster: same release line.** Otherwise the application does
   not fail, it waits: the client keeps trying to connect. Reaching a cluster of
   another line takes the [multi-version client](#the-multi-version-client).
2. **API version ≤ what the installed library supports.**
   [`get_max_api_version`] gives that maximum: 710 for a 7.1 library, 740 for a
   7.4 one.
3. **API version ≤ header version of the crate** (740).
4. **One API version per process, selected before anything else.** It cannot be
   changed afterwards. Selecting another value fails with error 2201.
5. **With the multi-version client, the API version must be supported by every
   client library that is loaded**, so it is bounded by the oldest one.
6. **This crate is tested from API version 610**, the default with the oldest
   supported `libfdb_c` (6.1). Older API versions can be selected, and one test
   runs versionstamped operations at 510, but nothing else is verified below
   610. The versionstamp helpers of the tuple layer take the API version as an
   argument, because the offset they append changed at 520: pass them the
   version the process selected.

The same rules apply to the official bindings. What differs is who picks the
header version: the Go and Java bindings are released with FoundationDB and
require a library at least as recent as themselves, while this crate caps its
header version by what the installed library supports, so that one crate
release loads next to any library from 6.1 to 7.4.

## What the crate does by default

When the application selects nothing, the crate selects
[`get_default_api_version`]: the newest version supported by both the crate and
the installed library.

| Installed `libfdb_c` | Default API version |
|---|---|
| 6.1 | 610 |
| 6.2 | 620 |
| 6.3 | 630 |
| 7.0 | 700 |
| 7.1 | 710 |
| 7.3 | 730 |
| 7.4 | 740 |

<div class="warning">

The default follows the installed library. It is convenient for tests and
tools, but it means that upgrading `libfdb_c` also changes the behavior of the
client, which is what the API version is meant to prevent. A production
application should select its API version explicitly, like the official
bindings require.

</div>

## Selecting the API version

Select it once, at the very beginning of `main`, before any
[`Database`](crate::Database) is created:

```no_run
use foundationdb::api::FdbApiBuilder;

fn main() -> foundationdb::FdbResult<()> {
    // The application was written and tested against the behavior of 7.3.
    FdbApiBuilder::default().set_runtime_version(730).build()?;

    // Creating a Database starts the network if needed.
    let db = foundationdb::Database::default()?;
    # drop(db);
    Ok(())
}
```

`build()` returns a [`NetworkBuilder`], on which network options can be set
before `boot()`. Dropping it is fine: the first `Database` starts the network.

To see what a process runs with:

```no_run
use foundationdb::api;

println!("library supports up to {}", api::get_max_api_version());
println!("default would be {}", api::get_default_api_version());
println!("selected: {:?}", api::get_selected_api_version());
```

## Setups

### One cluster, library of the same release line

The common case. Install the `libfdb_c` of the release line of the cluster and
select the API version the application was tested with, at most the one of that
line.

| Cluster | Install `libfdb_c` | Select API version |
|---|---|---|
| 7.4.x | 7.4.x | up to 740 |
| 7.3.x | 7.3.x | up to 730 |
| 7.1.x | 7.1.x | up to 710 |
| 6.3.x | 6.3.x | up to 630 |

### Upgrading a cluster without stopping the application

Example: from 7.1 to 7.3.

1. Keep the API version at 710 (select it explicitly if the application relied
   on the default).
2. Give the application both client libraries: one is the installed
   `libfdb_c`, the other is loaded through the
   [multi-version client](#the-multi-version-client). Restart it. It still
   talks to the 7.1 cluster.
3. Upgrade the cluster. The client switches to the 7.3 library by itself.
   Operations in flight fail with error 1039 (`cluster_version_changed`), which
   is retryable: [`Database::run`](crate::Database::run) retries it. During a
   commit, treat it like `commit_unknown_result`.
4. Once the cluster is upgraded for good, remove the 7.1 library.
5. Only then, raise the API version to 730 if the application wants the new
   behavior. Raising it earlier would make the 7.1 library unusable, and the
   application would lose the cluster.

### One application, clusters of several release lines

The same as step 2 above, permanently: one installed library, the others as
external clients, and an API version that the oldest library supports.

### Simulation workloads

A workload of `foundationdb-simulation` runs inside `fdbserver` and uses the
`libfdb_c` of that very `fdbserver`. There is nothing to install or select: the
registration macros select the newest API version supported by both the crate
and that library.

## The multi-version client

The installed library can load other client libraries and route every call to
the one that speaks the protocol of the cluster. The other libraries are given
with the network options `ExternalClientLibrary` (one file) or
`ExternalClientDirectory` (a directory):

```no_run
use foundationdb::api::FdbApiBuilder;
use foundationdb::options::NetworkOption;

fn main() -> foundationdb::FdbResult<()> {
    // 7.4 is installed, a 7.1 library is in the directory: 710 is the newest
    // API version that both support.
    let network = FdbApiBuilder::default()
        .set_runtime_version(710)
        .build()?
        .set_option(NetworkOption::ExternalClientDirectory(
            "/usr/lib/foundationdb/multiversion".to_string(),
        ))?;
    let _guard = network.boot()?;

    let db = foundationdb::Database::default()?;
    # drop(db);
    Ok(())
}
```

The same options can come from the environment, without any code: the client
library reads `FDB_NETWORK_OPTION_<OPTION_NAME>` variables when the first
network option is set or, at the latest, when the network is set up:

```text
FDB_NETWORK_OPTION_EXTERNAL_CLIENT_DIRECTORY=/usr/lib/foundationdb/multiversion
```

Things to know:

- The API version must be supported by every library. Below API version 730 a
  library that cannot be used is skipped silently, and the cluster it was meant
  for is simply never reached. From 730 it is an error.
- Give one library per release line. Two patch releases of the same line are
  both compatible with the cluster, and the client may not pick the newest.
- Each library runs its own network thread and writes its own trace files.
- The right library is only known once the client reached the cluster, so the
  first operations can fail with `cluster_version_changed` (retryable).

## Methods that need a recent library

The API version does not decide whether a function exists, the installed
library does. The crate never links a C function newer than 6.1: it looks it up
when it is called, and the method fails with error 2108
(`unsupported_operation`) when the library does not have it.

| Method | Needs `libfdb_c` |
|---|---|
| `Transaction::get_approximate_size` | 6.2 |
| `Transaction::get_estimated_range_size_bytes` | 6.3 |
| `Database::get_main_thread_busyness`, `Transaction::get_range_split_points` | 7.0 |
| `Transaction::get_mapped_range`, `Transaction::get_mapped_ranges` | 7.1 |
| `Database::get_client_status` | 7.3 |

Three methods depend on the API version instead, because they read the special
key space: `Transaction::conflicting_keys`, `Transaction::read_conflict_ranges`
and `Transaction::write_conflict_ranges` need API version 630 or newer, and
fail with error 2004 (`key_outside_legal_range`) below.

Options follow the installed library too: the crate exposes the options of
7.4, and an option newer than the installed library is refused or ignored by
it, whatever the API version.

## Migrating from the `fdb-X_Y` features

Up to 0.12 the crate was compiled for one FoundationDB release, chosen with a
cargo feature (`fdb-7_1`, `fdb-7_3`, ...). There is now a single build and the
features are gone.

1. **Remove the features from `Cargo.toml`**: `fdb-5_1` to `fdb-7_4` and
   `embedded-fdb-include`. Cargo refuses a feature that does not exist, so the
   build tells you where they are. `uuid`, `num-bigint`, `trace` and `recipes`
   are unchanged.

   ```toml
   # before
   foundationdb = { version = "0.12", features = ["embedded-fdb-include", "fdb-7_1"] }
   # after
   foundationdb = "0.13"
   ```

2. **Pin the API version if the feature was older than the installed
   library.** The feature also fixed the default API version: `fdb-7_1` meant
   710, whatever library was installed. The default now follows the library
   (730 next to a 7.3 library). To keep the behavior you had, select the old
   value explicitly, as shown in
   [Selecting the API version](#selecting-the-api-version).

3. **Do not change the installed `libfdb_c`.** A library from 6.1 to 7.4 keeps
   working. With `libfdb_c` 5.1, 5.2 or 6.0, stay on 0.12: these need the
   Cluster API, which is gone, together with `Database::new_compat` and the
   `Cluster` type. Use `Database::new` or `Database::default`.

4. **Expect methods instead of compile errors.** Every method now exists in
   every build. One that the installed library cannot serve fails at runtime
   with error 2108, or 2004 for the special key space reads (see
   [Methods that need a recent library](#methods-that-need-a-recent-library)),
   where it used not to compile.

5. **Simulation workloads** (`foundationdb-simulation`): remove `fdb-7_1`,
   `fdb-7_3`, `cpp-abi` and `fdb-docker`. Only the C workload ABI remains, which
   needs `fdbserver` 7.4.6 or newer and `useCAPI = true` in the test file.
   Workloads for `fdbserver` 7.1 and 7.3 stay on the previous release of
   `foundationdb-simulation`.

6. **`foundationdb-sys` users**: the functions newer than 6.1 are no longer
   `extern` declarations. Get them through `foundationdb_sys::late`, which
   returns `None` when the loaded library does not have them.

## Errors and what they mean

| Code | Name | Meaning here |
|---|---|---|
| 2201 | `api_version_already_set` | The process already selected another API version. |
| 2202 | `api_version_invalid` | The requested API version is newer than [`get_default_api_version`]. Install a newer `libfdb_c`, or select a lower version. |
| 2203 | `api_version_not_supported` | A client library refuses this API version. With the multi-version client and API version 730 or newer, it can come from an external library that is older than the API version. |
| 2204 | `api_function_missing` | With the multi-version client and API version 730 or newer: an external library lacks a function that the API version requires. Select an API version that this library supports. |
| 2108 | `unsupported_operation` | The installed library is older than the function behind the method. |
| 2004 | `key_outside_legal_range` | Among other causes: a special key space read below API version 630. |
| 1039 | `cluster_version_changed` | The multi-version client switched to another library. Retryable. |

No error at all, and transactions that never complete: check rule 1 first. A
library that cannot speak to the cluster keeps waiting for one that it
understands.

[API version upgrade guide]: https://apple.github.io/foundationdb/api-version-upgrade-guide.html
[`get_max_api_version`]: crate::api::get_max_api_version
[`get_default_api_version`]: crate::api::get_default_api_version
[`NetworkBuilder`]: crate::api::NetworkBuilder
