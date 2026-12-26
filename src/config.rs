use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::desktop::IconKind;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub general: GeneralConfig,
    #[serde(default)]
    pub watch: WatchConfig,
    #[serde(default)]
    pub guard: GuardConfig,
    #[serde(default)]
    pub new_files: NewFilesConfig,
    #[serde(default)]
    pub folder_dedup: FolderDedupConfig,
    #[serde(default)]
    pub note: NoteConfig,
    #[serde(default)]
    pub monitor: MonitorConfig,
    /// Desktop folder portals: embedded sidebar-free Explorer views pinned to the desktop.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub portals: Vec<PortalConfig>,
    #[serde(default = "default_zones")]
    pub zones: Vec<ZoneConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PortalView {
    #[default]
    Details,
    Icons,
    List,
    Tiles,
    Thumbnails,
}

impl std::str::FromStr for PortalView {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "details" | "detail" => Ok(Self::Details),
            "icons" | "icon" => Ok(Self::Icons),
            "list" => Ok(Self::List),
            "tiles" | "tile" => Ok(Self::Tiles),
            "thumbnails" | "thumbnail" => Ok(Self::Thumbnails),
            other => Err(format!("unknown view '{other}' (details/icons/list/tiles/thumbnails)")),
        }
    }
}

/// A desktop folder portal permanently pointing at `path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortalConfig {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub view: PortalView,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneralConfig {
    /// Automatically turn off Windows "Auto Arrange Icons" before positioning.
    #[serde(default = "default_true")]
    pub disable_auto_arrange: bool,
    /// Automatically save a backup snapshot before every real arrange/reset operation.
    #[serde(default = "default_true")]
    pub auto_backup: bool,
    /// Padding from the work area edges in grid cells (0 = start directly at the native edge).
    #[serde(default)]
    pub edge_padding_cols: i32,
    #[serde(default)]
    pub edge_padding_rows: i32,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            disable_auto_arrange: true,
            auto_backup: true,
            edge_padding_cols: 0,
            edge_padding_rows: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WatchArrangeMode {
    /// Place newly created desktop icons into the dedicated new-files zone; leave locked icons alone.
    NewOnly,
    /// Re-run full layout whenever desktop files change.
    Full,
}

impl Default for WatchArrangeMode {
    fn default() -> Self {
        Self::NewOnly
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchConfig {
    /// Debounce delay in milliseconds after a file event before checking Explorer.
    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: u64,
    /// Whether watcher places newly added icons into the new-files zone or re-sorts everything.
    #[serde(default)]
    pub mode: WatchArrangeMode,
    /// Automatically restore locked layout / matching resolution snapshot on display change.
    #[serde(default = "default_true")]
    pub restore_on_display_change: bool,
    /// Global hotkey to reset & re-arrange all icons by zone rules (and re-lock).
    #[serde(default = "default_hotkey_arrange")]
    pub hotkey_arrange: String,
    /// Global hotkey to restore the latest backup snapshot.
    #[serde(default = "default_hotkey_restore")]
    pub hotkey_restore: String,
    /// Global hotkey to save a snapshot for the current resolution (and lock current positions).
    #[serde(default = "default_hotkey_snapshot")]
    pub hotkey_snapshot: String,
    /// Global hotkey to exit the silent daemon cleanly (unlocks desktop icons).
    #[serde(default = "default_hotkey_quit")]
    pub hotkey_quit: String,
    /// Global hotkey to show / hide all desktop folder portals.
    #[serde(default = "default_hotkey_portals")]
    pub hotkey_portals: String,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            debounce_ms: default_debounce_ms(),
            mode: WatchArrangeMode::NewOnly,
            restore_on_display_change: true,
            hotkey_arrange: default_hotkey_arrange(),
            hotkey_restore: default_hotkey_restore(),
            hotkey_snapshot: default_hotkey_snapshot(),
            hotkey_quit: default_hotkey_quit(),
            hotkey_portals: default_hotkey_portals(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ManualDragPolicy {
    /// Allow dragging a single icon by hand (updates its locked coordinate); block batch sort/refresh.
    All,
    /// Only allow manually dragging items out of the New-Files Zone; lock all other icons strictly.
    NewFilesOnly,
    /// Strictly lock every icon against any movement until daemon exits or reset hotkey is pressed.
    None,
}

impl Default for ManualDragPolicy {
    fn default() -> Self {
        Self::All
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuardConfig {
    /// Actively guard pinned icon coordinates against right-click Sort, Refresh, Auto-Arrange, etc.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Check interval in milliseconds (default 600ms, <0.1% CPU).
    #[serde(default = "default_guard_poll_ms")]
    pub poll_interval_ms: u64,
    /// If at least this many icons move at once, treat as accidental Sort/Refresh and snap all back.
    #[serde(default = "default_mass_drift_threshold")]
    pub mass_drift_threshold: usize,
    /// Policy for intentional single-icon manual drags by the user.
    #[serde(default)]
    pub manual_drag: ManualDragPolicy,
}

impl Default for GuardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            poll_interval_ms: default_guard_poll_ms(),
            mass_drift_threshold: default_mass_drift_threshold(),
            manual_drag: ManualDragPolicy::All,
        }
    }
}

/// Dedicated landing zone for newly appearing desktop files.
/// New files stay pinned here across Sort/Refresh until the user moves them away or resets layout.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewFilesConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_new_files_anchor")]
    pub anchor: Anchor,
    #[serde(default = "default_row_first")]
    pub flow: Flow,
    #[serde(default)]
    pub offset_cols: i32,
    #[serde(default)]
    pub offset_rows: i32,
    #[serde(default = "default_new_files_cols")]
    pub max_cols: i32,
    #[serde(default = "default_new_files_rows")]
    pub max_rows: i32,
}

impl Default for NewFilesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            anchor: default_new_files_anchor(),
            flow: default_row_first(),
            offset_cols: 0,
            offset_rows: 0,
            max_cols: default_new_files_cols(),
            max_rows: default_new_files_rows(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FolderDedupMode {
    /// Keep only one taskbar Explorer window per folder display name (e.g. "Projects").
    SameName,
    /// Keep only one taskbar Explorer window per identical full folder path.
    SamePath,
}

impl Default for FolderDedupMode {
    fn default() -> Self {
        Self::SameName
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderDedupConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub mode: FolderDedupMode,
    #[serde(default = "default_dedup_poll_ms")]
    pub poll_interval_ms: u64,
}

impl Default for FolderDedupConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: FolderDedupMode::SameName,
            poll_interval_ms: default_dedup_poll_ms(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_hotkey_note")]
    pub hotkey_toggle: String,
    #[serde(default = "default_note_opacity")]
    pub opacity: u8,
    #[serde(default = "default_note_file")]
    pub file_name: String,
}

impl Default for NoteConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            hotkey_toggle: default_hotkey_note(),
            opacity: default_note_opacity(),
            file_name: default_note_file(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// When true, floats topmost with mouse click-through (ideal for borderless gaming HUD).
    /// When false, stays calmly pinned on the desktop layer. Toggle anytime with hotkey_hud_mode.
    #[serde(default)]
    pub topmost_hud: bool,
    #[serde(default = "default_hotkey_monitor")]
    pub hotkey_toggle: String,
    #[serde(default = "default_hotkey_hud_mode")]
    pub hotkey_hud_mode: String,
    #[serde(default = "default_monitor_opacity")]
    pub opacity: u8,
    #[serde(default = "default_monitor_refresh_ms")]
    pub refresh_ms: u64,
    /// Enable zero-injection Windows ETW DXGI FPS tracking (requires Admin or Performance Log Users).
    #[serde(default = "default_true")]
    pub enable_etw_fps: bool,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            topmost_hud: false,
            hotkey_toggle: default_hotkey_monitor(),
            hotkey_hud_mode: default_hotkey_hud_mode(),
            opacity: default_monitor_opacity(),
            refresh_ms: default_monitor_refresh_ms(),
            enable_etw_fps: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Anchor {
    TopLeft,
    BottomLeft,
    TopRight,
    BottomRight,
    TopCenter,
    BottomCenter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Flow {
    /// Fill vertically first (classic Windows desktop column rhythm).
    ColumnFirst,
    /// Fill horizontally first.
    RowFirst,
}

impl Default for Flow {
    fn default() -> Self {
        Self::ColumnFirst
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SortBy {
    Name,
    Extension,
    ModifiedDesc,
    Kind,
    KeepOrder,
}

impl Default for SortBy {
    fn default() -> Self {
        Self::Name
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZoneConfig {
    pub name: String,
    pub anchor: Anchor,
    #[serde(default)]
    pub flow: Flow,
    #[serde(default)]
    pub sort_by: SortBy,
    /// Optional column offset inward from the chosen anchor (in grid cells).
    #[serde(default)]
    pub offset_cols: i32,
    /// Optional row offset inward from the chosen anchor (in grid cells).
    #[serde(default)]
    pub offset_rows: i32,
    /// Soft limit on columns used by this zone before spilling over.
    #[serde(default)]
    pub max_cols: Option<i32>,
    /// Soft limit on rows used by this zone before spilling over.
    #[serde(default)]
    pub max_rows: Option<i32>,
    #[serde(default)]
    pub rules: MatchRule,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MatchRule {
    /// Match item kinds: virtual, shortcut, folder, file.
    #[serde(default)]
    pub kinds: Vec<IconKind>,
    /// Match lowercase file extensions without leading dot (e.g. ["pdf", "docx"]).
    #[serde(default)]
    pub extensions: Vec<String>,
    /// Match if display name contains any of these case-insensitive substrings.
    #[serde(default)]
    pub name_contains: Vec<String>,
    /// If true, acts as a catch-all zone for unmatched icons.
    #[serde(default)]
    pub fallback: bool,
}

fn default_true() -> bool {
    true
}

fn default_debounce_ms() -> u64 {
    450
}

fn default_guard_poll_ms() -> u64 {
    600
}

fn default_mass_drift_threshold() -> usize {
    2
}

fn default_new_files_anchor() -> Anchor {
    Anchor::BottomCenter
}

fn default_row_first() -> Flow {
    Flow::RowFirst
}

fn default_new_files_cols() -> i32 {
    8
}

fn default_new_files_rows() -> i32 {
    3
}

fn default_dedup_poll_ms() -> u64 {
    350
}

fn default_note_opacity() -> u8 {
    228
}

fn default_note_file() -> String {
    "ghost-desk-note.txt".to_string()
}

fn default_monitor_opacity() -> u8 {
    225
}

fn default_monitor_refresh_ms() -> u64 {
    1000
}

fn default_hotkey_arrange() -> String {
    "Ctrl+Alt+G".to_string()
}

fn default_hotkey_restore() -> String {
    "Ctrl+Alt+Z".to_string()
}

fn default_hotkey_snapshot() -> String {
    "Ctrl+Alt+S".to_string()
}

fn default_hotkey_quit() -> String {
    "Ctrl+Alt+Shift+Q".to_string()
}

fn default_hotkey_portals() -> String {
    "Ctrl+Alt+F".to_string()
}

fn default_hotkey_note() -> String {
    "Ctrl+Alt+N".to_string()
}

fn default_hotkey_monitor() -> String {
    "Ctrl+Alt+M".to_string()
}

fn default_hotkey_hud_mode() -> String {
    "Ctrl+Alt+T".to_string()
}

fn default_zones() -> Vec<ZoneConfig> {
    vec![
        ZoneConfig {
            name: "system".into(),
            anchor: Anchor::TopLeft,
            flow: Flow::ColumnFirst,
            sort_by: SortBy::Name,
            offset_cols: 0,
            offset_rows: 0,
            max_cols: Some(1),
            max_rows: Some(4),
            rules: MatchRule {
                kinds: vec![IconKind::Virtual],
                ..Default::default()
            },
        },
        ZoneConfig {
            name: "apps".into(),
            anchor: Anchor::TopLeft,
            flow: Flow::ColumnFirst,
            sort_by: SortBy::Name,
            offset_cols: 1,
            offset_rows: 0,
            max_cols: Some(5),
            max_rows: Some(10),
            rules: MatchRule {
                kinds: vec![IconKind::Shortcut],
                extensions: vec!["lnk".into()],
                ..Default::default()
            },
        },
        ZoneConfig {
            name: "folders".into(),
            anchor: Anchor::BottomLeft,
            flow: Flow::RowFirst,
            sort_by: SortBy::Name,
            offset_cols: 0,
            offset_rows: 0,
            max_cols: Some(6),
            max_rows: Some(3),
            rules: MatchRule {
                kinds: vec![IconKind::Folder],
                ..Default::default()
            },
        },
        ZoneConfig {
            name: "docs-media".into(),
            anchor: Anchor::TopRight,
            flow: Flow::ColumnFirst,
            sort_by: SortBy::Extension,
            offset_cols: 0,
            offset_rows: 0,
            max_cols: Some(4),
            max_rows: Some(8),
            rules: MatchRule {
                kinds: vec![IconKind::File],
                extensions: vec![
                    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "png", "jpg",
                    "jpeg", "webp", "svg", "gif", "mp4", "mkv", "mp3",
                ]
                .into_iter()
                .map(String::from)
                .collect(),
                ..Default::default()
            },
        },
        ZoneConfig {
            name: "links-games".into(),
            anchor: Anchor::BottomRight,
            flow: Flow::ColumnFirst,
            sort_by: SortBy::Name,
            offset_cols: 0,
            offset_rows: 0,
            max_cols: Some(5),
            max_rows: Some(5),
            rules: MatchRule {
                kinds: vec![IconKind::Shortcut],
                extensions: vec!["url".into()],
                ..Default::default()
            },
        },
        ZoneConfig {
            name: "inbox".into(),
            anchor: Anchor::BottomRight,
            flow: Flow::ColumnFirst,
            sort_by: SortBy::ModifiedDesc,
            offset_cols: 0,
            offset_rows: 0,
            max_cols: Some(4),
            max_rows: Some(5),
            rules: MatchRule {
                fallback: true,
                ..Default::default()
            },
        },
    ]
}

impl Default for Config {
    fn default() -> Self {
        Self {
            general: GeneralConfig::default(),
            watch: WatchConfig::default(),
            guard: GuardConfig::default(),
            new_files: NewFilesConfig::default(),
            folder_dedup: FolderDedupConfig::default(),
            note: NoteConfig::default(),
            monitor: MonitorConfig::default(),
            portals: Vec::new(),
            zones: default_zones(),
        }
    }
}

impl Config {
    pub fn default_path() -> PathBuf {
        // Keep everything portable right next to the executable when possible, or current dir.
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let beside_exe = dir.join("ghost-desk.toml");
                if beside_exe.exists() {
                    return beside_exe;
                }
            }
        }
        PathBuf::from("ghost-desk.toml")
    }

    pub fn base_dir(config_path: &Path) -> PathBuf {
        config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn load_or_default(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file {}", path.display()))?;
        let cfg: Config = toml::from_str(&raw)
            .with_context(|| format!("Failed to parse TOML config {}", path.display()))?;
        Ok(cfg)
    }

    pub fn write_default(path: &Path, overwrite: bool) -> Result<()> {
        if path.exists() && !overwrite {
            anyhow::bail!(
                "Config file {} already exists (use --force to overwrite)",
                path.display()
            );
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        Self::default().save(path)
    }

    /// Serialize this configuration to disk (the running daemon hot-reloads portal changes).
    pub fn save(&self, path: &Path) -> Result<()> {
        let mut content = format!(
            "# ghost-desk configuration\n\
             # Features: invisible zoning, anti-sort layout guard, dedicated new-files zone,\n\
             # unique taskbar folder windows, desktop folder portals, and a compact\n\
             # zero-injection FPS/GPU/CPU monitor + sticky note panel.\n\n{}",
            toml::to_string_pretty(self)?
        );
        if self.portals.is_empty() {
            content.push_str(
                "\n# 文件夹指向区示例（取消注释保存即可，后台会自动热加载；也可用 `ghost-desk portal add <路径>`）：\n\
                 # [[portals]]\n\
                 # name = \"下载\"\n\
                 # path = 'D:\\Downloads'\n\
                 # view = \"details\"   # details / icons / list / tiles / thumbnails\n",
            );
        }
        std::fs::write(path, content)
            .with_context(|| format!("Failed to write config to {}", path.display()))?;
        Ok(())
    }
}
