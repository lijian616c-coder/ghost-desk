use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::Config;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct SavedRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WidgetsState {
    /// Unified Monitor + Sticky Note desktop card bounds (expanded desktop height).
    pub panel_rect: Option<SavedRect>,
    /// Whether the panel is currently in compact topmost click-through Game HUD mode.
    pub panel_topmost: Option<bool>,
    /// Saved bounds of each desktop folder portal, keyed by portal name.
    #[serde(default)]
    pub portal_rects: HashMap<String, SavedRect>,
}

impl WidgetsState {
    pub fn file_path(config_path: &Path) -> PathBuf {
        Config::base_dir(config_path)
            .join(".ghost-desk-snapshots")
            .join("widgets_state.json")
    }

    pub fn load(config_path: &Path) -> Self {
        let path = Self::file_path(config_path);
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, config_path: &Path) {
        let path = Self::file_path(config_path);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }
}
