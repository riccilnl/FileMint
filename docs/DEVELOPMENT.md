# Development and deployment

Use isolated data and configuration directories for regression testing. Run Rust tests on the target Linux architecture and exercise the embedded UI with Chromium.

For a systemd user installation, retain the existing root/configuration paths and install an independently retained copy of the current verified executable as recovery/filemint. Example unit (replace /opt/filemint with the actual installation path):

```ini
[Unit]
Description=FileMint
After=network-online.target
[Service]
Type=simple
WorkingDirectory=/opt/filemint
ExecStartPre=/opt/filemint/recovery/filemint --upgrade-pre /opt/filemint /opt/filemint/config
ExecStart=/opt/filemint/filemint --root /opt/filemint/data /opt/filemint/config/admin.hash 8788
ExecStartPost=/opt/filemint/recovery/filemint --upgrade-health /opt/filemint /opt/filemint/config 8788
ExecStopPost=/opt/filemint/recovery/filemint --upgrade-rollback /opt/filemint /opt/filemint/config
Restart=on-failure
RestartSec=2
TimeoutStartSec=25
TimeoutStopSec=30
UMask=0077
NoNewPrivileges=yes
[Install]
WantedBy=default.target
```

Use tools/prepare-release.sh with an existing authorized Ed25519 release signing key (never commit private keys). Publish the binary, manifest and detached signature as the matching public GitHub Release assets. Provision the independently verified raw 32-byte Ed25519 public key encoded as base64 in config/update.pub. Without this trust anchor the web updater is disabled. A release manifest binds version, target, commit, length and SHA-256; upgrades reject downgrades and unverified artifacts. Validate recovery using a deliberately unhealthy candidate on an isolated installation before relying on it in production.

Back up real data independently. The upgrade recovery snapshot covers the previous executable and managed configuration, not the content of managed roots. Review WebDAV limitations and verify the actual intended client before migration. Do not replace an existing file manager before checking its roots and access requirements.

### Database maintenance

The metadata, upload and move journal connections share SQLite configuration but remain independent. Blocking SQL and filesystem work is run on blocking workers. Upload completion receipts are retained for 30 days after completion (legacy completed receipts without a timestamp are dated on first observation), and expired shares are removed at startup and approximately daily. Unfinished uploads, move recovery records, favorites and managed files are never removed by this maintenance. All schema initialization and legacy-shape reconciliation run once in a single startup transaction in db::migrate before the three independent connections open. An additive nullable completion timestamp and indexes are initialized idempotently; previous versions use explicit column lists for upload writes. Schema version 2 records the additive migration, without downgrading a higher version. Reopening after an older executable has reset the version is idempotent. A manual upgrade should retain a consistent database backup before introducing schema changes.

### Feature management

File sharing is enabled by default for compatibility with existing installations. An administrator can disable or re-enable it in Settings > Feature management. The persisted flag is in the existing SQLite database and is cached in memory. A disabled flag denies share creation/list/revocation and returns 404 on shared GET/HEAD requests; regular authenticated downloads and WebDAV remain available. A download already admitted before disabling may finish. Existing share records retain their original expiration and file identity checks; disabling does not delete them or extend their validity. The UI refreshes capabilities on login, page refresh and returning to a visible page. The server always enforces the flag, including for clients with stale UI state.

The feature flag table is additive; the signed-upgrade database backup includes it. Versions prior to 0.4.5 do not enforce the flag. When rolling back to such a version, previously disabled sharing can become available again; do not expose an older server when disabled sharing is required.

### Image browsing

List and grid share the same sorted entries, selection, access checks, and file actions. Filtering and sorting reconcile existing nodes by directory/session scope and entry version, retaining unchanged visible thumbnails. The server advertises preview MIME types and thumbnail extensions via /api/me; icon categories are presentation-only. A busy thumbnail worker replies 429 with Retry-After; the UI retries finitely. Disk cache initialization failures are logged once and fall back to on-demand decoding. The browser stores the last view in local storage. The grid requests only visible/near-visible thumbnails (one in-flight request per page); off-screen image object URLs are released. The server accepts JPEG, PNG, WebP and BMP, generates 320px-bounded JPEG thumbnails on a single blocking worker at a time, rejects input over 24 MiB or 24 megapixels / 8192px sides, and supplies decoder allocation limits (96 MiB; some decoder allocations are not strictly covered). GIF/AVIF retain original preview but use a file icon in the grid. Other unsupported or malformed images use icons. No background scanning or original-image prefetch is performed. Original previews remain on the authenticated download route.

A private lazily-created thumbnail-cache-v1 directory under the protected config directory is bounded to 64 MiB and 512 files with access-order eviction. Cache entries are derived from opened-file identity/size/timestamps and are disposable; no image cache is included in database or signed-update backups. Disk cache is disabled if the configured default root overlaps the config directory. Image decoding uses the minimal enabled formats of image 0.25.10; Rust MSRV is now 1.88. The server still builds as a single static Linux executable.

### Regression commands

Run cargo test --locked and cargo clippy --all-targets -- -D warnings. The Playwright scripts tools/browser-regression.cjs (mock routes, layout and interaction) and tools/browser-acceptance.cjs (isolated real server via FM_URL and FM_EXTRA) exercise the embedded UI. On Linux, tools/concurrency-acceptance.py BASELINE CANDIDATE compares SQLite lock contention, copy integrity, cross-filesystem moves and migration/rollback against temporary fixtures. Do not point these acceptance scripts at production.
