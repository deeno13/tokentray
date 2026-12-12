//! DeepSeek Harness usage, adapted from CodeNotch's MIT Windows adapter.
//!
//! Reads the Harness's own `~/.dsh/.credentials.yaml` `DEEPSEEK_API_KEY`
//! (or the environment variable) read only and asks only
//! `GET https://api.deepseek.com/user/balance`. Local transcripts under
//! `~/.dsh/sessions/<project>/<session>/session.v4.jsonl.zstd` are decoded
//! frame by frame and priced with DeepSeek's published `deepseek-flash` rates.
//!
//! DeepSeek publishes a balance, not a quota percentage. The Credits window's
//! denominator is our own estimate (local spend + reported balance), so it is
//! always marked `derived`; with no balance reading we show token activity as a
//! count, never an invented percentage. No key is logged, persisted or sent to JS.

use crate::usage::{LimitWindow, UsageSnapshot};
use crate::AppState;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager};

const POLL_SECS: u64 = 60;
const BALANCE_ENDPOINT: &str = "https://api.deepseek.com/user/balance";

static REFRESH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static SESSION_CACHE: Mutex<Option<HashMap<PathBuf, (u64, Totals)>>> = Mutex::new(None);

pub fn request_refresh() {
    REFRESH.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `deepseek-flash` per 1M tokens: (cache hit, cache miss, output).
/// Peak is 01:00–04:00 and 06:00–10:00 UTC on weekdays; off-peak is half.
fn rates(peak: bool) -> (f64, f64, f64) {
    if peak {
        (0.006, 0.30, 1.20)
    } else {
        (0.003, 0.15, 0.60)
    }
}

fn is_peak(ts_ms: u64) -> bool {
    use chrono::{Datelike, Timelike, Utc};
    let Some(dt) = chrono::DateTime::<Utc>::from_timestamp_millis(ts_ms as i64) else {
        return false;
    };
    if !matches!(
        dt.weekday(),
        chrono::Weekday::Mon
            | chrono::Weekday::Tue
            | chrono::Weekday::Wed
            | chrono::Weekday::Thu
            | chrono::Weekday::Fri
    ) {
        return false;
    }
    let hour = dt.hour();
    (1..4).contains(&hour) || (6..10).contains(&hour)
}

/// Cost of one usage record, in USD.
pub fn cost_usd(ts_ms: u64, input: u64, cache_read: u64, output: u64) -> f64 {
    let (hit, miss, out) = rates(is_peak(ts_ms));
    (cache_read as f64 * hit + input as f64 * miss + output as f64 * out) / 1_000_000.0
}

#[derive(Debug, Default, Clone)]
pub struct Totals {
    pub tokens: u64,
    pub cost: f64,
    pub sessions: usize,
}

#[derive(Debug, Clone)]
pub struct BalanceReading {
    pub currency: String,
    pub raw_balance: f64,
    pub is_available: bool,
}

/// The Harness writes one zstd frame per line, concatenated. `FrameDecoder`
/// stops at the first frame's end, so frames are walked until the source runs
/// out; a frame that will not decode is skipped along with its transcript.
fn decode_frames(bytes: &[u8]) -> Option<Vec<u8>> {
    use std::io::{Cursor, Read as _};
    let mut cursor = Cursor::new(bytes);
    let mut decoder = ruzstd::decoding::FrameDecoder::new();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len() * 4 + 4096);
    let total = bytes.len() as u64;
    let mut frames = 0u32;

    while cursor.position() < total {
        frames += 1;
        if frames > 200_000 || decoder.reset(&mut cursor).is_err() {
            break;
        }
        let mut idle = 0u32;
        while !decoder.is_finished() {
            let before = cursor.position();
            if decoder
                .decode_blocks(&mut cursor, ruzstd::decoding::BlockDecodingStrategy::UptoBytes(256 * 1024))
                .is_err()
            {
                break;
            }
            let available = decoder.can_collect();
            if available > 0 {
                let mut buf = vec![0u8; available];
                if let Ok(n) = decoder.read(&mut buf) {
                    out.extend_from_slice(&buf[..n]);
                }
            }
            if cursor.position() == before && decoder.can_collect() == 0 {
                idle += 1;
                if idle > 4 {
                    break;
                }
            } else {
                idle = 0;
            }
        }
        let available = decoder.can_collect();
        if available > 0 {
            let mut buf = vec![0u8; available];
            if let Ok(n) = decoder.read(&mut buf) {
                out.extend_from_slice(&buf[..n]);
            }
        }
    }

    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// One assistant step's usage line. `inputTokens` are cache misses and
/// `cacheReadTokens` hits, so the three billable buckets do not overlap.
pub fn fold_line(line: &[u8], start_ms: u64, end_ms: u64, totals: &mut Totals) -> bool {
    if line.len() < 2 || !line.windows(7).any(|w| w == b"\"usage\"") {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        return false;
    };
    let Some(usage) = value.get("data").and_then(|d| d.get("usage")) else {
        return false;
    };
    let ts = value.get("time").and_then(|t| t.as_u64()).unwrap_or(0);
    if ts < start_ms || ts >= end_ms {
        return false;
    }
    let get = |key: &str| usage.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
    let input = get("inputTokens");
    let cache_read = get("cacheReadTokens");
    let output = get("outputTokens");
    totals.tokens += input + cache_read + get("cacheWriteTokens") + output;
    totals.cost += cost_usd(ts, input, cache_read, output);
    true
}

fn fold_session(path: &Path, start_ms: u64, end_ms: u64, totals: &mut Totals) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let Some(text) = decode_frames(&bytes) else {
        return false;
    };
    let mut saw_any = false;
    for line in text.split(|b| *b == b'\n') {
        if fold_line(line, start_ms, end_ms, totals) {
            saw_any = true;
        }
    }
    saw_any
}

/// Every `session.v4.jsonl.zstd` under the Harness data directory.
fn transcripts() -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
        if depth > 6 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out, depth + 1);
            } else if path.file_name().and_then(|n| n.to_str()) == Some("session.v4.jsonl.zstd") {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    if let Some(home) = dirs::home_dir() {
        walk(&home.join(".dsh").join("sessions"), &mut out, 0);
    }
    out
}

fn modified_ms(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(modified.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64)
}

pub fn totals_all() -> Option<Totals> {
    let files = transcripts();
    if files.is_empty() && read_api_key().is_none() {
        return None;
    }
    let mut guard = SESSION_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let cache = guard.get_or_insert_with(HashMap::new);
    let mut totals = Totals::default();
    for path in &files {
        let mtime = modified_ms(path).unwrap_or(0);
        if let Some((cached_mtime, cached)) = cache.get(path) {
            if *cached_mtime == mtime && mtime > 0 {
                totals.tokens += cached.tokens;
                totals.cost += cached.cost;
                totals.sessions += cached.sessions;
                continue;
            }
        }
        let mut file_totals = Totals::default();
        if fold_session(path, 0, u64::MAX, &mut file_totals) {
            file_totals.sessions = 1;
        }
        totals.tokens += file_totals.tokens;
        totals.cost += file_totals.cost;
        totals.sessions += file_totals.sessions;
        if mtime > 0 {
            cache.insert(path.clone(), (mtime, file_totals));
        }
    }
    Some(totals)
}

fn credentials_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".dsh").join(".credentials.yaml"))
}

/// Reads only the `DEEPSEEK_API_KEY:` line; no other credential is touched.
pub fn parse_api_key_from_yaml(text: &str) -> Option<String> {
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("DEEPSEEK_API_KEY:") {
            let key = rest.trim().trim_matches('"').trim_matches('\'').trim();
            if !key.is_empty() {
                return Some(key.to_owned());
            }
        }
    }
    None
}

fn read_api_key() -> Option<String> {
    if let Some(path) = credentials_path() {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Some(key) = parse_api_key_from_yaml(&text) {
                return Some(key);
            }
        }
    }
    std::env::var("DEEPSEEK_API_KEY")
        .ok()
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty())
}

fn num(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(|v| {
            v.as_str()
                .and_then(|s| s.parse().ok())
                .or_else(|| v.as_f64())
        })
        .filter(|n: &f64| n.is_finite())
}

/// `GET /user/balance`: one `balance_infos` entry per currency. Prefer a
/// positive balance, then USD, then the first reported currency.
pub fn parse_balance_json(v: &Value) -> Option<BalanceReading> {
    let is_available = v
        .get("is_available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let infos = v.get("balance_infos")?.as_array()?;
    let mut candidates: Vec<BalanceReading> = Vec::new();
    for item in infos {
        candidates.push(BalanceReading {
            currency: item
                .get("currency")
                .and_then(Value::as_str)
                .unwrap_or("USD")
                .to_owned(),
            raw_balance: num(item.get("total_balance")).unwrap_or(0.0),
            is_available,
        });
    }
    candidates
        .iter()
        .find(|c| c.raw_balance > 0.0)
        .or_else(|| candidates.iter().find(|c| c.currency == "USD"))
        .or_else(|| candidates.first())
        .cloned()
}

enum BalanceFetch {
    Found(Option<BalanceReading>),
    RateLimited(u64),
}

fn fetch_balance(key: &str) -> BalanceFetch {
    let agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .new_agent();
    match agent
        .get(BALANCE_ENDPOINT)
        .header("Authorization", &format!("Bearer {key}"))
        .header("Accept", "application/json")
        .call()
    {
        Ok(mut response) => {
            let code = response.status().as_u16();
            if code == 429 {
                return BalanceFetch::RateLimited(
                    response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(60),
                );
            }
            if code >= 400 { return BalanceFetch::Found(None); }
            match response.body_mut().read_json::<Value>() {
                Ok(v) => BalanceFetch::Found(parse_balance_json(&v)),
                Err(_) => BalanceFetch::Found(None),
            }
        }
        Err(_) => BalanceFetch::Found(None),
    }
}

fn money(currency: &str, value: f64) -> String {
    match currency {
        "USD" => format!("${value:.2}"),
        "CNY" => format!("\u{a5}{value:.2}"),
        other => format!("{value:.2} {other}"),
    }
}

fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M tokens", tokens as f64 / 1_000_000.0)
    } else {
        format!("{}k tokens", tokens / 1000)
    }
}

/// The funded amount is ours (estimated local spend + reported balance). There
/// is no minimum top-up floor: a floor would invent spend we never observed.
fn snapshot_from(totals: Totals, balance: Option<BalanceReading>, fetched_at: u64) -> UsageSnapshot {
    let tokens = format_tokens(totals.tokens);
    let Some(b) = balance else {
        if totals.tokens == 0 {
            return UsageSnapshot {
                status: "unavailable".into(),
                note: "DeepSeek balance unavailable and no local transcripts found".into(),
                ..Default::default()
            };
        }
        return UsageSnapshot {
            status: "derived".into(),
            windows: vec![LimitWindow {
                id: "tokens".into(),
                label: "Tokens used".into(),
                used: 0.0,
                count: Some(totals.tokens as i64),
                derived: true,
                ..Default::default()
            }],
            note: format!("Balance unavailable · {tokens} in local transcripts (derived)"),
            fetched_at,
            ..Default::default()
        };
    };
    // Local spend is priced in USD. A balance in another currency cannot be
    // added to it, so fall back to activity instead of mixing units.
    if b.currency != "USD" {
        return UsageSnapshot {
            status: "derived".into(),
            windows: vec![LimitWindow {
                id: "tokens".into(),
                label: "Tokens used".into(),
                used: 0.0,
                count: Some(totals.tokens as i64),
                derived: true,
                ..Default::default()
            }],
            note: format!("Balance is in {} · {tokens} in local transcripts (derived)", b.currency),
            fetched_at,
            ..Default::default()
        };
    }
    let available = b.is_available && b.raw_balance > 0.0;
    let remaining = if available { b.raw_balance } else { 0.0 };
    let funded = totals.cost + remaining;
    let (used, note) = if !available {
        (
            1.0,
            format!("Balance unavailable · {tokens} in local transcripts (derived)"),
        )
    } else if funded > 0.0 {
        let spent = (funded - remaining).clamp(0.0, funded);
        (
            (spent / funded).clamp(0.0, 1.0),
            format!(
                "~{} used · ~{} funded · {} left · {} (derived)",
                money(&b.currency, spent),
                money(&b.currency, funded),
                money(&b.currency, remaining),
                tokens
            ),
        )
    } else {
        (
            0.0,
            format!("{} left · {} (derived)", money(&b.currency, remaining), tokens),
        )
    };
    UsageSnapshot {
        status: "ok".into(),
        windows: vec![LimitWindow {
            id: "credits".into(),
            label: "Credits (estimated)".into(),
            used,
            derived: true,
            ..Default::default()
        }],
        fetched_at,
        note,
        ..Default::default()
    }
}

fn store_path() -> PathBuf {
    crate::config::config_path().with_file_name("deepseek.json")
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

pub fn present() -> bool {
    transcripts().first().is_some() || read_api_key().is_some()
}

fn read_once(prev: &UsageSnapshot) -> UsageSnapshot {
    let mut snap = prev.clone();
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
    let balance = match read_api_key() {
        Some(key) => match fetch_balance(&key) {
            BalanceFetch::Found(balance) => balance,
            BalanceFetch::RateLimited(secs) => {
                snap.status = if snap.windows.is_empty() { "backoff" } else { "stale" }.into();
                snap.backoff_until = now_ms().saturating_add(secs.max(60) * 1000);
                snap.note = "DeepSeek rate limited the balance read; retrying shortly".into();
                return snap;
            }
        },
        None => None,
    };
    let Some(totals) = totals_all() else {
        return UsageSnapshot {
            status: "absent".into(),
            ..Default::default()
        };
    };
    snapshot_from(totals, balance, now_ms())
}

fn broadcast(app: &AppHandle, snap: UsageSnapshot) {
    *app.state::<AppState>().deepseek.lock().unwrap() = snap.clone();
    persist(&snap);
    let _ = app.emit("deepseek", &snap);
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
            let snap = app.state::<AppState>().deepseek.lock().unwrap().clone();
            let _ = app.emit("deepseek", &snap);
        }
        loop {
            if !crate::provider_enabled(&app, "deepseek") {
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
            let prev = app.state::<AppState>().deepseek.lock().unwrap().clone();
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
    use chrono::TimeZone;
    use serde_json::json;

    fn utc(hour: u32) -> u64 {
        chrono::Utc
            .with_ymd_and_hms(2026, 10, 19, hour, 0, 0) // a Monday
            .unwrap()
            .timestamp_millis() as u64
    }

    /// A self-contained zstd frame: one raw, last block. Enough to exercise
    /// frame walking without pulling in an encoder or real transcript data.
    fn raw_frame(text: &str) -> Vec<u8> {
        let bytes = text.as_bytes();
        let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x00];
        let header = ((bytes.len() as u32) << 3) | 1;
        frame.extend_from_slice(&header.to_le_bytes()[..3]);
        frame.extend_from_slice(bytes);
        frame
    }

    fn balance(currency: &str, raw_balance: f64, is_available: bool) -> BalanceReading {
        BalanceReading {
            currency: currency.into(),
            raw_balance,
            is_available,
        }
    }

    #[test]
    fn peak_and_offpeak_rates() {
        assert!(is_peak(utc(2)));
        assert!(!is_peak(utc(12)));
        assert!((cost_usd(utc(2), 1_000_000, 0, 0) - 0.30).abs() < 1e-9);
        assert!((cost_usd(utc(12), 1_000_000, 0, 0) - 0.15).abs() < 1e-9);
    }

    #[test]
    fn weekend_is_offpeak_and_cache_reads_use_the_hit_rate() {
        let sunday = chrono::Utc
            .with_ymd_and_hms(2026, 10, 18, 2, 0, 0)
            .unwrap()
            .timestamp_millis() as u64;
        assert!(!is_peak(sunday));
        assert!((cost_usd(utc(12), 0, 10_000_000, 0) - 0.03).abs() < 1e-9);
    }

    #[test]
    fn a_synthetic_usage_line_counts_each_bucket_once() {
        let mut totals = Totals::default();
        let line = br#"{"time":1792265428721,"data":{"usage":{"inputTokens":100,"outputTokens":20,"cacheReadTokens":1000,"cacheWriteTokens":5,"totalTokens":1125}}}"#;
        assert!(fold_line(line, 0, u64::MAX, &mut totals));
        assert_eq!(totals.tokens, 1125);
        assert!(totals.cost > 0.0);
        assert!(!fold_line(line, 1792265428722, u64::MAX, &mut Totals::default()));
        assert!(!fold_line(br#"{"time":1,"data":{}}"#, 0, u64::MAX, &mut Totals::default()));
    }

    #[test]
    fn concatenated_zstd_frames_are_decoded_one_at_a_time() {
        let a = "{\"time\":1792265428721,\"data\":{\"usage\":{\"inputTokens\":10}}}\n";
        let b = "{\"time\":1792265428722,\"data\":{\"usage\":{\"outputTokens\":20}}}\n";
        let mut frames = raw_frame(a);
        frames.extend(raw_frame(b));
        let text = decode_frames(&frames).expect("both frames should decode");
        let mut totals = Totals::default();
        let lines: Vec<_> = text.split(|b| *b == b'\n').collect();
        assert!(fold_line(lines[0], 0, u64::MAX, &mut totals));
        assert!(fold_line(lines[1], 0, u64::MAX, &mut totals));
        assert_eq!(totals.tokens, 30);
    }

    #[test]
    fn only_the_harness_api_key_is_borrowed() {
        let yaml = "records:\n  client-connection/default:\n    payload:\n      token: other\nDEEPSEEK_API_KEY: \"synthetic\"\n";
        assert_eq!(parse_api_key_from_yaml(yaml).as_deref(), Some("synthetic"));
        assert_eq!(parse_api_key_from_yaml("DEEPSEEK_API_KEY:   \n"), None);
        assert_eq!(parse_api_key_from_yaml("OTHER_KEY: synthetic\n"), None);
    }

    #[test]
    fn balance_reading_prefers_a_positive_wallet_and_string_amounts() {
        let v = json!({"is_available":true,"balance_infos":[
            {"currency":"USD","total_balance":"0"},
            {"currency":"USD","total_balance":"0.63"},
            {"currency":"CNY","total_balance":"9"}]});
        let b = parse_balance_json(&v).unwrap();
        assert_eq!(b.currency, "USD");
        assert!((b.raw_balance - 0.63).abs() < 1e-9);
        assert!(b.is_available);
        assert_eq!(
            parse_balance_json(&json!({"is_available":true,"balance_infos":[{"total_balance":2.5}]}))
                .unwrap()
                .raw_balance,
            2.5
        );
        assert!(parse_balance_json(&json!({"is_available":true})).is_none());
    }

    #[test]
    fn depleted_balance_reports_full_without_inventing_funds() {
        let snap = snapshot_from(Totals::default(), Some(balance("USD", 0.0, false)), 1);
        assert_eq!(snap.status, "ok");
        assert_eq!(snap.windows[0].used, 1.0);
        assert!(snap.windows[0].derived);
        assert!(snap.note.contains("Balance unavailable"));
        assert!(snap.note.contains("(derived)"));
    }

    #[test]
    fn balance_without_transcripts_does_not_invent_spend() {
        let snap = snapshot_from(Totals::default(), Some(balance("USD", 0.50, true)), 1);
        assert_eq!(snap.windows[0].used, 0.0);
        assert!(snap.note.contains("$0.50 left"));
    }

    #[test]
    fn no_balance_shows_activity_not_a_percentage() {
        let totals = Totals {
            tokens: 2_500_000,
            cost: 0.5,
            sessions: 1,
        };
        let snap = snapshot_from(totals, None, 1);
        assert_eq!(snap.status, "derived");
        assert_eq!(snap.windows[0].count, Some(2_500_000));
        assert!(!snap.note.contains('%'));
        assert!(snapshot_from(Totals::default(), None, 1).status == "unavailable");
    }

    #[test]
    fn a_foreign_currency_is_not_added_to_usd_spend() {
        let totals = Totals {
            tokens: 1000,
            ..Default::default()
        };
        let snap = snapshot_from(totals, Some(balance("CNY", 9.0, true)), 1);
        assert_eq!(snap.status, "derived");
        assert_eq!(snap.windows[0].count, Some(1000));
    }

    #[test]
    fn the_balance_request_goes_only_to_deepseek() {
        assert_eq!(BALANCE_ENDPOINT, "https://api.deepseek.com/user/balance");
    }

    #[test]
    fn cooldown_skips_credentials_and_network() {
        let previous = UsageSnapshot {
            status: "ok".into(),
            windows: vec![LimitWindow {
                id: "credits".into(),
                used: 0.25,
                derived: true,
                ..Default::default()
            }],
            backoff_until: now_ms() + 60_000,
            ..Default::default()
        };
        let next = read_once(&previous);
        assert_eq!(next.status, "backoff");
        assert_eq!(next.backoff_until, previous.backoff_until);
    }
}
