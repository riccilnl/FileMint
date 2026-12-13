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

The metadata, upload and move journal connections share SQLite configuration but remain independent. Blocking SQL and filesystem work is run on blocking workers. Upload completion receipts are retained for 30 days after completion (legacy completed receipts without a timestamp are dated on first observation), and expired shares are removed at startup and approximately daily. Unfinished uploads, move recovery records, favorites and managed files are never removed by this maintenance. An additive nullable completion timestamp and indexes are initialized idempotently; previous versions use explicit column lists for upload writes. Schema version 2 records the additive migration, without downgrading a higher version. Reopening after an older executable has reset the version is idempotent. A manual upgrade should retain a consistent database backup before introducing schema changes.

### Feature management

File sharing is enabled by default for compatibility with existing installations. An administrator can disable or re-enable it in Settings > Feature management. The persisted flag is in the existing SQLite database and is cached in memory. A disabled flag denies share creation/list/revocation and returns 404 on shared GET/HEAD requests; regular authenticated downloads and WebDAV remain available. A download already admitted before disabling may finish. Existing share records retain their original expiration and file identity checks; disabling does not delete them or extend their validity. The UI refreshes capabilities on login, page refresh and returning to a visible page. The server always enforces the flag, including for clients with stale UI state.

The feature flag table is additive; the signed-upgrade database backup includes it. Versions prior to 0.4.5 do not enforce the flag. When rolling back to such a version, previously disabled sharing can become available again; do not expose an older server when disabled sharing is required.
