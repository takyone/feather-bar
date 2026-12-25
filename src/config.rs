use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BarConfig {
    #[serde(default = "default_auto_collapse")]
    pub auto_collapse_secs: Option<u64>,
    /// Journal of bundle IDs hidden by FeatherBar (for display in the floating bar & clean restore).
    #[serde(default)]
    pub hidden_bundles: HashSet<String>,
}

fn default_auto_collapse() -> Option<u64> {
    Some(10)
}

impl Default for BarConfig {
    fn default() -> Self {
        Self {
            auto_collapse_secs: Some(10),
            hidden_bundles: HashSet::new(),
        }
    }
}

impl BarConfig {
    pub fn app_support_dir() -> Option<PathBuf> {
        let home = std::env::var_os("HOME")?;
        Some(
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("FeatherBar"),
        )
    }

    pub fn config_path() -> Option<PathBuf> {
        Some(Self::app_support_dir()?.join("config.json"))
    }

    pub fn bookmark_path() -> Option<PathBuf> {
        Some(Self::app_support_dir()?.join("controlcenter.bookmark"))
    }

    pub fn backup_plist_path() -> Option<PathBuf> {
        Some(Self::app_support_dir()?.join("group.com.apple.controlcenter.backup.plist"))
    }

    pub fn load() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(path) = Self::config_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = fs::write(path, json);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_and_roundtrip() {
        let mut cfg = BarConfig::default();
        assert_eq!(cfg.auto_collapse_secs, Some(10));
        cfg.hidden_bundles.insert("com.example.demo".to_string());
        let json = serde_json::to_string(&cfg).unwrap();
        let parsed: BarConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, parsed);
    }
}
