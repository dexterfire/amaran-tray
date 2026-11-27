use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct HotkeyConfig {
    pub increase: String,
    pub decrease: String,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            increase: "Ctrl+Alt+Up".to_string(),
            decrease: "Ctrl+Alt+Down".to_string(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Config {
    #[serde(default = "default_ws_url")]
    pub ws_url: String,
    #[serde(default)]
    pub node_id: Option<String>,
    #[serde(default)]
    pub device_name: Option<String>,
    #[serde(default = "default_step")]
    pub step: u16,
    #[serde(default)]
    pub hotkeys: HotkeyConfig,
    #[serde(default)]
    pub autostart: bool,
    #[serde(default)]
    pub asked_autostart: bool,
}

fn default_ws_url() -> String {
    "ws://127.0.0.1:12345".to_string()
}

fn default_step() -> u16 {
    10
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ws_url: default_ws_url(),
            node_id: None,
            device_name: None,
            step: default_step(),
            hotkeys: HotkeyConfig::default(),
            autostart: false,
            asked_autostart: false,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("json.tmp");
        {
            let mut file = fs::File::create(&tmp).map_err(|e| e.to_string())?;
            file.write_all(&bytes).map_err(|e| e.to_string())?;
            file.sync_all().map_err(|e| e.to_string())?;
        }
        fs::rename(&tmp, path).map_err(|e| e.to_string())
    }
}

pub fn config_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("config.json")))
        .unwrap_or_else(|| PathBuf::from("config.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_fill_missing_fields() {
        let config: Config = serde_json::from_str("{}").expect("defaults");
        assert_eq!(config.ws_url, "ws://127.0.0.1:12345");
        assert_eq!(config.step, 10);
        assert_eq!(config.hotkeys.increase, "Ctrl+Alt+Up");
        assert_eq!(config.hotkeys.decrease, "Ctrl+Alt+Down");
        assert_eq!(config.node_id, None);
    }

    #[test]
    fn config_round_trips() {
        let mut config = Config::default();
        config.node_id = Some("400Y5-5277C1".to_string());
        config.device_name = Some("amaran Verge #1".to_string());
        config.autostart = true;

        let text = serde_json::to_string(&config).expect("serialize");
        let restored: Config = serde_json::from_str(&text).expect("deserialize");

        assert_eq!(restored.node_id.as_deref(), Some("400Y5-5277C1"));
        assert_eq!(restored.device_name.as_deref(), Some("amaran Verge #1"));
        assert!(restored.autostart);
    }
}
