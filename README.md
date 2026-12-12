# FileMint

Independent local filesystem manager. Rust + embedded Web UI; target: a single Linux musl binary for Linux hosts.

## Development baseline

Run against a **temporary test directory only**: `cargo run -- --root /path/to/test-directory 8788`. Open http://127.0.0.1:8788. Explicit root, loopback-only, read-only browsing and streaming download. No production authentication yet. Do not reverse-proxy or expose this development version.

## Build

Cross-compile on macOS with cargo-zigbuild and an installed musl target:
```sh
cargo zigbuild --locked --release --target x86_64-unknown-linux-musl
```
Validate the binary and Web UI on an isolated Linux host before deployment.

See docs/DEVELOPMENT.md.
