# Apify

TokenTray reads the number Apify's Console shows under **Billing → Custom usage
limit**: this billing cycle's platform spend against the monthly cap the account
set for itself, and when the cycle rolls over. Enable or disable Apify in
Settings like any other provider. Disabling it stops polling and clears its
cached reading; no credential is stored by TokenTray.

## Readings

- **Monthly usage:** the ring is `current.monthlyUsageUsd` over
  `limits.maxMonthlyUsageUsd`. Both numbers are Apify's own. The details panel
  shows the amounts the way the Console writes them (`$1,200.60 of $1,500.00`)
  and the reset comes from the cycle's `endAt`.
- The share is deliberately not clamped at 100%: the platform pauses at the
  cap, but what Apify reports past it is still the number.
- **No cap set:** there is no ring and no 0% — the details panel says
  `$1,200.60 this cycle · no cap set`. A percentage would need a denominator
  that does not exist.
- The other ceilings the endpoint lists — compute units, proxy bandwidth,
  actor counts — are plan sizes rather than the thing that pauses the account,
  so they stay off the card.

There is no weekly window and no activity monitoring: Apify has no local agent
session to watch.

## Source and credentials

The adapter sends one read-only request per refresh:

```http
GET https://api.apify.com/v2/users/me/limits
Authorization: Bearer <Apify API token>
Accept: application/json
```

`api.apify.com` is the only host contacted for this provider. The token is
taken from the first source that has one:

1. `APIFY_TOKEN` in the environment — the name the Apify SDKs and CLI read.
2. The token in `~/.apify/auth.json`, where `apify login` keeps it. XDG_CONFIG_HOME
   and `%APPDATA%` variants of that path are checked on Windows.

There is no paste-a-token setting and no keychain or keyring read: file and
environment only. An exported environment token belongs to whatever account
issued it, so the CLI file's email and plan are only shown when that file is
the source of the reading.

No credential is copied, refreshed, logged, persisted, or sent to JavaScript.
The `PUT /v2/users/me/limits` endpoint that raises the cap is never called.

A missing token and HTTP 401 show `apify login` / `APIFY_TOKEN` guidance. HTTP
403 is its own message: a scoped token can be valid and still be refused this
endpoint, so telling someone to sign in again would not help. HTTP 429 persists
a wait of at least one minute and honours `Retry-After` as a floor-raiser. Other
failures keep the last good reading marked stale rather than inventing a number.

## Validation

The unit tests in `src/apify.rs` use synthetic fixtures: credential precedence
and account naming, capped / uncapped / over-cap spend, money formatting,
malformed and negative values, and the cooldown floor. No live token, account,
or API response is stored in the repository. Run them with `cargo test`.

## References

- [Get limits](https://docs.apify.com/api/v2/users-me-limits-get) — the endpoint
  and its `monthlyUsageCycle` / `limits` / `current` blocks.
- [API tokens](https://docs.apify.com/platform/integrations/api) — where a token
  is made and how `Authorization` is used.
- [Apify CLI reference](https://docs.apify.com/cli/docs/reference) — `apify
  login` and `~/.apify/auth.json`.

Adapted from CodeNotch's MIT `Sources/Providers/Apify*.swift` at revision
`64fcbe3ed008c69a507311cb5981e12b17c46feb`; see [THIRD_PARTY_NOTICES.md](../../THIRD_PARTY_NOTICES.md).
