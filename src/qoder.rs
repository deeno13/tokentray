//! Qoder usage adapter, adapted from CodeNotch's MIT Windows `qoder.rs`.
//!
//! Read-only reuse of the local signed-in `qodercli` session: a small Node
//! sidecar starts the official `@qoder-ai/qoder-agent-sdk` daemon with
//! `qodercliAuth()`, calls the documented account-plane `getUsageInfo()` query,
//! then stops the daemon. It starts no inference and spends no credits. Qoder
//! Desktop's DPAPI credential vault is never opened.
//!
//! CodeNotch's in-app WebKit browser sign-in path is deliberately not ported:
//! TokenTray does not open a login window, read browser cookie stores, or write
//! or refresh credentials. With no sidecar/SDK installed the cell simply stays
//! absent. The sidecar needs `node` on PATH (or `TOKENTRAY_QODER_NODE`) and the
//! SDK installed beside it; see `sidecars/qoder-usage.cjs`.

use crate::{
    usage::{LimitWindow, UsageSnapshot},
    AppState,
};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, Emitter, Manager};

const POLL_SECS: u64 = 300;
/// A cold daemon handshake is slow; a runaway node must never hang the poll thread.
const RUN_TIMEOUT: Duration = Duration::from_secs(120);

static REFRESH: AtomicBool = AtomicBool::new(false);

/// A manual refresh interrupts the poll sleep. Qoder publishes no cooldown, so
/// the next read happens at once; no credential is written or renewed.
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

/// The Qoder CLI's own data directory marks the install; its absence means no
/// cell (never a zero).
fn qoder_home() -> Option<PathBuf> {
    let dir = dirs::home_dir()?.join(".qoder");
    dir.is_dir().then_some(dir)
}

/// Where the sidecar may live. Node resolves `node_modules` from the script's
/// own directory, so the SDK must be installed beside whichever copy runs.
fn sidecar_candidates() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(p) = std::env::var("TOKENTRAY_QODER_SIDECAR") {
        if !p.trim().is_empty() { v.push(PathBuf::from(p)); }
    }
    if let Some(d) = crate::config::config_path().parent() {
        v.push(d.join("qoder-sdk").join("qoder-usage.cjs"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            v.push(d.join("qoder-usage.cjs"));
            v.push(d.join("resources").join("qoder-usage.cjs"));
        }
    }
    v
}

fn sidecar_path() -> Option<PathBuf> { sidecar_candidates().into_iter().find(|p| p.is_file()) }

fn node_program() -> String {
    std::env::var("TOKENTRAY_QODER_NODE").ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "node".to_string())
}

fn store_path() -> PathBuf { crate::config::config_path().with_file_name("qoder.json") }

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

fn present() -> bool { qoder_home().is_some() }

/// Spawns the sidecar hidden, drains stdout, and enforces RUN_TIMEOUT. The raw
/// JSON envelope is returned; stderr is discarded because it may quote errors
/// that mention local paths or account details.
fn run_sidecar(script: &Path) -> Result<String, String> {
    let dir = script.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut cmd = Command::new(node_program());
    cmd.arg(script)
        .current_dir(&dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().map_err(|e| format!("node: {e} (install Node.js or set TOKENTRAY_QODER_NODE)"))?;
    let mut stdout = child.stdout.take().ok_or_else(|| "no stdout pipe".to_string())?;
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {
                if started.elapsed() >= RUN_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("sidecar timed out".into());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => break None,
        }
    };
    let buf = reader.join().map_err(|_| "stdout reader panicked".to_string())?;
    let text = String::from_utf8_lossy(&buf).trim().to_string();
    match status {
        Some(s) if s.success() => Ok(text),
        // The sidecar prints its own JSON error envelope on exit 1; parse it like a success.
        Some(_) if text.starts_with('{') => Ok(text),
        Some(s) => Err(format!("sidecar exited with {}", s.code().map(|c| c.to_string()).unwrap_or_else(|| "a signal".into()))),
        None => Err("sidecar process could not be waited on".into()),
    }
}

// ---------------- Parsing ----------------

/// A percentage may be points (0–100) or a fraction (0–1). Counts are tried
/// first: at the bottom of the range the two readings collide, so a bare 1 %
/// must not become a full ring. Anything unparseable publishes no window.
fn fraction(pct: Option<&Value>, used: Option<&Value>, total: Option<&Value>) -> Option<f64> {
    let used_total = used.and_then(Value::as_f64).zip(total.and_then(Value::as_f64));
    if let Some((used, total)) = used_total.filter(|(_, total)| *total > 0.0) {
        return Some((used / total).clamp(0.0, 1.0));
    }
    let f = pct?.as_f64()?;
    let f = if f > 1.5 { f / 100.0 } else { f };
    Some(f.clamp(0.0, 1.0))
}

fn num(v: &Value, key: &str) -> Option<f64> { v.get(key).and_then(Value::as_f64) }

/// A signed-in standard account reports an all-zero plan bucket while its real
/// usage lives elsewhere; that empty object is a gap, not a 0 % reading.
fn has_signal(q: &Value) -> bool {
    num(q, "total").unwrap_or(0.0) > 0.0
        || num(q, "used").unwrap_or(0.0) > 0.0
        || num(q, "percentage").unwrap_or(0.0) > 0.0
}

fn bucket<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.get(key).filter(|x| x.is_object()).filter(|q| has_signal(q))
}

/// `expiresAt` is a millisecond timestamp; the far-future sentinel (~year 9999)
/// means the plan does not renew. Reporting that as a reset date is worse than
/// no date at all.
const NO_RENEWAL_AFTER_MS: u64 = 4_102_444_800_000;

fn expiry(v: &Value) -> Option<u64> {
    v.get("expiresAt").and_then(Value::as_f64)
        .map(|t| t.max(0.0) as u64)
        .filter(|t| *t < NO_RENEWAL_AFTER_MS)
}

fn humanise(s: &str) -> String {
    let spaced = s.replace('_', " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => spaced,
    }
}

/// UsageInfo JSON → (windows, note). A window only comes from a bucket with a
/// real number; an empty list with a note is honest.
pub fn windows_from(v: &Value) -> (Vec<LimitWindow>, String) {
    let mut out = Vec::new();
    let resets_at = expiry(v);
    let user_type = v.get("userType").and_then(Value::as_str).unwrap_or("Qoder");

    match bucket(v, "userQuota") {
        Some(q) => {
            if let Some(used) = fraction(q.get("percentage"), q.get("used"), q.get("total")) {
                out.push(LimitWindow { id: "quota".into(), label: "Plan usage".into(), used, resets_at, ..Default::default() });
            }
        }
        // No plan bucket to meter: the account's own total is what Qoder shows.
        None => {
            if let Some(p) = num(v, "totalUsagePercentage") {
                let p = (if p > 1.5 { p / 100.0 } else { p }).clamp(0.0, 1.0);
                out.push(LimitWindow { id: "quota".into(), label: "Total usage".into(), used: p, resets_at, ..Default::default() });
            }
        }
    }

    if let Some(a) = bucket(v, "addOnQuota") {
        if let Some(used) = fraction(a.get("percentage"), a.get("used"), a.get("total")) {
            out.push(LimitWindow { id: "addon".into(), label: "Add-on credits".into(), used, resets_at: None, ..Default::default() });
        }
    }

    if let Some(o) = v.get("orgResourcePackage").filter(|x| x.is_object()) {
        let available = o.get("available").and_then(Value::as_bool).unwrap_or(true);
        if available {
            if let Some(used) = fraction(o.get("percentage"), o.get("used"), o.get("cap")) {
                out.push(LimitWindow { id: "org".into(), label: "Organization package".into(), used, resets_at: None, ..Default::default() });
            }
        }
    }

    let mut bits: Vec<String> = vec![humanise(user_type)];
    let credits = ["userQuota", "addOnQuota", "orgResourcePackage"].iter().find_map(|k| bucket(v, k));
    if let Some(q) = credits {
        if let Some(rem) = num(q, "remaining") {
            let unit = q.get("unit").and_then(Value::as_str).unwrap_or("credits");
            bits.push(format!("{rem:.0} {unit} left"));
        }
    }
    if v.get("isQuotaExceeded").and_then(Value::as_bool) == Some(true) {
        bits.push("quota exceeded".into());
    }
    (out, bits.join(" · "))
}

enum Run {
    Ok(Value),
    NeedsAuth(String),
    Other(String),
}

fn read_once_raw() -> Run {
    let Some(script) = sidecar_path() else {
        return Run::NeedsAuth(
            "Install the Qoder sidecar: copy sidecars/qoder-usage.cjs to %APPDATA%\\TokenTray\\qoder-sdk\\qoder-usage.cjs and run npm install @qoder-ai/qoder-agent-sdk there".into(),
        );
    };
    match run_sidecar(&script) {
        Err(e) => Run::Other(e),
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Err(e) => Run::Other(format!("sidecar JSON: {e}")),
            Ok(v) => {
                if let Some(err) = v.get("error").and_then(Value::as_str) {
                    let msg = v.get("message").and_then(Value::as_str).unwrap_or(err).to_string();
                    return match err {
                        "needsAuth" | "sdk_missing" => Run::NeedsAuth(match err {
                            "sdk_missing" => "The SDK is not installed beside the sidecar — run npm install @qoder-ai/qoder-agent-sdk in the qoder-sdk folder".into(),
                            _ => format!("qodercli is not signed in — sign in with qodercli ({msg})"),
                        }),
                        other => Run::Other(format!("{other}: {msg}")),
                    };
                }
                match v.get("usage") {
                    None | Some(Value::Null) => Run::NeedsAuth("getUsageInfo returned nothing — sign in with qodercli".into()),
                    Some(u) => Run::Ok(u.clone()),
                }
            }
        },
    }
}

fn read_once(prev: &UsageSnapshot) -> UsageSnapshot {
    let mut snap = prev.clone();
    if !present() {
        snap.status = "absent".into();
        snap.windows.clear();
        snap.note.clear();
        snap.fetched_at = 0;
        return snap;
    }
    match read_once_raw() {
        Run::Ok(u) => {
            let (windows, note) = windows_from(&u);
            snap.fetched_at = now_ms();
            if windows.is_empty() {
                snap.status = "unavailable".into();
                snap.windows.clear();
                snap.note = format!("{note} — the plan publishes no quota bucket to meter");
            } else {
                snap.status = "ok".into();
                snap.windows = windows;
                snap.note = format!("{note} · via Qoder");
            }
        }
        Run::NeedsAuth(msg) => {
            snap.status = "needsAuth".into();
            snap.windows.clear();
            snap.fetched_at = 0;
            snap.note = msg;
        }
        Run::Other(msg) => {
            snap.status = if snap.windows.is_empty() { "error" } else { "stale" }.into();
            snap.note = msg;
        }
    }
    snap
}

fn broadcast(app: &AppHandle, snap: UsageSnapshot) {
    *app.state::<AppState>().qoder.lock().unwrap() = snap.clone();
    persist(&snap);
    let _ = app.emit("qoder", &snap);
}

pub fn start(app: AppHandle) {
    std::thread::spawn(move || {
        {
            let snap = app.state::<AppState>().qoder.lock().unwrap().clone();
            let _ = app.emit("qoder", &snap);
        }
        if !present() {
            broadcast(&app, UsageSnapshot { status: "absent".into(), ..Default::default() });
            loop {
                sleep_interruptible(600); // not installed: look again every 10 minutes
                if present() { break; }
            }
        }
        loop {
            if !crate::provider_enabled(&app, "qoder") { std::thread::sleep(Duration::from_secs(1)); continue; }
            let prev = app.state::<AppState>().qoder.lock().unwrap().clone();
            let snap = read_once(&prev);
            broadcast(&app, snap);
            sleep_interruptible(POLL_SECS);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn j(t: &str) -> Value { serde_json::from_str(t).unwrap() }

    #[test]
    fn quota_bucket_normalizes_points_and_fractions() {
        let (w, note) = windows_from(&j(r#"{"userType":"Pro","expiresAt":1760000000000,"userQuota":{"used":40,"total":100,"remaining":60,"percentage":40,"unit":"credits"}}"#));
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].id, "quota");
        assert!((w[0].used - 0.4).abs() < 1e-9);
        assert_eq!(w[0].resets_at, Some(1760000000000));
        assert!(note.contains("60 credits left"), "{note}");

        let (w, _) = windows_from(&j(r#"{"userQuota":{"percentage":0.25}}"#));
        assert!((w[0].used - 0.25).abs() < 1e-9);
    }

    #[test]
    fn one_percent_with_counts_is_not_a_full_ring() {
        let (w, _) = windows_from(&j(r#"{"userQuota":{"used":1,"total":100,"percentage":1}}"#));
        assert!((w[0].used - 0.01).abs() < 1e-9, "{}", w[0].used);
    }

    #[test]
    fn used_over_total_without_percentage() {
        let (w, _) = windows_from(&j(r#"{"userQuota":{"used":3,"total":12}}"#));
        assert!((w[0].used - 0.25).abs() < 1e-9);
    }

    #[test]
    fn total_usage_percentage_alone_makes_the_headline() {
        let (w, note) = windows_from(&j(r#"{"userType":"Free","totalUsagePercentage":72.5}"#));
        assert_eq!(w.len(), 1);
        assert!((w[0].used - 0.725).abs() < 1e-9);
        assert!(note.contains("Free"), "{note}");
    }

    #[test]
    fn missing_numbers_publish_nothing() {
        assert!(windows_from(&json!({})).0.is_empty());
        assert!(windows_from(&j(r#"{"userQuota":{"total":0,"used":0}}"#)).0.is_empty());
    }

    #[test]
    fn addon_and_org_packages_appear_only_when_metered() {
        let (w, _) = windows_from(&j(r#"{
            "userQuota":{"percentage":50},
            "addOnQuota":{"used":20,"total":100,"remaining":80,"unit":"credits"},
            "orgResourcePackage":{"used":10,"cap":40,"available":true}
        }"#));
        let ids: Vec<&str> = w.iter().map(|x| x.id.as_str()).collect();
        assert_eq!(ids, ["quota", "addon", "org"]);
        assert!((w[1].used - 0.2).abs() < 1e-9);
        assert!((w[2].used - 0.25).abs() < 1e-9);

        let (w, _) = windows_from(&j(r#"{"orgResourcePackage":{"used":10,"cap":40,"percentage":25,"available":false}}"#));
        assert!(w.is_empty());
    }

    #[test]
    fn exceeded_flag_reaches_the_note() {
        let (_, note) = windows_from(&j(r#"{"totalUsagePercentage":100,"isQuotaExceeded":true,"userType":"Pro"}"#));
        assert!(note.contains("quota exceeded"), "{note}");
    }

    #[test]
    fn empty_plan_bucket_yields_to_account_total() {
        let (w, note) = windows_from(&j(r#"{
            "userType":"personal_standard","totalUsagePercentage":96,"isQuotaExceeded":false,
            "expiresAt":253402214400000,
            "userQuota":{"total":0,"used":0,"remaining":0,"percentage":0,"unit":"credits"},
            "addOnQuota":{"total":2100,"used":2000,"remaining":100,"percentage":96,"unit":"credits"}
        }"#));
        let ids: Vec<&str> = w.iter().map(|x| x.id.as_str()).collect();
        assert_eq!(ids, ["quota", "addon"]);
        assert_eq!(w[0].label, "Total usage");
        assert!((w[0].used - 0.96).abs() < 1e-9);
        assert!(note.contains("100 credits left"), "{note}");
        assert!(note.contains("Personal standard"), "{note}");
    }

    #[test]
    fn far_future_expiry_is_not_a_renewal_date() {
        let (w, _) = windows_from(&j(r#"{"userQuota":{"used":10,"total":100},"expiresAt":253402214400000}"#));
        assert_eq!(w[0].resets_at, None);
        let (w, _) = windows_from(&j(r#"{"userQuota":{"used":10,"total":100},"expiresAt":1790000000000}"#));
        assert_eq!(w[0].resets_at, Some(1790000000000));
    }
}
