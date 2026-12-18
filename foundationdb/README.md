# FoundationDB Rust Client API

This is a wrapper library around the FoundationDB (Fdb) C API. It implements futures based interfaces over the Fdb future C implementations.

## Prerequisites

* Rust 1.89.0 or more,
* FoundationDB's client installed.

## Platform Support

Support for different platforms ("targets") are organized into three tiers, each with a different set of guarantees. For more information on the policies for targets at each tier, see the [Target Tier Policy](#target-tier-policy).

| Platform       | Tier   | Notes                                                                                                                               |
|----------------|--------|-------------------------------------------------------------------------------------------------------------------------------------|
| linux x86_64   | 1      |                                                                                                                                     |
| osx x86_64     | 2      |                                                                                                                                     |
| osx Silicon    | 2      |                                                                                                                                     |
| Windows x86_64 | 3      | [Windows build has been officially discontinue, now maintained by the community](https://github.com/apple/foundationdb/issues/5135) |

For more information on the policies for targets at each tier, see the

## Target Tier Policy

### Tier 1

`Tier 1` targets can be thought of as "guaranteed to work". This means that:

* we are actively checking correctness with the [BindingTester](https://github.com/apple/foundationdb/blob/master/bindings/bindingtester/spec/bindingApiTester.md),
* we are running classic Rust tests on each pull requests,
* you can use the crate on the platform.


### Tier 2

`Tier 2` targets can be thought of as "guaranteed to build". This means that:

* we are running classic Rust tests on each pull requests,
* you can use the crate on the platform.

But we are not checking correctness.

### Tier 3

`Tier 3` targets are platforms we would like to have as Tier 2. You might be able to compile, but no CI has been set up.

## Getting Started

### Install FoundationDB

You first need to install FoundationDB. You can follow the official documentation:

* [Getting Started on Linux](https://apple.github.io/foundationdb/getting-started-linux.html)
* [Getting started on macOS](https://apple.github.io/foundationdb/getting-started-mac.html)

### Add dependencies on foundationdb-rs

```shell
cargo add foundationdb
cargo add futures
```

This Rust crate is not tied to any Async Runtime.

### Supported FoundationDB versions

There is a single build of the crate, as for the official bindings: it embeds the `fdb_c.h` and
`fdb.options` of the newest supported release (7.4) and the API version is selected at runtime.

| What                         | Supported                                                                                   |
|------------------------------|---------------------------------------------------------------------------------------------|
| Installed `libfdb_c`         | 6.1 to 7.4. A method backed by a C function newer than the installed library fails with error 2108 (`unsupported_operation`): `get_approximate_size` (6.2), `get_estimated_range_size_bytes` (6.3), `get_main_thread_busyness`, `get_range_split_points` and `get_server_protocol` (7.0), `get_mapped_range` (7.1), `get_client_status`, `get_tag_throttled_duration` and `get_total_cost` (7.3). The recipes need 7.3. |
| API version                  | By default the newest supported by both the crate and the installed library (740 with a 7.4 library). The default follows the installed library: pin it with `FdbApiBuilder::set_runtime_version` to keep the same behavior when `libfdb_c` is upgraded. |
| Clusters of another version than the installed `libfdb_c` | Through the [multi-version client](https://apple.github.io/foundationdb/api-general.html#multi-version-client): load the older client library with the `ExternalClientLibrary` or `ExternalClientDirectory` network option and select an API version that it supports. |

The [API version and `libfdb_c` guide](https://docs.rs/foundationdb/latest/foundationdb/api/index.html#guide-api-version-and-libfdb_c-version)
([source](https://github.com/foundationdb-rs/foundationdb-rs/blob/main/foundationdb/docs/api-version.md))
explains what each version controls and how to set them up: pinning the API version, upgrading a
cluster without stopping the application, reaching clusters of several versions.

### Exposed features

| Features               | Notes                                                                          |
|------------------------|--------------------------------------------------------------------------------|
| `uuid`                 | Support for the uuid crate for Tuples                                          |
| `num-bigint`           | Support for the bigint crate for Tuples                                        |
| `trace`                | Enable tracing on transaction related operations                               |

### Hello, World using the crate

We are going to use the Tokio runtime for this example:

```rust
use futures::prelude::*;

#[tokio::main]
async fn main() {
    // Optional: creating a Database initializes the client automatically.
    foundationdb::boot().expect("failed to initialize FoundationDB");

    // Have fun with the FDB API
    hello_world().await.expect("could not run the hello world");

    // The network is stopped automatically at process exit.
}

async fn hello_world() -> foundationdb::FdbResult<()> {
    let db = foundationdb::Database::default()?;

    // write a value in a retryable closure
    match db
        .run(|trx, _maybe_committed| async move {
            trx.set(b"hello", b"world");
            Ok::<_, foundationdb::FdbBindingError>(())
        })
        .await
    {
        Ok(_) => println!("transaction committed"),
        Err(_) => eprintln!("cannot commit transaction"),
    };

    // read a value
    match db
        .run(|trx, _maybe_committed| async move { Ok::<_, foundationdb::FdbBindingError>(trx.get(b"hello", false).await.unwrap()) })
        .await
    {
        Ok(slice) => assert_eq!(b"world", slice.unwrap().as_ref()),
        Err(_) => eprintln!("cannot commit transaction"),
    }

    Ok(())
}
```

## Additional notes

### The class-scheduling tutorial

The official FoundationDB's tutorial is called the [Class Scheduling](https://apple.github.io/foundationdb/class-scheduling.html). You can find the Rust version in the [examples](https://github.com/foundationdb-rs/foundationdb-rs/tree/main/foundationdb/examples).

### The blob tutorial

The official FoundationDB documentation provides also [another topic](https://apple.github.io/foundationdb/largeval.html#modeling-large-values)
which is further discussed inside a [design recipe](https://apple.github.io/foundationdb/blob.html).
A Rust implementation can be found [here](https://github.com/foundationdb-rs/foundationdb-rs/tree/main/foundationdb/examples/blob.rs).

Another [example](https://github.com/foundationdb-rs/foundationdb-rs/tree/main/foundationdb/examples/blob-with-manifest.rs),
explores how to use subspaces to attach metadata to our blob.

### Must-read documentations

* [Developer Guide](https://apple.github.io/foundationdb/developer-guide.html)
* [Data Modeling Guide](https://apple.github.io/foundationdb/data-modeling.html)

### Initialization

The Client is initialized on first use: creating a `Database` starts the network automatically, like `fdb.open()` does in the official bindings. You can also initialize it explicitly with the safe and idempotent `foundationdb::boot` function. The network then runs until process exit, where it is stopped and joined automatically. See `foundationdb::api` for more configuration options of the Fdb Client.

**Warning**: the automatic stop at process exit is meant for tests and short-lived tools. In a production application, prefer handling the network stop yourself: the network thread is the event loop driving every transaction, you may still have on-going operations at exit time, and you usually want a clean teardown. Finish or cancel your work, drop the `Database` handles, then call `foundationdb::api::stop_network()` (`foundationdb::api::disable_stop_on_exit()` additionally turns the exit hook into a no-op).

###  Migration from 0.11 to 0.12

The initialization of the foundationdb API is now safe and idempotent, and the network can no longer be stopped by dropping the boot guard (issues #132, #195). Previously you had to write:

```rust,ignore
// old, up to 0.11
let network = unsafe { foundationdb::boot() };
// do stuff
drop(network);
```

Now this can be converted to:

```rust
foundationdb::boot().expect("failed to initialize FoundationDB");
// do stuff; the network is stopped automatically at process exit
```

Calling `boot` is even optional if you create a `Database`. Tests no longer need to be serialized with `--test-threads=1`: every test can boot in any order, in parallel.

### Raw future construction

`foundationdb::future::FdbFuture::new` now requires an `unsafe` call because it
takes ownership of a raw C future. When updating a direct caller, verify that the
pointer is valid and non-null, its result matches the requested Rust type, and no
other owner will destroy the future or release its result memory. Transfer each
pointer exactly once, and document those guarantees at the call site.

### API stability

_WARNING_ Until the 1.0 release of this library, the API may be in constant flux.
