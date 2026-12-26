use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
    RegisterHotKey, UnregisterHotKey, VK_LBUTTON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetAncestor, GetClassNameW,
    GetCursorPos, GetMessageW, GA_ROOT, KillTimer, MSG, PostMessageW, PostQuitMessage,
    RegisterClassW, SetTimer, TranslateMessage, WINDOW_EX_STYLE, WM_DISPLAYCHANGE, WM_HOTKEY,
    WM_TIMER, WM_USER, WNDCLASSW, WS_OVERLAPPED, WindowFromPoint,
};
use windows::core::{PCWSTR, w};

use crate::config::{Config, ManualDragPolicy, WatchArrangeMode};
use crate::dedup::FolderDeduplicator;
use crate::desktop::{
    DesktopMetrics, DesktopSession, Point, init_dpi_awareness, known_desktop_dirs, normalize_id,
};
use crate::layout::{
    DesktopGrid, compute_full_layout, compute_incremental_layout, compute_new_arrivals_layout,
    icons_covered_by_reserved, is_in_new_files_zone, take_reserved_dirty,
};
use crate::panel_ui::UnifiedPanelHandle;
use crate::portal_ui;
use crate::pinned::{PinnedEntry, PinnedLayout};
use crate::snapshot::{LayoutSnapshot, load_snapshot_file, save_snapshot_file};

const WM_GHOST_WAKE: u32 = WM_USER + 102;
const TIMER_DRAG_TRACK: usize = 9301;
const TIMER_CONFIG_WATCH: usize = 9302;

const HK_ARRANGE: i32 = 1;
const HK_RESTORE: i32 = 2;
const HK_SNAPSHOT: i32 = 3;
const HK_QUIT: i32 = 4;
const HK_PANEL_TOGGLE_1: i32 = 5;
const HK_PANEL_TOGGLE_2: i32 = 6;
const HK_HUD_MODE: i32 = 7;
const HK_PORTALS: i32 = 8;

/// Unix timestamp (ms) of the last completed left-mouse drag gesture on the Windows desktop.
static LAST_DESKTOP_DRAG_MS: AtomicU64 = AtomicU64::new(0);
/// Total number of completed left-mouse drag gestures on the desktop (monotonic).
static DESKTOP_DRAG_COUNT: AtomicU64 = AtomicU64::new(0);
/// Drag count already attributed to accepted icon moves by the guard.
static DRAGS_CONSUMED: AtomicU64 = AtomicU64::new(0);

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

enum DaemonAction {
    FsChange,
    DisplayChange,
    HotkeyArrange,
    HotkeyRestore,
    HotkeySnapshot,
    Quit,
}

struct SingleInstanceGuard(HANDLE);

impl SingleInstanceGuard {
    fn acquire() -> Option<Self> {
        unsafe {
            let h = CreateMutexW(None, false, w!("Local\\GhostDeskDaemonSingleInstance")).ok()?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(h);
                return None;
            }
            Some(Self(h))
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub fn run_watch_daemon(config_path: PathBuf, verbose: bool) -> Result<()> {
    let Some(_instance_guard) = SingleInstanceGuard::acquire() else {
        if verbose {
            eprintln!("[ghost-desk] another daemon instance is already running; exiting.");
        }
        return Ok(());
    };

    let config = Config::load_or_default(&config_path)?;
    let session = DesktopSession::open()?;
    let initial_metrics = session.metrics()?;
    let initial_icons = session.list_icons()?;

    let mut pinned = match PinnedLayout::load(&config_path)? {
        Some(existing) if existing.display_key == initial_metrics.display_key => existing,
        _ => {
            let fresh = PinnedLayout::from_icons(&initial_metrics, &initial_icons);
            let _ = fresh.save(&config_path);
            fresh
        }
    };

    let mut dedup = FolderDeduplicator::new();
    let mut last_display_key = initial_metrics.display_key.clone();

    if verbose {
        eprintln!(
            "[ghost-desk] daemon started: {} locked icon(s), display={}, guard={}, dedup={:?}, panel(note={}, monitor={})",
            pinned.entries.len(),
            last_display_key,
            config.guard.enabled,
            config.folder_dedup.mode,
            config.note.enabled,
            config.monitor.enabled
        );
    }

    let (tx, rx) = mpsc::channel::<DaemonAction>();

    // 1. Filesystem watcher for User Desktop and Public Desktop.
    let fs_tx = tx.clone();
    let mut watcher = RecommendedWatcher::new(
        move |res: notify::Result<Event>| {
            if let Ok(event) = res {
                if matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                ) {
                    let _ = fs_tx.send(DaemonAction::FsChange);
                }
            }
        },
        notify::Config::default(),
    )
    .context("Failed to initialize filesystem watcher")?;

    for dir in known_desktop_dirs() {
        if let Err(err) = watcher.watch(&dir, RecursiveMode::NonRecursive) {
            if verbose {
                eprintln!("[ghost-desk] warn: could not watch {}: {err}", dir.display());
            }
        } else if verbose {
            eprintln!("[ghost-desk] watching directory: {}", dir.display());
        }
    }

    // 2. Native Win32 UI + Hotkeys + Drag Gesture Tracker thread (hosts unified 2-in-1 Panel).
    let ui_tx = tx.clone();
    let ui_cfg_path = config_path.clone();
    let ui_cfg = config.clone();
    let ui_metrics = initial_metrics.clone();
    std::thread::spawn(move || {
        if let Err(err) = run_ui_and_hotkey_loop(ui_cfg_path, ui_cfg, ui_metrics, ui_tx, verbose) {
            if verbose {
                eprintln!("[ghost-desk] UI/hotkey thread stopped: {err}");
            }
        }
    });

    let mut last_guard_tick = Instant::now();
    let mut last_dedup_tick = Instant::now();
    let mut pending_fs_deadline: Option<Instant> = None;
    let mut pending_display_deadline: Option<Instant> = None;
    let mut pending_evict_deadline: Option<Instant> = None;

    loop {
        let now = Instant::now();
        let cfg = Config::load_or_default(&config_path).unwrap_or_else(|_| config.clone());

        let guard_interval = Duration::from_millis(cfg.guard.poll_interval_ms.max(250));
        let dedup_interval = Duration::from_millis(cfg.folder_dedup.poll_interval_ms.max(200));
        let debounce = Duration::from_millis(cfg.watch.debounce_ms.max(150));

        let mut wait = Duration::from_millis(250);
        if cfg.guard.enabled {
            let rem = guard_interval.saturating_sub(now.duration_since(last_guard_tick));
            wait = wait.min(rem);
        }
        if cfg.folder_dedup.enabled {
            let rem = dedup_interval.saturating_sub(now.duration_since(last_dedup_tick));
            wait = wait.min(rem);
        }
        if let Some(d) = pending_fs_deadline {
            wait = wait.min(d.saturating_duration_since(now));
        }
        if let Some(d) = pending_display_deadline {
            wait = wait.min(d.saturating_duration_since(now));
        }

        match rx.recv_timeout(wait) {
            Ok(action) => match action {
                DaemonAction::FsChange => {
                    pending_fs_deadline = Some(Instant::now() + debounce);
                }
                DaemonAction::DisplayChange => {
                    pending_display_deadline = Some(Instant::now() + Duration::from_millis(800));
                }
                DaemonAction::HotkeyArrange => {
                    if let Err(err) =
                        handle_reset_arrange(&session, &cfg, &config_path, &mut pinned, verbose)
                    {
                        if verbose {
                            eprintln!("[ghost-desk] reset-arrange error: {err}");
                        }
                    }
                }
                DaemonAction::HotkeyRestore => {
                    if let Err(err) = handle_restore(
                        &session,
                        &config_path,
                        "last_backup",
                        &mut pinned,
                        verbose,
                    ) {
                        if verbose {
                            eprintln!("[ghost-desk] restore error: {err}");
                        }
                    }
                }
                DaemonAction::HotkeySnapshot => {
                    if let (Ok(metrics), Ok(icons)) = (session.metrics(), session.list_icons()) {
                        let snap = LayoutSnapshot::capture(
                            metrics.display_key.clone(),
                            &metrics,
                            &icons,
                        );
                        if let Ok(path) = save_snapshot_file(&config_path, &snap) {
                            pinned = PinnedLayout::from_icons(&metrics, &icons);
                            let _ = pinned.save(&config_path);
                            if verbose {
                                eprintln!(
                                    "[ghost-desk] saved & locked snapshot {} ({} icons)",
                                    path.display(),
                                    snap.entries.len()
                                );
                            }
                        }
                    }
                }
                DaemonAction::Quit => {
                    if verbose {
                        eprintln!("[ghost-desk] quit requested via hotkey; desktop unlocked.");
                    }
                    break;
                }
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        let now = Instant::now();

        if cfg.folder_dedup.enabled && now.duration_since(last_dedup_tick) >= dedup_interval {
            last_dedup_tick = now;
            let events = dedup.tick(&cfg.folder_dedup);
            if verbose {
                for ev in events {
                    eprintln!("[ghost-desk] {ev}");
                }
            }
        }

        if pending_display_deadline.is_some_and(|d| now >= d) {
            pending_display_deadline = None;
            if cfg.watch.restore_on_display_change {
                if let Ok(metrics) = session.metrics() {
                    if metrics.display_key != last_display_key {
                        last_display_key = metrics.display_key.clone();
                        if verbose {
                            eprintln!("[ghost-desk] display changed -> {}", metrics.display_key);
                        }
                        if handle_restore(
                            &session,
                            &config_path,
                            &metrics.display_key,
                            &mut pinned,
                            verbose,
                        )
                        .is_err()
                        {
                            let _ = handle_reset_arrange(
                                &session,
                                &cfg,
                                &config_path,
                                &mut pinned,
                                verbose,
                            );
                        }
                    }
                }
            }
        }

        if pending_fs_deadline.is_some_and(|d| now >= d) {
            pending_fs_deadline = None;
            reconcile_desktop_icons(&session, &cfg, &config_path, &mut pinned, true, verbose);
            last_guard_tick = Instant::now();
        }

        if cfg.guard.enabled && now.duration_since(last_guard_tick) >= guard_interval {
            last_guard_tick = now;
            reconcile_desktop_icons(&session, &cfg, &config_path, &mut pinned, false, verbose);
        }

        // Folder portals / panel moved or resized -> relocate any icons hidden underneath them.
        if take_reserved_dirty() {
            pending_evict_deadline = Some(now + Duration::from_millis(450));
        }
        if pending_evict_deadline.is_some_and(|d| now >= d) && !is_left_mouse_down() {
            pending_evict_deadline = None;
            evict_icons_under_reserved(&session, &cfg, &config_path, &mut pinned, verbose);
        }
    }

    drop(watcher);
    Ok(())
}

/// Core layout guard + dedicated new-files arrival reconciler.
///
/// Accurately distinguishes:
/// - **Intentional single-icon or multi-icon user drags** (left mouse drag gesture on desktop +
///   moved items match `SVGIO_SELECTION` or share a rigid translation vector) -> accepted and
///   saved as the new locked coordinates.
/// - **Right-click Sort / Refresh / Auto-Arrange / Resolution resets** -> snapped right back to
///   the locked layout immediately.
fn reconcile_desktop_icons(
    session: &DesktopSession,
    cfg: &Config,
    config_path: &PathBuf,
    pinned: &mut PinnedLayout,
    from_fs_event: bool,
    verbose: bool,
) {
    // Never fight the user while left mouse button is held down (mid-drag).
    if is_left_mouse_down() {
        return;
    }

    let Ok(metrics) = session.metrics() else {
        return;
    };
    let Ok(mut icons) = session.list_icons() else {
        return;
    };

    // 1. If user accidentally turned "Auto arrange icons" back ON -> disable & restore locked layout.
    if metrics.auto_arrange && cfg.guard.enabled {
        if verbose {
            eprintln!("[ghost-desk] guard: auto-arrange detected -> disabling and restoring locked layout");
        }
        let _ = session.set_auto_arrange(false);
        std::thread::sleep(Duration::from_millis(160));
        if let Ok(ic) = session.list_icons() {
            icons = ic;
        }
        let targets = pinned.restore_targets_for(&icons);
        if !targets.is_empty() {
            let _ = session.set_positions(&targets);
        }
        return;
    }

    // 2. Detect newly created desktop icons -> place in dedicated New-Files Zone & lock.
    let new_ids: HashSet<String> = icons
        .iter()
        .map(|i| normalize_id(&i.id))
        .filter(|id| !pinned.entries.contains_key(id))
        .collect();

    if !new_ids.is_empty() {
        if cfg.watch.mode == WatchArrangeMode::Full && from_fs_event {
            let _ = handle_reset_arrange(session, cfg, config_path, pinned, verbose);
            return;
        }

        let plan = compute_new_arrivals_layout(cfg, &metrics, &icons, &new_ids);
        let targets: Vec<(String, _)> = plan
            .moves
            .iter()
            .map(|m| (m.id.clone(), m.to))
            .collect();

        if !targets.is_empty() {
            if let Ok(moved) = session.set_positions(&targets) {
                if verbose {
                    eprintln!("[ghost-desk] new-files zone: placed {moved} new icon(s)");
                }
            }
        }

        for m in &plan.moves {
            pinned.entries.insert(
                normalize_id(&m.id),
                PinnedEntry {
                    id: m.id.clone(),
                    display_name: m.display_name.clone(),
                    pos: m.to,
                    is_new_arrival: cfg.new_files.enabled,
                },
            );
        }
        let _ = pinned.save(config_path);
        if let Ok(refreshed) = session.list_icons() {
            icons = refreshed;
        }
    }

    // 3. Prune deleted icons from the pinned table.
    if pinned.prune_missing(&icons) {
        let _ = pinned.save(config_path);
    }

    if !cfg.guard.enabled {
        return;
    }

    // 4. Compare live coordinates against pinned coordinates.
    let drifted = pinned.drifted_icons(&icons);
    if drifted.is_empty() {
        return;
    }

    let grid = DesktopGrid::from_metrics(&metrics, &icons);
    let last_drag = LAST_DESKTOP_DRAG_MS.load(Ordering::Relaxed);
    let recent_desktop_drag = now_epoch_ms().saturating_sub(last_drag) <= 3000;
    let drag_total = DESKTOP_DRAG_COUNT.load(Ordering::Relaxed);
    let drags_since = drag_total.saturating_sub(DRAGS_CONSUMED.load(Ordering::Relaxed)) as usize;
    let selected_ids = session.selected_icon_ids().unwrap_or_default();

    let is_intentional_user_drag = if drifted.len() == 1 {
        // Single-icon move when auto-arrange is off.
        true
    } else if drags_since > 0 || recent_desktop_drag {
        // Multi-icon manual drag detection:
        // (a) >= 80% of moved icons are in Explorer's current SVGIO_SELECTION, OR
        // (b) user dragged & immediately deselected, and all moved icons shifted by a
        //     consistent rigid translation vector (dx, dy) within 1 grid cell, OR
        // (c) several quick successive drags between two guard ticks: N drags can move at
        //     most N x |selection| icons (Sort/Refresh never involves a left-drag at all).
        let in_selection = drifted
            .iter()
            .filter(|(id, _, _)| selected_ids.contains(&normalize_id(id)))
            .count();
        let selection_match = in_selection >= 2 && (in_selection * 5 >= drifted.len() * 4);
        let rigid_match =
            drifted.len() <= (icons.len() / 2).max(4) && is_rigid_translation(&drifted, &grid);
        let burst_match =
            drags_since > 0 && drifted.len() <= drags_since * selected_ids.len().max(1);
        selection_match || rigid_match || burst_match
    } else {
        false
    };
    // Attribute all drags observed so far to this reconciliation round.
    DRAGS_CONSUMED.store(drag_total, Ordering::Relaxed);

    if !is_intentional_user_drag {
        // Right-Click -> Sort By / Refresh / Explorer glitch: snap ALL drifted icons right back!
        let targets: Vec<(String, _)> = drifted
            .iter()
            .map(|(id, _cur, want)| (id.clone(), *want))
            .collect();
        if let Ok(restored) = session.set_positions(&targets) {
            if verbose {
                eprintln!(
                    "[ghost-desk] guard: blocked sort/refresh ({restored} icon(s) snapped back)"
                );
            }
        }
        return;
    }

    // Apply manual_drag policy to intentional single- or multi-icon user drag.
    let mut snap_back = Vec::new();
    let mut updated_count = 0usize;

    for (id, cur_pos, want_pos) in drifted {
        let key = normalize_id(&id);
        let is_new = pinned.entries.get(&key).is_some_and(|e| e.is_new_arrival);

        let allow = match cfg.guard.manual_drag {
            ManualDragPolicy::All => true,
            ManualDragPolicy::NewFilesOnly => is_new,
            ManualDragPolicy::None => false,
        };

        if allow {
            if let Some(entry) = pinned.entries.get_mut(&key) {
                entry.pos = cur_pos;
                if entry.is_new_arrival {
                    let cell = grid.point_to_cell(cur_pos);
                    if !is_in_new_files_zone(cell, &cfg.new_files, &grid, cfg) {
                        entry.is_new_arrival = false;
                    }
                }
                updated_count += 1;
            }
        } else {
            snap_back.push((id, want_pos));
        }
    }

    if updated_count > 0 {
        let _ = pinned.save(config_path);
        if verbose {
            eprintln!(
                "[ghost-desk] accepted manual drag of {updated_count} icon(s) and updated lock"
            );
        }
    }
    if !snap_back.is_empty() {
        let _ = session.set_positions(&snap_back);
    }
}

/// Move desktop icons that sit underneath a folder portal or the panel to the nearest free cell
/// of their own zone, and lock the new positions.
fn evict_icons_under_reserved(
    session: &DesktopSession,
    cfg: &Config,
    config_path: &PathBuf,
    pinned: &mut PinnedLayout,
    verbose: bool,
) {
    let (Ok(metrics), Ok(icons)) = (session.metrics(), session.list_icons()) else {
        return;
    };
    let covered = icons_covered_by_reserved(&metrics, &icons);
    if covered.is_empty() {
        return;
    }
    let plan = compute_incremental_layout(cfg, &metrics, &icons, &covered);
    let targets: Vec<(String, Point)> = plan.moves.iter().map(|m| (m.id.clone(), m.to)).collect();
    if targets.is_empty() || session.set_positions(&targets).is_err() {
        return;
    }
    for m in &plan.moves {
        let key = normalize_id(&m.id);
        match pinned.entries.get_mut(&key) {
            Some(e) => e.pos = m.to,
            None => {
                pinned.entries.insert(
                    key,
                    PinnedEntry {
                        id: m.id.clone(),
                        display_name: m.display_name.clone(),
                        pos: m.to,
                        is_new_arrival: false,
                    },
                );
            }
        }
    }
    let _ = pinned.save(config_path);
    if verbose {
        eprintln!(
            "[ghost-desk] relocated {} icon(s) out from under portals/panel",
            plan.moves.len()
        );
    }
}

/// Returns true if at least 80% of moved icons share the same `(dx, dy)` translation vector
/// within 1 grid cell tolerance (characteristic of a multi-icon drag, never of Sort By).
fn is_rigid_translation(drifted: &[(String, Point, Point)], grid: &DesktopGrid) -> bool {
    if drifted.len() < 2 {
        return true;
    }
    let mut dxs: Vec<i32> = drifted.iter().map(|(_, cur, old)| cur.x - old.x).collect();
    let mut dys: Vec<i32> = drifted.iter().map(|(_, cur, old)| cur.y - old.y).collect();
    dxs.sort_unstable();
    dys.sort_unstable();
    let med_dx = dxs[dxs.len() / 2];
    let med_dy = dys[dys.len() / 2];

    let tol_x = (grid.cell_w as f32 * 1.15) as i32;
    let tol_y = (grid.cell_h as f32 * 1.15) as i32;

    let consistent = drifted
        .iter()
        .filter(|(_, cur, old)| {
            let dx = cur.x - old.x;
            let dy = cur.y - old.y;
            (dx - med_dx).abs() <= tol_x && (dy - med_dy).abs() <= tol_y
        })
        .count();

    consistent * 5 >= drifted.len() * 4
}

fn is_left_mouse_down() -> bool {
    let state = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) };
    (state as u16 & 0x8000) != 0
}

fn handle_reset_arrange(
    session: &DesktopSession,
    config: &Config,
    config_path: &PathBuf,
    pinned: &mut PinnedLayout,
    verbose: bool,
) -> Result<()> {
    let mut metrics = session.metrics()?;
    let mut icons = session.list_icons()?;
    if config.general.auto_backup {
        let backup = LayoutSnapshot::capture("last_backup", &metrics, &icons);
        let _ = save_snapshot_file(config_path, &backup);
    }
    if config.general.disable_auto_arrange && metrics.auto_arrange {
        session.set_auto_arrange(false)?;
        std::thread::sleep(Duration::from_millis(180));
        metrics = session.metrics()?;
        icons = session.list_icons()?;
    }

    let plan = compute_full_layout(config, &metrics, &icons);
    let targets: Vec<(String, _)> = plan
        .changed_moves()
        .into_iter()
        .map(|m| (m.id.clone(), m.to))
        .collect();
    let moved = session.set_positions(&targets)?;

    let updated_icons = session.list_icons().unwrap_or(icons);
    *pinned = PinnedLayout::from_icons(&metrics, &updated_icons);
    let _ = pinned.save(config_path);

    if verbose {
        eprintln!("[ghost-desk] reset-arranged & locked {moved} icon(s)");
    }
    Ok(())
}

fn handle_restore(
    session: &DesktopSession,
    config_path: &PathBuf,
    name: &str,
    pinned: &mut PinnedLayout,
    verbose: bool,
) -> Result<()> {
    let snap = load_snapshot_file(config_path, name)?;
    let metrics = session.metrics()?;
    if metrics.auto_arrange {
        let _ = session.set_auto_arrange(false);
        std::thread::sleep(Duration::from_millis(160));
    }
    let moved = session.set_positions(&snap.to_targets())?;
    if let (Ok(m), Ok(icons)) = (session.metrics(), session.list_icons()) {
        *pinned = PinnedLayout::from_icons(&m, &icons);
        let _ = pinned.save(config_path);
    }
    if verbose {
        eprintln!("[ghost-desk] restored & locked snapshot '{name}' ({moved} icon(s))");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Thread 2: Hidden Hotkey / Display / Drag-Gesture Listener + Unified 2-in-1 Panel
// ---------------------------------------------------------------------------

struct DragTracker {
    down: bool,
    down_pos: POINT,
    down_on_desktop: bool,
    max_dist: i32,
}

impl Default for DragTracker {
    fn default() -> Self {
        Self {
            down: false,
            down_pos: POINT::default(),
            down_on_desktop: false,
            max_dist: 0,
        }
    }
}

impl DragTracker {
    fn poll(&mut self) {
        let pressed = is_left_mouse_down();
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt).is_err() } {
            return;
        }

        if pressed && !self.down {
            self.down = true;
            self.down_pos = pt;
            self.down_on_desktop = is_point_on_desktop(pt);
            self.max_dist = 0;
        } else if pressed && self.down {
            let d = (pt.x - self.down_pos.x)
                .abs()
                .max((pt.y - self.down_pos.y).abs());
            if d > self.max_dist {
                self.max_dist = d;
            }
        } else if !pressed && self.down {
            // Include the release point: a fast flick may have had no intermediate samples.
            let d_up = (pt.x - self.down_pos.x)
                .abs()
                .max((pt.y - self.down_pos.y).abs());
            self.max_dist = self.max_dist.max(d_up);
            let up_on_desktop = is_point_on_desktop(pt);
            if self.max_dist >= 12 && (self.down_on_desktop || up_on_desktop) {
                LAST_DESKTOP_DRAG_MS.store(now_epoch_ms(), Ordering::Relaxed);
                DESKTOP_DRAG_COUNT.fetch_add(1, Ordering::Relaxed);
            }
            self.down = false;
            self.max_dist = 0;
        }
    }
}

fn is_point_on_desktop(pt: POINT) -> bool {
    unsafe {
        let h = WindowFromPoint(pt);
        if h.0.is_null() {
            return false;
        }
        if is_desktop_class(h) {
            return true;
        }
        let root = GetAncestor(h, GA_ROOT);
        !root.0.is_null() && is_desktop_class(root)
    }
}

unsafe fn is_desktop_class(hwnd: HWND) -> bool {
    let mut buf = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return false;
    }
    let name = String::from_utf16_lossy(&buf[..len as usize]);
    matches!(
        name.as_str(),
        "SysListView32" | "SHELLDLL_DefView" | "Progman" | "WorkerW"
    )
}

struct UiThreadContext {
    tx: mpsc::Sender<DaemonAction>,
    panel: Option<UnifiedPanelHandle>,
    drag_tracker: DragTracker,
}

thread_local! {
    static UI_CTX: std::cell::RefCell<Option<UiThreadContext>> = const { std::cell::RefCell::new(None) };
}

unsafe extern "system" fn hidden_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TIMER => {
            if wparam.0 == TIMER_DRAG_TRACK {
                UI_CTX.with(|cell| {
                    if let Some(ctx) = cell.borrow_mut().as_mut() {
                        ctx.drag_tracker.poll();
                    }
                });
            } else if wparam.0 == TIMER_CONFIG_WATCH {
                portal_ui::reload_if_config_changed();
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            UI_CTX.with(|cell| {
                if let Some(ctx) = cell.borrow().as_ref() {
                    let _ = ctx.tx.send(DaemonAction::DisplayChange);
                }
            });
            LRESULT(0)
        }
        WM_HOTKEY => {
            let id = wparam.0 as i32;
            if id == HK_PORTALS {
                portal_ui::toggle_portals();
                return LRESULT(0);
            }
            UI_CTX.with(|cell| {
                if let Some(ctx) = cell.borrow().as_ref() {
                    match id {
                        HK_ARRANGE => {
                            let _ = ctx.tx.send(DaemonAction::HotkeyArrange);
                        }
                        HK_RESTORE => {
                            let _ = ctx.tx.send(DaemonAction::HotkeyRestore);
                        }
                        HK_SNAPSHOT => {
                            let _ = ctx.tx.send(DaemonAction::HotkeySnapshot);
                        }
                        HK_PANEL_TOGGLE_1 | HK_PANEL_TOGGLE_2 => {
                            if let Some(panel) = &ctx.panel {
                                panel.toggle_visible();
                            }
                        }
                        HK_HUD_MODE => {
                            if let Some(panel) = &ctx.panel {
                                panel.toggle_hud_mode();
                            }
                        }
                        HK_QUIT => {
                            let _ = ctx.tx.send(DaemonAction::Quit);
                            unsafe { PostQuitMessage(0) };
                        }
                        _ => {}
                    }
                }
            });
            LRESULT(0)
        }
        WM_GHOST_WAKE => LRESULT(0),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn run_ui_and_hotkey_loop(
    config_path: PathBuf,
    cfg: Config,
    metrics: DesktopMetrics,
    tx: mpsc::Sender<DaemonAction>,
    verbose: bool,
) -> Result<()> {
    init_dpi_awareness();
    // STA + OLE are required by the embedded IExplorerBrowser (drag & drop, clipboard, menus).
    let ole_ok = unsafe { windows::Win32::System::Ole::OleInitialize(None).is_ok() };

    let panel = if cfg.note.enabled || cfg.monitor.enabled {
        match UnifiedPanelHandle::create(config_path.clone(), &cfg.note, &cfg.monitor, &metrics) {
            Ok(h) => Some(h),
            Err(err) => {
                if verbose {
                    eprintln!("[ghost-desk] warn: unified panel init failed: {err}");
                }
                None
            }
        }
    } else {
        None
    };

    UI_CTX.with(|cell| {
        *cell.borrow_mut() = Some(UiThreadContext {
            tx,
            panel,
            drag_tracker: DragTracker::default(),
        });
    });

    unsafe {
        let hinstance = GetModuleHandleW(None)?;
        let class_name = w!("GhostDeskHiddenListener");

        let wc = WNDCLASSW {
            lpfnWndProc: Some(hidden_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            PCWSTR::null(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance.into()),
            None,
        )
        .context("Failed to create hidden listener window")?;

        let _ = SetTimer(Some(hwnd), TIMER_DRAG_TRACK, 15, None);
        let _ = SetTimer(Some(hwnd), TIMER_CONFIG_WATCH, 1500, None);

        portal_ui::init_portals(config_path.clone(), metrics.clone());

        let hotkeys = [
            (HK_ARRANGE, &cfg.watch.hotkey_arrange, "reset-arrange"),
            (HK_RESTORE, &cfg.watch.hotkey_restore, "restore"),
            (HK_SNAPSHOT, &cfg.watch.hotkey_snapshot, "snapshot-lock"),
            (HK_PANEL_TOGGLE_1, &cfg.note.hotkey_toggle, "toggle-panel"),
            (
                HK_PANEL_TOGGLE_2,
                &cfg.monitor.hotkey_toggle,
                "toggle-panel-alt",
            ),
            (HK_HUD_MODE, &cfg.monitor.hotkey_hud_mode, "toggle-hud-mode"),
            (HK_PORTALS, &cfg.watch.hotkey_portals, "toggle-portals"),
            (HK_QUIT, &cfg.watch.hotkey_quit, "quit"),
        ];

        let mut registered = Vec::new();
        for (id, spec, label) in hotkeys {
            if spec.trim().is_empty() {
                continue;
            }
            match parse_hotkey(spec) {
                Ok((mods, vk)) => {
                    if RegisterHotKey(Some(hwnd), id, mods | MOD_NOREPEAT, vk).is_ok() {
                        registered.push(id);
                        if verbose {
                            eprintln!("[ghost-desk] hotkey {spec} -> {label}");
                        }
                    } else if verbose {
                        eprintln!("[ghost-desk] warn: hotkey {spec} ({label}) already in use");
                    }
                }
                Err(err) => {
                    if verbose {
                        eprintln!("[ghost-desk] warn: invalid hotkey '{spec}': {err}");
                    }
                }
            }
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if portal_ui::translate_accelerator(&msg) {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = KillTimer(Some(hwnd), TIMER_DRAG_TRACK);
        let _ = KillTimer(Some(hwnd), TIMER_CONFIG_WATCH);
        portal_ui::destroy_portals();
        for id in registered {
            let _ = UnregisterHotKey(Some(hwnd), id);
        }
        let _ = PostMessageW(Some(hwnd), WM_GHOST_WAKE, WPARAM(0), LPARAM(0));
        let _ = DestroyWindow(hwnd);
    }

    UI_CTX.with(|cell| {
        if let Some(ctx) = cell.borrow_mut().take() {
            if let Some(panel) = ctx.panel {
                panel.destroy();
            }
        }
    });

    if ole_ok {
        unsafe { windows::Win32::System::Ole::OleUninitialize() };
    }

    Ok(())
}

fn parse_hotkey(spec: &str) -> Result<(HOT_KEY_MODIFIERS, u32)> {
    let mut mods = HOT_KEY_MODIFIERS(0);
    let mut key_vk: Option<u32> = None;

    for raw_part in spec.split('+') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods |= MOD_CONTROL,
            "alt" => mods |= MOD_ALT,
            "shift" => mods |= MOD_SHIFT,
            "win" | "super" => mods |= MOD_WIN,
            other => {
                let vk = parse_vk(other)?;
                key_vk = Some(vk);
            }
        }
    }

    let vk = key_vk.ok_or_else(|| anyhow!("missing main key in hotkey '{spec}'"))?;
    Ok((mods, vk))
}

fn parse_vk(key: &str) -> Result<u32> {
    if key.len() == 1 {
        let ch = key.chars().next().unwrap().to_ascii_uppercase();
        if ch.is_ascii_alphanumeric() {
            return Ok(ch as u32);
        }
    }
    if let Some(rest) = key.strip_prefix('f') {
        if let Ok(n) = rest.parse::<u32>() {
            if (1..=24).contains(&n) {
                return Ok(0x70 + (n - 1));
            }
        }
    }
    Err(anyhow!("unsupported key token '{key}'"))
}
