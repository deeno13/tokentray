# Amp

TokenTray reads the Amp CLI login from `~/.local/share/amp/secrets.json`. On
Windows it also checks `%LOCALAPPDATA%\amp\secrets.json`, `%APPDATA%\amp\secrets.json`
and `XDG_DATA_HOME\amp\secrets.json`. Run `amp login`, then refresh TokenTray.
Disable Amp in **Settings → Providers** to stop polling; its login file is left
untouched.

## Readings

- **Subscription / Tier:** Agent usage is the headline ring and Orb usage is a
  separate row. Amp reports percentages remaining; TokenTray shows the
  complementary percentages used. Both the older `Amp … Subscription` format
  and the current `Amp … Tier` format are supported. The Tier format includes
  dollar and orb-hour amounts; the ring uses Amp's own reported percentages
  rather than recomputing them and implying more precision than Amp displays.
- **Renewal:** Amp's integer days appear as an approximate text row, not as a
  reset timestamp or a cycle duration.
- **Amp Free:** the headline is the fraction consumed from the reported dollar
  allowance; the remaining balance and hourly replenishment rate appear as
  text rows. Continuous replenishment is not presented as a scheduled reset.

Neither Orb usage nor the Free allowance is a weekly quota, so neither draws a
weekly ring. This adapter does not track agent activity or invent a quota for
credit-only accounts whose response has no supported allowance.

## Source and credentials

The adapter sends a read-only JSON-RPC method to Amp's own internal endpoint:

```http
POST https://ampcode.com/api/internal
Authorization: Bearer <Amp CLI key>
Content-Type: application/json

{"jsonrpc":"2.0","method":"userDisplayBalanceInfo","params":{},"id":1}
```

Only the `apiKey@https://ampcode.com/` entry (also accepted without the
trailing slash) is used. Keys for other servers in the same file are ignored.
The file is re-read on refresh, so logging in again or rotating the key needs
no app restart. No credential is copied, refreshed, logged, or written by
TokenTray, and no credential is sent to JavaScript.

OAuth-based CLI logins can store a short-lived access token in that entry.
This adapter does not use the CLI's refresh token or renew access tokens. If a
previously working account returns an authentication error, run `amp usage` in
a terminal to let the CLI renew its token, then refresh TokenTray. If the CLI
also needs authentication, run `amp login`. Automatic OAuth renewal is not
included.

The endpoint returns `result.displayText`, or a flat `displayText`, rather than
structured quota fields. Its wording is an internal contract and can change.
Unknown or invalid responses show an error, never a fabricated 0%.

Missing credentials and HTTP 401/403 show `amp login` guidance. HTTP 429
persists a wait of at least one minute and honors `Retry-After`. Other failures
keep the last reading marked stale.

## References

- Adapted from CodeNotch's MIT provider `Sources/Providers/AmpCredentials.swift`,
  `AmpProvider.swift` and `AmpUsage.swift`, and its `docs/providers/amp.md`.
- [Amp security reference](https://ampcode.com/security) documents the CLI credential path.
- [OpenUsage issue #1188](https://github.com/robinebers/openusage/issues/1188)
  links to the Amp implementation used as a reference for the request and
  synthetic response fixtures.

## Validation

The Rust unit tests in `src/amp.rs` use synthetic responses and temporary
credential files. They cover parsing, invalid values, credential isolation and
rotation, authentication and throttling mapping, and missing quota. No live
account data or key is committed.
