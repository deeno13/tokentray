//! Command Code quota, adapted from CodeNotch's MIT Windows adapter.
//!
//! Reads the desktop app's own `~/.commandcode/auth.json` key (or the
//! `COMMAND_CODE_API_KEY` environment variable) read only, then asks only the
//! `/alpha` billing endpoints on api.commandcode.ai. The key is never logged,
//! persisted, or sent to JavaScript. The headline is the monthly spend; the
//! app also publishes 5-hour and weekly window limits when it has them.

use crate::usage::{LimitWindow, UsageSnapshot};
use crate::AppState;
use serde_json::Value;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager};

const API: &str = "https://api.commandcode.ai/alpha";
const POLL_SECS: u64 = 300;
const COOLDOWN_SECS: u64 = 60;

static REFRESH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn request_refresh() {
    REFRESH.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn auth_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".commandcode").join("auth.json"))
}

pub fn present() -> bool {
    auth_path().is_some_and(|path| path.is_file())
        || std::env::var("COMMAND_CODE_API_KEY").is_ok_and(|key| !key.trim().is_empty())
}

/// The only field borrowed from the desktop app's auth file. Kept separate so
/// the parse can be tested with a synthetic object and nothing else is retained.
pub fn parse_api_key(root: &Value) -> Option<String> {
    root.get("apiKey")?
        .as_str()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
}

fn credential() -> Option<String> {
    if let Ok(key) = std::env::var("COMMAND_CODE_API_KEY") {
        let key = key.trim();
        if !key.is_empty() {
            return Some(key.to_owned());
        }
    }
    let text = std::fs::read_to_string(auth_path()?).ok()?;
    parse_api_key(&serde_json::from_str::<Value>(&text).ok()?)
}

fn store_path() -> PathBuf {
    crate::config::config_path().with_file_name("commandcode.json")
}

pub fn load_persisted() -> UsageSnapshot {
    std::fs::read_to_string(store_path())
        .ok()
        .and_then(|text| serde_json::from_str::<UsageSnapshot>(&text).ok())
        .map(|mut snap| {
            if !snap.windows.is_empty() {
                snap.status = "stale".into();
            }
            snap
        })
        .unwrap_or_default()
}

fn persist(snap: &UsageSnapshot) {
    if let Ok(text) = serde_json::to_string_pretty(snap) {
        let _ = std::fs::write(store_path(), text);
    }
}

fn alpha_url(path: &str) -> String {
    format!("{API}{path}")
}

fn reset_at(value: Option<&Value>) -> Option<u64> {
    let value = value?;
    if let Some(stamp) = value.as_str() {
        return chrono::DateTime::parse_from_rfc3339(stamp)
            .ok()
            .map(|date| date.timestamp_millis().max(0) as u64);
    }
    let number = value.as_f64()?;
    if number <= 0.0 || !number.is_finite() {
        return None;
    }
    Some(if number > 1_000_000_000_000.0 {
        number as u64
    } else {
        (number * 1000.0) as u64
    })
}

fn window(id: &str, label: &str, value: &Value) -> Option<LimitWindow> {
    let cap = value.get("cap")?.as_f64()?;
    if cap <= 0.0 || !cap.is_finite() {
        return None;
    }
    let used = value.get("used").and_then(Value::as_f64).unwrap_or(0.0);
    Some(LimitWindow {
        id: id.into(),
        label: label.into(),
        used: (used / cap).clamp(0.0, 1.0),
        resets_at: reset_at(value.get("resetAt")),
        ..Default::default()
    })
}

/// Monthly headline = spend / (spend + credits left). A zero denominator means
/// the app has told us nothing: no window is emitted rather than a fake 0%.
pub fn windows_from(summary: &Value, credits: &Value, subscription: &Value) -> Vec<LimitWindow> {
    let used = summary
        .get("totalCost")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let remaining = credits
        .pointer("/credits/monthlyCredits")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let cap = used + remaining;
    if cap <= 0.0 || !cap.is_finite() {
        return Vec::new();
    }
    let sub = subscription.get("data").unwrap_or(subscription);
    let mut windows = vec![LimitWindow {
        id: "monthly".into(),
        label: "Monthly limit".into(),
        used: (used / cap).clamp(0.0, 1.0),
        resets_at: reset_at(sub.get("currentPeriodEnd")),
        ..Default::default()
    }];
    if let Some(w) = credits
        .pointer("/windowLimits/fiveHour")
        .and_then(|value| window("fiveHour", "5h limit", value))
    {
        windows.push(w);
    }
    if let Some(w) = credits
        .pointer("/windowLimits/weekly")
        .and_then(|value| window("weekly", "Weekly limit", value))
    {
        windows.push(w);
    }
    windows
}

enum Failure {
    Auth,
    RateLimited,
    Other,
}

fn get(path: &str, token: &str, query: &[(&str, &str)]) -> Result<Value, Failure> {
    let agent = ureq::Agent::config_builder()
        .max_redirects(5)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .new_agent();
    let mut request = agent
        .get(&alpha_url(path))
        .header("Authorization", &format!("Bearer {token}"))
        .header("User-Agent", "command-code-desktop")
        .header("x-command-code-version", "desktop")
        .header("Accept", "application/json");
    for (key, value) in query {
        request = request.query(key, value);
    }
    match request.call() {
        Ok(mut response) => match response.status().as_u16() {
            401 | 403 => Err(Failure::Auth),
            429 => Err(Failure::RateLimited),
            400..=599 => Err(Failure::Other),
            _ => response.body_mut().read_json::<Value>().map_err(|_| Failure::Other),
        },
        Err(_) => Err(Failure::Other),
    }
}

fn fetch(token: &str) -> Result<Vec<LimitWindow>, Failure> {
    let whoami = get("/whoami", token, &[])?;
    let org = whoami.pointer("/org/id").and_then(Value::as_str);
    let org_query = org.map(|id| vec![("orgId", id)]).unwrap_or_default();
    let credits = get("/billing/credits", token, &org_query)?;
    let subscription = get("/billing/subscriptions", token, &org_query)?;
    let sub = subscription.get("data").unwrap_or(&subscription);
    let since = sub.get("currentPeriodStart").and_then(Value::as_str);
    let mut summary_query = org_query;
    if let Some(since) = since {
        summary_query.push(("since", since));
    }
    let summary = get("/usage/summary", token, &summary_query)?;
    if !summary.is_object() || !credits.is_object() {
        return Err(Failure::Other);
    }
    Ok(windows_from(&summary, &credits, &subscription))
}

fn read_once(prev: &UsageSnapshot) -> UsageSnapshot {
    let mut snap = prev.clone();
    // A cooldown outlives the note that announced it: no credential read and no
    // request until the deadline, including when the user asks for a refresh.
    if prev.backoff_until > now_ms() {
        snap.status = "backoff".into();
        return snap;
    }
    if !present() {
        return UsageSnapshot {
            status: "absent".into(),
            ..Default::default()
        };
    }
    let Some(token) = credential() else {
        return UsageSnapshot {
            status: "needsAuth".into(),
            note: "Sign in with the Command Code app to read its usage".into(),
            ..Default::default()
        };
    };
    match fetch(&token) {
        Ok(windows) if !windows.is_empty() => UsageSnapshot {
            status: "ok".into(),
            windows,
            fetched_at: now_ms(),
            note: "Command Code billing".into(),
            backoff_until: 0,
        },
        Ok(_) => UsageSnapshot {
            status: "none".into(),
            note: "Command Code has nothing metered on this account yet".into(),
            ..Default::default()
        },
        Err(Failure::Auth) => UsageSnapshot {
            status: "needsAuth".into(),
            note: "Command Code rejected its sign-in; sign in again in the Command Code app".into(),
            ..Default::default()
        },
        Err(Failure::RateLimited) => {
            snap.status = if snap.windows.is_empty() { "backoff" } else { "stale" }.into();
            snap.backoff_until = now_ms().saturating_add(COOLDOWN_SECS * 1000);
            snap.note = "Command Code is rate limited; retrying shortly".into();
            snap
        }
        Err(Failure::Other) => {
            // Keep the last reading marked stale; a failed request is not a 0%.
            snap.status = if snap.windows.is_empty() { "error" } else { "stale" }.into();
            snap.note = "Command Code billing could not be read".into();
            snap
        }
    }
}

fn broadcast(app: &AppHandle, snap: UsageSnapshot) {
    *app.state::<AppState>().commandcode.lock().unwrap() = snap.clone();
    persist(&snap);
    let _ = app.emit("commandcode", &snap);
}

fn sleep_interruptible(secs: u64) {
    for _ in 0..secs {
        if REFRESH.swap(false, std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

pub fn start(app: AppHandle) {
    std::thread::spawn(move || {
        {
            let snap = app.state::<AppState>().commandcode.lock().unwrap().clone();
            let _ = app.emit("commandcode", &snap);
        }
        loop {
            if !crate::provider_enabled(&app, "commandcode") {
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
            let prev = app.state::<AppState>().commandcode.lock().unwrap().clone();
            let snap = read_once(&prev);
            let wait = if snap.status == "absent" { 600 } else { POLL_SECS };
            broadcast(&app, snap);
            sleep_interruptible(wait);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn monthly_and_extra_windows_match_command_code_billing() {
        let summary = json!({"totalCost": 50.5});
        let credits = json!({"credits":{"monthlyCredits":19.5},"windowLimits":{
            "fiveHour":{"used":0,"cap":14,"resetAt":0},
            "weekly":{"used":22.45,"cap":35,"resetAt":1787857355088_u64}}});
        let sub = json!({"data":{"currentPeriodEnd":"2026-09-13T15:21:27.000Z"}});
        let windows = windows_from(&summary, &credits, &sub);
        assert_eq!(
            windows.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(),
            ["monthly", "fiveHour", "weekly"]
        );
        assert!((windows[0].used - 50.5 / 70.0).abs() < 0.0001);
        assert!(windows[0].resets_at.is_some());
        assert_eq!(windows[1].resets_at, None);
        assert_eq!(windows[2].resets_at, Some(1787857355088));
    }

    #[test]
    fn zero_cap_does_not_invent_usage() {
        assert!(windows_from(&json!({"totalCost":0}), &json!({"credits":{}}), &json!({})).is_empty());
        assert!(windows_from(&json!({}), &json!({"windowLimits":{"fiveHour":{"used":1}}}), &json!({})).is_empty());
    }

    #[test]
    fn resets_are_read_as_instants_or_epoch_values() {
        assert_eq!(reset_at(Some(&json!("2026-09-13T15:21:27Z"))).is_some(), true);
        assert_eq!(reset_at(Some(&json!(1787857355088_u64))), Some(1787857355088));
        assert_eq!(reset_at(Some(&json!(1787857355_u64))), Some(1787857355000));
        assert_eq!(reset_at(Some(&json!(0))), None);
        assert_eq!(reset_at(Some(&json!("not a date"))), None);
    }

    #[test]
    fn only_the_desktop_api_key_is_borrowed() {
        assert_eq!(
            parse_api_key(&json!({"apiKey":"  synthetic  ","other":"ignored"})).as_deref(),
            Some("synthetic")
        );
        assert_eq!(parse_api_key(&json!({"api_key":"synthetic"})), None);
        assert_eq!(parse_api_key(&json!({"apiKey":"   "})), None);
    }

    #[test]
    fn every_request_stays_on_the_command_code_alpha_host() {
        assert_eq!(alpha_url("/whoami"), "https://api.commandcode.ai/alpha/whoami");
        assert!(alpha_url("/usage/summary").starts_with("https://api.commandcode.ai/alpha/"));
    }

    #[test]
    fn cooldown_skips_credentials_and_network() {
        let previous = UsageSnapshot {
            status: "ok".into(),
            windows: windows_from(
                &json!({"totalCost":10}),
                &json!({"credits":{"monthlyCredits":10}}),
                &json!({}),
            ),
            backoff_until: now_ms() + 60_000,
            ..Default::default()
        };
        let next = read_once(&previous);
        assert_eq!(next.status, "backoff");
        assert_eq!(next.backoff_until, previous.backoff_until);
    }
}
