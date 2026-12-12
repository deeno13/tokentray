//! Kiro adapter, ported from CodeNotch's MIT Swift providers
//! (`KiroCredentials.swift`, `KiroLimits.swift`, `KiroProvider.swift`).
//!
//! The kiro-cli session is borrowed read-only from its local SQLite state:
//! Windows uses `%APPDATA%\kiro-cli\data.sqlite3` (or `%LOCALAPPDATA%`,
//! `~/.kiro`, `~/.local/share`); `KIRO_DATA_DIR` overrides the directory.
//! The stored access token and profile ARN are used for one read-only
//! `GetUsageLimits` call that reports monthly credits and overage.
//! No CLI process is spawned (so monitoring starts no agent turn and spends
//! no credits), nothing is written to SQLite, and no token is refreshed:
//! an expired token is reported as needing sign-in.

use crate::usage::{LimitWindow, UsageSnapshot};
use crate::AppState;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::{path::{Path, PathBuf}, time::Duration};
use tauri::{AppHandle, Emitter, Manager};

const ID: &str = "kiro";
const TOKEN_KEYS: [&str; 3] = ["kirocli:odic:token", "kirocli:social:token", "kirocli:external-idp:token"];
const TOKEN_FIELDS: [&str; 3] = ["access_token", "accessToken", "token"];
const PROFILE_KEY: &str = "api.codewhisperer.profile";

enum Failure {
    Absent,
    Auth(&'static str),
    RateLimited(u64),
    Invalid(String),
    Network,
}

fn now_ms() -> u64 { crate::extras::now_ms() }

/// Windows equivalents of the macOS Application Support / local share paths.
fn database_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("KIRO_DATA_DIR") {
        if !dir.is_empty() { return Some(PathBuf::from(dir).join("data.sqlite3")); }
    }
    let mut candidates = Vec::new();
    if let Some(p) = dirs::config_dir() { candidates.push(p.join("kiro-cli").join("data.sqlite3")); }
    if let Some(p) = dirs::data_local_dir() { candidates.push(p.join("kiro-cli").join("data.sqlite3")); }
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".kiro").join("data.sqlite3"));
        candidates.push(home.join(".local").join("share").join("kiro-cli").join("data.sqlite3"));
        candidates.push(home.join(".config").join("kiro-cli").join("data.sqlite3"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    path.with_file_name(format!("{name}{suffix}"))
}

/// `mode=ro` first so a just-rotated token still in the WAL is visible;
/// `immutable=1` when the CLI's `-shm` is gone. Never opens read-write, and
/// never attempts a WAL read without `-shm` (which would create sidecars).
fn open_ro(path: &Path) -> Option<Connection> {
    if !path.is_file() { return None; }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if sidecar(path, "-shm").exists() {
        if let Ok(c) = Connection::open_with_flags(path, flags) {
            if c.prepare("SELECT 1 FROM auth_kv LIMIT 1").and_then(|mut s| s.query([]).map(|_| ())).is_ok() {
                return Some(c);
            }
        }
    }
    let mut uri = String::from("file:///");
    uri.push_str(&path.to_string_lossy().replace('\\', "/").trim_start_matches('/')
        .replace('#', "%23").replace('?', "%3F"));
    uri.push_str("?immutable=1");
    Connection::open_with_flags(&uri, flags | OpenFlags::SQLITE_OPEN_URI).ok()
}

fn json_row(path: &Path, table: &str, key: &str) -> Option<Value> {
    if !matches!(table, "auth_kv" | "state") { return None; }
    let conn = open_ro(path)?;
    let sql = format!("SELECT value FROM {table} WHERE key = ?1");
    let text: String = conn.query_row(&sql, [key], |r| r.get(0)).ok()?;
    serde_json::from_str(&text).ok()
}

fn clean_field(v: &Value, fields: &[&str]) -> Option<String> {
    fields.iter().find_map(|f| v.get(*f).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .map(str::to_owned)
}

fn token_from(path: &Path) -> Option<(String, Value)> {
    for key in TOKEN_KEYS {
        if let Some(row) = json_row(path, "auth_kv", key) {
            if let Some(token) = clean_field(&row, &TOKEN_FIELDS) { return Some((token, row)); }
        }
    }
    None
}

fn arn_from(path: &Path) -> Option<String> {
    json_row(path, "state", PROFILE_KEY).and_then(|row| clean_field(&row, &["arn"]))
}

/// The CLI owns refresh. A token that says it is expired is not used and not
/// renewed here; a token with no expiry claim is used as the CLI stored it.
fn token_expired(row: &Value, now: u64) -> bool {
    match row.get("expires_at") {
        Some(Value::Number(n)) => {
            let raw = n.as_f64().unwrap_or(0.0);
            let seconds = if raw > 1e11 { raw / 1000.0 } else { raw };
            seconds <= (now / 1000) as f64
        }
        Some(Value::String(s)) => chrono::DateTime::parse_from_rfc3339(s)
            .map(|d| (d.timestamp_millis().max(0) as u64) <= now).unwrap_or(false),
        _ => false,
    }
}

/// Only the two CodeWhisperer / Q regions the CLI itself uses are allowed.
fn endpoint(arn: &str) -> Option<&'static str> {
    let parts: Vec<&str> = arn.splitn(6, ':').collect();
    if parts.len() != 6 || parts[0] != "arn" || parts[1] != "aws" || parts[2] != "codewhisperer"
        || parts[4].is_empty() || !parts[5].starts_with("profile/") || parts[5].len() <= 8
        || arn.chars().any(|c| c.is_control() || c.is_whitespace()) { return None; }
    match parts[3] {
        "us-east-1" => Some("https://codewhisperer.us-east-1.amazonaws.com/"),
        "eu-central-1" => Some("https://q.eu-central-1.amazonaws.com/"),
        _ => None,
    }
}

fn number(v: Option<&Value>) -> Option<f64> { v?.as_f64().filter(|n| n.is_finite()) }
fn usable(n: f64) -> Result<f64, ()> { if n.is_finite() && n >= 0.0 { Ok(n) } else { Err(()) } }
fn first(values: &[Option<f64>]) -> Option<f64> { values.iter().find_map(|n| *n) }

fn reset_at(v: &Value) -> Option<u64> {
    v.get("nextDateReset").and_then(Value::as_f64)
        .filter(|n| n.is_finite() && (1_000_000_000.0..4_102_444_800.0).contains(n))
        .map(|n| (n * 1000.0) as u64)
}

/// `GetUsageLimits`: currentUsage includes overage, so plan spend is the
/// remainder. A bonus wallet is folded into currentUsage and cannot be split,
/// so a plan reading above the limit is only accepted when bonuses are present.
pub fn parse_limits(v: &Value) -> Result<Vec<LimitWindow>, ()> {
    let list = v.get("usageBreakdownList").and_then(Value::as_array).ok_or(())?;
    let credits: Vec<&Value> = list.iter()
        .filter(|c| c.get("resourceType").and_then(Value::as_str) == Some("CREDIT")).collect();
    if credits.len() != 1 { return Err(()); }
    let c = credits[0];

    let plan_limit = usable(first(&[number(c.get("usageLimitWithPrecision")), number(c.get("usageLimit"))]).ok_or(())?)?;
    let total = usable(first(&[number(c.get("currentUsageWithPrecision")), number(c.get("currentUsage"))]).ok_or(())?)?;
    let overage = usable(first(&[
        number(c.get("currentOveragesWithPrecision")), number(c.get("currentOverages")), Some(0.0),
    ]).ok_or(())?)?;
    if total < overage { return Err(()); }
    let plan_used = total - overage;
    let has_bonus = c.get("bonuses").and_then(Value::as_array).map(|b| !b.is_empty()).unwrap_or(false);
    if !has_bonus && plan_used > plan_limit { return Err(()); }

    let status = v.get("overageConfiguration").and_then(|o| o.get("overageStatus"))
        .and_then(Value::as_str).map(str::to_ascii_uppercase);
    let enabled = match status.as_deref() { Some("ENABLED") => Some(true), Some("DISABLED") => Some(false), _ => None };
    let cap = if enabled == Some(true) {
        first(&[number(c.get("overageCapWithPrecision")), number(c.get("overageCap"))])
            .and_then(|n| usable(n).ok()).filter(|n| *n > 0.0)
    } else { None };
    let reset = reset_at(c).or_else(|| reset_at(v));

    let mut out = Vec::new();
    if plan_limit > 0.0 {
        out.push(LimitWindow { id: "credits".into(), label: "Monthly credits".into(),
            used: plan_used / plan_limit, resets_at: reset, ..Default::default() });
    }
    if let Some(cap) = cap {
        out.push(LimitWindow { id: "overage".into(), label: "Overage".into(),
            used: overage / cap, resets_at: reset, ..Default::default() });
    }
    if out.is_empty() { Err(()) } else { Ok(out) }
}

fn fetch(token: &str, arn: &str, url: &str) -> Result<Value, Failure> {
    let agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .new_agent();
    let body = json!({ "profileArn": arn }).to_string();
    match agent.post(url)
        .header("Authorization", &format!("Bearer {token}"))
        .header("Content-Type", "application/x-amz-json-1.0")
        .header("X-Amz-Target", "AmazonCodeWhispererService.GetUsageLimits")
        .header("Accept", "application/json")
        .send(&body) {
        Ok(mut r) => {
            let code = r.status().as_u16();
            match code {
                401 | 403 => Err(Failure::Auth("Kiro rejected this CLI session. Run kiro-cli login again.")),
                429 => Err(Failure::RateLimited(60)),
                400..=599 => Err(Failure::Invalid(format!("Kiro answered HTTP {code}."))),
                _ => r.body_mut().read_json::<Value>().map_err(|_| Failure::Invalid("Kiro returned an unrecognized usage response.".into())),
            }
        }
        Err(_) => Err(Failure::Network),
    }
}

fn read_once(app: &AppHandle, prev: &UsageSnapshot, consecutive: &mut u32) -> UsageSnapshot {
    if prev.backoff_until > now_ms() { return prev.clone(); }
    let result = (|| {
        let path = database_path().ok_or(Failure::Absent)?;
        let (token, row) = token_from(&path)
            .ok_or(Failure::Auth("No kiro-cli session found. Run kiro-cli login."))?;
        if token_expired(&row, now_ms()) {
            return Err(Failure::Auth("Kiro session expired — run kiro-cli login again. TokenTray never refreshes tokens."));
        }
        let arn = arn_from(&path)
            .ok_or(Failure::Auth("No Kiro profile in this session. Run kiro-cli login."))?;
        let url = endpoint(&arn)
            .ok_or_else(|| Failure::Invalid("This Kiro profile region has no supported usage endpoint.".into()))?;
        let v = fetch(&token, &arn, url)?;
        parse_limits(&v).map_err(|_| Failure::Invalid("Kiro reported no monthly credit limits.".into()))
    })();
    match result {
        Ok(windows) => {
            *consecutive = 0;
            crate::account::publish(app, ID, Default::default());
            UsageSnapshot { status: "ok".into(), windows, fetched_at: now_ms(), ..Default::default() }
        }
        Err(Failure::Absent) => UsageSnapshot {
            status: "absent".into(), note: "Kiro CLI is not installed or has no session. Run kiro-cli login.".into(), ..Default::default()
        },
        Err(Failure::Auth(note)) => {
            crate::account::publish(app, ID, Default::default());
            UsageSnapshot { status: "needsAuth".into(), note: note.into(), ..Default::default() }
        }
        Err(Failure::RateLimited(seconds)) => {
            *consecutive = consecutive.saturating_add(1);
            let wait = crate::extras::backoff_secs(*consecutive - 1, seconds);
            UsageSnapshot {
                status: if prev.windows.is_empty() { "backoff" } else { "stale" }.into(),
                note: format!("Kiro requested a cooldown, retrying in {wait}s"),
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
            note: "Could not reach Kiro. Check your connection.".into(),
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
    const ARN: &str = "arn:aws:codewhisperer:us-east-1:123456789012:profile/test";

    fn database(token_json: &str, profile_json: &str) -> PathBuf {
        let n = FILE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("tokentray-kiro-{}-{n}.sqlite3", std::process::id()));
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE auth_kv(key TEXT PRIMARY KEY, value TEXT); CREATE TABLE state(key TEXT PRIMARY KEY, value TEXT);").unwrap();
        conn.execute("INSERT INTO auth_kv(key,value) VALUES (?1,?2)", ["kirocli:odic:token", token_json]).unwrap();
        conn.execute("INSERT INTO state(key,value) VALUES (?1,?2)", [PROFILE_KEY, profile_json]).unwrap();
        drop(conn);
        for suffix in ["-wal", "-shm", "-journal"] { let _ = std::fs::remove_file(sidecar(&path, suffix)); }
        path
    }

    #[test]
    fn endpoints_are_allowlisted() {
        assert_eq!(endpoint(ARN), Some("https://codewhisperer.us-east-1.amazonaws.com/"));
        assert_eq!(endpoint("arn:aws:codewhisperer:eu-central-1:123456789012:profile/test"), Some("https://q.eu-central-1.amazonaws.com/"));
        for bad in ["", "not-an-arn", "arn:aws-cn:codewhisperer:eu-central-1:123:profile/test",
            "arn:aws:s3:us-east-1:123:profile/test", "arn:aws:codewhisperer::123:profile/test",
            "arn:aws:codewhisperer:ap-southeast-1:123:profile/test",
            "arn:aws:codewhisperer:us-east-1:123:profile/", "arn:aws:codewhisperer:us-east-1:123:profile/test "] {
            assert!(endpoint(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn credit_row_splits_plan_and_overage() {
        let v = json!({
            "nextDateReset": 1788220800.0,
            "overageConfiguration": {"overageStatus": "ENABLED"},
            "usageBreakdownList": [{
                "resourceType": "CREDIT", "currentUsageWithPrecision": 13603.49,
                "usageLimitWithPrecision": 10000.0, "currentOveragesWithPrecision": 3603.49,
                "overageCapWithPrecision": 10000.0, "bonuses": []
            }]
        });
        let w = parse_limits(&v).unwrap();
        assert_eq!(w.len(), 2);
        assert!((w[0].used - 1.0).abs() < 0.000001);
        assert_eq!(w[0].label, "Monthly credits");
        assert!((w[1].used - 0.360349).abs() < 0.000001);
        assert!(w[0].resets_at.is_some());
        // Integer fields alone still subtract overage from the plan total.
        let integer = json!({"usageBreakdownList":[{"resourceType":"CREDIT","currentUsage":8000,"usageLimit":10000,"currentOverages":3000,"bonuses":[]}]});
        let w = parse_limits(&integer).unwrap();
        assert!((w[0].used - 0.5).abs() < 0.000001);
    }

    #[test]
    fn bad_credit_rows_are_not_zero_readings() {
        assert!(parse_limits(&json!({})).is_err());
        assert!(parse_limits(&json!({"usageBreakdownList":[{"resourceType":"CREDIT","currentUsageWithPrecision":100,"usageLimitWithPrecision":10,"bonuses":[]}]})).is_err());
        assert!(parse_limits(&json!({"usageBreakdownList":[
            {"resourceType":"CREDIT","currentUsage":1,"usageLimit":10},
            {"resourceType":"CREDIT","currentUsage":2,"usageLimit":20}]})).is_err());
        // Milliseconds are a unit change, not a reset date.
        let ms = json!({"nextDateReset":1788220800000.0,"usageBreakdownList":[{"resourceType":"CREDIT","currentUsage":5,"usageLimit":10}]});
        assert!(parse_limits(&ms).unwrap()[0].resets_at.is_none());
    }

    #[test]
    fn sqlite_session_is_read_only_and_never_refreshed() {
        let db = database(r#"{"access_token":"synthetic","refresh_token":"never","expires_at":4102444800}"#, &format!(r#"{{"arn":"{ARN}"}}"#));
        let before = std::fs::read(&db).unwrap();
        let (token, row) = token_from(&db).unwrap();
        assert_eq!(token, "synthetic");
        assert!(!token_expired(&row, now_ms()));
        assert_eq!(arn_from(&db).as_deref(), Some(ARN));
        assert_eq!(std::fs::read(&db).unwrap(), before);
        for suffix in ["-wal", "-shm", "-journal"] {
            assert!(!sidecar(&db, suffix).exists(), "a read created {suffix}");
        }
        std::fs::remove_file(&db).unwrap();
    }

    #[test]
    fn expired_and_incomplete_tokens_are_not_used() {
        let now = 1_800_000_000_000u64;
        assert!(token_expired(&json!({"expires_at": 1}), now));
        assert!(token_expired(&json!({"expires_at": "2020-01-01T00:00:00Z"}), now));
        assert!(!token_expired(&json!({"expires_at": 4102444800u64}), now));
        assert!(!token_expired(&json!({}), now));
        let db = database(r#"{"refresh_token":"never"}"#, &format!(r#"{{"arn":"{ARN}"}}"#));
        assert!(token_from(&db).is_none());
        std::fs::remove_file(&db).unwrap();
    }
}
