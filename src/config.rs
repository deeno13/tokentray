use std::{path::PathBuf, collections::BTreeSet};
use serde::{Deserialize, Serialize};
pub const PROVIDERS: [&str; 16] = ["codex","claude","cursor","antigravity","glm","grok","opencode","copilot","mistral","kilo","apify","commandcode","deepseek","kimi","kiro","amp"];
pub const RING_COLORS: [&str; 8] = ["urgency","provider","teal","blue","violet","rose","amber","green"];
pub const LAYOUTS: [&str; 2] = ["grid","stack"];
pub fn config_path() -> PathBuf { dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("TokenTray").join("config.json") }
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings { pub disabled: BTreeSet<String>, pub acrylic: bool, pub start_minimized: bool, pub ring_color: String, pub layout: String, pub onboarded: bool }
impl Default for Settings { fn default() -> Self { Self { disabled: BTreeSet::new(), acrylic: true, start_minimized: true, ring_color: "urgency".into(), layout: "grid".into(), onboarded: false } } }
impl Settings {
    /// Claude account rows are discovered at runtime, so their ids are validated by shape.
    pub fn known(id: &str) -> bool { PROVIDERS.contains(&id) || crate::claude_accounts::is_account_id(id) }
    pub fn enabled(&self, id: &str) -> bool { Self::known(id) && !self.disabled.contains(id) }
    pub fn valid(&self) -> bool { self.disabled.iter().all(|id| Self::known(id)) && RING_COLORS.contains(&self.ring_color.as_str()) && LAYOUTS.contains(&self.layout.as_str()) }
    pub fn load() -> Self { std::fs::read(config_path()).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default() }
    pub fn save(&self) -> Result<(), String> {
        if self.disabled.iter().any(|id| !Self::known(id)) { return Err("Unknown provider".into()); }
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
    #[test] fn unknown_ring_color_is_rejected() { let mut s = Settings::default(); s.ring_color = "hot-pink".into(); assert!(!s.valid()); assert!(s.save().is_err()); let mut s = Settings::default(); s.ring_color = String::new(); assert!(!s.valid()); }
}
