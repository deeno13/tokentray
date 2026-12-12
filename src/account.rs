//! Allowlisted display metadata only. Kept in memory, never in quota caches.
use serde::Serialize;
use serde_json::Value;
use tauri::{AppHandle, Manager, Emitter};
#[derive(Clone, Default, Serialize)]
pub struct Account { pub email: Option<String>, pub username: Option<String>, pub plan: Option<String> }
pub fn clean(value: Option<&str>) -> Option<String> { value.map(str::trim).filter(|s| !s.is_empty() && s.len() <= 254 && !s.chars().any(char::is_control)).map(str::to_owned) }
pub fn codex(v: &Value) -> Account { Account { email:clean(v["account"]["email"].as_str()), plan:clean(v["account"]["planType"].as_str()), ..Default::default() } }
pub fn publish(app: &AppHandle, id: &str, account: Account) {
    let map = { let state=app.state::<crate::AppState>(); let mut map=state.accounts.lock().unwrap();map.insert(id.into(),account);map.clone() };
    let _=app.emit("accounts",map);
}
fn read_json(path: &std::path::Path) -> Value { std::fs::read(path).ok().and_then(|b|serde_json::from_slice(&b).ok()).unwrap_or(Value::Null) }
/// One Claude account's identity, from its own folder and sign-in record.
pub fn claude_at(dir: &std::path::Path, profile_file: &std::path::Path) -> (Account, String) {
    let profile=read_json(profile_file);
    let credentials=[".credentials.json","credentials.json"].into_iter().map(|name|read_json(&dir.join(name))).find(|v|!v.is_null()).unwrap_or(Value::Null);
    let account = project(&profile, &credentials);
    let fp = fingerprint(&account);
    (account, fp)
}
fn project(profile: &Value, credentials: &Value) -> Account {
    Account {email:clean(profile["oauthAccount"]["emailAddress"].as_str()),plan:clean(credentials["claudeAiOauth"]["subscriptionType"].as_str()),..Default::default()}
}
/// Fingerprint of what the user sees as the account. A token refresh keeps it;
/// an account switch changes it, so the caller can retire the old account's
/// reading and its 429 cooldown. Never persisted or sent to JavaScript.
/// Incomplete metadata yields no fingerprint: a file caught mid-write must not
/// look like a switch.
fn fingerprint(account: &Account) -> String {
    match (account.email.as_deref(),account.plan.as_deref()) {
        (Some(email),Some(plan)) => format!("{email}\u{1f}{plan}"),
        _ => String::new(),
    }
}
#[cfg(test)] mod tests {
    use super::*;use serde_json::json;use std::path::Path;
    #[test] fn claude_identity_reads_one_account_folder() {
        let dir = std::env::temp_dir().join(format!("tokentray-claude-identity-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".claude.json"), br#"{"oauthAccount":{"emailAddress":"work@example.com"}}"#).unwrap();
        std::fs::write(dir.join(".credentials.json"), br#"{"claudeAiOauth":{"accessToken":"NEVER-EXPORT","subscriptionType":"team"}}"#).unwrap();
        let (account, fp) = claude_at(&dir, &dir.join(".claude.json"));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(account.email.as_deref(), Some("work@example.com"));
        assert_eq!(account.plan.as_deref(), Some("team"));
        assert!(!fp.contains("NEVER-EXPORT"));
        assert!(!serde_json::to_string(&account).unwrap().contains("NEVER-EXPORT"));
        let (missing, fp) = claude_at(Path::new("/tokentray-nonexistent-fixture"), Path::new("/tokentray-nonexistent-fixture/.claude.json"));
        assert!(missing.email.is_none());
        assert!(fp.is_empty());
    }
    #[test] fn account_projection_excludes_secrets() {let a=codex(&json!({"account":{"email":"sample@example.com","planType":"plus","accessToken":"NEVER-EXPORT"},"token":"NEVER-EXPORT"}));let output=serde_json::to_string(&a).unwrap();assert!(!output.contains("NEVER-EXPORT"));assert_eq!(a.email.as_deref(),Some("sample@example.com"));assert_eq!(a.plan.as_deref(),Some("plus"));}
    #[test] fn missing_and_invalid_metadata_remain_unknown() {assert!(codex(&json!({"account":null})).email.is_none());assert!(clean(Some("bad\nvalue")).is_none());assert!(clean(Some(&"a".repeat(255))).is_none());}
    #[test] fn fingerprint_ignores_a_refreshed_token_but_not_a_switched_account() {
        let profile=json!({"oauthAccount":{"emailAddress":"old@example.com"}});
        let before=project(&profile,&json!({"claudeAiOauth":{"subscriptionType":"pro","accessToken":"NEVER-EXPORT","refreshToken":"NEVER-EXPORT"}}));
        let refreshed=project(&profile,&json!({"claudeAiOauth":{"subscriptionType":"pro","accessToken":"ROTATED","refreshToken":"ROTATED"}}));
        let switched=project(&json!({"oauthAccount":{"emailAddress":"new@example.com"}}),&json!({"claudeAiOauth":{"subscriptionType":"team","accessToken":"ROTATED"}}));
        assert_eq!(fingerprint(&before),fingerprint(&refreshed));
        assert_ne!(fingerprint(&before),fingerprint(&switched));
        assert!(!fingerprint(&before).contains("NEVER-EXPORT"));
        assert!(fingerprint(&project(&profile,&json!({}))).is_empty());
    }
}
