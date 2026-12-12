//! Claude account discovery, adapted from CodeNotch's MIT Windows port
//! (windows/codenotch/src/claude_accounts.rs). Read-only: credentials stay in the
//! official CLI's own folders. TokenTray never creates or removes a folder, never
//! starts a sign-in and never refreshes a token.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// One signed-in Claude Code account. `id` is the provider row's settings id:
/// "claude" for the default account, "claude-<slug>" for ~/.claude-<slug>.
#[derive(Clone)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub dir: PathBuf,
    /// Claude Code's own record of the sign-in, for the account's email address.
    pub profile_file: PathBuf,
}

fn valid_slug(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Settings may keep a Claude account row switched off while its folder is gone,
/// so account ids are validated by shape, not by presence on disk.
pub fn is_account_id(id: &str) -> bool {
    id.strip_prefix("claude-").is_some_and(valid_slug)
}

fn directory(home: &Path, id: &str) -> Option<PathBuf> {
    if id == "default" { Some(home.join(".claude")) }
    else if valid_slug(id) { Some(home.join(format!(".claude-{id}"))) }
    else { None }
}

/// The default account's folder: CLAUDE_CONFIG_DIR when set, else ~/.claude.
pub fn default_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).or_else(|| dirs::home_dir().map(|h| h.join(".claude")))
}

/// Claude Code's own record of the account. The default profile keeps it beside its folder, at
/// `~/.claude.json`; a `CLAUDE_CONFIG_DIR` profile and every ~/.claude-<slug> keep it inside.
fn account_file(home: &Path, id: &str, dir: &Path) -> PathBuf {
    if id == "default" && dir == home.join(".claude") { home.join(".claude.json") } else { dir.join(".claude.json") }
}

#[derive(Deserialize)]
struct AccountFile {
    #[serde(rename = "oauthAccount")]
    oauth_account: Option<OauthAccount>,
}

#[derive(Deserialize)]
struct OauthAccount {
    #[serde(rename = "emailAddress")]
    email_address: Option<String>,
}

type Stamp = (Option<SystemTime>, u64);

/// The file also holds Claude Code's project history and is rewritten often: parse it only when it changes.
static ADDRESSES: Mutex<BTreeMap<PathBuf, (Stamp, Option<String>)>> = Mutex::new(BTreeMap::new());

fn signed_in_address(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let stamp = (meta.modified().ok(), meta.len());
    let mut cache = ADDRESSES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((seen, address)) = cache.get(path) {
        if *seen == stamp { return address.clone(); }
    }
    let address = std::fs::read(path).ok()
        .and_then(|bytes| serde_json::from_slice::<AccountFile>(&bytes).ok())
        .and_then(|file| file.oauth_account?.email_address)
        .filter(|address| !address.is_empty());
    cache.insert(path.to_path_buf(), (stamp, address.clone()));
    address
}

/// `Gmail` for a gmail.com address, `Acme` for someone@acme.co.uk: the domain, because that is
/// what tells a personal login from a work one.
fn account_label(address: &str) -> Option<String> {
    let (_, domain) = address.rsplit_once('@')?;
    let first = domain.split('.').next()?;
    if !first.chars().any(char::is_alphabetic) { return None; }
    let mut chars = first.chars();
    let head = chars.next()?;
    Some(head.to_uppercase().chain(chars).collect())
}

/// The account's own name once it has signed in, the folder before that.
fn display_name(id: &str, address: Option<&str>) -> String {
    match address.and_then(account_label) {
        Some(label) => format!("Claude {label}"),
        None if id == "default" => "Claude".into(),
        None => format!("Claude ({id})"),
    }
}

/// A lone account is just Claude, and only accounts whose names would collide pay for the whole address.
fn display_names(accounts: &[(String, Option<String>)]) -> Vec<String> {
    if accounts.len() == 1 { return vec!["Claude".into()]; }
    let names: Vec<String> = accounts.iter().map(|(id, address)| display_name(id, address.as_deref())).collect();
    names.iter().zip(accounts).map(|(name, (_, address))| {
        match address {
            Some(address) if names.iter().filter(|other| *other == name).count() > 1 => format!("Claude {address}"),
            _ => name.clone(),
        }
    }).collect()
}

fn has_credential(dir: &Path) -> bool {
    [".credentials.json", "credentials.json"].iter().any(|n| dir.join(n).is_file())
}

/// `~/.claude` (or CLAUDE_CONFIG_DIR) and every `~/.claude-<slug>` Claude Code has signed in to:
/// no credential, no account, so a folder whose sign-in never finished is not one. The default
/// account stays listed without a credential so its row can ask for a sign-in, as it always has.
pub fn profiles_at(home: &Path, default: &Path) -> Vec<Profile> {
    let mut ids = vec!["default".to_string()];
    if let Ok(entries) = std::fs::read_dir(home) {
        let mut found: Vec<String> = entries.flatten().filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let id = name.strip_prefix(".claude-")?;
            if id == "default" || !valid_slug(id) || !e.path().is_dir() || !has_credential(&e.path()) { return None; }
            // CLAUDE_CONFIG_DIR may already point at one of these folders; it is the default account then, not a second one.
            if e.path() == default { return None; }
            Some(id.to_string())
        }).collect();
        found.sort();
        ids.extend(found);
    }
    let accounts: Vec<(String, PathBuf, PathBuf, Option<String>)> = ids.into_iter().filter_map(|id| {
        let dir = if id == "default" { default.to_path_buf() } else { directory(home, &id)? };
        let profile_file = account_file(home, &id, &dir);
        let address = signed_in_address(&profile_file);
        Some((id, dir, profile_file, address))
    }).collect();
    let names = display_names(&accounts.iter().map(|(id, _, _, address)| (id.clone(), address.clone())).collect::<Vec<_>>());
    accounts.into_iter().zip(names).map(|((id, dir, profile_file, _address), name)| Profile {
        id: if id == "default" { "claude".into() } else { format!("claude-{id}") },
        name, dir, profile_file,
    }).collect()
}

pub fn profiles() -> Vec<Profile> {
    let Some(home) = dirs::home_dir() else { return Vec::new() };
    let default = default_dir().unwrap_or_else(|| home.join(".claude"));
    profiles_at(&home, &default)
}

/// What the popup lists: one row per account, no local paths.
#[derive(Clone, Serialize)]
pub struct AccountView { pub id: String, pub name: String }
pub fn views(profiles: &[Profile]) -> Vec<AccountView> {
    profiles.iter().map(|p| AccountView { id: p.id.clone(), name: p.name.clone() }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn profile_paths_cannot_escape_home() {
        let home = Path::new("/fixture");
        for id in ["../secret", "/tmp/x", "work/other", "work\\other", "", "."] { assert!(directory(home, id).is_none()); }
        assert_eq!(directory(home, "work-2").unwrap(), home.join(".claude-work-2"));
    }
    #[test]
    fn account_ids_are_validated_by_shape() {
        assert!(is_account_id("claude-work"));
        assert!(is_account_id("claude-2"));
        for bad in ["claude", "claude-", "claude-../secret", "claude-work/other", "claude-work\\other", "codex", ""] {
            assert!(!is_account_id(bad), "{bad}");
        }
        assert!(!is_account_id(&format!("claude-{}", "a".repeat(65))));
    }
    #[test]
    fn only_folders_claude_code_has_signed_in_to_are_accounts() {
        let home = std::env::temp_dir().join(format!("tokentray-claude-profiles-{}", std::process::id()));
        for (folder, signed_in) in [(".claude-work", true), (".claude-2", false), (".claude-mem", false)] {
            std::fs::create_dir_all(home.join(folder)).unwrap();
            if signed_in { std::fs::write(home.join(folder).join(".credentials.json"), "{}").unwrap(); }
        }
        let items = profiles_at(&home, &home.join(".claude"));
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(items.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["claude", "claude-work"]);
        assert_eq!((items[0].name.as_str(), items[1].name.as_str()), ("Claude", "Claude (work)"));
        assert_eq!(profiles_at(Path::new("/tokentray-nonexistent-fixture"), Path::new("/tokentray-nonexistent-fixture/.claude"))[0].name, "Claude");
    }
    #[test]
    fn a_config_dir_folder_is_not_listed_twice() {
        let home = std::env::temp_dir().join(format!("tokentray-claude-configdir-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".claude-work")).unwrap();
        std::fs::write(home.join(".claude-work").join(".credentials.json"), "{}").unwrap();
        let items = profiles_at(&home, &home.join(".claude-work"));
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(items.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["claude"]);
        assert_eq!(items[0].dir, home.join(".claude-work"));
    }
    #[test]
    fn the_default_account_file_sits_beside_its_folder_and_the_others_inside() {
        let home = Path::new("/fixture");
        assert_eq!(account_file(home, "default", &home.join(".claude")), home.join(".claude.json"));
        assert_eq!(account_file(home, "default", Path::new("/elsewhere")), Path::new("/elsewhere/.claude.json"));
        assert_eq!(account_file(home, "work", &home.join(".claude-work")), home.join(".claude-work").join(".claude.json"));
    }
    #[test]
    fn names_come_from_the_signed_in_domain() {
        assert_eq!(account_label("me@gmail.com").as_deref(), Some("Gmail"));
        assert_eq!(account_label("me@acme.co.uk").as_deref(), Some("Acme"));
        for unusable in ["no-at-sign", "me@", "me@.com", "me@1.com", "me@-.com"] { assert_eq!(account_label(unusable), None, "{unusable}"); }
        let named = |accounts: &[(&str, Option<&str>)]| display_names(&accounts.iter()
            .map(|(id, address)| (id.to_string(), address.map(Into::into))).collect::<Vec<_>>());
        assert_eq!(named(&[("default", Some("me@gmail.com"))]), ["Claude"]);
        assert_eq!(named(&[("default", Some("me@gmail.com")), ("work", Some("me@acme.com"))]), ["Claude Gmail", "Claude Acme"]);
        assert_eq!(named(&[("default", None), ("2", None)]), ["Claude", "Claude (2)"]);
        assert_eq!(named(&[("default", Some("a@gmail.com")), ("2", Some("b@gmail.com")), ("3", None)]),
            ["Claude a@gmail.com", "Claude b@gmail.com", "Claude (3)"]);
    }
}
