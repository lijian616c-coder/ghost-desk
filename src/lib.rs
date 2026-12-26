pub mod config;
pub mod dedup;
pub mod desktop;
pub mod layout;
pub mod monitor;
pub mod panel_ui;
pub mod pinned;
pub mod portal_ui;
pub mod snapshot;
pub mod ui_state;
pub mod watcher;

use std::path::Path;

use anyhow::Result;

use crate::config::Config;
use crate::desktop::DesktopSession;
use crate::layout::{LayoutPlan, compute_full_layout};
use crate::pinned::PinnedLayout;
use crate::snapshot::{LayoutSnapshot, load_snapshot_file, save_snapshot_file};

pub struct ArrangeResult {
    pub plan: LayoutPlan,
    pub moved_count: usize,
    pub backup_path: Option<std::path::PathBuf>,
}

/// Arrange desktop icons according to invisible-zone rules and persist as the locked baseline.
///
/// When `dry_run` is true, no desktop state or snapshot files are modified.
pub fn arrange_once(
    config_path: &Path,
    dry_run: bool,
    force_disable_auto_arrange: bool,
) -> Result<ArrangeResult> {
    let config = Config::load_or_default(config_path)?;
    let session = DesktopSession::open()?;
    let mut metrics = session.metrics()?;
    let mut icons = session.list_icons()?;

    if dry_run {
        let plan = compute_full_layout(&config, &metrics, &icons);
        return Ok(ArrangeResult {
            plan,
            moved_count: 0,
            backup_path: None,
        });
    }

    let backup_path = if config.general.auto_backup {
        let backup = LayoutSnapshot::capture("last_backup", &metrics, &icons);
        Some(save_snapshot_file(config_path, &backup)?)
    } else {
        None
    };

    if (force_disable_auto_arrange || config.general.disable_auto_arrange) && metrics.auto_arrange {
        session.set_auto_arrange(false)?;
        std::thread::sleep(std::time::Duration::from_millis(180));
        metrics = session.metrics()?;
        icons = session.list_icons()?;
    }

    let plan = compute_full_layout(&config, &metrics, &icons);
    let targets: Vec<(String, _)> = plan
        .changed_moves()
        .into_iter()
        .map(|m| (m.id.clone(), m.to))
        .collect();
    let moved_count = session.set_positions(&targets)?;

    // Save the post-arrange coordinates as the authoritative locked layout for the guard.
    let updated_icons = session.list_icons().unwrap_or(icons);
    let pinned = PinnedLayout::from_icons(&metrics, &updated_icons);
    let _ = pinned.save(config_path);

    Ok(ArrangeResult {
        plan,
        moved_count,
        backup_path,
    })
}

pub fn save_current_snapshot(
    config_path: &Path,
    name: Option<String>,
) -> Result<(LayoutSnapshot, std::path::PathBuf)> {
    let session = DesktopSession::open()?;
    let metrics = session.metrics()?;
    let icons = session.list_icons()?;
    let snap_name = name.unwrap_or_else(|| metrics.display_key.clone());
    let snap = LayoutSnapshot::capture(snap_name, &metrics, &icons);
    let path = save_snapshot_file(config_path, &snap)?;
    let pinned = PinnedLayout::from_icons(&metrics, &icons);
    let _ = pinned.save(config_path);
    Ok((snap, path))
}

pub fn restore_named_snapshot(config_path: &Path, name: Option<String>) -> Result<(String, usize)> {
    let session = DesktopSession::open()?;
    let metrics = session.metrics()?;
    let snap_name = name.unwrap_or_else(|| "last_backup".to_string());
    let snap = load_snapshot_file(config_path, &snap_name)?;
    if metrics.auto_arrange {
        session.set_auto_arrange(false)?;
        std::thread::sleep(std::time::Duration::from_millis(160));
    }
    let moved = session.set_positions(&snap.to_targets())?;
    if let (Ok(m), Ok(icons)) = (session.metrics(), session.list_icons()) {
        let pinned = PinnedLayout::from_icons(&m, &icons);
        let _ = pinned.save(config_path);
    }
    Ok((snap.name, moved))
}
