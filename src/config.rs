use std::{path::PathBuf, collections::BTreeSet};
use serde::{Deserialize, Serialize};
pub const PROVIDERS: [&str; 16] = ["codex","claude","cursor","antigravity","glm","grok","opencode","copilot","mistral","kilo","apify","commandcode","deepseek","kimi","kiro","amp"];
/// The providers that existed before new ones started off without a sign-in; an older config
/// already made its choice about these.
const ORIGINAL_PROVIDERS: [&str; 8] = ["codex","claude","cursor","antigravity","glm","grok","opencode","copilot"];
pub const RING_COLORS: [&str; 8] = ["urgency","provider","teal","blue","violet","rose","amber","green"];
pub const LAYOUTS: [&str; 2] = ["grid","stack"];
pub fn config_path() -> PathBuf { dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("TokenTray").join("config.json") }
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings { pub disabled: BTreeSet<String>, pub acrylic: bool, pub start_minimized: bool, pub ring_color: String, pub layout: String, pub onboarded: bool, pub seen: BTreeSet<String> }
impl Default for Settings { fn default() -> Self { Self { disabled: BTreeSet::new(), acrylic: true, start_minimized: true, ring_color: "urgency".into(), layout: "grid".into(), onboarded: false, seen: BTreeSet::new() } } }
impl Settings {
    /// Claude account rows are discovered at runtime, so their ids are validated by shape.
    pub fn known(id: &str) -> bool { PROVIDERS.contains(&id) || crate::claude_accounts::is_account_id(id) }
    pub fn enabled(&self, id: &str) -> bool { Self::known(id) && !self.disabled.contains(id) }
    pub fn valid(&self) -> bool { self.disabled.iter().all(|id| Self::known(id)) && self.seen.iter().all(|id| PROVIDERS.contains(&id.as_str())) && RING_COLORS.contains(&self.ring_color.as_str()) && LAYOUTS.contains(&self.layout.as_str()) }
    pub fn load() -> Self { std::fs::read(config_path()).ok().and_then(|bytes| Self::parse(&bytes)).unwrap_or_default() }
    /// `seen` lists providers whose first reading has decided their default. A config written
    /// before it existed has already decided the original providers.
    fn parse(bytes: &[u8]) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let upgraded = value.get("seen").is_none();
        let mut s: Self = serde_json::from_value(value).ok()?;
        if upgraded { s.seen = ORIGINAL_PROVIDERS.iter().map(|id| id.to_string()).collect(); }
        Some(s)
    }
    pub fn save(&self) -> Result<(), String> {
        if self.disabled.iter().any(|id| !Self::known(id)) || self.seen.iter().any(|id| !PROVIDERS.contains(&id.as_str())) { return Err("Unknown provider".into()); }
        if !RING_COLORS.contains(&self.ring_color.as_str()) { return Err("Unknown ring color".into()); }
        if !LAYOUTS.contains(&self.layout.as_str()) { return Err("Unknown layout".into()); }
        let bytes = serde_json::to_vec_pretty(self).map_err(|_| "Could not encode settings")?;
        let path = config_path(); let staged = path.with_extension("tmp");
        std::fs::write(&staged, bytes).map_err(|_| "Could not save settings")?;
        std::fs::rename(staged, path).map_err(|_| "Could not replace settings".into())
    }
}
#[cfg(test)] mod tests {
    use super::*;
    #[test] fn defaults_enable_all_providers() { let s: Settings = serde_json::from_str("{}").unwrap(); for id in PROVIDERS { assert!(s.enabled(id)); } assert!(!s.enabled("unknown")); assert!(s.start_minimized); }
    #[test] fn disabled_providers_survive_round_trip() { let mut s = Settings::default(); s.disabled.insert("codex".into()); s.acrylic = false; s.start_minimized = false; let restored: Settings = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap(); assert!(!restored.enabled("codex")); assert!(restored.enabled("claude")); assert!(!restored.acrylic); assert!(!restored.start_minimized); }
    #[test] fn claude_account_rows_are_valid_settings_ids() {
        let mut s = Settings::default(); s.disabled.insert("claude-work".into());
        assert!(s.valid()); assert!(!s.enabled("claude-work")); assert!(s.enabled("claude")); assert!(s.enabled("claude-2"));
        let restored: Settings = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert!(!restored.enabled("claude-work"));
        for bad in ["claude-../escape", "claude-", "claude-work/other"] { s.disabled.insert(bad.into()); assert!(!s.valid(), "{bad}"); assert!(!s.enabled(bad)); s.disabled.remove(bad); }
    }
    #[test] fn ring_color_defaults_to_urgency_and_survives_round_trip() { let s: Settings = serde_json::from_str("{}").unwrap(); assert_eq!(s.ring_color, "urgency"); assert!(s.valid()); let mut s = Settings::default(); s.ring_color = "amber".into(); let restored: Settings = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap(); assert_eq!(restored.ring_color, "amber"); }
    #[test] fn layout_defaults_to_grid_and_rejects_unknown_values() { let s: Settings = serde_json::from_str("{}").unwrap(); assert_eq!(s.layout, "grid"); assert!(!s.onboarded, "a fresh profile has not been through first run"); let mut s = Settings::default(); s.layout = "stack".into(); s.onboarded = true; let restored: Settings = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap(); assert_eq!(restored.layout, "stack"); assert!(restored.onboarded); let mut s = Settings::default(); s.layout = "carousel".into(); assert!(!s.valid()); assert!(s.save().is_err()); }
    #[test] fn an_older_config_has_already_decided_the_original_providers() {
        let old = Settings::parse(br#"{"disabled":["grok"],"onboarded":true}"#).unwrap();
        assert!(old.seen.contains("codex") && old.seen.contains("copilot") && !old.seen.contains("mistral"));
        let fresh = Settings::parse(b"{}").unwrap(); assert!(fresh.seen.contains("codex"), "an empty object is still an existing config");
        assert!(Settings::default().seen.is_empty());
        let current = Settings::parse(br#"{"seen":["mistral"]}"#).unwrap(); assert_eq!(current.seen.len(), 1);
        let mut s = Settings::default(); s.seen.insert("claude-work".into()); assert!(!s.valid());
    }
    #[test] fn unknown_ring_color_is_rejected() { let mut s = Settings::default(); s.ring_color = "hot-pink".into(); assert!(!s.valid()); assert!(s.save().is_err()); let mut s = Settings::default(); s.ring_color = String::new(); assert!(!s.valid()); }
}
