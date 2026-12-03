# Third-party crates patched for wasm32

Laravel for Rust builds for `wasm32-unknown-unknown` (Cloudflare Workers) on this branch. These dependencies don't, so an application patches them from here:

| Crate | Pulled in by | Change |
| --- | --- | --- |
| `crossterm` 0.29.0 | `comfy-table`'s `tty` feature (console tables) | no terminal on wasm32: size, raw mode and the like return an error |
| `symlink` 0.1.0 | `tracing-appender` | an `unsupported` module for targets that are neither Unix nor Windows: every call returns an error |

```toml
[patch.crates-io]
crossterm = { git = "https://github.com/packstub/rust-framework", branch = "wasm32" }
symlink = { git = "https://github.com/packstub/rust-framework", branch = "wasm32" }
```

Each crate keeps its own license files.
