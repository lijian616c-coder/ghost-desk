use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::desktop::{DesktopIcon, DesktopMetrics, Point, normalize_id};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinnedEntry {
    pub id: String,
    pub display_name: String,
    pub pos: Point,
    #[serde(default)]
    pub is_new_arrival: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinnedLayout {
    pub display_key: String,
    pub entries: HashMap<String, PinnedEntry>,
}

impl PinnedLayout {
    pub fn file_path(config_path: &Path) -> PathBuf {
        Config::base_dir(config_path)
            .join(".ghost-desk-snapshots")
            .join("pinned_layout.json")
    }

    pub fn from_icons(metrics: &DesktopMetrics, icons: &[DesktopIcon]) -> Self {
        let mut entries = HashMap::with_capacity(icons.len());
        for icon in icons {
            entries.insert(
                normalize_id(&icon.id),
                PinnedEntry {
                    id: icon.id.clone(),
                    display_name: icon.display_name.clone(),
                    pos: icon.pos,
                    is_new_arrival: false,
                },
            );
        }
        Self {
            display_key: metrics.display_key.clone(),
            entries,
        }
    }

    pub fn load(config_path: &Path) -> Result<Option<Self>> {
        let path = Self::file_path(config_path);
        if !path.exists() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        let layout: Self = serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse {}", path.display()))?;
        Ok(Some(layout))
    }

    pub fn save(&self, config_path: &Path) -> Result<PathBuf> {
        let path = Self::file_path(config_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(&path, json)
            .with_context(|| format!("Failed to save {}", path.display()))?;
        Ok(path)
    }

    /// Return all icons whose current desktop coordinates differ from their pinned coordinates.
    pub fn drifted_icons(&self, icons: &[DesktopIcon]) -> Vec<(String, Point, Point)> {
        let mut drifted = Vec::new();
        for icon in icons {
            let key = normalize_id(&icon.id);
            if let Some(pinned) = self.entries.get(&key) {
                if (icon.pos.x - pinned.pos.x).abs() > 8 || (icon.pos.y - pinned.pos.y).abs() > 8 {
                    drifted.push((icon.id.clone(), icon.pos, pinned.pos));
                }
            }
        }
        drifted
    }

    /// Build target list to restore every pinned icon currently present on the desktop.
    pub fn restore_targets_for(&self, icons: &[DesktopIcon]) -> Vec<(String, Point)> {
        let mut targets = Vec::new();
        for icon in icons {
            let key = normalize_id(&icon.id);
            if let Some(pinned) = self.entries.get(&key) {
                if (icon.pos.x - pinned.pos.x).abs() > 4 || (icon.pos.y - pinned.pos.y).abs() > 4 {
                    targets.push((icon.id.clone(), pinned.pos));
                }
            }
        }
        targets
    }

    /// Remove entries for icons that no longer exist on the desktop.
    pub fn prune_missing(&mut self, icons: &[DesktopIcon]) -> bool {
        let live: std::collections::HashSet<String> =
            icons.iter().map(|i| normalize_id(&i.id)).collect();
        let before = self.entries.len();
        self.entries.retain(|k, _| live.contains(k));
        self.entries.len() != before
    }
}
