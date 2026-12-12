//! Codex's documented app-server protocol, plus a read-only rollout fallback.
//! No auth.json access, no agent turns, and no ChatGPT HTTP endpoint: see docs/research.md.
use crate::{usage::{LimitWindow, UsageSnapshot}, AppState};
use serde_json::{json, Value};
use std::{io::{BufRead, BufReader, Read, Seek, SeekFrom, Write}, path::{Path, PathBuf}, process::{Command, Stdio}, sync::{atomic::{AtomicBool, Ordering}, mpsc}, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};
use tauri::{AppHandle, Emitter, Manager};

static REFRESH: AtomicBool = AtomicBool::new(false);
const TAIL_BYTES: u64 = 256 * 1024;

pub fn request_refresh() { REFRESH.store(true, Ordering::Relaxed); }
pub fn load_persisted() -> UsageSnapshot { crate::extras::load_cache("codex") }

fn now_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0) }
fn codex_home() -> Option<PathBuf> { dirs::home_dir().map(|h| h.join(".codex")) }

fn executable() -> Option<PathBuf> {
    let mut paths = Vec::new();
    if let Some(p) = dirs::data_local_dir() { paths.push(p.join("Programs/OpenAI/Codex/bin/codex.exe")); }
    if let Some(p) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&p) { paths.push(dir.join("codex.exe")); }
    }
    paths.into_iter().find(|p| p.is_file())
}

fn label(mins: Option<f64>, slot: &str) -> String {
    match mins {
        Some(m) if m.is_finite() && m > 0.0 => {
            let m = m as i64;
            if m == 300 { "5-hour limit".into() }
            else if m == 10080 { "Weekly limit".into() }
            // A free plan reports its 30-day window as primary; it is a real monthly limit.
            else if m == 43200 { "Monthly limit".into() }
            else if m % 1440 == 0 { format!("{}-day limit", m / 1440) }
            else if m % 60 == 0 { format!("{}-hour limit", m / 60) }
            else { format!("{m}-minute limit") }
        }
        _ => if slot == "monthly" { "Monthly limit".into() } else { format!("{slot} limit") },
    }
}

fn pct(v: &Value, camel: &str, snake: &str) -> Option<f64> {
    v.get(camel).or_else(|| v.get(snake)).and_then(Value::as_f64)
        .filter(|p| p.is_finite() && *p >= 0.0)
}

fn push_unique(out: &mut Vec<LimitWindow>, window: LimitWindow) {
    if !out.iter().any(|w| w.id == window.id) { out.push(window); }
}

fn app_window(w: &Value, id: &str, group: &str) -> Option<LimitWindow> {
    let used = pct(w, "usedPercent", "used_percent")?;
    let mins = w.get("windowDurationMins").and_then(Value::as_f64);
    let label = label(mins, id);
    Some(LimitWindow {
        id: id.into(),
        label: if group.is_empty() { label } else { format!("{group} · {label}") },
        used: (used / 100.0).clamp(0.0, 1.0),
        resets_at: w.get("resetsAt").or_else(|| w.get("reset_at")).and_then(Value::as_u64).and_then(|s| s.checked_mul(1000)),
        ..Default::default()
    })
}

fn group_for(id: &str) -> String {
    let lower = id.to_lowercase();
    if lower.contains("spark") || lower.contains("bengalfox") { "Spark".into() }
    else if lower.contains("review") { "Code review".into() }
    else { id.into() }
}

fn is_spark(extra: &Value) -> bool {
    ["limit_name", "limitName", "metered_feature", "meteredFeature", "limit_id", "limitId"].iter().any(|key| {
        extra.get(*key).and_then(Value::as_str).is_some_and(|s| {
            let s = s.to_lowercase();
            s.contains("spark") || s.contains("bengalfox")
        })
    })
}

/// Primary and secondary come from the core `codex` bucket (never a legacy Spark
/// bucket); Spark and Code review are appended as separate detail rows.
fn append_pair(rl: &Value, id: &str, group: &str, out: &mut Vec<LimitWindow>) {
    if !rl.is_object() { return; }
    for (slot, camel, snake) in [("primary", "primaryWindow", "primary_window"), ("secondary", "secondaryWindow", "secondary_window")] {
        // app-server buckets use bare primary/secondary; usage payloads use *_window.
        let Some(w) = rl.get(camel).or_else(|| rl.get(snake)).or_else(|| rl.get(slot)) else { continue };
        if let Some(window) = app_window(w, &format!("{id}/{slot}"), group) { push_unique(out, window); }
    }
}

pub fn parse(v: &Value) -> Vec<LimitWindow> {
    let mut out = Vec::new();
    let by_id = v.get("rateLimitsByLimitId").and_then(Value::as_object).filter(|m| !m.is_empty());
    let core = match by_id {
        Some(map) => map.get("codex"),
        None => v.get("rateLimits"),
    };
    let core = core.filter(|w| w.is_object() && w.get("limitId").and_then(Value::as_str).map_or(true, |id| id == "codex"));
    if let Some(core) = core {
        for slot in ["primary", "secondary"] {
            if let Some(w) = core.get(slot).and_then(|w| app_window(w, slot, "")) { push_unique(&mut out, w); }
        }
        if let Some(w) = core.get("monthly").or_else(|| core.get("monthlyWindow")).and_then(|w| app_window(w, "monthly", "")) {
            push_unique(&mut out, w);
        }
    }
    // Extras are detail rows: never let a Spark or code-review window become
    // the first window TokenTray draws as the ring.
    if out.is_empty() { return out; }
    if let Some(map) = by_id {
        for (id, bucket) in map {
            if id == "codex" { continue; }
            let group = group_for(id);
            append_pair(bucket, &format!("{group}/{id}"), &group, &mut out);
        }
    }
    for extra in v.get("additionalRateLimits").or_else(|| v.get("additional_rate_limits")).and_then(Value::as_array).into_iter().flatten() {
        if !is_spark(extra) { continue; }
        let rl = extra.get("rateLimit").or_else(|| extra.get("rate_limit")).unwrap_or(extra);
        append_pair(rl, "spark", "Spark", &mut out);
    }
    if let Some(review) = v.get("codeReviewRateLimit").or_else(|| v.get("code_review_rate_limit")) {
        append_pair(review, "code-review", "Code review", &mut out);
    }
    out
}

// ---------------- Fallback: the newest local rollout snapshot ----------------

fn list_dirs(p: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(p).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default()
}

/// The thread index records resumed threads in their *latest* date directory.
fn indexed_rollout(database: &Path) -> Option<PathBuf> {
    use rusqlite::{Connection, OpenFlags};
    // No immutable=1: a just-resumed thread may still be in the writer's WAL.
    // Never create or migrate this database.
    if !database.is_file() { return None; }
    let db = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    db.busy_timeout(Duration::from_millis(50)).ok()?;
    let mut query = db.prepare("SELECT rollout_path FROM threads WHERE archived = 0 ORDER BY updated_at_ms DESC LIMIT 8")
        .or_else(|_| db.prepare("SELECT rollout_path FROM threads WHERE archived = 0 ORDER BY updated_at DESC LIMIT 8")).ok()?;
    let paths = query.query_map([], |row| row.get::<_, String>(0)).ok()?;
    let found = paths.filter_map(Result::ok).map(PathBuf::from).find(|path| {
        path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl")) && path.is_file()
    });
    found
}

fn recent_rollout(root: &Path) -> Option<PathBuf> {
    let mut days = Vec::new();
    let mut years = list_dirs(root);
    years.sort_by(|a, b| b.cmp(a));
    'outer: for y in years {
        let mut months = list_dirs(&y);
        months.sort_by(|a, b| b.cmp(a));
        for m in months {
            let mut ds = list_dirs(&m);
            ds.sort_by(|a, b| b.cmp(a));
            for d in ds {
                days.push(d);
                if days.len() >= 3 { break 'outer; }
            }
        }
    }
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for d in days {
        if let Ok(rd) = std::fs::read_dir(d) {
            for e in rd.flatten() {
                let p = e.path();
                let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                if !(name.starts_with("rollout-") && name.ends_with(".jsonl")) { continue; }
                let Ok(md) = e.metadata() else { continue };
                let Ok(mt) = md.modified() else { continue };
                if md.is_file() && best.as_ref().map(|(t, _)| mt > *t).unwrap_or(true) { best = Some((mt, p)); }
            }
        }
    }
    best.map(|(_, p)| p)
}

fn newest_rollout_in(home: &Path) -> Option<PathBuf> {
    indexed_rollout(&home.join("state_5.sqlite")).or_else(|| recent_rollout(&home.join("sessions")))
}

fn tail_text(path: &Path) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES)));
    let mut raw = Vec::new();
    f.read_to_end(&mut raw).ok()?;
    Some(String::from_utf8_lossy(&raw).into_owned())
}

fn rollout_window(w: &Value, slot: &str, now: u64) -> Option<LimitWindow> {
    let used = pct(w, "used_percent", "usedPercent")?;
    let mins = w.get("window_minutes").and_then(Value::as_f64);
    let resets_at = w.get("resets_at").or_else(|| w.get("resetsAt")).and_then(Value::as_u64).and_then(|s| s.checked_mul(1000))
        .or_else(|| w.get("resets_in_seconds").and_then(Value::as_u64).and_then(|s| now.checked_add(s.saturating_mul(1000))));
    Some(LimitWindow { id: slot.into(), label: label(mins, slot), used: (used / 100.0).clamp(0.0, 1.0), resets_at, ..Default::default() })
}

/// The last core rate_limits snapshot in a rollout → (windows, its own timestamp).
pub fn parse_rollout(text: &str, now: u64) -> Option<(Vec<LimitWindow>, Option<u64>)> {
    for line in text.lines().rev().filter(|l| l.contains("rate_limits")) {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let rl = v.get("rate_limits").or_else(|| v.get("payload").and_then(|p| p.get("rate_limits"))).filter(|r| r.is_object());
        let Some(rl) = rl else { continue };
        // A newer Spark event must not stand in for core Codex usage.
        if rl.get("limit_id").or_else(|| rl.get("limitId")).and_then(Value::as_str).is_some_and(|id| id != "codex") { continue; }
        let recorded = v.get("timestamp").or_else(|| v.get("payload").and_then(|p| p.get("timestamp"))).and_then(Value::as_str)
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).map(|d| d.timestamp_millis().max(0) as u64);
        let mut out = Vec::new();
        for slot in ["primary", "secondary"] {
            let Some(w) = rl.get(slot).filter(|w| w.is_object()) else { continue };
            if let Some(window) = rollout_window(w, slot, now) { push_unique(&mut out, window); }
        }
        if out.is_empty() { continue; }
        return Some((out, recorded));
    }
    None
}

fn rollout_snapshot() -> Option<UsageSnapshot> {
    let path = newest_rollout_in(&codex_home()?)?;
    let text = tail_text(&path)?;
    let (windows, recorded) = parse_rollout(&text, now_ms())?;
    // The reading is from the last run, not from this read: keep its own timestamp.
    let fetched_at = recorded.unwrap_or_else(|| {
        std::fs::metadata(&path).and_then(|m| m.modified()).ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64).unwrap_or(0)
    });
    Some(UsageSnapshot { status: "stale".into(), windows, fetched_at, note: "from last Codex run".into(), ..Default::default() })
}

// ---------------- Putting it together ----------------

/// Only initialize + account/read + account/rateLimits/read are sent; no turns.
fn app_server_windows(app: &AppHandle) -> Result<Vec<LimitWindow>, &'static str> {
    let exe = executable().ok_or("Install the native Codex CLI and sign in with ChatGPT.")?;
    let mut cmd = Command::new(exe);
    cmd.arg("app-server").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)] { use std::os::windows::process::CommandExt; cmd.creation_flags(0x0800_0000); }
    let mut child = cmd.spawn().map_err(|_| "Could not start Codex CLI.")?;
    let mut input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            if let Ok(value) = serde_json::from_str::<Value>(&line) { if tx.send(value).is_err() { break; } }
        }
    });
    let result = (|| {
        writeln!(input, "{}", json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"tokentray","title":"TokenTray","version":env!("CARGO_PKG_VERSION")}}})).map_err(|_| "Codex connection closed.")?;
        input.flush().map_err(|_| "Codex connection closed.")?;
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            let value = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).map_err(|_| "Codex timed out. Check your CLI sign-in and connection.")?;
            if value.get("id").and_then(Value::as_u64) == Some(1) {
                if value.get("error").is_some() { return Err("Codex initialization failed. Update your CLI."); }
                writeln!(input, "{}", json!({"method":"initialized"})).map_err(|_| "Codex connection closed.")?;
                writeln!(input, "{}", json!({"id":3,"method":"account/read","params":{"refreshToken":false}})).map_err(|_| "Codex connection closed.")?;
                input.flush().map_err(|_| "Codex connection closed.")?;
            }
            if value.get("id").and_then(Value::as_u64) == Some(3) {
                crate::account::publish(app,"codex",crate::account::codex(&value["result"]));
                writeln!(input,"{}",json!({"id":2,"method":"account/rateLimits/read"})).map_err(|_| "Codex connection closed.")?;
                input.flush().map_err(|_| "Codex connection closed.")?;
            }
            if value.get("id").and_then(Value::as_u64) == Some(2) {
                if value.get("error").is_some() { return Err("Codex could not read quotas. Sign in to the CLI with ChatGPT."); }
                let windows = parse(&value["result"]);
                return if windows.is_empty() { Err("Codex returned no metered limits for this account.") } else { Ok(windows) };
            }
        }
    })();
    drop(input);
    let _ = child.kill();
    let _ = child.wait();
    drop(rx);
    let _ = reader.join();
    result
}

fn read_once(app: &AppHandle) -> Result<UsageSnapshot, &'static str> {
    match app_server_windows(app) {
        Ok(windows) => Ok(UsageSnapshot { status: "ok".into(), windows, fetched_at: now_ms(), note: "Codex app-server".into(), ..Default::default() }),
        Err(note) => match rollout_snapshot() {
            Some(mut snapshot) => { snapshot.note = format!("{note} · {}", snapshot.note); Ok(snapshot) }
            None => Err(note),
        },
    }
}

pub fn start(app: AppHandle) {
    std::thread::spawn(move || loop {
            if !crate::provider_enabled(&app, "codex") { std::thread::sleep(std::time::Duration::from_secs(1)); continue; }
        let prev = app.state::<AppState>().codex.lock().unwrap().clone();
        let snapshot = match read_once(&app) {
            Ok(snapshot) => snapshot,
            Err(note) => UsageSnapshot { status: if prev.windows.is_empty() { "unavailable" } else { "stale" }.into(), note: note.into(), ..prev },
        };
        crate::extras::save_cache("codex", &snapshot);
        *app.state::<AppState>().codex.lock().unwrap() = snapshot.clone();
        let _ = app.emit("codex", snapshot);
        // A manual refresh can shorten the five-minute poll, never below 60 s.
        for second in 0..300 { std::thread::sleep(Duration::from_secs(1)); if second >= 59 && REFRESH.swap(false, Ordering::Relaxed) { break; } }
    });
}

#[cfg(test)] mod tests {
    use super::*;
    #[test] fn missing_is_not_zero() { assert!(parse(&json!({"rateLimits":{"primary":{"usedPercent":null}}})).is_empty()); }
    #[test] fn maps_win_and_duration_defines_label() {
        let w = parse(&json!({"rateLimits":{"primary":{"usedPercent":99}},"rateLimitsByLimitId":{"codex":{"primary":{"usedPercent":25,"windowDurationMins":10080,"resetsAt":1800000000}},"spark":{"secondary":{"usedPercent":7,"windowDurationMins":300}}}}));
        assert_eq!(w.len(), 2); assert_eq!(w[0].label,"Weekly limit"); assert_eq!(w[0].used,0.25); assert_eq!(w[0].resets_at,Some(1800000000000)); assert!(w[1].label.contains("Spark"));
    }
    #[test] fn a_free_plan_monthly_primary_is_not_dropped() {
        let w = parse(&json!({"rateLimits":{"primary":{"usedPercent":16,"windowDurationMins":43200,"resetsAt":1800000000},"secondary":null},"planType":"free"}));
        assert_eq!(w.len(), 1); assert_eq!(w[0].id,"primary"); assert_eq!(w[0].label,"Monthly limit"); assert_eq!(w[0].used,0.16);
    }
    #[test] fn extras_are_appended_after_the_core_pair() {
        let w = parse(&json!({
            "rateLimitsByLimitId":{"codex":{"primary":{"usedPercent":25,"windowDurationMins":300},"secondary":{"usedPercent":10,"windowDurationMins":10080}}},
            "additionalRateLimits":[{"limitName":"Spark","rateLimit":{"primaryWindow":{"usedPercent":99,"windowDurationMins":300}}}],
            "codeReviewRateLimit":{"primaryWindow":{"usedPercent":90,"windowDurationMins":10080}}
        }));
        assert_eq!(w.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(), ["primary","secondary","spark/primary","code-review/primary"]);
        assert_eq!(w.iter().map(|x| x.label.as_str()).collect::<Vec<_>>(), ["5-hour limit","Weekly limit","Spark · 5-hour limit","Code review · Weekly limit"]);
        assert_eq!(w[2].used,0.99); assert_eq!(w[3].used,0.90);
    }
    #[test] fn non_spark_extras_and_broken_windows_are_skipped() {
        let w = parse(&json!({"rateLimits":{"primary":{"usedPercent":1,"windowDurationMins":300}},
            "additionalRateLimits":["nope",{"limitName":"other","rateLimit":{"primaryWindow":{"usedPercent":80}}},
            {"limitName":"Spark","rateLimit":{"primaryWindow":{"usedPercent":null},"secondaryWindow":{"usedPercent":12,"windowDurationMins":10080}}}],
            "codeReviewRateLimit":"nope"}));
        assert_eq!(w.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(), ["primary","spark/secondary"]);
        assert_eq!(w[1].label,"Spark · Weekly limit");
    }
    #[test] fn rollout_uses_the_last_core_snapshot_and_its_timestamp() {
        let core = r#"{"timestamp":"2026-09-14T07:00:00Z","payload":{"rate_limits":{"primary":{"used_percent":32,"window_minutes":10080,"resets_at":1790000000}}}}"#;
        let spark = r#"{"timestamp":"2026-09-14T07:00:01Z","payload":{"rate_limits":{"limit_id":"codex_bengalfox","primary":{"used_percent":0,"window_minutes":300}}}}"#;
        let (w, at) = parse_rollout(&format!("{core}\n{spark}"), 1_800_000_000_000).unwrap();
        assert_eq!(w.len(), 1); assert_eq!(w[0].used,0.32); assert_eq!(w[0].label,"Weekly limit");
        assert_eq!(w[0].resets_at,Some(1790000000000)); assert_eq!(at,Some(1789369200000));
        assert!(parse_rollout(spark, 0).is_none());
    }
    #[test] fn rollout_missing_percent_is_not_zero() {
        let text = r#"{"timestamp":"2026-09-14T07:00:00Z","rate_limits":{"primary":{"used_percent":null,"window_minutes":300},"secondary":{"used_percent":5,"window_minutes":10080}}}"#;
        let (w, at) = parse_rollout(text, 0).unwrap();
        assert_eq!(w.len(), 1); assert_eq!(w[0].id,"secondary"); assert_eq!(w[0].used,0.05); assert!(at.is_some());
        assert!(parse_rollout(r#"{"rate_limits":{"primary":{"used_percent":null}}}"#, 0).is_none());
    }
    #[test] fn rollout_index_stays_read_only_and_falls_back_to_a_bounded_scan() {
        let root = std::env::temp_dir().join(format!("tokentray-rollout-test-{}-{}", std::process::id(), now_ms()));
        // A resumed thread keeps its original (old) date directory.
        for day in ["2026/09/12", "2026/09/13", "2026/09/14", "2026/07/31"] {
            std::fs::create_dir_all(root.join("sessions").join(day)).unwrap();
        }
        let active = root.join("sessions/2026/07/31/rollout-active.jsonl");
        std::fs::write(&active, "{}").unwrap();
        assert!(!root.join("state_5.sqlite").exists());
        assert_eq!(newest_rollout_in(&root), None, "the bounded scan cannot see the old directory");
        let db = rusqlite::Connection::open(root.join("state_5.sqlite")).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL;CREATE TABLE threads (rollout_path TEXT, archived INTEGER, updated_at_ms INTEGER);").unwrap();
        db.execute("INSERT INTO threads VALUES (?1, 0, 100)", [active.to_str().unwrap()]).unwrap();
        assert_eq!(newest_rollout_in(&root), Some(active.clone()));
        db.execute("UPDATE threads SET archived = 1", []).unwrap();
        assert_eq!(newest_rollout_in(&root), None);
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }
}
