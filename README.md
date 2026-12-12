# FileMint

Independent local filesystem manager. Rust + embedded Web UI; target: a single Linux musl binary for Linux hosts.

## Development baseline

For optional CLI provisioning, create an administrator password hash with `cargo run -- --init-password /path/to/private/admin.hash` (password via stdin, minimum 12 bytes). Run against an isolated test directory with `cargo run -- --root /path/to/test-directory /path/to/private/admin.hash 8788`. Open http://127.0.0.1:8788 and set the administrator password on first use if the hash does not exist. First-run setup is loopback-only; keep it off the network. Loopback-only, authenticated browsing, streaming download and directory creation. Do not expose this preview directly to the network.

## Build

Cross-compile on macOS with cargo-zigbuild and an installed musl target:
```sh
cargo zigbuild --locked --release --target x86_64-unknown-linux-musl
```
Validate the binary and Web UI on an isolated Linux host before deployment.

See docs/DEVELOPMENT.md.

## Additional file roots

Create a `roots.json` next to the administrator hash file and restart the service.
The default `local` root remains available. Each additional root is explicitly
configured by the host operator and may be read-only.

```json
[
  {"id":"documents","label":"Documents","path":"/path/to/documents","read_only":true}
]
```

The current preview supports uploads without overwrite, same-root file and
directory copying/moving/renaming, recursive deletion, batch results, name
search (up to 500 hits and 100,000 visited entries), sorting and basic media/text
previews. Cross-filesystem moves are rejected, and cross-root transfers are not
implemented yet. Directory copies do not preserve all filesystem metadata and
reject links/special files. Do not use this preview to replace a backup utility.
