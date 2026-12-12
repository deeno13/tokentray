//! Kilo coding-plan usage, ported from CodeNotch's MIT Swift providers
//! (`KiloCredentials.swift`, `KiloUsage.swift`, `KiloProvider.swift`,
//! revision `64fcbe3ed008c69a507311cb5981e12b17c46feb`).
//!
//! Credential: the entry the Kilo CLI wrote under `kilo` in `auth.json`, read
//! on every fetch (the CLI rotates `access` in place). On Windows that file is
//! found under XDG_DATA_HOME, `%APPDATA%` (dirs::data_dir), and the familiar
//! `~/.local/share/kilo` path. An OAuth `access` or an API `key` is used as-is;
//! `refresh` is never read or spent and no file is ever written.
//!
//! Endpoints, all on `api.kilo.ai` and only there: two tRPC GETs for the
//! coding-plan windows and the REST balance route. The balance is unspent
//! credit with no honest denominator, so it is reported as a note, never as a
//! percentage. A 429 persists a cooldown that outlives a restart; a signed-out
//! or unreadable response never produces an invented zero.

use crate::{extras, usage::{LimitWindow, UsageSnapshot}, AppState};
use serde_json::Value;
use std::{path::{Path, PathBuf}, time::Duration};
use tauri::{AppHandle, Emitter, Manager};

const ID: &str = "kilo";
const BASE: &str = "https://api.kilo.ai";
const SUBSCRIPTIONS: &str = "codingPlans.listSubscriptions";
const USAGE_PROCEDURE: &str = "codingPlans.getUsage";
const BALANCE_PATH: &str = "api/profile/balance";
const POLL_SECS: u64 = 300;
const BACKOFF_BASE_SECS: u64 = 60;
const BACKOFF_CAP_SECS: u64 = 900;

fn auth_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME") {
        paths.push(PathBuf::from(dir).join("kilo/auth.json"));
    }
    if let Some(home) = dirs::home_dir() {
        paths.push(home.join(".local/share/kilo/auth.json"));
    }
    if let Some(data) = dirs::data_dir() {
        paths.push(data.join("kilo/auth.json")); // %APPDATA%\kilo\auth.json
    }
    paths
}

#[derive(Debug)]
struct Credential {
    token: String,
    organization_id: Option<String>,
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn json_file(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Only the CLI's own access token or key is used. An expired access token is
/// still sent: refreshing it is the CLI's job, and guessing here would race it.
fn credential_from(root: &Value) -> Option<Credential> {
    let entry = &root["kilo"];
    match entry["type"].as_str()? {
        "api" => Some(Credential { token: non_empty(entry["key"].as_str())?, organization_id: None }),
        "oauth" => Some(Credential {
            token: non_empty(entry["access"].as_str())?,
            organization_id: non_empty(entry["accountId"].as_str()),
        }),
        _ => None,
    }
}

fn credential() -> Option<Credential> {
    auth_paths().into_iter().find_map(|path| json_file(&path)).as_ref().and_then(credential_from)
}

#[derive(Debug)]
enum Failure {
    Auth,
    Backoff(u64),
    Invalid,
    Network,
}

fn retry_after(header: Option<&str>) -> u64 {
    let Some(header) = header else { return 0 };
    if let Ok(seconds) = header.parse::<u64>() {
        return seconds;
    }
    // HTTP dates can only raise the wait as seen from now, not lower it.
    chrono::DateTime::parse_from_rfc2822(header)
        .ok()
        .and_then(|date| (date.timestamp() - chrono::Utc::now().timestamp()).max(0).try_into().ok())
        .unwrap_or(0)
}

fn backoff_secs(consecutive: u32, retry_after: u64) -> u64 {
    let doubled = BACKOFF_BASE_SECS.saturating_mul(1u64 << consecutive.min(4));
    doubled.clamp(BACKOFF_BASE_SECS, BACKOFF_CAP_SECS).max(retry_after)
}

fn get(url: &str, credential: &Credential) -> Result<Value, Failure> {
    let agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .new_agent();
    let mut request = agent
        .get(url)
        .header("Authorization", &format!("Bearer {}", credential.token))
        .header("Accept", "application/json")
        .header("User-Agent", &format!("TokenTray/{}", env!("CARGO_PKG_VERSION")));
    if let Some(organization_id) = &credential.organization_id {
        request = request.header("x-kilocode-organizationid", organization_id);
    }
    match request.call() {
        Ok(mut response) => {
            let code = response.status().as_u16();
            match code {
                401 | 403 => Err(Failure::Auth),
                429 => Err(Failure::Backoff(retry_after(response.headers().get("retry-after").and_then(|v| v.to_str().ok())))),
                400..=599 => Err(Failure::Network),
                _ => response.body_mut().read_json::<Value>().map_err(|_| Failure::Invalid),
            }
        }
        Err(_) => Err(Failure::Network),
    }
}

fn trpc_url(procedure: &str, input: Option<&str>) -> String {
    match input {
        Some(input) => url::Url::parse_with_params(&format!("{BASE}/api/trpc/{procedure}"), &[("input", input)])
            .map(|url| url.to_string())
            .unwrap_or_else(|_| format!("{BASE}/api/trpc/{procedure}")),
        None => format!("{BASE}/api/trpc/{procedure}"),
    }
}

/// A tRPC GET answers `{"result":{"data":{"json":…}}}`; errors arrive as
/// `{"error":…}` with HTTP 200 and must never be read as data.
fn unwrap(payload: &Value) -> Result<&Value, Failure> {
    if payload.get("error").is_some() {
        return Err(Failure::Invalid);
    }
    let result = payload.get("result").ok_or(Failure::Invalid)?;
    result.get("data").and_then(|data| data.get("json")).or_else(|| result.get("data")).ok_or(Failure::Invalid)
}

#[derive(Debug)]
struct Subscription {
    id: String,
    plan_name: String,
}

fn parse_subscriptions(payload: &Value) -> Result<Vec<Subscription>, Failure> {
    let list = unwrap(payload)?.as_array().ok_or(Failure::Invalid)?;
    Ok(list
        .iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?;
            let plan_name = item.get("planName")?.as_str()?;
            // Active and past-due plans meter; a cancelled one has stopped.
            if !matches!(item.get("status").and_then(Value::as_str), Some("active" | "past_due")) {
                return None;
            }
            Some(Subscription { id: id.into(), plan_name: plan_name.into() })
        })
        .collect())
}

fn parse_iso(value: Option<&Value>) -> Option<u64> {
    value?
        .as_str()
        .and_then(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).ok())
        .map(|date| date.timestamp_millis().max(0) as u64)
}

fn period_hours(period: &Value) -> Option<f64> {
    let value = period.get("value")?.as_f64()?;
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    match period.get("unit")?.as_str()? {
        "hour" => Some(value),
        "day" => Some(value * 24.0),
        "week" => Some(value * 7.0 * 24.0),
        "month" => Some(value * 30.0 * 24.0),
        _ => None,
    }
}

fn label(hours: Option<f64>) -> String {
    match hours {
        Some(1.0) => "Hourly limit".into(),
        Some(24.0) => "Daily limit".into(),
        Some(168.0) => "Weekly limit".into(),
        Some(720.0) => "Monthly limit".into(),
        Some(hours) if hours > 0.0 => format!("{}h limit", hours as i64),
        _ => "Plan limit".into(),
    }
}

/// `remainingPercent` is what is left, so the ring gets its inverse. The
/// period gives the window length; the id is an opaque slug, so sorting by
/// length is what puts the shortest window first for the headline ring.
fn parse_windows(payload: &Value) -> Result<Vec<LimitWindow>, Failure> {
    let entries = unwrap(payload)?
        .get("subscription")
        .and_then(|subscription| subscription.get("windows"))
        .and_then(Value::as_array)
        .ok_or(Failure::Invalid)?;
    let mut windows = Vec::new();
    for entry in entries {
        let Some(id) = entry.get("id").and_then(Value::as_str) else { continue };
        let Some(remaining) = entry.get("remainingPercent").and_then(Value::as_f64).filter(|value| value.is_finite()) else { continue };
        let hours = entry.get("period").and_then(period_hours);
        windows.push((
            hours.unwrap_or(f64::MAX),
            LimitWindow {
                id: id.into(),
                label: label(hours),
                used: (1.0 - remaining / 100.0).clamp(0.0, 1.0),
                resets_at: parse_iso(entry.get("resetsAt")),
                ..Default::default()
            },
        ));
    }
    if windows.is_empty() {
        return Err(Failure::Invalid);
    }
    windows.sort_by(|(a, _), (b, _)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Ok(windows.into_iter().map(|(_, window)| window).collect())
}

/// A REST balance is unspent dollars, not a share of an allowance. Report it
/// as text so the UI never has to invent a denominator.
fn parse_balance(payload: &Value) -> Option<String> {
    let balance = payload.get("balance")?.as_f64()?;
    if !balance.is_finite() {
        return None;
    }
    Some(format!("Credit balance: ${balance:.2}"))
}

fn fetch_plan(credential: &Credential) -> Result<(Vec<LimitWindow>, Option<String>), Failure> {
    // An API key is refused here like a plan-less account: both read balance
    // only, neither is a sign-out.
    let subscriptions = match get(&trpc_url(SUBSCRIPTIONS, None), credential).and_then(|body| parse_subscriptions(&body)) {
        Ok(subscriptions) => subscriptions,
        Err(Failure::Auth | Failure::Invalid) => return Ok((Vec::new(), None)),
        Err(failure) => return Err(failure),
    };
    for subscription in subscriptions {
        let input = serde_json::json!({"subscriptionId": subscription.id}).to_string();
        match get(&trpc_url(USAGE_PROCEDURE, Some(&input)), credential).and_then(|body| parse_windows(&body)) {
            Ok(windows) => return Ok((windows, Some(subscription.plan_name))),
            Err(Failure::Auth | Failure::Invalid) => continue,
            Err(failure) => return Err(failure),
        }
    }
    Ok((Vec::new(), None))
}

fn read_once(app: Option<&AppHandle>, previous: &UsageSnapshot, consecutive: &mut u32) -> UsageSnapshot {
    let mut snapshot = previous.clone();
    if snapshot.backoff_until > extras::now_ms() {
        return snapshot; // no credential read, no request inside the cooldown
    }
    let Some(credential) = credential() else {
        snapshot.status = "needsAuth".into();
        snapshot.note = "Run the Kilo CLI (kilo) and sign in to read its coding-plan usage.".into();
        return snapshot;
    };

    let result: Result<(Vec<LimitWindow>, Option<String>, Option<String>), Failure> = (|| {
        let (windows, plan) = fetch_plan(&credential)?;
        let balance = match get(&format!("{BASE}/{BALANCE_PATH}"), &credential) {
            Ok(body) => parse_balance(&body),
            Err(Failure::Invalid) => None,
            Err(failure) => return Err(failure),
        };
        if windows.is_empty() && balance.is_none() {
            return Err(Failure::Invalid);
        }
        Ok((windows, plan, balance))
    })();

    match result {
        Ok((windows, plan, balance)) => {
            *consecutive = 0;
            snapshot.status = if windows.is_empty() { "unavailable" } else { "ok" }.into();
            snapshot.windows = windows;
            snapshot.fetched_at = extras::now_ms();
            snapshot.backoff_until = 0;
            snapshot.note = match balance {
                Some(balance) if snapshot.windows.is_empty() => format!("{balance} · no coding-plan quota reported"),
                Some(balance) => balance,
                None => String::new(),
            };
            if let Some(app) = app {
                crate::account::publish(app, ID, crate::account::Account {
                    plan: crate::account::clean(plan.as_deref()),
                    ..Default::default()
                });
            }
        }
        Err(Failure::Auth) => {
            snapshot.status = "needsAuth".into();
            snapshot.note = "Kilo rejected the credential — sign in again with the Kilo CLI.".into();
        }
        Err(Failure::Backoff(retry_after)) => {
            *consecutive = consecutive.saturating_add(1);
            let wait = backoff_secs(*consecutive - 1, retry_after);
            snapshot.status = if snapshot.windows.is_empty() { "backoff" } else { "stale" }.into();
            snapshot.note = format!("Kilo requested a cooldown, retrying in {wait}s");
            snapshot.backoff_until = extras::now_ms().saturating_add(wait.saturating_mul(1000));
        }
        Err(Failure::Network) => {
            snapshot.status = if snapshot.windows.is_empty() { "error" } else { "stale" }.into();
            snapshot.note = "Kilo could not be reached. Check your connection.".into();
        }
        Err(Failure::Invalid) => {
            snapshot.status = if snapshot.windows.is_empty() { "unavailable" } else { "stale" }.into();
            snapshot.note = "No metered Kilo quota was reported.".into();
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
        let mut consecutive = 0u32;
        let mut generation = extras::refresh_generation();
        loop {
            if !crate::provider_enabled(&app, ID) {
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
            let previous = app.state::<AppState>().extras.lock().unwrap().get(ID).cloned().unwrap_or_default();
            let snapshot = read_once(Some(&app), &previous, &mut consecutive);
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
    fn credentials_use_only_the_cli_access_token_or_key() {
        let api = credential_from(&json!({"kilo":{"type":"api","key":"synthetic-key"}})).unwrap();
        assert_eq!(api.token, "synthetic-key");
        assert!(api.organization_id.is_none());
        let oauth = credential_from(&json!({"kilo":{"type":"oauth","access":"synthetic-access","refresh":"NEVER-EXPORT","accountId":"org-1"}})).unwrap();
        assert_eq!(oauth.token, "synthetic-access");
        assert_eq!(oauth.organization_id.as_deref(), Some("org-1"));
        assert!(credential_from(&json!({"kilo":{"type":"oauth","refresh":"NEVER-EXPORT"}})).is_none(), "an emptied entry is not a credential");
        assert!(credential_from(&json!({"kilo":{"type":"api","key":"  "}})).is_none());
        assert!(credential_from(&json!({})).is_none());
    }

    #[test]
    fn trpc_errors_are_not_readings() {
        assert!(unwrap(&json!({"error":{"message":"rejected"},"result":{"data":{"json":[]}}})).is_err());
        assert!(unwrap(&json!({"result":{}})).is_err());
        assert_eq!(unwrap(&json!({"result":{"data":{"json":[1]}}})).unwrap(), &json!([1]));
        assert_eq!(unwrap(&json!({"result":{"data":[1]}})).unwrap(), &json!([1]));
    }

    #[test]
    fn only_active_and_past_due_plans_meter() {
        let subscriptions = parse_subscriptions(&json!({"result":{"data":{"json":[
            {"id":"a","planName":"Pro","status":"active"},
            {"id":"b","planName":"Old","status":"canceled"},
            {"id":"c","planName":"Late","status":"past_due"},
            {"id":"d","status":"active"}
        ]}}})).unwrap();
        assert_eq!(subscriptions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["a", "c"]);
    }

    #[test]
    fn remaining_percent_is_inverted_and_shortest_window_leads() {
        let windows = parse_windows(&json!({"result":{"data":{"json":{"subscription":{"windows":[
            {"id":"month","remainingPercent":20,"period":{"value":1,"unit":"month"},"resetsAt":"2026-10-01T00:00:00.123Z"},
            {"id":"five","remainingPercent":0,"period":{"value":5,"unit":"hour"},"resetsAt":"2026-09-09T13:00:00Z"}
        ]}}}}})).unwrap();
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].id, "five");
        assert_eq!(windows[0].label, "5h limit");
        assert_eq!(windows[0].used, 1.0);
        assert_eq!(windows[1].id, "month");
        assert_eq!(windows[1].label, "Monthly limit");
        assert_eq!(windows[1].used, 0.8);
        assert!(windows[0].resets_at.is_some());
    }

    #[test]
    fn missing_and_malformed_quotas_are_never_zero() {
        assert!(parse_windows(&json!({"result":{"data":{"json":{"subscription":{"windows":[]}}}}})).is_err());
        assert!(parse_windows(&json!({"result":{"data":{"json":{"subscription":{"windows":[{"id":"x","period":{"value":1,"unit":"hour"}}]}}}}})).is_err());
        assert!(parse_windows(&json!({"result":{"data":{"json":{"subscription":{"windows":[{"id":"x","remainingPercent":"80"}]}}}}})).is_err());
    }

    #[test]
    fn balance_is_a_note_not_a_percentage() {
        assert_eq!(parse_balance(&json!({"balance":14.28})).as_deref(), Some("Credit balance: $14.28"));
        assert_eq!(parse_balance(&json!({"balance":0})).as_deref(), Some("Credit balance: $0.00"));
        assert!(parse_balance(&json!({})).is_none());
        assert!(parse_balance(&json!({"balance":"14"})).is_none());
    }

    #[test]
    fn backoff_never_lowers_the_wait_and_recovers() {
        assert_eq!(backoff_secs(0, 0), 60);
        assert!(backoff_secs(2, 0) > backoff_secs(0, 0));
        assert!(backoff_secs(9, 0) <= BACKOFF_CAP_SECS);
        assert_eq!(backoff_secs(0, 3600), 3600);
    }
}
