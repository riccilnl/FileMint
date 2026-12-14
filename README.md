# FileMint

A native Rust file manager with an embedded Web UI. Single static Linux x86-64 musl executable; no Docker or Node runtime required.

## Features

- Multiple configured filesystem roots, read-only locations and per-account root grants.
- Browsing, sorting, recursive name search, upload/download, batch rename/copy/move/delete, and cross-root transfers.
- List and responsive thumbnail grid with remembered view, image navigation and zoom; lazy JPEG/PNG/WebP/BMP thumbnails, bounded private disk cache.
- Media previews, UTF-8 text editing with revision conflicts, ZIP archives and extraction, persistent resumable upload.
- Directory favorites, expiring revocable single-file shares with an administrator-controlled on/off switch, Basic-auth WebDAV.
- Signed GitHub release staging and systemd-assisted upgrade recovery.

## Run

Create separate data and private configuration directories, then run:

```sh
filemint --root /path/to/data /path/to/private/admin.hash 8788
```

Visit http://127.0.0.1:8788 for first-run setup. For a remote host use SSH port forwarding. By default first-run setup is loopback-only. For an explicitly trusted private LAN, create `lan-bind.txt` alongside the hash file containing the server private IPv4 address and prefix (for example `192.168.1.10/24`) and restart. The service then accepts the exact IP:port Host only from that subnet, including first-run setup. Complete setup promptly; HTTP is unencrypted, and any admitted LAN device can claim an uninitialized account. Do not expose this mode to the Internet. Remove the file to disable direct LAN access.

The administrator can add locations and accounts in Settings. Files stay in their existing directories. Do not include configuration directories in managed roots. Overlapping roots are rejected.

As an alternative to direct LAN mode, for a trusted internal HTTPS reverse proxy, set the exact HTTPS origin in `origin.txt`, the specific backend interface address in `proxy-bind.txt`, and the proxy's source IP in `proxy-peer.txt`, alongside the administrator hash. Keep the backend inaccessible to other peers. Configure TLS and access restrictions at the proxy; do not trust arbitrary forwarded headers.

## Build

Rust 1.88 or newer is required.

```sh
cargo test --locked
cargo zigbuild --locked --release --target x86_64-unknown-linux-musl
```

## Boundaries

No silent destination overwrite. Cross-filesystem moves verify copied content and journal interrupted source quarantine. Recovery may leave a destination copy when a move cannot be safely finalized; inspect both locations. Directory copies are not metadata-preserving backups. Symlinks and special files are not followed. External concurrent filesystem mutations are not fully transactional.

Text editing is limited to 1 MiB UTF-8 files. ZIP extraction rejects traversal and links and has entry/expanded-size limits. Resume uses a persistent upload ID and exact offsets; the UI matches reselected files by size, timestamp, and sampled content. Shares are bound to a file identity, not immutable snapshots.

WebDAV exposes a basic class-1 subset at `/dav/{root}/`: OPTIONS, PROPFIND (depth 0/1), GET/HEAD, new-file PUT, MKCOL, COPY, MOVE, DELETE. Locking and overwrite semantics required by some clients are not supported. Use HTTPS outside loopback.

Online upgrade is disabled unless a trusted Ed25519 public key and recovery executable are provisioned. See [deployment](docs/DEVELOPMENT.md).
