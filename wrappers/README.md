# Wrappers

This directory contains a collection of wrappers and their implementations. The general scheme to use these is by doing the following:

```toml
[features]
shuttle = [
   "tokio/shuttle",
   "parking-lot/shuttle",
   # ... etc. for all wrapped dependencies
]

[dependencies]
tokio = { package = "shuttle-tokio", version = "1" }
parking_lot = { package = "shuttle-parking_lot", version = "0.12" }
# ... etc. for all wrapped dependencies
```

When running without the `shuttle` feature flag enabled, the code will behave as normal (ie., run with primitives from `std`, `rand`, `tokio` etc), and when the `shuttle` feature flag is enabled, the code will use primitives which are compatible with Shuttle.

When depending on many crates with wrappers, the entries in the `shuttle` feature may become fairly long. You also run the risk of forgetting to update the list when adding a dependency, causing you to not use the Shuttle-compatible version when running under Shuttle. To solve these issues, the [shuttle-enabler](shuttle_enabler) crate exists. To use it, make your `Cargo.toml` the following instead of the above:

```toml
[features]
shuttle = [
   "shuttle-enabler/shuttle",
]

[dependencies]
shuttle-enabler = "0.1.0"
tokio = { package = "shuttle-tokio", version = "1" }
parking_lot = { package = "shuttle-parking_lot", version = "0.12" }
```

`shuttle-enabler`'s `shuttle` feature enables the `shuttle` feature of every wrapper in this directory. Because Cargo compiles each crate once with the union of the features requested of it, your own `tokio` dependency is the same `shuttle-tokio` crate and so gets swapped too, without being named in the list. Adding another wrapped dependency later needs no change to the feature list.

Note that depending on `shuttle-enabler` will cause all crates in `shuttle-enabler` to be compiled when the `shuttle` flag is enabled. Note also that this relies on your dependency on a wrapper and `shuttle-enabler`'s dependency on it resolving to semver-compatible versions; if they do not, Cargo builds two separate copies and only `shuttle-enabler`'s gets the `shuttle` feature, leaving your code on the real implementation. See [shuttle_enabler/README.md](shuttle_enabler/README.md) for details.

## Keeping std primitives out

A `std` primitive left in the code still compiles and runs under Shuttle, but Shuttle can't see it. [backdoor](backdoor) has a `clippy.toml` that rejects the `std` paths in a clippy pass with the `shuttle` feature, and the `shuttle-backdoor` crate for the deliberate exceptions.

## A note on versioning

The wrappers use minimal version constraints for the crates they wrap:
- For crates at version 1.x or higher (like `tokio`, `lazy_static`), the dependency is set to `1`
- For crates at version 0.x (like `rand`, `parking_lot`), the dependency is the minor version (e.g., `0.8`, `0.12`)

Thus, by default, cargo will select the latest compatible version of the wrapped crate.

This means that if no further constraining of the versioning is done, then depending on the wrapper will give you the latest version of the wrapped crate. If you want to use a specific version of a crate, or want to constrain the versioning, then this can be done by adding a second field in your `Cargo.toml`.

For example, if you want to pin `tokio` to `1.36.0`, you can add the following:

```toml
[dependencies]
tokio = { package = "shuttle-tokio", version = "1" }
tokio-version-importer-do-not-use-directly = { package = "tokio", version = "=1.36.0" }
```

A more robust alternative which removes the possibility of accidentally using the version importer crate is the following:
- create a dedicated `versions` crate that specifies the dependency versions you want (e.g., for `tokio`)
- have all your crates depend on this `versions` crate

For projects spanning multiple workspaces, you should use workspace dependencies with `workspace = true`.
