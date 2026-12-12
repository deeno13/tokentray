# Changelog

## [Unreleased]

### Added

- Codex falls back to the newest local session snapshot when `codex app-server` is unavailable, marked stale with the snapshot's own timestamp.
- Codex shows Spark and Code review windows when reported, and labels a free plan's 30-day primary window as monthly.
- OpenCode reads an `oc_sk_` console key under auth.json `"opencode"` in preference to a leftover `opencode-go` key, and supports the OpenCode 1.18+ OAuth sign-in in `opencode.db` (read-only, WAL-aware) against `inference/go/v1/usage`.
- OpenCode shows its monthly window; a sign-in without a Go plan reports "No OpenCode Go subscription" instead of a ring.

### Changed

- Credentials remain read-only throughout; TokenTray makes no Codex HTTP request and refreshes no provider sign-in.
- Antigravity now reads the official `agy` CLI's read-only `/usage` print first when installed, showing Gemini 5-hour/weekly and Claude/GPT 5-hour/weekly/Argon as separate windows. The CLI runs hidden with piped stdio and a timeout, at most once every five minutes including manual refreshes; the local bridge, Google quota API and derived activity count remain as fallbacks.
- Read-only Mistral monthly budget adapter using an existing `MISTRAL_API_KEY`, Mistral Vibe `.env`, or OpenCode `mistral` key.

### Security

- The Mistral adapter sends the borrowed key only to `api.mistral.ai`, with redirects disabled.
- Kilo coding-plan quota windows with the credit balance as a note, read from the Kilo CLI's own sign-in.
- Apify's monthly platform spend against the account's cap, read from the `apify login` token file or `APIFY_TOKEN`. No token-paste setting.

### Security

- Both adapters borrow credentials read-only: no refresh, sign-in, or provider configuration edits, and no credential reaches the frontend.
- Read-only Command Code adapter: monthly spend plus 5-hour and weekly limits from the desktop app's `/alpha` billing endpoints.
- Read-only DeepSeek Harness adapter: official balance plus locally priced transcripts. Its credit ring is marked derived, and activity is shown instead of a percentage when no balance is readable.
- Synthetic-fixture unit tests and UI entries for both providers.

### Dependencies

- `ruzstd` for decoding the Harness's zstd session transcripts.
- Read-only adapters for Kimi Code, Kiro and Amp, ported from CodeNotch's MIT Swift providers. Kimi reads the Kimi Code CLI session for its 5-hour and weekly/monthly quotas; Kiro reads the kiro-cli SQLite session for monthly credits; Amp reads the Amp CLI key for Agent/Orb usage or the Free allowance.
- Provider and network-host rows for the three new adapters.

### Security

- Expired Kimi or Kiro access tokens are reported as needing sign-in; no token is refreshed and no CLI agent turn is started.
- Every signed-in Claude account is shown as its own provider row: `~/.claude` (or `CLAUDE_CONFIG_DIR`) and each `~/.claude-<slug>` folder holding a Claude Code sign-in, discovered read-only. Rows are named from the sign-in (Claude Gmail, Claude Acme), from the folder (Claude (work)), or plain Claude when it is the only account. The default account keeps the `claude` settings id and its existing cache.
- Per-account Claude readings: separate credentials, cached snapshots, a five-minute request floor (manual refresh included), and 429 Retry-After backoff persisted per account. Disabling a row stops reading that account.

### Changed

- An expired Claude credential reports *Sign-in needed* without sending the token; Claude Code refreshes it on its next use.

## [0.1.1] - 2026-09-21

### Fixed

- The Settings page no longer shows a second close icon beside the header's close control.
- `install.ps1` and the Scoop autoupdate accept `sha256sum`'s binary-mode marker instead of failing to match the release asset name.

[0.1.1]: https://github.com/deeno13/tokentray/releases/tag/v0.1.1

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
