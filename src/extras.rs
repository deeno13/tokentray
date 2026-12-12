//! GLM, Grok, OpenCode Go and Copilot. Adapters derived from CodeNotch's MIT
//! wire-format implementations. Only provider-owned keys go to allowlisted hosts.
use crate::{usage::{LimitWindow, UsageSnapshot}, AppState};
use serde_json::Value;
use std::{collections::BTreeMap, path::{Path, PathBuf}, time::{Duration, SystemTime, UNIX_EPOCH}, sync::atomic::{AtomicU64, Ordering}};
use tauri::{AppHandle, Emitter, Manager};
static REFRESH: AtomicU64 = AtomicU64::new(0);
const IDS: [&str; 4] = ["glm", "grok", "opencode", "copilot"];
const OPENCODE_KEY_USAGE: &str = "https://opencode.ai/zen/go/v1/usage";
const OPENCODE_OAUTH_USAGE: &str = "https://opencode.ai/inference/go/v1/usage";
pub fn now_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64 }
pub fn request_refresh() { REFRESH.fetch_add(1, Ordering::Relaxed); }
/// Shared manual-refresh counter, so provider modules outside this file honor
/// the same tray/Settings refresh without a second signal.
pub fn refresh_generation() -> u64 { REFRESH.load(Ordering::Relaxed) }
/// Shared refresh counter so an adapter can join the generic pollers' manual refresh.
pub fn generation() -> u64 { REFRESH.load(Ordering::Relaxed) }
/// 60 s × 2^n capped at 15 min; a server hint only raises the wait.
pub fn backoff_secs(consecutive: u32, retry_after: u64) -> u64 {
    (60u64.saturating_mul(1u64 << consecutive.min(4))).clamp(60, 900).max(retry_after)
}
pub fn load_cache(id: &str) -> UsageSnapshot {
    let mut s: UsageSnapshot = std::fs::read(crate::config::config_path().with_file_name(format!("{id}.json"))).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if !s.windows.is_empty() { s.status = "stale".into(); } s
}
pub fn save_cache(id: &str, s: &UsageSnapshot) {
    if let Ok(text) = serde_json::to_string(s) { let _ = std::fs::write(crate::config::config_path().with_file_name(format!("{id}.json")), text); }
}
pub fn load_persisted() -> BTreeMap<String, UsageSnapshot> { IDS.into_iter().map(|id| (id.into(), load_cache(id))).collect() }
fn json_file(path: &Path) -> Option<Value> { serde_json::from_slice(&std::fs::read(path).ok()?).ok() }
fn secret(v: &Value) -> Option<String> {
    v.as_str().or_else(|| ["key","apiKey","api_key","token","accessToken","auth_token"].iter().find_map(|k| v.get(k).and_then(Value::as_str)))
        .filter(|s| !s.trim().is_empty() && !s.starts_with("enc:v1:")).map(str::to_owned)
}
fn opencode_auth(home: &Path) -> Option<Value> {
    let mut paths = Vec::new();
    if let Some(p) = std::env::var_os("XDG_DATA_HOME") { paths.push(PathBuf::from(p).join("opencode/auth.json")); }
    paths.push(home.join(".local/share/opencode/auth.json"));
    if let Some(p) = dirs::config_dir() { paths.push(p.join("opencode/auth.json")); }
    paths.into_iter().find_map(|p| json_file(&p))
}

// OpenCode's own sign-in is borrowed read-only. The credential kind decides the
// endpoint: an OAuth token goes to inference/go, a Go key to zen/go.
#[derive(Debug, Clone)]
struct OpencodeCredential {
    token: String,
    oauth: bool,
    org: Option<String>,
    expires: Option<u64>,
}

fn opencode_value(v: &Value) -> Option<OpencodeCredential> {
    if v.get("type").and_then(Value::as_str) == Some("oauth") {
        let token = secret(&v["access"])?;
        let org = v["metadata"]["orgID"].as_str().map(str::to_owned);
        // auth.json writes a number, opencode.db a numeric string.
        let expires = v["expires"].as_u64().or_else(|| v["expires"].as_str().and_then(|s| s.parse().ok()));
        return Some(OpencodeCredential { token, oauth: true, org, expires });
    }
    secret(v).map(|token| OpencodeCredential { token, oauth: false, org: None, expires: None })
}

fn opencode_dirs(home: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(x) = std::env::var_os("XDG_DATA_HOME").filter(|x| !x.is_empty()) { out.push(PathBuf::from(x).join("opencode")); }
    out.push(home.join(".local/share/opencode"));
    if let Some(p) = dirs::config_dir() { let p = p.join("opencode"); if !out.contains(&p) { out.push(p); } }
    out
}

/// mode=ro first so a token just rotated into the WAL is visible; immutable=1
/// only as a fallback. Never create or migrate OpenCode's database.
fn opencode_open_ro(path: &Path) -> Option<rusqlite::Connection> {
    use rusqlite::OpenFlags;
    if !path.is_file() { return None; }
    let works = |c: &rusqlite::Connection| c.prepare("SELECT 1 FROM credential LIMIT 1").and_then(|mut s| s.query([]).map(|_| ())).is_ok();
    if let Ok(c) = rusqlite::Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX) {
        if works(&c) { return Some(c); }
    }
    let mut uri = String::from("file:///");
    uri.push_str(&path.to_string_lossy().replace('\\', "/").trim_start_matches('/').replace('#', "%23").replace('?', "%3F"));
    uri.push_str("?immutable=1");
    rusqlite::Connection::open_with_flags(&uri, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok().filter(works)
}

/// Active OpenCode rows, newest first. Another integration's row belongs to that
/// vendor and must not be claimed as OpenCode Go usage.
fn opencode_db_rows(conn: &rusqlite::Connection) -> Option<Vec<(String, String)>> {
    conn.prepare("SELECT integration_id, value FROM credential \
         WHERE integration_id IN ('opencode-go', 'opencode') AND COALESCE(active, 1) != 0 \
         ORDER BY time_updated DESC")
        .and_then(|mut s| {
            s.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
                .map(|it| it.flatten().collect())
        }).ok()
}

fn opencode_row(rows: &[(String, String)], id: &str) -> Option<OpencodeCredential> {
    rows.iter().filter(|(name, _)| name == id).find_map(|(_, value)| {
        serde_json::from_str::<Value>(value).ok().and_then(|v| opencode_value(&v))
    })
}

fn opencode_console(rows: &[(String, String)], id: &str) -> Option<OpencodeCredential> {
    opencode_row(rows, id).filter(|c| !c.oauth && c.token.starts_with("oc_sk_"))
}

fn opencode_credential_from(dirs: &[PathBuf]) -> Option<OpencodeCredential> {
    let found: Vec<(Option<Value>, Vec<(String, String)>)> = dirs.iter().map(|d| {
        (json_file(&d.join("auth.json")),
         opencode_open_ro(&d.join("opencode.db")).and_then(|conn| opencode_db_rows(&conn)).unwrap_or_default())
    }).collect();
    // A console key wins wherever it lives: a leftover opencode-go sk- key is
    // expired and signing in again does not renew it.
    for (_, rows) in &found {
        if let Some(c) = opencode_console(rows, "opencode").or_else(|| opencode_console(rows, "opencode-go")) { return Some(c); }
    }
    for (auth, _) in &found {
        for id in ["opencode", "opencode-go"] {
            if let Some(c) = auth.as_ref().and_then(|v| v.get(id)).and_then(|v| opencode_value(v))
                .filter(|c| !c.oauth && c.token.starts_with("oc_sk_")) { return Some(c); }
        }
    }
    // Without a console key, keep the pre-1.18 order: file Go key, database,
    // then the file's OAuth entry (which OpenCode stops updating after 1.18).
    for (auth, _) in &found {
        if let Some(c) = auth.as_ref().and_then(|v| v.get("opencode-go")).and_then(|v| opencode_value(v)) { return Some(c); }
    }
    for (_, rows) in &found {
        if let Some(c) = opencode_row(rows, "opencode-go").or_else(|| opencode_row(rows, "opencode")) { return Some(c); }
    }
    for (auth, _) in &found {
        if let Some(c) = auth.as_ref().and_then(|v| v.get("opencode")).and_then(|v| opencode_value(v)).filter(|c| c.oauth) { return Some(c); }
    }
    None
}

fn opencode_credential(home: &Path) -> Option<OpencodeCredential> { opencode_credential_from(&opencode_dirs(home)) }

fn opencode_url(cred: &OpencodeCredential) -> &'static str {
    if cred.oauth { OPENCODE_OAUTH_USAGE } else { OPENCODE_KEY_USAGE }
}

/// 401 from an unexpired OAuth sign-in cannot be told from "no Go plan" without
/// another request to a vendor host, so report the subscription state the user
/// can act on instead of inventing a ring.
fn opencode_auth_failure(cred: &OpencodeCredential) -> Failure {
    if cred.oauth && cred.expires.map_or(true, |e| e > now_ms()) { Failure::NoSubscription } else { Failure::Auth }
}

fn zai_base(url: &str) -> Option<&'static str> {
    let parsed: url::Url = url.parse().ok()?;
    let host = parsed.host_str()?;
    if parsed.scheme() != "https" { return None; }
    if host == "z.ai" || host.ends_with(".z.ai") { Some("https://api.z.ai") }
    else if host == "bigmodel.cn" || host.ends_with(".bigmodel.cn") { Some("https://open.bigmodel.cn") } else { None }
}
fn glm_credential(home: &Path) -> Option<(String, String)> {
    let claude = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| home.join(".claude"));
    if let Some(v) = json_file(&claude.join("settings.json")) {
        if let Some(base) = v["env"]["ANTHROPIC_BASE_URL"].as_str().and_then(zai_base) {
            if let Some(token) = secret(&v["env"]["ANTHROPIC_AUTH_TOKEN"]).or_else(|| secret(&v["env"]["ANTHROPIC_API_KEY"])) { return Some((token,base.into())); }
        }
    }
    if let Some(v) = json_file(&home.join(".zcode/v2/config.json")) {
        if let Some(providers) = v["provider"].as_object() {
            for (id, p) in providers {
                if !id.contains("coding-plan") || p["enabled"] == false { continue; }
                if let (Some(token), Some(base)) = (secret(&p["options"]["apiKey"]), p["options"]["baseURL"].as_str().and_then(zai_base)) { return Some((token,base.into())); }
            }
        }
    }
    if let Some(v) = json_file(&home.join(".zcode/v2/credentials.json")) {
        if let Some(t) = secret(&v["oauth:zai:access_token"]) { return Some((t,"https://api.z.ai".into())); }
    }
    let v = opencode_auth(home)?;
    for id in ["zai-coding-plan","zai","z-ai","z.ai","zhipu","zhipuai"] {
        if let Some(t) = secret(&v[id]) { return Some((t, if id.starts_with("zhipu") { "https://open.bigmodel.cn" } else { "https://api.z.ai" }.into())); }
    }
    None
}
fn grok_trusted(id: &str, entry: &Value) -> bool {
    id == "https://auth.x.ai" || id.starts_with("https://auth.x.ai::") || entry["oidc_issuer"] == "https://auth.x.ai"
}
fn grok_token(v: &Value) -> Option<String> {
    let entries = v.as_object()?;
    let trusted: Vec<&Value> = entries.iter().filter(|(id, entry)| grok_trusted(id, entry)).map(|(_, entry)| entry).collect();
    // Prefer a live xAI session; fall back to the stored key after its short access-token TTL.
    trusted.iter().find(|entry| iso(&entry["expires_at"]).map(|t| t > now_ms()).unwrap_or(true))
        .or_else(|| trusted.first()).and_then(|entry| secret(&entry["key"]))
}
fn grok_plan(v: &Value) -> Option<String> { crate::account::clean(v["subscription_tier_display"].as_str()) }
fn gh_token() -> Option<String> {
    for key in ["GH_TOKEN","GITHUB_TOKEN"] { if let Ok(t) = std::env::var(key) { if !t.trim().is_empty() { return Some(t); } } }
    let mut cmd = std::process::Command::new("gh");
    cmd.args(["auth","token","--hostname","github.com"]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
    #[cfg(windows)] { use std::os::windows::process::CommandExt; cmd.creation_flags(0x0800_0000); }
    let mut child = cmd.spawn().ok()?;
    let start = std::time::Instant::now();
    loop {
        if let Ok(Some(status)) = child.try_wait() { if !status.success() { return None; } break; }
        if start.elapsed() > Duration::from_secs(10) { let _ = child.kill(); let _ = child.wait(); return None; }
        std::thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output().ok()?;
    String::from_utf8(output.stdout).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}
#[derive(Debug)] enum Failure { Auth, NoSubscription, Backoff(u64), Invalid, Network }
fn auth_headers(id: &str, token: &str) -> Vec<(&'static str, String)> {
    let authorization = if id == "glm" { token.to_string() } else { format!("Bearer {token}") };
    let mut headers = vec![("Authorization", authorization), ("Accept", "application/json".into()), ("User-Agent", format!("TokenTray/{}", env!("CARGO_PKG_VERSION")))];
    if id == "glm" { headers.push(("Content-Type", "application/json".into())); }
    if id == "grok" { headers.push(("X-XAI-Token-Auth", "xai-grok-cli".into())); }
    if id == "copilot" { headers.push(("X-GitHub-Api-Version", "2022-11-28".into())); }
    headers
}
fn fetch(id: &str, url: &str, token: &str) -> Result<Value, Failure> { fetch_org(id, url, token, None) }
fn fetch_org(id: &str, url: &str, token: &str, org: Option<&str>) -> Result<Value, Failure> {
    let agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .new_agent();
    let mut request = agent.get(url);
    for (key, value) in auth_headers(id, token) { request = request.header(key, &value); }
    if let Some(org) = org { request = request.header("x-opencode-org-id", org); }
    match request.call() {
        Ok(mut r) => {
            let code = r.status().as_u16();
            match code {
                401 | 403 => Err(Failure::Auth),
                429 => Err(Failure::Backoff(r.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|s| s.parse::<u64>().ok()).unwrap_or(60).max(60))),
                400..=599 => Err(Failure::Network),
                _ => r.body_mut().read_json::<Value>().map_err(|_| Failure::Invalid),
            }
        }
        Err(_) => Err(Failure::Network),
    }
}
fn iso(v: &Value) -> Option<u64> {
    if let Some(n) = v.as_u64() { return if n > 10_000_000_000 { Some(n) } else { n.checked_mul(1000) }; }
    let s = v.as_str()?;
    chrono::DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp_millis().max(0) as u64).or_else(|| chrono::NaiveDate::parse_from_str(s,"%Y-%m-%d").ok().and_then(|d| d.and_hms_opt(0,0,0)).map(|d| d.and_utc().timestamp_millis().max(0) as u64))
}
fn window(id: &str, label: &str, pct: &Value, reset: Option<u64>) -> Option<LimitWindow> {
    let pct = pct.as_f64().filter(|p| p.is_finite() && *p >= 0.0)?;
    Some(LimitWindow { id:id.into(), label:label.into(), used:pct/100.0, resets_at:reset, ..Default::default() })
}
pub fn parse(id: &str, v: &Value) -> Result<Vec<LimitWindow>, String> {
    let mut out = Vec::new();
    match id {
        "glm" => {
            if v["success"] == false || v["code"].as_i64().map(|c| c != 200).unwrap_or(false) { return Err("Provider rejected request".into()); }
            if let Some(limits) = v["data"]["limits"].as_array() { for (index,l) in limits.iter().enumerate() {
                let label = if l["type"] == "TIME_LIMIT" { "Monthly MCP" } else if l["unit"] == 3 && l["number"] == 5 { "5-hour limit" } else if l["unit"] == 6 && l["number"] == 1 { "Weekly limit" } else { "Usage limit" };
                if let Some(w) = window(&format!("glm-{index}"), label, &l["percentage"], l["nextResetTime"].as_u64()) { out.push(w); }
            }}
        }
        "grok" => {
            let c = &v["config"]; let reset = iso(&c["currentPeriod"]["end"]).or_else(|| iso(&c["billingPeriodEnd"]));
            if let Some(w) = window("credits", "Grok Build credits", &c["creditUsagePercent"],reset) { out.push(w); }
            else if let Some(products) = c["productUsage"].as_array() { for p in products { let name = p["product"].as_str().unwrap_or("Usage"); if let Some(w) = window(name,name,&p["usagePercent"],reset) { out.push(w); } } }
            // A weekly pool states its window in currentPeriod and omits the percent
            // until usage lands. Grok's own /usage still draws that as 0%, not unmetered.
            if out.is_empty() && c["currentPeriod"]["type"].as_str().map(|kind| kind.contains("WEEKLY")).unwrap_or(false) {
                out.push(LimitWindow { id:"credits".into(), label:"Grok Build credits".into(), used:0.0, resets_at:reset, ..Default::default() });
            }
        }
        "opencode" => { for (key,label) in [("rolling","5-hour limit"),("weekly","Weekly limit"),("monthly","Monthly limit")] {
            if let Some(w) = window(key,label,&v["usage"][key]["percent"],iso(&v["usage"][key]["resetsAt"])) { out.push(w); }
        }}
        "copilot" => { for (key,label) in [("premium_interactions","Premium requests"),("chat","Chat requests"),("completions","Completions")] {
            let q = &v["quota_snapshots"][key]; if q["unlimited"] == true { continue; }
            let total = q["entitlement"].as_f64();
            let used = q["used"].as_f64().or_else(|| Some(total? - q["remaining"].as_f64()?));
            if let (Some(total),Some(used)) = (total,used) { if total > 0.0 && used.is_finite() {
                out.push(LimitWindow { id:key.into(), label:label.into(), used:used.max(0.0)/total, resets_at: iso(&q["reset_date"]).or_else(|| iso(&q["reset_at"])).or_else(|| iso(&v["quota_reset_date"])), ..Default::default() });
            }}
        }}
        _ => {}
    }
    if out.is_empty() { Err("No metered quota reported".into()) } else { Ok(out) }
}
fn read(app: &AppHandle, id: &str) -> Result<Vec<LimitWindow>, Failure> {
    let home = dirs::home_dir().ok_or(Failure::Auth)?;
    let opencode_cred = if id == "opencode" { Some(opencode_credential(&home).ok_or(Failure::Auth)?) } else { None };
    let (url, token) = match id {
        "glm" => { let (token,base) = glm_credential(&home).ok_or(Failure::Auth)?; (format!("{base}/api/monitor/usage/quota/limit"),token) }
        "grok" => ("https://cli-chat-proxy.grok.com/v1/billing?format=credits".into(), json_file(&home.join(".grok/auth.json")).and_then(|v| grok_token(&v)).ok_or(Failure::Auth)?),
        "opencode" => { let cred = opencode_cred.as_ref().unwrap(); (opencode_url(cred).into(), cred.token.clone()) }
        "copilot" => ("https://api.github.com/copilot_internal/user".into(), gh_token().ok_or(Failure::Auth)?),
        _ => return Err(Failure::Invalid),
    };
    // A 401 from an OAuth sign-in may mean this account has no Go plan, not that
    // it needs a new sign-in. An API key has no such distinction.
    let v = match opencode_cred.as_ref() {
        Some(cred) => match fetch_org(id,&url,&token,cred.org.as_deref()) {
            Err(Failure::Auth) => return Err(opencode_auth_failure(cred)),
            other => other?,
        },
        None => fetch(id,&url,&token)?,
    };
    if id == "glm" { match v["code"].as_i64() { Some(401 | 403) => return Err(Failure::Auth), Some(429) => return Err(Failure::Backoff(60)), _ => {} } }
    let mut account=crate::account::Account::default();
    if id == "copilot" {
        account.plan=crate::account::clean(v["copilot_plan"].as_str());
        // Same credential as the quota request. No extra scopes or token refresh.
        if let Ok(profile)=fetch(id,"https://api.github.com/user",&token) {account.email=crate::account::clean(profile["email"].as_str());account.username=crate::account::clean(profile["login"].as_str());}
    }
    if id == "opencode" { account.plan=Some("Go".into()); }
    if id == "grok" {
        if let Some(auth)=json_file(&home.join(".grok/auth.json")) {if let Some(entries)=auth.as_object() {account.email=entries.values().find(|entry|secret(&entry["key"]).as_deref()==Some(token.as_str())).and_then(|entry|crate::account::clean(entry["email"].as_str()));}}
        if let Ok(settings)=fetch(id,"https://cli-chat-proxy.grok.com/v1/settings",&token) { account.plan=grok_plan(&settings); }
    }
    crate::account::publish(app,id,account);
    parse(id,&v).map_err(|_| Failure::Invalid)
}
pub fn start(app: AppHandle) {
    for id in IDS { let app = app.clone(); std::thread::spawn(move || {
        let mut generation = REFRESH.load(Ordering::Relaxed); let mut failures = 0u32;
        loop {
            if !crate::provider_enabled(&app, id) { std::thread::sleep(std::time::Duration::from_secs(1)); continue; }
            let prev = app.state::<AppState>().extras.lock().unwrap().get(id).cloned().unwrap_or_default();
            if prev.backoff_until > now_ms() { std::thread::sleep(Duration::from_secs(1)); continue; }
            let snapshot = match read(&app, id) {
                Ok(windows) => { failures = 0; UsageSnapshot { status:"ok".into(), windows, fetched_at:now_ms(), note:String::new(), backoff_until:0 } }
                Err(e) => {
                    let (status,note,deadline,clear) = match e {
                        Failure::Auth => ("needsAuth","Sign in to the provider's CLI or editor, then refresh.",0,true),
                        // No plan means there is nothing to ring, not a stale reading.
                        Failure::NoSubscription => ("unavailable","No OpenCode Go subscription on this account",0,true),
                        Failure::Invalid => ("unavailable","No metered quota reported, or the provider response has changed.",0,false),
                        Failure::Network => ("error","Provider could not be reached. Check your connection.",0,false),
                        Failure::Backoff(seconds) => { failures = failures.saturating_add(1); ("backoff","Provider requested a cooldown. Refresh will wait.", now_ms().saturating_add(seconds.max(60 * (1u64 << failures.min(4))).saturating_mul(1000)),false) }
                    };
                    if clear { crate::account::publish(&app,id,Default::default()); }
                    UsageSnapshot { status:if !clear && !prev.windows.is_empty() { "stale" } else { status }.into(), note:note.into(), backoff_until:deadline, windows:if clear { vec![] } else { prev.windows }, fetched_at:if clear { 0 } else { prev.fetched_at } }
                }
            };
            save_cache(id,&snapshot);
            app.state::<AppState>().extras.lock().unwrap().insert(id.into(),snapshot.clone());
            let _ = app.emit(id, snapshot);
            for second in 0..300 { std::thread::sleep(Duration::from_secs(1)); let latest = REFRESH.load(Ordering::Relaxed); if second >= 59 && latest != generation { generation = latest; break; } }
        }
    }); }
}

#[cfg(test)] mod tests {
    use super::*; use serde_json::json;
    #[test] fn provider_authentication_schemes_match_their_clients() {
        assert!(auth_headers("glm", "synthetic").contains(&("Authorization", "synthetic".into())));
        assert!(auth_headers("grok", "synthetic").contains(&("X-XAI-Token-Auth", "xai-grok-cli".into())));
        assert!(auth_headers("opencode", "synthetic").contains(&("Authorization", "Bearer synthetic".into())));
        assert!(!auth_headers("grok", "synthetic").iter().any(|(key,_)| *key == "X-GitHub-Api-Version"));
    }
    #[test] fn no_invented_zero() { for id in IDS { assert!(parse(id,&json!({})).is_err()); } }
    #[test] fn glm_envelope_and_millisecond_reset() {
        assert!(parse("glm",&json!({"code":401,"success":false,"data":{"limits":[{"percentage":0}]}})).is_err());
        let w = parse("glm",&json!({"code":200,"data":{"limits":[{"unit":3,"number":5,"percentage":12.5,"nextResetTime":1800000000000u64}]}})).unwrap();
        assert_eq!(w[0].used,0.125); assert_eq!(w[0].resets_at,Some(1800000000000));
    }
    #[test] fn grok_issuer_boundary() { assert!(grok_token(&json!({"https://auth.x.ai.evil::client":{"key":"synthetic"}})).is_none()); assert_eq!(grok_token(&json!({"https://auth.x.ai::client":{"key":"synthetic"}})),Some("synthetic".into())); }
    #[test] fn grok_keeps_an_expired_trusted_session() { assert_eq!(grok_token(&json!({"https://auth.x.ai::client":{"key":"synthetic","expires_at":"2000-01-01T00:00:00Z"}})),Some("synthetic".into())); }
    #[test] fn grok_plan_from_settings() { assert_eq!(grok_plan(&json!({"subscription_tier_display":"X Premium"})).as_deref(),Some("X Premium")); assert!(grok_plan(&json!({})).is_none()); }
    #[test] fn zai_host_boundary() { assert!(zai_base("https://api.z.ai.evil/anthropic").is_none()); assert_eq!(zai_base("https://api.z.ai/api/anthropic"),Some("https://api.z.ai")); }
    #[test] fn copilot_does_not_guess_usage() {
        assert!(parse("copilot",&json!({"quota_snapshots":{"chat":{"entitlement":300}}})).is_err());
        let w = parse("copilot",&json!({"quota_snapshots":{"premium_interactions":{"entitlement":300,"remaining":225},"chat":{"unlimited":true}}})).unwrap(); assert_eq!(w.len(),1); assert_eq!(w[0].used,0.25);
    }
    #[test] fn opencode_zero_is_valid_when_reported() { let w = parse("opencode",&json!({"usage":{"rolling":{"percent":0,"resetsAt":"2026-09-09T00:00:00.123Z"}}})).unwrap(); assert_eq!(w[0].used,0.0); assert!(w[0].resets_at.is_some()); }
    #[test] fn grok_product_fallback() { let w = parse("grok",&json!({"config":{"productUsage":[{"product":"GrokBuild","usagePercent":8}]}})).unwrap(); assert_eq!(w[0].used,0.08); }
    #[test] fn grok_credits_percent() {
        let w = parse("grok",&json!({"config":{"creditUsagePercent":2.0,"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY","end":"2026-09-27T13:44:13.713276+00:00"}}})).unwrap();
        assert_eq!(w[0].used,0.02); assert!(w[0].resets_at.is_some());
    }
    #[test] fn grok_weekly_period_without_percent_is_zero() {
        let w = parse("grok",&json!({"config":{"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY","end":"2026-09-27T13:44:13.713276+00:00"}}})).unwrap();
        assert_eq!(w[0].id,"credits"); assert_eq!(w[0].used,0.0); assert!(w[0].resets_at.is_some());
        assert!(parse("grok",&json!({"config":{"currentPeriod":{"type":"USAGE_PERIOD_TYPE_MONTHLY"}}})).is_err());
    }
    #[test] fn grok_timestamps_include_nanos_and_offsets() {
        assert!(iso(&json!("2026-09-20T22:08:20.466761100Z")).is_some());
        assert!(iso(&json!("2026-09-27T13:44:13.713276+00:00")).is_some());
    }
}

#[cfg(test)] mod opencode_tests {
    use super::*;
    use serde_json::json;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("tokentray-oc-{name}-{}-{}", std::process::id(), now_ms()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Tmp { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

    fn write_db(dir: &Path, rows: &[(&str, &str, Option<i64>, i64)]) {
        let conn = rusqlite::Connection::open(dir.join("opencode.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE credential (id text PRIMARY KEY, integration_id text, label text NOT NULL,
             value text NOT NULL, connector_id text, method_id text, active integer,
             time_created integer NOT NULL, time_updated integer NOT NULL)",
        ).unwrap();
        for (i, (integration, value, active, updated)) in rows.iter().enumerate() {
            conn.execute("INSERT INTO credential VALUES (?1, ?2, 'x', ?3, NULL, NULL, ?4, 0, ?5)",
                rusqlite::params![format!("cred_{i}"), integration, value, active, updated]).unwrap();
        }
    }

    #[test] fn console_key_wins_over_a_leftover_go_key() {
        let dir = Tmp::new("console");
        std::fs::write(dir.0.join("auth.json"), r#"{"opencode-go":{"type":"api","key":"sk-stale"},"opencode":{"type":"api","key":"oc_sk_console"}}"#).unwrap();
        let cred = opencode_credential_from(&[dir.0.clone()]).unwrap();
        assert_eq!(cred.token, "oc_sk_console");
        assert_eq!(opencode_url(&cred), OPENCODE_KEY_USAGE);

        let dir = Tmp::new("db-stale");
        std::fs::write(dir.0.join("auth.json"), r#"{"opencode-go":{"type":"api","key":"sk-stale"},"opencode":{"type":"api","key":"oc_sk_console"}}"#).unwrap();
        write_db(&dir.0, &[("opencode-go", r#"{"type":"api","key":"sk-stale"}"#, Some(1), 9)]);
        assert_eq!(opencode_credential_from(&[dir.0.clone()]).unwrap().token, "oc_sk_console");
    }

    #[test] fn oauth_sign_in_in_the_database_uses_the_inference_route() {
        let dir = Tmp::new("oauth-db");
        write_db(&dir.0, &[
            ("openrouter", r#"{"type":"api","key":"sk-or"}"#, Some(1), 10),
            ("opencode", r#"{"type":"oauth","access":"st_synthetic","expires":"1792877970039","metadata":{"orgID":"org_1"}}"#, Some(1), 3),
        ]);
        let cred = opencode_credential_from(&[dir.0.clone()]).unwrap();
        assert_eq!(cred.token, "st_synthetic");
        assert!(cred.oauth);
        assert_eq!(cred.org.as_deref(), Some("org_1"));
        assert_eq!(cred.expires, Some(1792877970039));
        assert_eq!(opencode_url(&cred), OPENCODE_OAUTH_USAGE);
        let conn = opencode_open_ro(&dir.0.join("opencode.db")).unwrap();
        assert!(conn.execute("DROP TABLE credential", []).is_err(), "the credential database must never be writable");
    }

    #[test] fn inactive_and_other_vendor_rows_are_not_claimed() {
        let dir = Tmp::new("rows");
        write_db(&dir.0, &[
            ("openrouter", r#"{"type":"api","key":"sk-or"}"#, Some(1), 9),
            ("opencode", r#"{"type":"oauth","access":"st_inactive"}"#, Some(0), 9),
            ("opencode", r#"{"type":"oauth","access":"st_live"}"#, Some(1), 1),
        ]);
        assert_eq!(opencode_credential_from(&[dir.0.clone()]).unwrap().token, "st_live");
        let other = Tmp::new("other");
        write_db(&other.0, &[("openrouter", r#"{"type":"api","key":"sk-or"}"#, Some(1), 9)]);
        assert!(opencode_credential_from(&[other.0.clone()]).is_none());
    }

    #[test] fn file_go_key_and_oauth_still_resolve_without_a_console_key() {
        let dir = Tmp::new("lone-go");
        std::fs::write(dir.0.join("auth.json"), r#"{"opencode-go":{"type":"api","key":"sk-go"}}"#).unwrap();
        assert_eq!(opencode_credential_from(&[dir.0.clone()]).unwrap().token, "sk-go");

        let dir = Tmp::new("lone-oauth");
        std::fs::write(dir.0.join("auth.json"), r#"{"opencode":{"type":"oauth","access":"st_abc","metadata":{"orgID":"org_1"}}}"#).unwrap();
        let cred = opencode_credential_from(&[dir.0.clone()]).unwrap();
        assert_eq!(cred.token, "st_abc");
        assert_eq!(opencode_url(&cred), OPENCODE_OAUTH_USAGE);
    }

    #[test] fn a_401_without_go_plan_is_not_a_needs_auth_ring() {
        let valid = OpencodeCredential { token: "synthetic".into(), oauth: true, org: None, expires: Some(now_ms() + 60_000) };
        let expired = OpencodeCredential { token: "synthetic".into(), oauth: true, org: None, expires: Some(1) };
        let key = OpencodeCredential { token: "synthetic".into(), oauth: false, org: None, expires: None };
        assert!(matches!(opencode_auth_failure(&valid), Failure::NoSubscription));
        assert!(matches!(opencode_auth_failure(&expired), Failure::Auth));
        assert!(matches!(opencode_auth_failure(&key), Failure::Auth));
    }

    #[test] fn monthly_window_is_reported_alongside_rolling_and_weekly() {
        let windows = parse("opencode", &json!({"usage":{
            "rolling":{"percent":12.5,"resetsAt":"2026-09-06T12:31:06.611Z"},
            "weekly":{"percent":0,"resetsAt":"2026-09-07T00:00:00Z"},
            "monthly":{"percent":40,"resetsAt":"2026-10-03T13:09:45.611Z"}
        }})).unwrap();
        assert_eq!(windows.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(), ["rolling","weekly","monthly"]);
        assert_eq!(windows[2].label, "Monthly limit");
        assert_eq!(windows[2].used, 0.40);
        assert!(windows[2].resets_at.is_some());
    }
}

