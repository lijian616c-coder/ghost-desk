use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::desktop::{DesktopIcon, DesktopMetrics, Point};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotEntry {
    pub id: String,
    pub display_name: String,
    pub pos: Point,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayoutSnapshot {
    pub name: String,
    pub created_unix: u64,
    pub display_key: String,
    pub entries: Vec<SnapshotEntry>,
}

impl LayoutSnapshot {
    pub fn capture(name: impl Into<String>, metrics: &DesktopMetrics, icons: &[DesktopIcon]) -> Self {
        let created_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let entries = icons
            .iter()
            .map(|i| SnapshotEntry {
                id: i.id.clone(),
                display_name: i.display_name.clone(),
                pos: i.pos,
            })
            .collect();

        Self {
            name: name.into(),
            created_unix,
            display_key: metrics.display_key.clone(),
            entries,
        }
    }

    pub fn to_targets(&self) -> Vec<(String, Point)> {
        self.entries
            .iter()
            .map(|e| (e.id.clone(), e.pos))
            .collect()
    }
}

pub fn snapshots_dir(config_path: &Path) -> PathBuf {
    let base = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    base.join(".ghost-desk-snapshots")
}

pub fn snapshot_file(config_path: &Path, name: &str) -> PathBuf {
    let sanitized: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    snapshots_dir(config_path).join(format!("{sanitized}.json"))
}

pub fn save_snapshot_file(config_path: &Path, snapshot: &LayoutSnapshot) -> Result<PathBuf> {
    let dir = snapshots_dir(config_path);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("Failed to create snapshot directory {}", dir.display()))?;
    let path = snapshot_file(config_path, &snapshot.name);
    let json = serde_json::to_string_pretty(snapshot)?;
    std::fs::write(&path, json)
        .with_context(|| format!("Failed to write snapshot {}", path.display()))?;
    Ok(path)
}

pub fn load_snapshot_file(config_path: &Path, name: &str) -> Result<LayoutSnapshot> {
    let path = snapshot_file(config_path, name);
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("Snapshot '{}' not found at {}", name, path.display()))?;
    let snap: LayoutSnapshot = serde_json::from_str(&raw)
        .with_context(|| format!("Failed to parse snapshot {}", path.display()))?;
    Ok(snap)
}
