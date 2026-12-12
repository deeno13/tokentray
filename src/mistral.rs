//! Mistral AI / Mistral Vibe monthly budget adapter.
//!
//! Read-only credential reuse, adapted from CodeNotch's MIT Windows `mistral.rs`.
//! The key is borrowed from the tool that already owns it, in this order:
//!   1. `MISTRAL_API_KEY` environment variable
//!   2. Mistral Vibe CLI's own `.env` (`$VIBE_HOME/.env` or `~/.vibe/.env`)
//!   3. An existing `mistral` entry in OpenCode's local `auth.json`
//! CodeNotch's own credential file/Credential Manager target are not read: they
//! are not written by the vendor's tool. No sign-in, refresh, or credential
//! write happens here, and the key never leaves Rust or the allowlisted host.
//!
//! Endpoint: GET `https://api.mistral.ai/v1/billing/budget`, with an optional
//! `/v1/billing/subscription` read for the plan note. Redirects are disabled so
//! a borrowed key can only be sent to `api.mistral.ai`.

use crate::{
    account::Account,
    usage::{LimitWindow, UsageSnapshot},
    AppState,
};
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, Emitter, Manager};

const API: &str = "https://api.mistral.ai/v1";
const POLL_SECS: u64 = 300;
const BACKOFF_BASE_SECS: u64 = 60;
const BACKOFF_CAP_SECS: u64 = 900;

static REFRESH: AtomicBool = AtomicBool::new(false);
static CONSECUTIVE_429: AtomicU32 = AtomicU32::new(0);

/// A manual refresh interrupts the poll sleep; the cooldown deadline in the
/// snapshot is still checked before any credential read or network call.
pub fn request_refresh() { REFRESH.store(true, Ordering::Relaxed); }

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn sleep_interruptible(total_secs: u64) {
    for _ in 0..total_secs {
        if REFRESH.swap(false, Ordering::Relaxed) { return; }
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn store_path() -> PathBuf { crate::config::config_path().with_file_name("mistral.json") }

pub fn load_persisted() -> UsageSnapshot {
    std::fs::read_to_string(store_path())
        .ok()
        .and_then(|t| serde_json::from_str::<UsageSnapshot>(&t).ok())
        .map(|mut s| { if !s.windows.is_empty() { s.status = "stale".into(); } s })
        .unwrap_or_default()
}

fn persist(s: &UsageSnapshot) {
    if let Ok(text) = serde_json::to_string_pretty(s) { let _ = std::fs::write(store_path(), text); }
}

// ---------------- Credentials (borrowed, never written) ----------------

/// `MISTRAL_API_KEY=...` in a Vibe `.env`, with optional `export` and quotes.
fn parse_env_key(text: &str) -> Option<String> {
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        let line = line.strip_prefix("export ").map(str::trim_start).unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else { continue };
        if k.trim() != "MISTRAL_API_KEY" { continue; }
        let v = v.trim();
        let unquoted = if let Some(rest) = v.strip_prefix('"') {
            rest.split_once('"').map(|(inner, _)| inner).unwrap_or(v)
        } else if let Some(rest) = v.strip_prefix('\'') {
            rest.split_once('\'').map(|(inner, _)| inner).unwrap_or(v)
        } else {
            v.split('#').next().unwrap_or(v).trim()
        };
        if !unquoted.is_empty() { return Some(unquoted.to_string()); }
    }
    None
}

/// An OpenCode `auth.json` entry can be a bare string or an object with a key.
/// Encrypted (`enc:v1:`) values are unusable without OpenCode's own decryption.
fn auth_entry_key(v: &Value) -> Option<String> {
    v.as_str()
        .or_else(|| ["key", "apiKey", "api_key", "access"].iter().find_map(|k| v.get(k).and_then(Value::as_str)))
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with("enc:v1:"))
        .map(str::to_owned)
}

fn opencode_auth_key() -> Option<String> {
    let mut paths = Vec::new();
    if let Some(d) = dirs::data_local_dir() { paths.push(d.join("opencode").join("auth.json")); }
    if let Some(h) = dirs::home_dir() { paths.push(h.join(".local").join("share").join("opencode").join("auth.json")); }
    if let Some(d) = dirs::config_dir() { paths.push(d.join("opencode").join("auth.json")); }
    for path in paths {
        let Ok(text) = std::fs::read_to_string(path) else { continue };
        let Ok(root) = serde_json::from_str::<Value>(&text) else { continue };
        if let Some(key) = root.get("mistral").and_then(auth_entry_key) { return Some(key); }
    }
    None
}

fn vibe_env_path() -> Option<PathBuf> {
    if let Ok(home) = std::env::var("VIBE_HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() { return Some(PathBuf::from(trimmed).join(".env")); }
    }
    dirs::home_dir().map(|h| h.join(".vibe").join(".env"))
}

fn credential() -> Option<(&'static str, String)> {
    if let Ok(key) = std::env::var("MISTRAL_API_KEY") {
        let trimmed = key.trim();
        if !trimmed.is_empty() { return Some(("MISTRAL_API_KEY", trimmed.to_string())); }
    }
    if let Some(k) = vibe_env_path().and_then(|p| std::fs::read_to_string(p).ok()).as_deref().and_then(parse_env_key) {
        return Some(("Mistral Vibe .env", k));
    }
    if let Some(k) = opencode_auth_key() { return Some(("OpenCode auth.json", k)); }
    None
}

// ---------------- API Fetch & Parsing ----------------

enum FetchError {
    Auth,
    RateLimited(Option<u64>),
    Other(String),
}

fn get_json(path: &str, token: &str) -> Result<Value, FetchError> {
    let agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .new_agent();
    let response = agent
        .get(&format!("{API}{path}"))
        .header("Authorization", &format!("Bearer {token}"))
        .header("Accept", "application/json")
        .header("User-Agent", &format!("TokenTray/{}", env!("CARGO_PKG_VERSION")))
        .call();
    match response {
        Ok(mut r) => {
            let code = r.status().as_u16();
            match code {
                401 | 403 => Err(FetchError::Auth),
                429 => {
                    let secs = r.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|s| s.trim().parse::<u64>().ok());
                    Err(FetchError::RateLimited(secs))
                }
                400..=599 => Err(FetchError::Other(format!("HTTP {code}"))),
                _ => r.body_mut().read_json::<Value>().map_err(|e| FetchError::Other(format!("invalid JSON: {e}"))),
            }
        }
        Err(err) => Err(FetchError::Other(err.to_string())),
    }
}

fn format_currency(amount: f64, code: Option<&str>) -> String {
    match code.map(|c| c.to_ascii_uppercase()).as_deref() {
        None | Some("USD") => format!("${amount:.2}"),
        Some("EUR") => format!("€{amount:.2}"),
        Some("GBP") => format!("£{amount:.2}"),
        Some(other) => format!("{other} {amount:.2}"),
    }
}

fn parse_budget_window(obj: &Value, id: &str, name: &str) -> Option<LimitWindow> {
    let pct = obj.get("usage_percentage")?.as_f64()?;
    if !pct.is_finite() || pct < 0.0 { return None; }
    let used = (pct / 100.0).clamp(0.0, 1.0);
    let initial = obj.get("initial_budget").and_then(Value::as_f64)
        .filter(|b| b.is_finite() && *b > 0.0);
    let currency = obj.get("currency").and_then(Value::as_str).map(str::trim)
        .filter(|s| !s.is_empty());
    let label = match initial {
        Some(total) => format!("{name} ({} / {})", format_currency(used * total, currency), format_currency(total, currency)),
        None => name.to_string(),
    };
    let resets_at = obj.get("reset_at").and_then(Value::as_str)
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp_millis().max(0) as u64);
    Some(LimitWindow { id: id.into(), label, used, resets_at, ..Default::default() })
}

/// The budget endpoint returns either two named budgets or a flat single
/// budget; both describe the same monthly window, so one parser drives both.
const BUDGETS: [(&str, &str); 2] = [("vibe_budget", "Vibe Budget"), ("api_budget", "API Budget")];

pub fn parse_budgets(v: &Value) -> Vec<LimitWindow> {
    let mut windows = Vec::new();
    for (id, label) in BUDGETS {
        if let Some(w) = v.get(id).and_then(|o| parse_budget_window(o, id.trim_end_matches("_budget"), label)) {
            windows.push(w);
        }
    }
    if windows.is_empty() {
        if let Some(w) = parse_budget_window(v, "api", "API Budget") { windows.push(w); }
    }
    windows.sort_by(|a, b| b.used.total_cmp(&a.used));
    windows
}

fn note_from_subscription(v: &Value) -> String {
    let Some(plan) = v.get("plan_name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    let payg = v.get("vibe_payg_enabled").and_then(Value::as_bool).unwrap_or(false)
        || v.get("payg_enabled").and_then(Value::as_bool).unwrap_or(false);
    if payg { format!("{plan} plan · PAYG on") } else { format!("{plan} plan") }
}

fn read_once(app: Option<&AppHandle>, prev: &UsageSnapshot) -> UsageSnapshot {
    if prev.backoff_until > now_ms() {
        let mut s = prev.clone();
        if !s.windows.is_empty() { s.status = "stale".into(); }
        return s;
    }
    let Some((_, token)) = credential() else {
        return UsageSnapshot {
            status: "needsAuth".into(),
            note: "No Mistral key found. Set MISTRAL_API_KEY, sign in with Mistral Vibe, or use an existing OpenCode mistral key.".into(),
            ..Default::default()
        };
    };

    match get_json("/billing/budget", &token) {
        Ok(budget) => {
            CONSECUTIVE_429.store(0, Ordering::Relaxed);
            let windows = parse_budgets(&budget);
            if windows.is_empty() {
                return UsageSnapshot {
                    status: "unavailable".into(),
                    fetched_at: now_ms(),
                    note: "Mistral reported no active budget on this account".into(),
                    ..Default::default()
                };
            }
            let mut account = Account::default();
            let note = match get_json("/billing/subscription", &token) {
                Ok(sub) => {
                    account.plan = crate::account::clean(sub.get("plan_name").and_then(Value::as_str));
                    note_from_subscription(&sub)
                }
                Err(_) => String::new(),
            };
            if let Some(app) = app { crate::account::publish(app, "mistral", account); }
            UsageSnapshot { status: "ok".into(), windows, fetched_at: now_ms(), note, ..Default::default() }
        }
        Err(FetchError::Auth) => UsageSnapshot {
            status: "needsAuth".into(),
            note: "The Mistral key was rejected. Check the key's source and sign in again there.".into(),
            ..Default::default()
        },
        Err(FetchError::RateLimited(retry_after)) => {
            let n = CONSECUTIVE_429.fetch_add(1, Ordering::Relaxed);
            let secs = retry_after.unwrap_or_else(|| BACKOFF_BASE_SECS.saturating_mul(1u64 << n.min(4)))
                .clamp(BACKOFF_BASE_SECS, BACKOFF_CAP_SECS);
            let mut s = prev.clone();
            s.status = if s.windows.is_empty() { "backoff" } else { "stale" }.into();
            s.backoff_until = now_ms().saturating_add(secs.saturating_mul(1000));
            s.note = format!("Rate limited — retrying in {secs}s");
            s
        }
        Err(FetchError::Other(msg)) => {
            let mut s = prev.clone();
            s.status = if s.windows.is_empty() { "error" } else { "stale" }.into();
            s.note = format!("Live read failed ({msg})");
            s
        }
    }
}

fn broadcast(app: &AppHandle, mut snap: UsageSnapshot) {
    if snap.status == "needsAuth" {
        crate::account::publish(app, "mistral", Default::default());
        snap.windows.clear();
        snap.fetched_at = 0;
    }
    *app.state::<AppState>().mistral.lock().unwrap() = snap.clone();
    persist(&snap);
    let _ = app.emit("mistral", &snap);
}

pub fn start(app: AppHandle) {
    std::thread::spawn(move || {
        {
            let snap = app.state::<AppState>().mistral.lock().unwrap().clone();
            let _ = app.emit("mistral", &snap);
        }
        loop {
            if !crate::provider_enabled(&app, "mistral") { std::thread::sleep(Duration::from_secs(1)); continue; }
            let until = app.state::<AppState>().mistral.lock().unwrap().backoff_until;
            if until > now_ms() {
                sleep_interruptible(((until - now_ms()) / 1000).clamp(1, 30));
                continue;
            }
            let prev = app.state::<AppState>().mistral.lock().unwrap().clone();
            let snap = read_once(Some(&app), &prev);
            broadcast(&app, snap);
            sleep_interruptible(POLL_SECS);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn vibe_and_api_budgets_are_metered_highest_first() {
        let windows = parse_budgets(&json!({
            "vibe_budget": {"usage_percentage": 54.5, "initial_budget": 127.5, "currency": "EUR", "reset_at": "2026-12-01T00:00:00Z"},
            "api_budget": {"usage_percentage": 0.0, "initial_budget": 12.75, "currency": "EUR", "reset_at": "2026-12-01T00:00:00Z"}
        }));
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].id, "vibe");
        assert_eq!(windows[0].label, "Vibe Budget (€69.49 / €127.50)");
        assert!((windows[0].used - 0.545).abs() < 1e-9);
        assert!(windows[0].resets_at.is_some());
        assert_eq!(windows[1].id, "api");
        assert_eq!(windows[1].label, "API Budget (€0.00 / €12.75)");
    }

    #[test]
    fn flat_budget_and_invalid_percentage() {
        let windows = parse_budgets(&json!({"usage_percentage": 125.0, "initial_budget": 20.0, "currency": "USD"}));
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id, "api");
        assert_eq!(windows[0].used, 1.0);
        assert_eq!(windows[0].label, "API Budget ($20.00 / $20.00)");
        assert!(parse_budgets(&json!({"usage_percentage": -5.0})).is_empty());
        assert!(parse_budgets(&json!({})).is_empty(), "missing quota is unavailable, never zero");
    }

    #[test]
    fn borrowed_keys_are_parsed_without_secrets_in_fixtures() {
        assert_eq!(parse_env_key("# comment\nexport MISTRAL_API_KEY=\"sk-test-123\"\n"), Some("sk-test-123".into()));
        assert_eq!(parse_env_key("MISTRAL_API_KEY='sk-single' # trailing\n"), Some("sk-single".into()));
        assert_eq!(auth_entry_key(&json!("sk-bare")), Some("sk-bare".into()));
        assert_eq!(auth_entry_key(&json!({"apiKey": "sk-object"})), Some("sk-object".into()));
        assert!(auth_entry_key(&json!({"access": "enc:v1:opaque"})).is_none());
    }

    #[test]
    fn subscription_note_reports_plan_and_payg() {
        assert_eq!(note_from_subscription(&json!({"plan_name": "EDU", "payg_enabled": false})), "EDU plan");
        assert_eq!(note_from_subscription(&json!({"plan_name": "Pro", "vibe_payg_enabled": true})), "Pro plan · PAYG on");
        assert_eq!(note_from_subscription(&json!({})), String::new());
    }

    #[test]
    fn cooldown_skips_credentials_and_network() {
        let previous = UsageSnapshot { status: "backoff".into(), backoff_until: now_ms() + 60_000, ..Default::default() };
        let next = read_once(None, &previous);
        assert_eq!(next.status, "backoff");
        assert_eq!(next.backoff_until, previous.backoff_until);
        assert!(next.windows.is_empty());
    }
}
