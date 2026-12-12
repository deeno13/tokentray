//! Claude usage adapter (official), implemented from the upstream Codenotch's documented behaviour.
//! Endpoint: GET https://api.anthropic.com/api/oauth/usage
//! Headers: Authorization: Bearer <token>; anthropic-beta: oauth-2025-04-20; 15 s timeout
//! Rules (upstream's discipline):
//!   - the credential comes from Claude Code's own store (Windows: ~/.claude/.credentials.json), read only
//!   - accounts, plural: ~/.claude (or CLAUDE_CONFIG_DIR) and every ~/.claude-<slug> holding a sign-in,
//!     discovered by claude_accounts. Each account is its own provider row with its own credentials,
//!     cached reading, request floor and retry deadline; the default row keeps the id "claude"
//!   - 401/403 → re-read the credential once and retry (Claude Code may have just refreshed the token) → still failing means needsAuth
//!   - 429 → back off 60 s × 2^n capped at 15 min, Retry-After only raises it; the deadline is persisted per account
//!   - a five-minute floor separates requests per account, including manual refreshes; a window that rolled over earns one early read
//!   - an expired token is never sent (the endpoint answers it with 429, not 401): it reports needsAuth until Claude Code refreshes it
//!   - never invent a percentage on failure: keep the last reading marked stale, and the UI shows how old it is
//! Reply (snake_case): { limits:[{kind,percent,resets_at}], five_hour:{utilization,resets_at}, seven_day:{...} }
//! limits is the forward-compatible main shape; five_hour/seven_day are merged in as a fallback (a window that just rolled over disappears from limits).

use crate::AppState;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager};

const ENDPOINT: &str = "https://api.anthropic.com/api/oauth/usage";
const POLL_IDLE_SECS: u64 = 300;
/// Per-account floor, including tray refreshes and failed attempts.
const MIN_FETCH_SECS: u64 = 300;
const BACKOFF_BASE_SECS: u64 = 60;
const BACKOFF_CAP_SECS: u64 = 900;

static REFRESH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// True once the credential belongs to a different account than the last check.
/// The first check only records the account, so a relaunch keeps the persisted
/// reading; an unreadable identity keeps the last known account.
fn account_switched(last: &mut Option<String>, current: &str) -> bool {
    if current.is_empty() { return false; }
    let switched = last.as_deref().map_or(false, |l| l != current);
    *last = Some(current.to_string());
    switched
}

/// Immediate refresh from the tray or a command
pub fn request_refresh() {
    REFRESH.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Sleep in slices so request_refresh can interrupt it. True when a refresh cut it short.
fn sleep_interruptible(total_secs: u64) -> bool {
    for _ in 0..total_secs {
        if REFRESH.swap(false, std::sync::atomic::Ordering::Relaxed) {
            return true;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    false
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LimitWindow {
    pub id: String,
    pub label: String,
    /// 0.0–1.0 (fraction used)
    pub used: f64,
    /// Reset time, ms epoch (None = unknown)
    pub resets_at: Option<u64>,
    /// Pure count window (no published denominator, e.g. Antigravity's requests today) — the cell shows ~N and the ring draws only its track
    #[serde(default)]
    pub count: Option<i64>,
    /// The number is ours, not the vendor's (upstream fidelity=.derived) — the card adds a ~ prefix
    #[serde(default)]
    pub derived: bool,
    /// A text-only row (renewal, balance, replenishment): no percentage is published.
    #[serde(default)]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UsageSnapshot {
    /// ok | stale | needsAuth | backoff | error
    pub status: String,
    pub windows: Vec<LimitWindow>,
    pub fetched_at: u64,
    pub note: String,
    #[serde(default)]
    pub backoff_until: u64,
}

/// The default account keeps the original cache file so existing readings survive
/// the upgrade; every other account caches beside it under its row id.
fn store_path(id: &str) -> std::path::PathBuf {
    let name = if id == "claude" { "usage.json".to_string() } else { format!("{id}.json") };
    crate::config::config_path().with_file_name(name)
}

fn load_cache(id: &str) -> UsageSnapshot {
    std::fs::read_to_string(store_path(id))
        .ok()
        .and_then(|t| serde_json::from_str::<UsageSnapshot>(&t).ok())
        .map(|mut s| {
            if !s.windows.is_empty() {
                s.status = "stale".into(); // an old reading after a restart is labelled as such
            }
            s
        })
        .unwrap_or_default()
}

pub fn load_persisted() -> BTreeMap<String, UsageSnapshot> {
    crate::claude_accounts::profiles().into_iter().map(|p| (p.id.clone(), load_cache(&p.id))).collect()
}

fn persist(id: &str, s: &UsageSnapshot) {
    if let Ok(t) = serde_json::to_string_pretty(s) {
        let _ = std::fs::write(store_path(id), t);
    }
}

/// Reads one account's Claude Code OAuth credential. Returns (token, expired hint).
fn read_credentials(dir: &std::path::Path) -> Option<(String, bool)> {
    for name in [".credentials.json", "credentials.json"] {
        let p = dir.join(name);
        let Ok(text) = std::fs::read_to_string(&p) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let oauth = v.get("claudeAiOauth").unwrap_or(&v);
        if let Some(tok) = oauth.get("accessToken").and_then(|x| x.as_str()) {
            // An empty token is signed out, not expired: try the next candidate file.
            if tok.trim().is_empty() { continue; }
            let expired = oauth
                .get("expiresAt")
                .and_then(|x| x.as_f64())
                .map(|ms| (ms as u64) <= now_ms())
                .unwrap_or(false);
            return Some((tok.to_string(), expired));
        }
    }
    None
}

/// For doctor: credential probe report (prints no secret values)
pub fn probe_credentials() -> String {
    let list = crate::claude_accounts::profiles();
    if list.is_empty() {
        return "credential: no home directory to read ~/.claude from".into();
    }
    list.iter().map(|p| match read_credentials(&p.dir) {
        Some((tok, expired)) => format!(
            "credential[{}]: found (token {} chars, {})",
            p.name, tok.len(),
            if expired { "expired — Claude Code refreshes it on its next use" } else { "valid" }
        ),
        None => format!(
            "credential[{}]: {} not found (needsAuth; the desktop app may use another store — signing in once with the Claude Code CLI creates it)",
            p.name, p.dir.join(".credentials.json").display()
        ),
    }).collect::<Vec<_>>().join("\n  ")
}

fn parse_reset(v: &serde_json::Value) -> Option<u64> {
    v.as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.timestamp_millis().max(0) as u64)
}

fn label_for(kind: &str) -> String {
    match kind {
        "session" => "Current session".into(),
        "seven_day" | "weekly_all" => "Weekly (all models)".into(),
        "seven_day_opus" | "weekly_opus" => "Weekly (Opus)".into(),
        "weekly_scoped" => "Weekly (model-scoped)".into(),
        other => {
            // Forward compatibility: an unknown kind gets a readable label
            let mut s = other.replace('_', " ");
            if let Some(c) = s.get_mut(0..1) {
                c.make_ascii_uppercase();
            }
            s
        }
    }
}

fn parse_response(v: &serde_json::Value) -> Vec<LimitWindow> {
    let mut out: Vec<LimitWindow> = Vec::new();
    if let Some(arr) = v.get("limits").and_then(|x| x.as_array()) {
        for l in arr {
            let Some(kind) = l.get("kind").and_then(|x| x.as_str()) else {
                continue;
            };
            let Some(pct) = l.get("percent").and_then(|x| x.as_f64()) else {
                continue;
            };
            if !pct.is_finite() || pct < 0.0 { continue; }
            let resets = l.get("resets_at").and_then(parse_reset);
            if resets.is_none() {
                continue; // upstream rule: a window without a reset time is not shown
            }
            out.push(LimitWindow {
                id: kind.to_string(),
                label: label_for(kind),
                used: (pct / 100.0).clamp(0.0, 1.0),
                resets_at: resets, ..Default::default()
            });
        }
    }
    // Fallback merge: a window that just rolled over disappears from limits while the named field remains.
    // In practice the kinds in limits are weekly_all/weekly_scoped, not seven_day — deduplicating by id
    // alone would add the seven_day fallback a second time (the card showed "Weekly all" and
    // "Weekly (all models)" as twins). Three dedupe rules: id alias / same resets_at and percentage / same label.
    let aliases: [(&str, &str, &[&str]); 2] = [
        ("five_hour", "session", &["session", "five_hour"]),
        ("seven_day", "seven_day", &["seven_day", "weekly_all", "weekly"]),
    ];
    for (field, id, alias) in aliases {
        let Some(w) = v.get(field) else { continue };
        let Some(u) = w.get("utilization").and_then(|x| x.as_f64()) else { continue };
        if !u.is_finite() || u < 0.0 { continue; }
        let used = (u / 100.0).clamp(0.0, 1.0);
        let resets_at = w.get("resets_at").and_then(parse_reset);
        let label = label_for(id);
        let dup = out.iter().any(|x| {
            alias.contains(&x.id.as_str())
                || x.label == label
                || (resets_at.is_some()
                    && x.resets_at.map(|r| r / 1000) == resets_at.map(|r| r / 1000)
                    && (x.used - used).abs() < 0.005)
        });
        if dup {
            continue;
        }
        out.push(LimitWindow { id: id.into(), label, used, resets_at, ..Default::default() });
    }
    // session always comes first (upstream display order)
    out.sort_by_key(|w| if w.id == "session" { 0 } else { 1 });
    out
}

enum FetchErr {
    NeedsAuth,
    RateLimited(u64), // suggested wait in seconds (the Retry-After before the floor is applied)
    Other(String),
}

fn fetch_once(token: &str) -> Result<Vec<LimitWindow>, FetchErr> {
    let agent = ureq::Agent::config_builder()
        .max_redirects(5)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .new_agent();
    let resp = agent
        .get(ENDPOINT)
        .header("Authorization", &format!("Bearer {token}"))
        .header("anthropic-beta", "oauth-2025-04-20")
        .call();
    match resp {
        Ok(mut r) => {
            let code = r.status().as_u16();
            match code {
                401 | 403 => Err(FetchErr::NeedsAuth),
                429 => {
                    let ra = r
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                    Err(FetchErr::RateLimited(ra))
                }
                400..=599 => Err(FetchErr::Other(format!("HTTP {code}"))),
                _ => {
                    let v: serde_json::Value = r
                        .body_mut()
                        .read_json()
                        .map_err(|e| FetchErr::Other(format!("parse: {e}")))?;
                    Ok(parse_response(&v))
                }
            }
        }
        Err(e) => Err(FetchErr::Other(format!("{e}"))),
    }
}

fn backoff_secs(consecutive: u32, retry_after_floor: u64) -> u64 {
    let exp = BACKOFF_BASE_SECS.saturating_mul(1u64 << consecutive.min(4));
    exp.clamp(BACKOFF_BASE_SECS, BACKOFF_CAP_SECS).max(retry_after_floor)
}

/// The five-minute request floor. A window that rolled over since the last attempt
/// is worth one early read; after that read the floor holds again.
fn should_fetch(last_fetch: u64, now: u64, windows: &[LimitWindow]) -> bool {
    last_fetch == 0 || now.saturating_sub(last_fetch) >= MIN_FETCH_SECS * 1000
        || windows.iter().any(|w| matches!(w.resets_at, Some(reset) if reset > last_fetch && reset <= now))
}

/// Per-account poller state beyond the published snapshot.
#[derive(Default)]
struct AccountState {
    snap: UsageSnapshot,
    consecutive_429: u32,
    /// Last network attempt, for the request floor (memory only; seeded from the cache).
    last_fetch: u64,
    /// The account the reading and cooldown belong to (memory only).
    fingerprint: Option<String>,
}

/// The default account keeps the original event name; other accounts emit under their row id.
fn event_name(id: &str) -> &str {
    if id == "claude" { "usage" } else { id }
}

fn publish(app: &AppHandle, id: &str, snap: &UsageSnapshot) {
    app.state::<AppState>().usage.lock().unwrap().insert(id.into(), snap.clone());
    persist(id, snap);
    let _ = app.emit(event_name(id), snap);
}

/// One account's turn: the same read the single-account loop always did, gated by
/// this account's own cooldown and request floor.
fn poll_account(app: &AppHandle, p: &crate::claude_accounts::Profile, state: &mut AccountState) {
    let (account, fingerprint) = crate::account::claude_at(&p.dir, &p.profile_file);
    // A switched account retires the previous account's reading and 429 cooldown:
    // both describe a credential that is no longer in use.
    if account_switched(&mut state.fingerprint, &fingerprint) {
        state.consecutive_429 = 0;
        state.snap = UsageSnapshot::default();
        publish(app, &p.id, &state.snap);
        crate::account::publish(app, &p.id, account.clone());
    }
    // No requests inside this account's backoff window
    if state.snap.backoff_until > now_ms() { return; }
    if !should_fetch(state.last_fetch, now_ms(), &state.snap.windows) { return; }
    match read_credentials(&p.dir) {
        None => {
            state.snap.status = "needsAuth".into();
            state.snap.note = "No Claude Code credential found".into();
            state.snap.windows.clear();
            state.snap.fetched_at = 0;
        }
        // An expired token is never sent: the endpoint answers it with 429 + Retry-After,
        // not 401, so sending it reads as rate limiting. Only Claude Code refreshes it.
        Some((_, true)) => {
            state.snap.status = "needsAuth".into();
            state.snap.note = "Credential expired — run any claude command (or chat with Claude) to refresh it".into();
            state.snap.windows.clear();
            state.snap.fetched_at = 0;
        }
        Some((token, _)) => {
            state.last_fetch = now_ms();
            // On 401/403 re-read the credential and retry once (Claude Code may have just refreshed it)
            let result = match fetch_once(&token) {
                Err(FetchErr::NeedsAuth) => match read_credentials(&p.dir) {
                    Some((t2, expired2)) if t2 != token && !expired2 => fetch_once(&t2),
                    _ => Err(FetchErr::NeedsAuth),
                },
                other => other,
            };
            match result {
                Ok(windows) => {
                    state.consecutive_429 = 0;
                    state.snap.status = if windows.is_empty() { "unavailable" } else { "ok" }.into();
                    state.snap.windows = windows;
                    state.snap.fetched_at = now_ms();
                    state.snap.note.clear();
                    state.snap.backoff_until = 0;
                }
                Err(FetchErr::NeedsAuth) => {
                    state.snap.status = "needsAuth".into();
                    state.snap.note = "Credential rejected (switched accounts?)".into();
                    state.snap.windows.clear();
                    state.snap.fetched_at = 0;
                }
                Err(FetchErr::RateLimited(ra)) => {
                    state.consecutive_429 += 1;
                    let wait = backoff_secs(state.consecutive_429 - 1, ra);
                    state.snap.status = if state.snap.windows.is_empty() { "backoff" } else { "stale" }.into();
                    state.snap.note = format!("Rate limited, retrying in {wait}s");
                    state.snap.backoff_until = now_ms().saturating_add(wait.saturating_mul(1000));
                }
                Err(FetchErr::Other(msg)) => {
                    state.snap.status = if state.snap.windows.is_empty() { "error" } else { "stale" }.into();
                    state.snap.note = msg;
                }
            }
        }
    }
    publish(app, &p.id, &state.snap);
    // needsAuth means the credential is gone, so the account goes with it. Every other
    // status keeps a live reading or a cooldown: the account is local display metadata
    // and does not depend on the usage endpoint.
    let account = if state.snap.status == "needsAuth" { crate::account::Account::default() } else { account };
    crate::account::publish(app, &p.id, account);
}

pub fn start(app: AppHandle) {
    std::thread::spawn(move || {
        // Broadcast the persisted old readings at startup (stale beats blank)
        let mut accounts: BTreeMap<String, AccountState> = {
            let st = app.state::<AppState>();
            let map = st.usage.lock().unwrap();
            map.iter().map(|(id, snap)| {
                let _ = app.emit(event_name(id), snap);
                (id.clone(), AccountState { snap: snap.clone(), last_fetch: snap.fetched_at, ..Default::default() })
            }).collect()
        };
        let mut published: Vec<(String, String)> = Vec::new();
        let mut next_regular = now_ms();
        let mut interrupted = false;
        loop {
            let requested = REFRESH.swap(false, std::sync::atomic::Ordering::Relaxed) || interrupted;
            let now = now_ms();
            let retry_due = accounts.values().any(|s| s.snap.backoff_until > 0 && s.snap.backoff_until <= now);
            if requested || now >= next_regular || retry_due {
                // Re-read the list each tick: an account signed into or removed while this runs needs no restart
                let profiles = crate::claude_accounts::profiles();
                let listed: Vec<(String, String)> = profiles.iter().map(|p| (p.id.clone(), p.name.clone())).collect();
                if listed != published {
                    published = listed;
                    let _ = app.emit("claude-accounts", crate::claude_accounts::views(&profiles));
                }
                accounts.retain(|id, _| profiles.iter().any(|p| &p.id == id));
                app.state::<AppState>().usage.lock().unwrap().retain(|id, _| profiles.iter().any(|p| &p.id == id));
                // Expired deadlines retire even for a disabled account, so they do not keep waking the loop.
                for state in accounts.values_mut() {
                    if state.snap.backoff_until > 0 && state.snap.backoff_until <= now_ms() {
                        state.snap.backoff_until = 0;
                    }
                }
                for p in &profiles {
                    if !crate::provider_enabled(&app, &p.id) { continue; }
                    let state = accounts.entry(p.id.clone()).or_insert_with(|| {
                        let snap = load_cache(&p.id);
                        AccountState { last_fetch: snap.fetched_at, snap, ..Default::default() }
                    });
                    poll_account(&app, p, state);
                }
                next_regular = now_ms().saturating_add(POLL_IDLE_SECS * 1000);
            }
            // Wake for the next regular poll or the soonest retry deadline. A manual refresh
            // interrupts the sleep; each account's floor and cooldown still gate the request.
            let now = now_ms();
            let retry = accounts.values().map(|s| s.snap.backoff_until).filter(|d| *d > now).min();
            let wake = retry.unwrap_or(next_regular).min(next_regular);
            interrupted = sleep_interruptible(((wake.saturating_sub(now)) / 1000).clamp(1, 30));
        }
    });
}

#[cfg(test)] mod tests {
    use super::*; use serde_json::json;
    #[test] fn duplicate_weekly_alias_is_merged() {
        let windows = parse_response(&json!({"limits":[{"kind":"weekly_all","percent":20,"resets_at":"2026-09-15T00:00:00Z"}],"seven_day":{"utilization":20,"resets_at":"2026-09-15T00:00:00Z"}}));
        assert_eq!(windows.len(),1);
    }
    #[test] fn missing_and_negative_are_not_zero() { assert!(parse_response(&json!({"five_hour":{"utilization":-1}})).is_empty()); assert!(parse_response(&json!({})).is_empty()); }
    #[test] fn retry_after_never_lowers_backoff() { assert!(backoff_secs(0,0)>=60); assert!(backoff_secs(3,0)>backoff_secs(0,0)); assert!(backoff_secs(0,3600)>=3600); }
    #[test] fn account_switch_only_fires_when_the_fingerprint_changes() {
        let mut last=None;
        assert!(!account_switched(&mut last,"old@example.com\u{1f}pro"));
        assert!(!account_switched(&mut last,"old@example.com\u{1f}pro"));
        assert!(!account_switched(&mut last,"")); // a file caught mid-write is not a switch
        assert!(!account_switched(&mut last,"old@example.com\u{1f}pro"));
        assert!(account_switched(&mut last,"new@example.com\u{1f}team"));
        assert!(account_switched(&mut last,"old@example.com\u{1f}pro"));
    }
    const EXP: u64 = 1_000_000_000;
    #[test] fn fetch_floor_applies_to_every_attempt() {
        assert!(should_fetch(0, EXP, &[]));
        assert!(!should_fetch(EXP, EXP + 60_000, &[]));
        assert!(!should_fetch(EXP, EXP + MIN_FETCH_SECS * 1000 - 1, &[]));
        assert!(should_fetch(EXP, EXP + MIN_FETCH_SECS * 1000, &[]));
        assert!(!should_fetch(EXP, EXP - 1, &[]));
    }
    #[test] fn a_rollover_bypasses_the_floor_only_once() {
        let reset = EXP + 60_000;
        let windows = vec![LimitWindow { resets_at: Some(reset), ..Default::default() }];
        assert!(!should_fetch(EXP, reset - 1, &windows));
        assert!(should_fetch(EXP, reset, &windows));
        assert!(!should_fetch(reset, reset + 1, &windows));
        assert!(!should_fetch(reset + 1, reset + 60_000, &windows));
    }
    #[test] fn each_account_keeps_its_own_cache_file() {
        assert_eq!(store_path("claude").file_name().unwrap(), "usage.json");
        assert_eq!(store_path("claude-work").file_name().unwrap(), "claude-work.json");
    }
    #[test] fn credentials_are_read_per_account_and_expired_is_flagged() {
        let dir = std::env::temp_dir().join(format!("tokentray-claude-cred-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(read_credentials(&dir).is_none());
        std::fs::write(dir.join(".credentials.json"), format!(r#"{{"claudeAiOauth":{{"accessToken":"synthetic","expiresAt":{}}}}}"#, now_ms() + 3_600_000)).unwrap();
        let (tok, expired) = read_credentials(&dir).unwrap();
        assert_eq!(tok, "synthetic");
        assert!(!expired);
        std::fs::write(dir.join(".credentials.json"), r#"{"claudeAiOauth":{"accessToken":"synthetic","expiresAt":1}}"#).unwrap();
        assert!(read_credentials(&dir).unwrap().1);
        std::fs::write(dir.join(".credentials.json"), r#"{"claudeAiOauth":{"accessToken":"  "}}"#).unwrap();
        assert!(read_credentials(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
