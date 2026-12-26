use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, IServiceProvider,
};
use windows::Win32::System::SystemServices::{
    SFGAO_FILESYSTEM, SFGAO_FOLDER, SFGAO_LINK, SFGAO_STREAM,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Shell::Common::{ITEMIDLIST, STRRET};
use windows::Win32::UI::Shell::{
    CSIDL_DESKTOP, FOLDERID_Desktop, FOLDERID_PublicDesktop, FWF_AUTOARRANGE, FWF_SNAPTOGRID,
    IEnumIDList, IFolderView2, IShellBrowser, IShellFolder, IShellView, IShellView2, IShellWindows,
    KF_FLAG_DEFAULT, SHGDN_FORPARSING, SHGDN_NORMAL, SHGetKnownFolderPath, SID_STopLevelBrowser,
    SVGIO_ALLVIEW, SVGIO_SELECTION, SVSI_NOTAKEFOCUS, SVSI_POSITIONITEM, SWC_DESKTOP,
    SWFO_NEEDDISPATCH, ShellWindows, StrRetToBSTR,
};
use windows::core::{BSTR, Interface};

/// Win32 SVSI_NOSTATECHANGE (0x80000000): position item without altering selection/focus state.
const SVSI_NOSTATECHANGE: u32 = 0x8000_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IconKind {
    Virtual,
    Shortcut,
    Folder,
    File,
}

impl std::fmt::Display for IconKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IconKind::Virtual => write!(f, "virtual"),
            IconKind::Shortcut => write!(f, "shortcut"),
            IconKind::Folder => write!(f, "folder"),
            IconKind::File => write!(f, "file"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopIcon {
    /// Canonical stable identifier (filesystem path or virtual ::{CLSID} parsing name).
    pub id: String,
    /// Human-readable label shown under the desktop icon.
    pub display_name: String,
    /// Classification of the item.
    pub kind: IconKind,
    /// Lowercase extension without leading dot (for files and shortcuts).
    pub extension: Option<String>,
    /// Last modified time in seconds since UNIX epoch (for filesystem items).
    pub modified_unix: Option<u64>,
    /// Current desktop position in pixels.
    pub pos: Point,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopMetrics {
    pub work_area: Rect,
    pub monitor_area: Rect,
    pub dpi: u32,
    pub spacing: Point,
    pub auto_arrange: bool,
    pub snap_to_grid: bool,
    pub display_key: String,
    pub desktop_dirs: Vec<PathBuf>,
}

/// Enable Per-Monitor V2 DPI awareness once per process.
pub fn init_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// RAII wrapper for COM initialization on the current thread.
struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else {
            // RPC_E_CHANGED_MODE (0x80010106) means COM is already initialized in another apartment.
            const RPC_E_CHANGED_MODE: i32 = 0x80010106_u32 as i32;
            if hr.0 == RPC_E_CHANGED_MODE {
                Ok(Self {
                    should_uninit: false,
                })
            } else {
                Err(anyhow!("CoInitializeEx failed: {:?}", hr))
            }
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// RAII wrapper for heap-allocated child PIDLs returned by Shell COM APIs.
struct OwnedPidl(*mut ITEMIDLIST);

impl OwnedPidl {
    fn as_const(&self) -> *const ITEMIDLIST {
        self.0 as *const ITEMIDLIST
    }
}

impl Drop for OwnedPidl {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0 as *const _)) };
        }
    }
}

/// Live handle to the Windows Desktop Shell COM view (`IFolderView2` + `IShellFolder`).
///
/// Uses official Shell COM interfaces only — no DLL injection, no cross-process memory access,
/// no Explorer hooks, and resilient against wallpaper engines modifying `WorkerW`.
pub struct DesktopSession {
    folder: IShellFolder,
    shell_view2: IShellView2,
    folder_view: IFolderView2,
    // IMPORTANT: Rust drops struct fields in declaration order.
    // `_com` MUST be declared last so all COM interfaces call Release()
    // before CoUninitialize() tears down the COM apartment.
    _com: ComGuard,
}

impl DesktopSession {
    pub fn open() -> Result<Self> {
        init_dpi_awareness();
        let com = ComGuard::init()?;

        let (folder_view, shell_view2, folder) = unsafe {
            let shell_windows: IShellWindows =
                CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER)
                    .context("Failed to create IShellWindows instance (is Explorer running?)")?;

            let v_loc = VARIANT::from(CSIDL_DESKTOP as i32);
            let v_empty = VARIANT::default();
            let mut hwnd: i32 = 0;

            let dispatch = shell_windows
                .FindWindowSW(
                    &v_loc,
                    &v_empty,
                    SWC_DESKTOP,
                    &mut hwnd,
                    SWFO_NEEDDISPATCH,
                )
                .context("IShellWindows::FindWindowSW(SWC_DESKTOP) failed")?;

            let service_provider: IServiceProvider = dispatch
                .cast()
                .context("Failed to cast desktop dispatch to IServiceProvider")?;

            let shell_browser: IShellBrowser = service_provider
                .QueryService(&SID_STopLevelBrowser)
                .context("Failed to query SID_STopLevelBrowser")?;

            let shell_view: IShellView = shell_browser
                .QueryActiveShellView()
                .context("Failed to query active desktop IShellView")?;

            let folder_view: IFolderView2 = shell_view
                .cast()
                .context("Failed to cast desktop IShellView to IFolderView2")?;

            let shell_view2: IShellView2 = shell_view
                .cast()
                .context("Failed to cast desktop IShellView to IShellView2")?;

            let folder: IShellFolder = folder_view
                .GetFolder()
                .context("Failed to get desktop IShellFolder")?;

            (folder_view, shell_view2, folder)
        };

        Ok(Self {
            folder,
            shell_view2,
            folder_view,
            _com: com,
        })
    }

    pub fn metrics(&self) -> Result<DesktopMetrics> {
        let (work_area, monitor_area, dpi) = query_primary_monitor()?;
        let spacing = unsafe {
            let mut pt = POINT::default();
            self.folder_view
                .GetSpacing(&mut pt)
                .context("IFolderView::GetSpacing failed")?;
            Point {
                x: if pt.x > 0 { pt.x } else { 75 },
                y: if pt.y > 0 { pt.y } else { 100 },
            }
        };

        let flags = unsafe {
            self.folder_view
                .GetCurrentFolderFlags()
                .context("IFolderView2::GetCurrentFolderFlags failed")?
        };
        let auto_arrange = (flags & FWF_AUTOARRANGE.0 as u32) != 0;
        let snap_to_grid = (flags & FWF_SNAPTOGRID.0 as u32) != 0;

        let display_key = format!(
            "{}x{}_work{}x{}_dpi{}",
            monitor_area.width(),
            monitor_area.height(),
            work_area.width(),
            work_area.height(),
            dpi
        );

        let desktop_dirs = known_desktop_dirs();

        Ok(DesktopMetrics {
            work_area,
            monitor_area,
            dpi,
            spacing,
            auto_arrange,
            snap_to_grid,
            display_key,
            desktop_dirs,
        })
    }

    pub fn set_auto_arrange(&self, enabled: bool) -> Result<()> {
        let mask = FWF_AUTOARRANGE.0 as u32;
        let value = if enabled { mask } else { 0 };
        unsafe {
            self.folder_view
                .SetCurrentFolderFlags(mask, value)
                .context("IFolderView2::SetCurrentFolderFlags(FWF_AUTOARRANGE) failed")?;
        }
        Ok(())
    }

    /// Enumerate all desktop icons with their metadata and current pixel coordinates.
    pub fn list_icons(&self) -> Result<Vec<DesktopIcon>> {
        let items = self.enumerate_raw()?;
        Ok(items.into_iter().map(|(icon, _pidl)| icon).collect())
    }

    /// Return normalized canonical IDs of all desktop icons currently selected by the user.
    pub fn selected_icon_ids(&self) -> Result<HashSet<String>> {
        let mut selected = HashSet::new();
        let count = unsafe { self.folder_view.ItemCount(SVGIO_SELECTION).unwrap_or(0) };
        if count <= 0 {
            return Ok(selected);
        }

        let Ok(enum_ids) = (unsafe { self.folder_view.Items::<IEnumIDList>(SVGIO_SELECTION) }) else {
            return Ok(selected);
        };

        let mut batch = [std::ptr::null_mut::<ITEMIDLIST>(); 32];
        loop {
            let mut fetched: u32 = 0;
            let hr = unsafe { enum_ids.Next(&mut batch, Some(&mut fetched)) };
            if fetched == 0 {
                break;
            }
            for &raw_pidl in &batch[..fetched as usize] {
                if raw_pidl.is_null() {
                    continue;
                }
                let owned = OwnedPidl(raw_pidl);
                let pidl = owned.as_const();
                let id = self
                    .get_display_name(pidl, SHGDN_FORPARSING)
                    .or_else(|_| self.get_display_name(pidl, SHGDN_NORMAL));
                if let Ok(s) = id {
                    selected.insert(normalize_id(&s));
                }
            }
            if hr.0 != 0 {
                break;
            }
        }

        Ok(selected)
    }

    /// Batch-position icons by their canonical `id` (`SHGDN_FORPARSING`).
    ///
    /// On Windows 10/11, suppressing redraw via `IFolderView2::SetRedraw(false)`, temporarily
    /// clearing `FWF_SNAPTOGRID` so icons do not bounce off occupied cells mid-move, and
    /// positioning each item via `IShellView2::SelectAndPositionItem` with
    /// `SVSI_POSITIONITEM | SVSI_NOSTATECHANGE | SVSI_NOTAKEFOCUS` avoids both Win11 frame-drop
    /// freezes and snap-to-grid collision rejection.
    pub fn set_positions(&self, targets: &[(String, Point)]) -> Result<usize> {
        if targets.is_empty() {
            return Ok(0);
        }

        let target_map: HashMap<String, Point> = targets
            .iter()
            .map(|(id, pt)| (normalize_id(id), *pt))
            .collect();

        let raw_items = self.enumerate_raw()?;
        let mut items_to_move: Vec<(OwnedPidl, POINT)> = Vec::new();

        for (icon, pidl) in raw_items {
            if let Some(pt) = target_map.get(&normalize_id(&icon.id)) {
                items_to_move.push((pidl, POINT { x: pt.x, y: pt.y }));
            }
        }

        if items_to_move.is_empty() {
            return Ok(0);
        }

        let orig_flags = unsafe { self.folder_view.GetCurrentFolderFlags().unwrap_or(0) };
        let was_snap = (orig_flags & FWF_SNAPTOGRID.0 as u32) != 0;

        let position_flags =
            SVSI_POSITIONITEM.0 as u32 | SVSI_NOTAKEFOCUS.0 as u32 | SVSI_NOSTATECHANGE;

        unsafe {
            let _ = self.folder_view.SetRedraw(false);
            if was_snap {
                let _ = self
                    .folder_view
                    .SetCurrentFolderFlags(FWF_SNAPTOGRID.0 as u32, 0);
            }
        }

        let mut moved = 0usize;
        let mut last_err: Option<anyhow::Error> = None;

        for (pidl, pt) in &items_to_move {
            let res = unsafe {
                self.shell_view2
                    .SelectAndPositionItem(pidl.as_const(), position_flags, pt)
            };
            match res {
                Ok(()) => moved += 1,
                Err(err) => {
                    // Fallback to single-item IFolderView::SelectAndPositionItems if needed.
                    let ptr = pidl.as_const();
                    let fallback = unsafe {
                        self.folder_view
                            .SelectAndPositionItems(1, &ptr, Some(pt), position_flags)
                    };
                    if fallback.is_ok() {
                        moved += 1;
                    } else {
                        last_err = Some(err.into());
                    }
                }
            }
        }

        unsafe {
            if was_snap {
                let _ = self.folder_view.SetCurrentFolderFlags(
                    FWF_SNAPTOGRID.0 as u32,
                    FWF_SNAPTOGRID.0 as u32,
                );
            }
            let _ = self.folder_view.SetRedraw(true);
        }

        if moved == 0 {
            if let Some(err) = last_err {
                return Err(err.context("Failed to position desktop icons"));
            }
        }

        Ok(moved)
    }

    fn enumerate_raw(&self) -> Result<Vec<(DesktopIcon, OwnedPidl)>> {
        let count = unsafe {
            self.folder_view
                .ItemCount(SVGIO_ALLVIEW)
                .context("IFolderView::ItemCount failed")?
        };

        let mut results = Vec::with_capacity(count as usize);

        for idx in 0..count {
            let pidl_ptr = unsafe {
                self.folder_view
                    .Item(idx)
                    .with_context(|| format!("IFolderView::Item({idx}) failed"))?
            };
            let owned = OwnedPidl(pidl_ptr);
            let pidl = owned.as_const();

            let display_name = self.get_display_name(pidl, SHGDN_NORMAL)?;
            let parsing_name = self
                .get_display_name(pidl, SHGDN_FORPARSING)
                .unwrap_or_else(|_| display_name.clone());

            let pt = unsafe {
                self.folder_view
                    .GetItemPosition(pidl)
                    .with_context(|| format!("IFolderView::GetItemPosition({display_name}) failed"))?
            };

            let mut attrs: u32 =
                (SFGAO_FOLDER | SFGAO_FILESYSTEM | SFGAO_LINK | SFGAO_STREAM).0;
            let pidl_slice = [pidl];
            let _ = unsafe { self.folder.GetAttributesOf(&pidl_slice, &mut attrs) };

            let is_filesystem = (attrs & SFGAO_FILESYSTEM.0) != 0;
            let is_link = (attrs & SFGAO_LINK.0) != 0;
            let is_folder = (attrs & SFGAO_FOLDER.0) != 0;
            let is_stream = (attrs & SFGAO_STREAM.0) != 0;

            let extension = if is_filesystem {
                Path::new(&parsing_name)
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s.to_ascii_lowercase())
            } else {
                None
            };

            let kind = if !is_filesystem {
                IconKind::Virtual
            } else if is_link || matches!(extension.as_deref(), Some("lnk" | "url")) {
                IconKind::Shortcut
            } else if is_folder && !is_stream {
                IconKind::Folder
            } else {
                IconKind::File
            };

            let modified_unix = if is_filesystem {
                std::fs::metadata(&parsing_name)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
            } else {
                None
            };

            let icon = DesktopIcon {
                id: parsing_name,
                display_name,
                kind,
                extension,
                modified_unix,
                pos: Point { x: pt.x, y: pt.y },
            };
            results.push((icon, owned));
        }

        Ok(results)
    }

    fn get_display_name(
        &self,
        pidl: *const ITEMIDLIST,
        flags: windows::Win32::UI::Shell::SHGDNF,
    ) -> Result<String> {
        unsafe {
            let mut strret = STRRET::default();
            self.folder
                .GetDisplayNameOf(pidl, flags, &mut strret)
                .context("IShellFolder::GetDisplayNameOf failed")?;
            let mut bstr = BSTR::default();
            StrRetToBSTR(&mut strret, Some(pidl), &mut bstr).context("StrRetToBSTR failed")?;
            Ok(bstr.to_string())
        }
    }
}

pub fn normalize_id(id: &str) -> String {
    id.trim().to_ascii_lowercase()
}

pub fn known_desktop_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for folder_id in [&FOLDERID_Desktop, &FOLDERID_PublicDesktop] {
        if let Ok(pwstr) = unsafe { SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None) } {
            let s = unsafe { pwstr.to_string().ok() };
            unsafe { CoTaskMemFree(Some(pwstr.0 as *const _)) };
            if let Some(path_str) = s {
                let pb = PathBuf::from(path_str);
                if pb.exists() && !dirs.contains(&pb) {
                    dirs.push(pb);
                }
            }
        }
    }
    dirs
}

fn query_primary_monitor() -> Result<(Rect, Rect, u32)> {
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut info).as_bool() {
            return Err(anyhow!("GetMonitorInfoW failed"));
        }

        let mut dpi_x: u32 = 96;
        let mut dpi_y: u32 = 96;
        let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);

        let to_rect = |r: RECT| Rect {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        };

        Ok((to_rect(info.rcWork), to_rect(info.rcMonitor), dpi_x))
    }
}
