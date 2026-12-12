//! Kimi Code adapter, ported from CodeNotch's MIT Swift providers
//! (`KimiCredentials.swift`, `KimiUsage.swift`, `KimiProvider.swift`).
//!
//! Borrows the OAuth token the Kimi Code CLI writes to
//! `~/.kimi-code/credentials/kimi-code.json` (`KIMI_CODE_HOME` moves that root)
//! and asks the same `/usages` endpoint the CLI's `/usage` asks. The CLI owns
//! the token and its 15-minute refresh: this module only reads it, and an
//! expired token is reported as needing sign-in, never renewed here.
//! No credential is logged, persisted, or sent to JavaScript.

use crate::usage::{LimitWindow, UsageSnapshot};
use crate::AppState;
use serde_json::Value;
use std::{fs, path::{Path, PathBuf}, time::Duration};
use tauri::{AppHandle, Emitter, Manager};

const ID: &str = "kimi";
const ENDPOINT: &str = "https://api.kimi.com/coding/v1/usages";

#[derive(Debug)]
enum Failure {
    Auth(&'static str),
    RateLimited(u64),
    Invalid(String),
    Network,
}

fn now_ms() -> u64 { crate::extras::now_ms() }

/// `KIMI_CODE_HOME` replaces the whole data root, as in the CLI.
fn auth_path() -> PathBuf {
    if let Some(root) = std::env::var_os("KIMI_CODE_HOME") {
        if !root.is_empty() {
            return PathBuf::from(root).join("credentials").join("kimi-code.json");
        }
    }
    dirs::home_dir().unwrap_or_default().join(".kimi-code").join("credentials").join("kimi-code.json")
}

fn credentials(path: &Path) -> Result<String, Failure> {
    let text = fs::read_to_string(path)
        .map_err(|_| Failure::Auth("No Kimi Code session found. Run the Kimi Code CLI to sign in."))?;
    let v: Value = serde_json::from_str(&text)
        .map_err(|_| Failure::Invalid("Kimi's credential file is unreadable. Sign in with the Kimi Code CLI again.".into()))?;
    let token = v.get("access_token").and_then(Value::as_str)
        .filter(|t| !t.is_empty() && !t.chars().any(char::is_control))
        .ok_or(Failure::Auth("No Kimi Code access token in this session. Sign in with the CLI."))?;
    // `expires_at` is epoch seconds. A session without one is not one to trust.
    let expires = v.get("expires_at").and_then(Value::as_f64)
        .filter(|e| e.is_finite() && *e > 0.0)
        .ok_or(Failure::Auth("Kimi's session has no expiry. Sign in with the CLI again."))?;
    if expires <= (now_ms() / 1000) as f64 {
        return Err(Failure::Auth("Kimi Code credential expired — run the Kimi CLI to sign in again. TokenTray never refreshes tokens."));
    }
    Ok(token.to_string())
}

fn fetch(token: &str) -> Result<Value, Failure> {
    let agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .new_agent();
    match agent.get(ENDPOINT)
        .header("Authorization", &format!("Bearer {token}"))
        .header("Accept", "application/json")
        .call() {
        Ok(mut r) => {
            let code = r.status().as_u16();
            match code {
                401 | 403 => Err(Failure::Auth("Kimi rejected this CLI session. Run the Kimi CLI to sign in again.")),
                // The endpoint's own answer for an account with no Kimi Code plan.
                404 => Err(Failure::Invalid("No Kimi Code plan on this account.".into())),
                429 => Err(Failure::RateLimited(r.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|s| s.parse::<u64>().ok()).unwrap_or(60).max(60))),
                400..=599 => Err(Failure::Invalid(format!("Kimi answered HTTP {code}."))),
                _ => r.body_mut().read_json::<Value>().map_err(|_| Failure::Invalid("Kimi returned an unrecognized usage response.".into())),
            }
        }
        Err(_) => Err(Failure::Network),
    }
}

fn count(v: Option<&Value>) -> Option<f64> {
    let n = match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }?;
    n.is_finite().then_some(n)
}

fn reset(v: Option<&Value>) -> Option<u64> {
    v?.as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.timestamp_millis().max(0) as u64)
}

/// Legacy row: counts arrive as decimal strings; when `used` is omitted, a
/// valid limit and remaining pair still identifies the quota exactly.
fn legacy_row(id: &str, label: &str, detail: &Value) -> Option<LimitWindow> {
    let limit = count(detail.get("limit"));
    let used = match count(detail.get("used")) {
        Some(u) if u >= 0.0 => u,
        None => {
            let l = limit.filter(|l| *l > 0.0)?;
            let remaining = count(detail.get("remaining"))?;
            if remaining < 0.0 || remaining > l { return None; }
            l - remaining
        }
        _ => return None,
    };
    let resets_at = reset(detail.get("resetTime"));
    match limit.filter(|l| *l > 0.0) {
        Some(l) => Some(LimitWindow { id: id.into(), label: label.into(), used: used / l, resets_at, ..Default::default() }),
        // No denominator: a count is more honest than an invented fraction.
        None => Some(LimitWindow { id: id.into(), label: label.into(), used: 0.0, count: Some(used as i64), resets_at, ..Default::default() }),
    }
}

/// Current response: precise `used_ratio` (number or numeric string).
fn quota_row(id: &str, label: &str, detail: &Value) -> Option<LimitWindow> {
    let used = count(detail.get("used_ratio"))?;
    if used < 0.0 { return None; }
    Some(LimitWindow {
        id: id.into(), label: label.into(), used,
        resets_at: reset(detail.get("reset_time")), ..Default::default()
    })
}

/// Only the windows the CLI names are kept: a 300-minute rate window and a
/// week. Anything else is dropped rather than mislabelled.
fn window_kind(window: Option<&Value>) -> Option<(&'static str, &'static str)> {
    let w = window?;
    let duration = count(w.get("duration"))?;
    if duration <= 0.0 { return None; }
    match w.get("timeUnit").and_then(Value::as_str)? {
        "TIME_UNIT_MINUTE" if duration % 60.0 == 0.0 && duration / 60.0 == 5.0 => Some(("rolling", "5h limit")),
        "TIME_UNIT_HOUR" if duration == 5.0 => Some(("rolling", "5h limit")),
        "TIME_UNIT_WEEK" if duration == 1.0 => Some(("weekly", "Weekly limit")),
        _ => None,
    }
}

fn upsert(windows: &mut Vec<LimitWindow>, window: LimitWindow) {
    if let Some(index) = windows.iter().position(|w| w.id == window.id) {
        windows.retain(|w| w.id != window.id);
        windows.insert(index, window);
    } else {
        windows.push(window);
    }
}

fn plan(v: &Value) -> Option<String> {
    let level = v.get("user")?.get("membership")?.get("level")?.as_str()?;
    let name = level.strip_prefix("LEVEL_").unwrap_or(level);
    let mut chars = name.chars();
    let first = chars.next()?.to_uppercase().collect::<String>();
    Some(first + &chars.as_str().to_lowercase())
}

fn rank(id: &str) -> u8 {
    match id { "rolling" => 0, "weekly" => 1, "monthly-total" => 2, "monthly-code" => 3, _ => 4 }
}

/// Returns (windows, plan). An empty or unrecognized response is an error:
/// missing quota is unavailable, never a set of 0% rings.
pub fn parse(v: &Value) -> Result<(Vec<LimitWindow>, Option<String>), ()> {
    let mut windows = Vec::new();
    if let Some(summary) = v.get("usage") {
        if let Some(w) = legacy_row("weekly", "Weekly limit", summary) { windows.push(w); }
    }
    if let Some(limits) = v.get("limits").and_then(Value::as_array) {
        for entry in limits {
            let Some((id, label)) = window_kind(entry.get("window")) else { continue };
            if let Some(detail) = entry.get("detail") {
                if let Some(w) = legacy_row(id, label, detail) { windows.push(w); }
            }
        }
    }
    if let Some(usages) = v.get("usages") {
        for (key, id, label) in [
            ("limit_5h", "rolling", "5h limit"),
            ("limit_7d", "weekly", "Weekly limit"),
            ("limit_month_total", "monthly-total", "Monthly limit"),
            ("limit_month_code", "monthly-code", "Monthly code limit"),
        ] {
            if let Some(detail) = usages.get(key) {
                if let Some(w) = quota_row(id, label, detail) { upsert(&mut windows, w); }
            }
        }
    }
    if windows.is_empty() { return Err(()); }
    windows.sort_by_key(|w| rank(&w.id));
    Ok((windows, plan(v)))
}

fn read_once(app: &AppHandle, prev: &UsageSnapshot, consecutive: &mut u32) -> UsageSnapshot {
    if prev.backoff_until > now_ms() { return prev.clone(); }
    let result = (|| {
        let token = credentials(&auth_path())?;
        let v = fetch(&token)?;
        parse(&v).map_err(|_| Failure::Invalid("No Kimi Code usage limits on this account.".into()))
    })();
    match result {
        Ok((windows, tier)) => {
            *consecutive = 0;
            crate::account::publish(app, ID, crate::account::Account {
                plan: crate::account::clean(tier.as_deref()), ..Default::default()
            });
            UsageSnapshot { status: "ok".into(), windows, fetched_at: now_ms(), ..Default::default() }
        }
        Err(Failure::Auth(note)) => {
            crate::account::publish(app, ID, Default::default());
            UsageSnapshot { status: "needsAuth".into(), note: note.into(), ..Default::default() }
        }
        Err(Failure::RateLimited(seconds)) => {
            *consecutive = consecutive.saturating_add(1);
            let wait = crate::extras::backoff_secs(*consecutive - 1, seconds);
            UsageSnapshot {
                status: if prev.windows.is_empty() { "backoff" } else { "stale" }.into(),
                note: format!("Kimi requested a cooldown, retrying in {wait}s"),
                windows: prev.windows.clone(), fetched_at: prev.fetched_at,
                backoff_until: now_ms().saturating_add(wait.saturating_mul(1000)),
            }
        }
        Err(Failure::Invalid(note)) => UsageSnapshot {
            status: if prev.windows.is_empty() { "unavailable" } else { "stale" }.into(),
            note, windows: prev.windows.clone(), fetched_at: prev.fetched_at, ..Default::default()
        },
        Err(Failure::Network) => UsageSnapshot {
            status: if prev.windows.is_empty() { "error" } else { "stale" }.into(),
            note: "Could not reach Kimi. Check your connection.".into(),
            windows: prev.windows.clone(), fetched_at: prev.fetched_at, ..Default::default()
        },
    }
}

fn broadcast(app: &AppHandle, snap: UsageSnapshot) {
    app.state::<AppState>().extras.lock().unwrap().insert(ID.into(), snap.clone());
    crate::extras::save_cache(ID, &snap);
    let _ = app.emit(ID, &snap);
}

pub fn start(app: AppHandle) {
    std::thread::spawn(move || {
        broadcast(&app, crate::extras::load_cache(ID));
        let mut consecutive = 0;
        let mut generation = crate::extras::generation();
        loop {
            if !crate::provider_enabled(&app, ID) { std::thread::sleep(Duration::from_secs(1)); continue; }
            let prev = app.state::<AppState>().extras.lock().unwrap().get(ID).cloned().unwrap_or_default();
            let snap = read_once(&app, &prev, &mut consecutive);
            broadcast(&app, snap);
            for second in 0..300 {
                std::thread::sleep(Duration::from_secs(1));
                let latest = crate::extras::generation();
                if second >= 59 && latest != generation { generation = latest; break; }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    static FILE: AtomicU64 = AtomicU64::new(0);

    fn credential_file(text: &str) -> PathBuf {
        let n = FILE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("tokentray-kimi-{}-{n}.json", std::process::id()));
        fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn legacy_summary_and_five_hour_window() {
        let v = json!({
            "user": {"membership": {"level": "LEVEL_ADVANCED"}},
            "usage": {"limit": "100", "used": "2", "remaining": "98", "resetTime": "2026-09-15T19:39:34.389610Z"},
            "limits": [{"window": {"duration": 300, "timeUnit": "TIME_UNIT_MINUTE"},
                        "detail": {"limit": "100", "used": "8", "remaining": "92", "resetTime": "2026-09-11T16:39:34.389610Z"}}]
        });
        let (w, plan) = parse(&v).unwrap();
        assert_eq!(w.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(), ["rolling", "weekly"]);
        assert!((w[0].used - 0.08).abs() < 0.0001);
        assert!((w[1].used - 0.02).abs() < 0.0001);
        assert!(w[0].resets_at.is_some());
        assert_eq!(plan.as_deref(), Some("Advanced"));
    }

    #[test]
    fn precise_ratios_replace_legacy_duplicates_and_add_monthly() {
        let v = json!({
            "limits": [{"window": {"duration": 300, "timeUnit": "TIME_UNIT_MINUTE"},
                        "detail": {"limit": "100", "used": "38", "remaining": "62"}}],
            "usages": {
                "limit_5h": {"used_ratio": 0.3832, "reset_time": "2026-11-05T15:58:26Z"},
                "limit_7d": {"used_ratio": "0.125"},
                "limit_month_total": {"used_ratio": 0.0233, "reset_time": "2026-12-06T00:00:00Z"},
                "limit_month_code": {"used_ratio": 0.0189}
            }
        });
        let (w, _) = parse(&v).unwrap();
        assert_eq!(w.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(), ["rolling", "weekly", "monthly-total", "monthly-code"]);
        assert!((w[0].used - 0.3832).abs() < 0.000001);
        assert!((w[1].used - 0.125).abs() < 0.000001);
        assert!(w[2].resets_at.is_some());
    }

    #[test]
    fn missing_and_invalid_ratios_are_never_zero_or_a_fabrication() {
        assert!(parse(&json!({})).is_err());
        assert!(parse(&json!({"usages": {"unknown": {"used_ratio": 0.5}}})).is_err());
        let v = json!({
            "limits": [{"window": {"duration": 5, "timeUnit": "TIME_UNIT_HOUR"}, "detail": {"limit": 100, "used": 8}}],
            "usages": {"limit_5h": {"used_ratio": true}, "limit_month_total": {"used_ratio": "NaN"}}
        });
        let (w, _) = parse(&v).unwrap();
        assert_eq!(w.len(), 1);
        assert!((w[0].used - 0.08).abs() < 0.000001);
        // A reported zero is a reading; an unknown denominator is a count.
        let (z, _) = parse(&json!({"usages": {"limit_5h": {"used_ratio": 0}}})).unwrap();
        assert_eq!(z[0].used, 0.0);
        let (c, _) = parse(&json!({"usage": {"used": "7"}})).unwrap();
        assert_eq!(c[0].count, Some(7));
    }

    #[test]
    fn credentials_are_read_only_and_expiry_needs_sign_in() {
        let path = credential_file(r#"{"access_token":"synthetic","refresh_token":"never","expires_at":4102444800}"#);
        let before = fs::read(&path).unwrap();
        assert_eq!(credentials(&path).unwrap(), "synthetic");
        assert_eq!(fs::read(&path).unwrap(), before);
        fs::remove_file(&path).unwrap();

        let path = credential_file(r#"{"access_token":"synthetic","expires_at":1}"#);
        assert!(matches!(credentials(&path), Err(Failure::Auth(_))));
        fs::remove_file(&path).unwrap();

        let path = credential_file(r#"{"access_token":"synthetic"}"#);
        assert!(matches!(credentials(&path), Err(Failure::Auth(_))));
        fs::remove_file(&path).unwrap();
    }
}
