# Changelog

## [0.2.0] - 2026-12-12

### Added

- New read-only providers, ported from CodeNotch:
  - **Mistral**: monthly Vibe/API budget from `MISTRAL_API_KEY`, Mistral Vibe's `.env`, or an OpenCode `mistral` key.
  - **Kilo**: coding-plan quota windows, with the credit balance as a note, from the Kilo CLI sign-in.
  - **Apify**: this cycle's platform spend against the monthly cap, from `apify login` or `APIFY_TOKEN`.
  - **Command Code**: monthly spend plus 5-hour and weekly limits from the desktop app's `/alpha` billing endpoints.
  - **DeepSeek Harness**: official balance plus locally priced transcripts. The credit ring is marked derived, and activity is shown instead of a percentage when no balance is readable.
  - **Kimi**: 5-hour and weekly/monthly quotas from the Kimi Code CLI session.
  - **Kiro**: monthly credits from the kiro-cli session.
  - **Amp**: Agent/Orb usage or the Free allowance from the Amp CLI key.
- Every signed-in Claude account is its own row: `~/.claude` (or `CLAUDE_CONFIG_DIR`) and each `~/.claude-<slug>` folder holding a sign-in. Credentials, cached readings, the five-minute request floor and 429 backoff are kept per account. The default account keeps the `claude` settings id and its cache.
- Antigravity reads the official `agy` CLI's `/usage` print first when installed, showing Gemini 5-hour/weekly and Claude/GPT 5-hour/weekly/Argon as separate windows. The local bridge, Google quota API and derived activity count remain as fallbacks.
- A provider's first reading sets its default: on when a sign-in is found, off when none is. Providers from earlier versions keep their current setting.
- Codex falls back to the newest local session snapshot when `codex app-server` is unavailable, marked stale with the snapshot's own timestamp. Spark and Code review windows appear when reported, and a free plan's 30-day primary window is labelled monthly.
- OpenCode prefers an `oc_sk_` console key under auth.json `"opencode"`, supports the OpenCode 1.18+ OAuth sign-in in `opencode.db`, and shows the monthly window. A sign-in without a Go plan reports "No OpenCode Go subscription".

### Fixed

- Large activity counts are shortened in the ring (for example `~29.8M`) and shown in full in details.
- The Settings page no longer shows a second close icon beside the header's close control.
- `install.ps1` and the Scoop autoupdate accept `sha256sum`'s binary-mode marker instead of failing to match the release asset name.

### Security

- Every new adapter borrows credentials read-only, sends them only to its provider's own host with redirects disabled, and never refreshes a token, starts a sign-in, or edits provider configuration. An expired Claude, Kimi or Kiro token reports *Sign-in needed* without being sent.
- `rusqlite` 0.44 bundles a SQLite with the WAL page-size fix (RUSTSEC-2026-0459); TokenTray opens other apps' SQLite files.
- `ruzstd` 0.9.1 bounds per-block output (RUSTSEC-2026-0344).

[0.2.0]: https://github.com/deeno13/tokentray/releases/tag/v0.2.0

## [0.1.0] - 2026-09-21

First public release.

### Added

- Portable Windows tray app with light/dark Acrylic UI.
- Read-only adapters for Codex, Claude Code, Cursor, Antigravity, GLM, Grok, OpenCode Go, and GitHub Copilot.
- Usage rings, reset times, details, stack layout, provider settings, startup options, and CLI flags.
- Per-user NSIS installer registered in Apps & Features, alongside the portable executable. Its uninstaller clears the "Start with Windows" entry, and it installs the WebView2 Runtime when that is missing.
- `install.ps1` / `uninstall.ps1` one-liners that verify the release checksum before installing.
- Scoop manifest; winget manifests staged for submission.
- Windows CI and tagged-release workflow with SHA-256 checksums.

### Security

- Credentials stay in Rust and are never logged, stored, or returned to the frontend.
- Missing quota is *unavailable*, never zero.
- Monitoring starts no agent turns, redeems no reset credits, and edits no provider configuration.
- Release binaries carry a Sigstore-signed SLSA build provenance attestation; GitHub Actions are pinned to commit SHAs and `cargo-deny` gates dependencies in CI.
- TokenTray reports a missing WebView2 Runtime instead of failing to draw a window with no explanation.

### Known limitations

- Unsigned builds; SmartScreen warns and Smart App Control blocks them. No automatic updates.
- Windows-native credentials only; WSL-only sign-ins and multiple accounts are unsupported.
- Antigravity's fallback count is activity data, not a quota percentage.

[0.1.0]: https://github.com/deeno13/tokentray/releases/tag/v0.1.0
