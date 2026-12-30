## Custom tuple types

[`custom_tuple_type.rs`](custom_tuple_type.rs) stores temperatures as keys in
the `custom-tuple-type-example` directory with layer name `temperature-v1`.
It writes 35°C, -10°C, 20°C and 0°C. A forward range scan returns -10°C, 0°C,
20°C and 35°C without sorting in Rust.

Start a local FoundationDB cluster, then run the example from the workspace root.

```sh
cargo run -p foundationdb --example custom_tuple_type
```

See [tests](../tests/) for more examples.
