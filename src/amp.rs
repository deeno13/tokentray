//! Amp adapter, ported from CodeNotch's MIT Swift providers
//! (`AmpCredentials.swift`, `AmpUsage.swift`, `AmpProvider.swift`) and its
//! `docs/providers/amp.md`.
//!
//! Borrows the Amp CLI key from `~/.local/share/amp/secrets.json` (also
//! `%LOCALAPPDATA%` / `%APPDATA%` and `XDG_DATA_HOME` on Windows) and sends a
//! read-only `userDisplayBalanceInfo` JSON-RPC call to ampcode.com. Only the
//! key for that exact server is used; keys for proxies or lookalike hosts are
//! ignored. Nothing is written, logged, or returned to JavaScript, and no
//! token is refreshed: a rejected key is reported as needing sign-in.

use crate::usage::{LimitWindow, UsageSnapshot};
use crate::AppState;
use serde_json::{json, Value};
use std::{fs, path::{Path, PathBuf}, time::Duration};
use tauri::{AppHandle, Emitter, Manager};

const ID: &str = "amp";
const ENDPOINT: &str = "https://ampcode.com/api/internal";

#[derive(Debug)]
enum Failure {
    Auth(&'static str),
    RateLimited(u64),
    Invalid(&'static str),
    Network,
}

fn now_ms() -> u64 { crate::extras::now_ms() }

fn secrets_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME") {
        if !dir.is_empty() { return Some(PathBuf::from(dir).join("amp").join("secrets.json")); }
    }
    let mut candidates = Vec::new();
    if let Some(p) = dirs::data_local_dir() { candidates.push(p.join("amp").join("secrets.json")); }
    if let Some(home) = dirs::home_dir() { candidates.push(home.join(".local").join("share").join("amp").join("secrets.json")); }
    if let Some(p) = dirs::config_dir() { candidates.push(p.join("amp").join("secrets.json")); }
    candidates.into_iter().find(|p| p.is_file())
}

fn load_secret(path: &Path) -> Result<String, Failure> {
    let text = fs::read_to_string(path).map_err(|_| Failure::Invalid("Couldn't read Amp's secrets.json. Check its permissions or run amp login again."))?;
    let v: Value = serde_json::from_str(&text)
        .map_err(|_| Failure::Invalid("Amp's secrets.json is invalid. Run amp login again."))?;
    // A secrets file can hold several servers. Never send another server's key
    // to ampcode.com just because its prefix matches.
    for key in ["apiKey@https://ampcode.com/", "apiKey@https://ampcode.com"] {
        if let Some(value) = v.get(key).and_then(Value::as_str) {
            let token = value.trim();
            if !token.is_empty() && !token.chars().any(char::is_whitespace) { return Ok(token.to_string()); }
        }
    }
    Err(Failure::Auth("No Amp CLI key for ampcode.com. Run amp login in a terminal."))
}

fn retry_after(header: Option<&str>) -> u64 {
    let Some(header) = header else { return 60; };
    if let Ok(seconds) = header.parse::<u64>() { return seconds.max(60); }
    chrono::DateTime::parse_from_rfc2822(header.trim())
        .map(|d| (d.timestamp_millis().max(0) as u64).saturating_sub(now_ms()) / 1000)
        .unwrap_or(0).max(60)
}

fn fetch(token: &str) -> Result<Value, Failure> {
    let agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .new_agent();
    let body = json!({"jsonrpc": "2.0", "method": "userDisplayBalanceInfo", "params": {}, "id": 1}).to_string();
    match agent.post(ENDPOINT)
        .header("Authorization", &format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .send(&body) {
        Ok(mut r) => {
            let code = r.status().as_u16();
            match code {
                401 | 403 => Err(Failure::Auth("Amp rejected this CLI key. Run amp login in a terminal.")),
                429 => Err(Failure::RateLimited(retry_after(r.headers().get("retry-after").and_then(|v| v.to_str().ok())))),
                400..=599 => Err(Failure::Invalid(match code {
                    500..=599 => "Amp is unavailable. Try again later.",
                    _ => "Amp answered with an unexpected status.",
                })),
                _ => r.body_mut().read_json::<Value>().map_err(|_| Failure::Invalid("Amp returned an unrecognized usage response. Try again later.")),
            }
        }
        Err(_) => Err(Failure::Network),
    }
}

// Amp's API returns display text, not structured quotas. Unknown wording must
// fail visibly rather than turn a missing match into 0%.
pub struct Reading { plan: Option<String>, windows: Vec<LimitWindow> }

fn number_prefix(s: &str) -> Option<(f64, usize)> {
    let end = s.bytes().take_while(|b| b.is_ascii_digit() || *b == b',' || *b == b'.').count();
    if end == 0 { return None; }
    let raw = &s[..end];
    if !raw.bytes().any(|b| b.is_ascii_digit()) { return None; }
    let n: f64 = raw.replace(',', "").parse().ok()?;
    n.is_finite().then_some((n, end))
}

fn number_after<'a>(text: &'a str, low: &str, marker: &str, from: usize) -> Option<(f64, usize)> {
    let at = low.get(from..)?.find(marker)? + from + marker.len();
    let (n, len) = number_prefix(text.get(at..)?)?;
    Some((n, at + len))
}

fn number_before(text: &str, end: usize) -> Option<f64> {
    let bytes = text.as_bytes();
    let mut start = end;
    while start > 0 && matches!(bytes[start - 1], b'0'..=b'9' | b',' | b'.') { start -= 1; }
    if start == end { return None; }
    text.get(start..end)?.replace(',', "").parse::<f64>().ok().filter(|n| n.is_finite())
}

fn plan_before<'a>(line: &'a str, low: &str, marker: &str) -> Option<String> {
    let at = low.find(marker)?;
    let amp = low[..at].find("amp ")?;
    let name = line.get(amp + 4..at)?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

fn renewal(text: &str) -> Option<LimitWindow> {
    let marker = "resets upon renewal in ";
    let at = text.to_ascii_lowercase().find(marker)? + marker.len();
    let (days, _) = number_prefix(text.get(at..)?)?;
    if days < 1.0 || days > 3650.0 || days.fract() != 0.0 { return None; }
    let detail = if days == 1.0 { "About 1 day".into() } else { format!("About {} days", days as u64) };
    Some(LimitWindow { id: "renewal".into(), label: "Renewal".into(), detail: Some(detail), ..Default::default() })
}

fn in_range(pct: f64) -> bool { pct.is_finite() && (0.0..=100.0).contains(&pct) }

/// `Amp <plan> Tier: agent usage $X of $Y remaining (N%), orb usage Xh of Yh
/// ... remaining (M%)`. Amp's own percentages are used rather than recomputed
/// from amounts, so the ring agrees with what Amp displays.
fn parse_tier(text: &str) -> Result<Option<Reading>, ()> {
    let Some(line) = text.lines().map(str::trim).find(|l| l.to_ascii_lowercase().contains("tier:")) else { return Ok(None) };
    let ll = line.to_ascii_lowercase();
    let plan = plan_before(line, &ll, " tier:");
    let (agent, end) = number_after(line, &ll, "agent usage $", 0).ok_or(())?;
    let (agent_total, end) = number_after(line, &ll, " of $", end).ok_or(())?;
    let (agent_pct, end) = number_after(line, &ll, " remaining (", end).ok_or(())?;
    let (orb, end) = number_after(line, &ll, "orb usage ", end).ok_or(())?;
    let (orb_total, end) = number_after(line, &ll, "h of ", end).ok_or(())?;
    let (orb_pct, _) = number_after(line, &ll, " remaining (", end).ok_or(())?;
    if !in_range(agent_pct) || !in_range(orb_pct) || agent_total <= 0.0 || orb_total <= 0.0
        || agent > agent_total || orb > orb_total { return Err(()); }
    let mut windows = vec![
        LimitWindow { id: "agent".into(), label: "Agent usage".into(), used: (100.0 - agent_pct) / 100.0, ..Default::default() },
        LimitWindow { id: "orb".into(), label: "Orb usage".into(), used: (100.0 - orb_pct) / 100.0, ..Default::default() },
    ];
    if let Some(r) = renewal(text) { windows.push(r); }
    Ok(Some(Reading { plan, windows }))
}

/// Older format: `Amp <plan> Subscription: N% other usage and M% orb usage
/// remaining`. The percentages are what remains; the ring shows usage.
fn parse_subscription(text: &str) -> Result<Option<Reading>, ()> {
    let Some(line) = text.lines().map(str::trim).find(|l| l.to_ascii_lowercase().contains("subscription:")) else { return Ok(None) };
    let ll = line.to_ascii_lowercase();
    let plan = plan_before(line, &ll, " subscription:");
    let agent_end = ll.find("% other usage and ").ok_or(())?;
    let orb_end = ll.find("% orb usage remaining").ok_or(())?;
    let agent_pct = number_before(line, agent_end).ok_or(())?;
    let orb_pct = number_before(line, orb_end).ok_or(())?;
    if !in_range(agent_pct) || !in_range(orb_pct) { return Err(()); }
    let mut windows = vec![
        LimitWindow { id: "agent".into(), label: "Agent usage".into(), used: (100.0 - agent_pct) / 100.0, ..Default::default() },
        LimitWindow { id: "orb".into(), label: "Orb usage".into(), used: (100.0 - orb_pct) / 100.0, ..Default::default() },
    ];
    if let Some(r) = renewal(text) { windows.push(r); }
    Ok(Some(Reading { plan, windows }))
}

/// `Amp Free: $X/$Y remaining (replenishes +$Z/hour)`: the fraction consumed
/// is ours, not Amp's published percentage, so it is marked derived.
fn parse_free(text: &str) -> Result<Option<Reading>, ()> {
    let Some(line) = text.lines().map(str::trim).find(|l| l.to_ascii_lowercase().contains("amp free:")) else { return Ok(None) };
    let ll = line.to_ascii_lowercase();
    let (remaining, _) = number_after(line, &ll, "amp free: $", 0).ok_or(())?;
    let (total, _) = number_after(line, &ll, "/$", 0).ok_or(())?;
    let (rate, _) = number_after(line, &ll, "replenishes +$", 0).ok_or(())?;
    if total <= 0.0 || remaining > total { return Err(()); }
    Ok(Some(Reading { plan: Some("Free".into()), windows: vec![
        LimitWindow { id: "free".into(), label: "Free allowance".into(), used: (total - remaining) / total, derived: true, ..Default::default() },
        LimitWindow { id: "freeBalance".into(), label: "Free balance".into(),
            detail: Some(format!("${remaining:.2} of ${total:.2} left")), ..Default::default() },
        LimitWindow { id: "replenishment".into(), label: "Replenishment".into(),
            detail: Some(format!("${rate:.2}/hour")), ..Default::default() },
    ] }))
}

pub fn parse(v: &Value) -> Result<Reading, ()> {
    if let Some(ok) = v.get("ok") { if ok.as_bool() != Some(true) { return Err(()); } }
    if let Some(error) = v.get("error") { if !error.is_null() { return Err(()); } }
    let payload = match v.get("result") {
        Some(r) if r.is_object() => r,
        Some(_) => return Err(()),
        None => v,
    };
    let display = payload.get("displayText").and_then(Value::as_str).ok_or(())?;
    let text = display.replace("**", "");
    let low = text.to_ascii_lowercase();
    if let Some(reading) = parse_tier(&text)? { return Ok(reading); }
    // A subscription that was present but malformed must not fall through to
    // the Free allowance: that would silently change the ring's meaning.
    if low.contains("tier:") { return Err(()); }
    if let Some(reading) = parse_subscription(&text)? { return Ok(reading); }
    if low.contains("subscription:") { return Err(()); }
    parse_free(&text)?.ok_or(())
}

fn read_once(app: &AppHandle, prev: &UsageSnapshot, consecutive: &mut u32) -> UsageSnapshot {
    if prev.backoff_until > now_ms() { return prev.clone(); }
    let result = (|| {
        let path = secrets_path().ok_or(Failure::Auth("No Amp CLI login found. Run amp login in a terminal."))?;
        let token = load_secret(&path)?;
        let v = fetch(&token)?;
        parse(&v).map_err(|_| Failure::Invalid("Amp returned an unrecognized usage response. Try again later."))
    })();
    match result {
        Ok(reading) => {
            *consecutive = 0;
            crate::account::publish(app, ID, crate::account::Account {
                plan: crate::account::clean(reading.plan.as_deref()), ..Default::default()
            });
            UsageSnapshot { status: "ok".into(), windows: reading.windows, fetched_at: now_ms(), ..Default::default() }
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
                note: format!("Amp requested a cooldown, retrying in {wait}s"),
                windows: prev.windows.clone(), fetched_at: prev.fetched_at,
                backoff_until: now_ms().saturating_add(wait.saturating_mul(1000)),
            }
        }
        Err(Failure::Invalid(note)) => UsageSnapshot {
            status: if prev.windows.is_empty() { "unavailable" } else { "stale" }.into(),
            note: note.into(), windows: prev.windows.clone(), fetched_at: prev.fetched_at, ..Default::default()
        },
        Err(Failure::Network) => UsageSnapshot {
            status: if prev.windows.is_empty() { "error" } else { "stale" }.into(),
            note: "Could not reach Amp. Check your connection.".into(),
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

    fn response(text: &str) -> Value { json!({"ok": true, "result": {"displayText": text}}) }

    fn credential_file(text: &str) -> PathBuf {
        let n = FILE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("tokentray-amp-{}-{n}.json", std::process::id()));
        fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn tier_uses_the_percentages_amp_reports() {
        let r = parse(&response("**Amp Gigawatt Tier:** agent usage $150.25 of $200 remaining (75%), orb usage 900.5h of 1,000h a1.xxlarge orb hours remaining (90%) - period 2026-09-01 to 2026-10-01, resets upon renewal in 25 days\nIndividual credits: $0 remaining - https://ampcode.com/settings")).unwrap();
        assert_eq!(r.plan.as_deref(), Some("Gigawatt"));
        assert_eq!(r.windows.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(), ["agent", "orb", "renewal"]);
        assert!((r.windows[0].used - 0.25).abs() < 0.0001);
        assert!((r.windows[1].used - 0.10).abs() < 0.0001);
        assert_eq!(r.windows[2].detail.as_deref(), Some("About 25 days"));
        assert!(r.windows.iter().all(|w| w.resets_at.is_none()));
    }

    #[test]
    fn subscription_and_free_allowance() {
        let r = parse(&response("Signed in as fixture@example.invalid\n**Amp Megawatt Subscription:** 75% other usage and 95% orb usage remaining - resets upon renewal in 20 days")).unwrap();
        assert_eq!(r.plan.as_deref(), Some("Megawatt"));
        assert!((r.windows[0].used - 0.25).abs() < 0.0001);
        assert!((r.windows[1].used - 0.05).abs() < 0.0001);
        assert_eq!(r.windows[2].detail.as_deref(), Some("About 20 days"));

        let r = parse(&json!({"result": {"displayText": "Amp Free: $4.50/$10.00 remaining (replenishes +$0.50/hour)"}})).unwrap();
        assert_eq!(r.plan.as_deref(), Some("Free"));
        assert!((r.windows[0].used - 0.55).abs() < 0.0001);
        assert!(r.windows[0].derived);
        assert_eq!(r.windows[1].detail.as_deref(), Some("$4.50 of $10.00 left"));
        assert_eq!(r.windows[2].detail.as_deref(), Some("$0.50/hour"));
        assert!(r.windows.iter().all(|w| w.resets_at.is_none()));
    }

    #[test]
    fn invalid_and_unrecognized_responses_never_become_zero() {
        for v in [json!({}), json!([]), json!({"result": {}}),
            json!({"result": {"displayText": "Signed in as fixture@example.invalid"}}),
            json!({"result": null, "displayText": "Amp Free: $4.50/$10.00 remaining (replenishes +$0.50/hour)"}),
            json!({"ok": false, "result": {"displayText": "Amp Free: $4.50/$10.00 remaining (replenishes +$0.50/hour)"}}),
            json!({"error": {"code": -32000}, "result": {"displayText": "Amp Free: $4.50/$10.00 remaining (replenishes +$0.50/hour)"}}),
            response("Amp Megawatt Subscription: 101% other usage and 50% orb usage remaining"),
            response("Amp Free: $11/$10 remaining (replenishes +$0.50/hour)"),
            response("Amp Free: $0/$0 remaining (replenishes +$0.50/hour)")] {
            assert!(parse(&v).is_err(), "{v}");
        }
    }

    #[test]
    fn only_the_official_server_key_is_used() {
        let path = credential_file(r#"{"apiKey@https://proxy.example/":"proxy-key","apiKey@https://ampcode.com/":" sgamp_fixture "}"#);
        assert_eq!(load_secret(&path).unwrap(), "sgamp_fixture");
        fs::write(&path, r#"{"apiKey@https://ampcode.com":"sgamp_rotated"}"#).unwrap();
        let rotated = fs::read(&path).unwrap();
        assert_eq!(load_secret(&path).unwrap(), "sgamp_rotated");
        assert_eq!(fs::read(&path).unwrap(), rotated);
        fs::remove_file(&path).unwrap();

        for text in ["{}", r#"{"apiKey@https://ampcode.com.evil/":"other"}"#,
            r#"{"apiKey@http://ampcode.com/":"other"}"#, r#"{"apiKey@https://ampcode.com/":"sgamp bad\r\nHeader: value"}"#] {
            let path = credential_file(text);
            assert!(matches!(load_secret(&path), Err(Failure::Auth(_))), "{text}");
            fs::remove_file(&path).unwrap();
        }
        let path = credential_file("not json");
        assert!(matches!(load_secret(&path), Err(Failure::Invalid(_))));
        fs::remove_file(&path).unwrap();
    }
}
