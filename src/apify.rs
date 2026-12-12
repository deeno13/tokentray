//! Apify monthly usage, ported from CodeNotch's MIT Swift providers
//! (`ApifyCredentials.swift`, `ApifyProvider.swift`, `ApifyUsage.swift`,
//! revision `64fcbe3ed008c69a507311cb5981e12b17c46feb`).
//!
//! Credential: `APIFY_TOKEN` in the environment, or the token in the `apify
//! login` file (`~/.apify/auth.json`, plus XDG_CONFIG_HOME and %APPDATA%
//! variants on Windows). There is no token-paste setting and no keychain or
//! keyring read: file and environment only, both read-only.
//!
//! One GET to `https://api.apify.com/v2/users/me/limits` (and only that host)
//! gives this cycle's platform spend and the account's own monthly cap. The
//! spend is a percentage only when the cap is real; with no cap it is reported
//! as text, never as 0%. A 429 persists a cooldown that outlives a restart.

use crate::{extras, usage::{LimitWindow, UsageSnapshot}, AppState};
use serde_json::Value;
use std::{path::{Path, PathBuf}, time::Duration};
use tauri::{AppHandle, Emitter, Manager};

const ID: &str = "apify";
const ENDPOINT: &str = "https://api.apify.com/v2/users/me/limits";
const HEADLINE: &str = "monthly";
const POLL_SECS: u64 = 300;
const MIN_BACKOFF_SECS: u64 = 60;

fn auth_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        paths.push(PathBuf::from(dir).join(".apify/auth.json"));
    }
    if let Some(home) = dirs::home_dir() {
        paths.push(home.join(".apify/auth.json"));
    }
    if let Some(config) = dirs::config_dir() {
        paths.push(config.join(".apify/auth.json")); // %APPDATA%\apify\auth.json
    }
    paths
}

#[derive(Debug)]
struct Credential {
    token: String,
    email: Option<String>,
    username: Option<String>,
    plan: Option<String>,
    from_cli_file: bool,
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn json_file(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Apify writes plan ids shouted (`SCALE`, `STARTER`); the card prints them
/// the way its Console does, so they are tamed once here.
fn capitalize(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase(),
        None => String::new(),
    }
}

/// An exported environment token belongs to whatever account issued it; the
/// CLI file's address must not be lent to a reading that may be someone else's.
fn credential_from(env_token: Option<String>, file: Option<&Value>) -> Option<Credential> {
    if let Some(token) = env_token.filter(|token| !token.is_empty()) {
        return Some(Credential {
            token,
            email: None,
            username: None,
            plan: None,
            from_cli_file: false,
        });
    }
    let file = file?;
    Some(Credential {
        token: non_empty(file.get("token").and_then(Value::as_str))?,
        email: crate::account::clean(file.get("email").and_then(Value::as_str)),
        username: crate::account::clean(file.get("username").and_then(Value::as_str)),
        plan: file
            .get("plan")
            .and_then(|plan| plan.get("id"))
            .and_then(Value::as_str)
            .and_then(|id| crate::account::clean(Some(id)))
            .map(|id| capitalize(&id)),
        from_cli_file: true,
    })
}

fn credential() -> Option<Credential> {
    let env_token = std::env::var("APIFY_TOKEN").ok().and_then(|token| non_empty(Some(&token)));
    let file = auth_paths().into_iter().find_map(|path| json_file(&path));
    credential_from(env_token, file.as_ref())
}

#[derive(Debug)]
enum Failure {
    Auth,
    Forbidden,
    Backoff(u64),
    Invalid,
    Network,
}

fn retry_after(header: Option<&str>) -> u64 {
    let Some(header) = header else { return 0 };
    if let Ok(seconds) = header.parse::<u64>() {
        return seconds;
    }
    chrono::DateTime::parse_from_rfc2822(header)
        .ok()
        .and_then(|date| (date.timestamp() - chrono::Utc::now().timestamp()).max(0).try_into().ok())
        .unwrap_or(0)
}

/// A minute at least, whatever the header says: its own hint can be `0`.
fn backoff_secs(retry_after: u64) -> u64 {
    retry_after.max(MIN_BACKOFF_SECS)
}

fn get(token: &str) -> Result<Value, Failure> {
    let agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .new_agent();
    let request = agent
        .get(ENDPOINT)
        .header("Authorization", &format!("Bearer {token}"))
        .header("Accept", "application/json")
        .header("User-Agent", &format!("TokenTray/{}", env!("CARGO_PKG_VERSION")));
    match request.call() {
        Ok(mut response) => {
            let code = response.status().as_u16();
            match code {
                401 => Err(Failure::Auth),
                403 => Err(Failure::Forbidden),
                429 => Err(Failure::Backoff(retry_after(response.headers().get("retry-after").and_then(|v| v.to_str().ok())))),
                400..=599 => Err(Failure::Network),
                _ => response.body_mut().read_json::<Value>().map_err(|_| Failure::Invalid),
            }
        }
        Err(_) => Err(Failure::Network),
    }
}

fn parse_iso(value: Option<&Value>) -> Option<u64> {
    value?
        .as_str()
        .and_then(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).ok())
        .map(|date| date.timestamp_millis().max(0) as u64)
}

/// "$1,200.60", the way the Console writes it, whatever the machine's region.
fn money(value: f64) -> String {
    let cents = (value * 100.0).round() as i64;
    let digits = (cents.unsigned_abs() / 100).to_string();
    let grouped = digits
        .chars()
        .rev()
        .enumerate()
        .fold(String::new(), |mut out, (index, digit)| {
            if index > 0 && index % 3 == 0 {
                out.push(',');
            }
            out.push(digit);
            out
        })
        .chars()
        .rev()
        .collect::<String>();
    format!("${}{grouped}.{:02}", if cents < 0 { "-" } else { "" }, cents.unsigned_abs() % 100)
}

/// One window: this cycle's platform spend against the cap the account set for
/// itself. The other ceilings under `limits` are plan sizes, not what pauses
/// the account, so they stay off the ring. A missing cap yields no window and
/// a text reading rather than a fabricated 0%.
fn parse_limits(payload: &Value) -> Result<(Vec<LimitWindow>, String), Failure> {
    let data = payload.get("data").ok_or(Failure::Invalid)?;
    let used = data
        .get("current")
        .and_then(|current| current.get("monthlyUsageUsd"))
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .ok_or(Failure::Invalid)?;
    let cycle = data.get("monthlyUsageCycle");
    let resets_at = parse_iso(cycle.and_then(|cycle| cycle.get("endAt")));
    let cap = data
        .get("limits")
        .and_then(|limits| limits.get("maxMonthlyUsageUsd"))
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0);

    let Some(cap) = cap else {
        return Ok((
            Vec::new(),
            format!("Monthly usage: {} this cycle · no cap set", money(used)),
        ));
    };
    // Deliberately not clamped: the platform pauses at the cap, but what Apify
    // reports above it is still the number.
    Ok((
        vec![LimitWindow {
            id: HEADLINE.into(),
            label: "Monthly usage".into(),
            used: used / cap,
            resets_at,
            ..Default::default()
        }],
        format!("Monthly usage: {} of {}", money(used), money(cap)),
    ))
}

fn read_once(app: Option<&AppHandle>, previous: &UsageSnapshot) -> UsageSnapshot {
    let mut snapshot = previous.clone();
    if snapshot.backoff_until > extras::now_ms() {
        return snapshot; // no credential read, no request inside the cooldown
    }
    let Some(credential) = credential() else {
        snapshot.status = "needsAuth".into();
        snapshot.note = "Run apify login or set APIFY_TOKEN to read Apify usage.".into();
        return snapshot;
    };

    let result = get(&credential.token).and_then(|payload| parse_limits(&payload));
    match result {
        Ok((windows, note)) => {
            snapshot.status = if windows.is_empty() { "unavailable" } else { "ok" }.into();
            snapshot.windows = windows;
            snapshot.fetched_at = extras::now_ms();
            snapshot.backoff_until = 0;
            snapshot.note = note;
            if let (Some(app), true) = (app, credential.from_cli_file) {
                crate::account::publish(app, ID, crate::account::Account {
                    email: credential.email.clone(),
                    username: credential.username.clone(),
                    plan: credential.plan.clone(),
                });
            }
        }
        Err(Failure::Auth) => {
            snapshot.status = "needsAuth".into();
            snapshot.note = "Apify rejected the token — run apify login again, or update APIFY_TOKEN.".into();
        }
        Err(Failure::Forbidden) => {
            snapshot.status = if snapshot.windows.is_empty() { "unavailable" } else { "stale" }.into();
            snapshot.note = "This Apify token cannot read account limits — use one with full account access.".into();
        }
        Err(Failure::Backoff(retry_after)) => {
            let wait = backoff_secs(retry_after);
            snapshot.status = if snapshot.windows.is_empty() { "backoff" } else { "stale" }.into();
            snapshot.note = format!("Apify requested a cooldown, retrying in {wait}s");
            snapshot.backoff_until = extras::now_ms().saturating_add(wait.saturating_mul(1000));
        }
        Err(Failure::Network) => {
            snapshot.status = if snapshot.windows.is_empty() { "error" } else { "stale" }.into();
            snapshot.note = "Apify could not be reached. Check your connection.".into();
        }
        Err(Failure::Invalid) => {
            snapshot.status = if snapshot.windows.is_empty() { "unavailable" } else { "stale" }.into();
            snapshot.note = "Apify did not report a usable monthly usage limit.".into();
        }
    }
    snapshot
}

pub fn start(app: AppHandle) {
    {
        let snapshot = extras::load_cache(ID);
        app.state::<AppState>().extras.lock().unwrap().insert(ID.into(), snapshot.clone());
        let _ = app.emit(ID, &snapshot);
    }
    std::thread::spawn(move || {
        let mut generation = extras::refresh_generation();
        loop {
            if !crate::provider_enabled(&app, ID) {
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
            let previous = app.state::<AppState>().extras.lock().unwrap().get(ID).cloned().unwrap_or_default();
            let snapshot = read_once(Some(&app), &previous);
            extras::save_cache(ID, &snapshot);
            app.state::<AppState>().extras.lock().unwrap().insert(ID.into(), snapshot.clone());
            let _ = app.emit(ID, &snapshot);
            // A manual refresh interrupts the wait, never the cooldown itself.
            for second in 0..POLL_SECS {
                std::thread::sleep(Duration::from_secs(1));
                let latest = extras::refresh_generation();
                if second >= 59 && latest != generation {
                    generation = latest;
                    break;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn environment_token_wins_and_never_borrows_the_cli_identity() {
        let file = json!({"token":"synthetic-file","email":"cli@example.com","plan":{"id":"SCALE"}});
        let credential = credential_from(Some("synthetic-env".into()), Some(&file)).unwrap();
        assert_eq!(credential.token, "synthetic-env");
        assert!(!credential.from_cli_file);
        assert!(credential.email.is_none());
        assert!(credential.plan.is_none());
    }

    #[test]
    fn cli_file_is_the_fallback_and_empty_env_is_ignored() {
        let file = json!({"token":"synthetic-file","email":"cli@example.com","username":"cli","plan":{"id":"STARTER"}});
        let credential = credential_from(None, Some(&file)).unwrap();
        assert_eq!(credential.token, "synthetic-file");
        assert!(credential.from_cli_file);
        assert_eq!(credential.email.as_deref(), Some("cli@example.com"));
        assert_eq!(credential.plan.as_deref(), Some("Starter"));
        assert_eq!(credential_from(Some(String::new()), Some(&file)).unwrap().token, "synthetic-file");
        assert!(credential_from(None, None).is_none());
        assert!(credential_from(None, Some(&json!({"email":"cli@example.com"}))).is_none());
    }

    #[test]
    fn monthly_spend_is_measured_against_the_accounts_own_cap() {
        let (windows, note) = parse_limits(&json!({"data":{
            "monthlyUsageCycle":{"startAt":"2026-09-02T00:00:00.000Z","endAt":"2026-10-01T23:59:59.999Z"},
            "limits":{"maxMonthlyUsageUsd":1500,"maxMonthlyComputeUnits":100},
            "current":{"monthlyUsageUsd":1200.6,"monthlyComputeUnits":50}
        }})).unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id, "monthly");
        assert!((windows[0].used - 0.8004).abs() < 1e-9);
        assert!(windows[0].resets_at.is_some());
        assert_eq!(note, "Monthly usage: $1,200.60 of $1,500.00");
    }

    #[test]
    fn no_cap_is_a_text_reading_not_a_zero_percent() {
        let (windows, note) = parse_limits(&json!({"data":{
            "limits":{},"current":{"monthlyUsageUsd":1200.6}
        }})).unwrap();
        assert!(windows.is_empty(), "there is no honest denominator");
        assert_eq!(note, "Monthly usage: $1,200.60 this cycle · no cap set");
    }

    #[test]
    fn overspend_is_reported_past_the_cap() {
        let (windows, _) = parse_limits(&json!({"data":{"limits":{"maxMonthlyUsageUsd":1500},"current":{"monthlyUsageUsd":1800}}})).unwrap();
        assert_eq!(windows[0].used, 1.2);
    }

    #[test]
    fn malformed_and_negative_values_are_unavailable() {
        assert!(parse_limits(&json!({})).is_err());
        assert!(parse_limits(&json!({"data":{"current":{}}})).is_err());
        assert!(parse_limits(&json!({"data":{"current":{"monthlyUsageUsd":"1200"}}})).is_err());
        assert!(parse_limits(&json!({"data":{"current":{"monthlyUsageUsd":-1}}})).is_err());
    }

    #[test]
    fn money_is_grouped_the_way_the_console_writes_it() {
        assert_eq!(money(1200.6), "$1,200.60");
        assert_eq!(money(0.0), "$0.00");
        assert_eq!(money(1234567.89), "$1,234,567.89");
    }

    #[test]
    fn retry_after_never_lowers_the_one_minute_floor() {
        assert_eq!(backoff_secs(0), 60);
        assert_eq!(backoff_secs(1200), 1200);
    }
}
