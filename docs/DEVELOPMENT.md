# Development scope
- First baseline: capability-confined read-only browsing, streaming download, single Range, embedded UI; explicit root and loopback only. Test traversal, external symlinks, nonregular files and range handling. Symlink races and directory rename behavior require further Linux security review.
- Next: authentication/permissions/CSRF, roots, secure mutations, uploads, bulk actions and previews; then search, favorites, sharing, text editor, archive, resumable transfer, WebDAV and verified upgrade.
- Preserve original directory data; do not invent migration requirements before inspecting the current File Browser container. No arbitrary command execution.
- Target: native static musl executable, systemd, Caddy internal HTTPS, no extra runtime. Cross-compile on macOS; use isolated Linux Chromium desktop/mobile validation.
- Size and idle RSS targets are goals, not measurements. Compare with original on identical workload. Do not replace an existing installation until validation is complete.
