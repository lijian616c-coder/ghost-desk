use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CLSCTX_LOCAL_SERVER, CoCreateInstance};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::{IShellWindows, IWebBrowserApp, ShellWindows};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, GetClassNameW, HWND_NOTOPMOST, HWND_TOPMOST, IsIconic, PostMessageW,
    SW_RESTORE, SWP_NOMOVE, SWP_NOSIZE, SetForegroundWindow, SetWindowPos, ShowWindow, WM_CLOSE,
};
use windows::core::Interface;

use crate::config::{FolderDedupConfig, FolderDedupMode};

#[derive(Debug, Clone)]
struct ExplorerEntry {
    hwnd: isize,
    key: String,
    label: String,
}

/// Keeps open File Explorer windows unique on the taskbar.
///
/// Uses official `IShellWindows` COM enumeration (zero DLL injection, zero Explorer hooks).
/// Respects Windows 11 multi-tab Explorer windows: never closes a duplicate HWND if it holds
/// more than one tab.
pub struct FolderDeduplicator {
    shell_windows: Option<IShellWindows>,
    /// Tracks when each `(hwnd, key)` was first observed so we always keep the older window
    /// and close the newly opened duplicate.
    first_seen: HashMap<(isize, String), Instant>,
    /// Cooldown for HWNDs we already asked to close.
    closing_cooldown: HashMap<isize, Instant>,
}

impl FolderDeduplicator {
    pub fn new() -> Self {
        let shell_windows =
            unsafe { CoCreateInstance::<_, IShellWindows>(&ShellWindows, None, CLSCTX_LOCAL_SERVER).ok() };
        Self {
            shell_windows,
            first_seen: HashMap::new(),
            closing_cooldown: HashMap::new(),
        }
    }

    /// Scan open Explorer windows once and deduplicate according to `cfg`.
    /// Returns human-readable descriptions of deduplicated folders (for verbose logging).
    pub fn tick(&mut self, cfg: &FolderDedupConfig) -> Vec<String> {
        if !cfg.enabled {
            return Vec::new();
        }
        if self.shell_windows.is_none() {
            self.shell_windows = unsafe {
                CoCreateInstance::<_, IShellWindows>(&ShellWindows, None, CLSCTX_LOCAL_SERVER).ok()
            };
        }
        let Some(sw) = self.shell_windows.as_ref() else {
            return Vec::new();
        };

        let entries = enumerate_explorer_windows(sw, cfg.mode);
        let now = Instant::now();

        // Count how many tabs belong to each top-level Explorer HWND (Windows 11 tabbed Explorer).
        let mut tabs_per_hwnd: HashMap<isize, usize> = HashMap::new();
        for e in &entries {
            *tabs_per_hwnd.entry(e.hwnd).or_insert(0) += 1;
        }

        // Maintain first-seen timestamps for active (hwnd, key) pairs.
        let mut live_pairs = std::collections::HashSet::with_capacity(entries.len());
        for e in &entries {
            let pair = (e.hwnd, e.key.clone());
            self.first_seen.entry(pair.clone()).or_insert(now);
            live_pairs.insert(pair);
        }
        self.first_seen.retain(|pair, _| live_pairs.contains(pair));
        self.closing_cooldown
            .retain(|_, ts| now.duration_since(*ts) < Duration::from_secs(2));

        // Group entries by dedup key.
        let mut by_key: HashMap<String, Vec<ExplorerEntry>> = HashMap::new();
        for e in entries {
            by_key.entry(e.key.clone()).or_default().push(e);
        }

        let mut closed_log = Vec::new();

        for (key, mut group) in by_key {
            // Deduplicate entries that share the exact same HWND (multiple tabs in one window).
            let mut unique_hwnds: Vec<ExplorerEntry> = Vec::new();
            for item in group.drain(..) {
                if !unique_hwnds.iter().any(|u| u.hwnd == item.hwnd) {
                    unique_hwnds.push(item);
                }
            }
            if unique_hwnds.len() <= 1 {
                continue;
            }

            // Oldest window stays; newer duplicate windows get closed.
            unique_hwnds.sort_by_key(|e| {
                self.first_seen
                    .get(&(e.hwnd, key.clone()))
                    .copied()
                    .unwrap_or(now)
            });

            let keeper = &unique_hwnds[0];
            let mut activated_keeper = false;

            for dup in &unique_hwnds[1..] {
                if self.closing_cooldown.contains_key(&dup.hwnd) {
                    continue;
                }
                // Never close a multi-tab window containing unrelated tabs.
                if tabs_per_hwnd.get(&dup.hwnd).copied().unwrap_or(1) > 1 {
                    continue;
                }

                unsafe {
                    let dup_hwnd = HWND(dup.hwnd as *mut _);
                    let _ = PostMessageW(Some(dup_hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                self.closing_cooldown.insert(dup.hwnd, now);

                if !activated_keeper {
                    activate_window(HWND(keeper.hwnd as *mut _));
                    activated_keeper = true;
                }

                closed_log.push(format!(
                    "dedup '{}' (closed duplicate HWND=0x{:X}, focused HWND=0x{:X})",
                    dup.label, dup.hwnd, keeper.hwnd
                ));
            }
        }

        closed_log
    }
}

fn enumerate_explorer_windows(sw: &IShellWindows, mode: FolderDedupMode) -> Vec<ExplorerEntry> {
    let mut out = Vec::new();
    let count = match unsafe { sw.Count() } {
        Ok(c) if c > 0 => c,
        _ => return out,
    };

    for idx in 0..count {
        let v_idx = VARIANT::from(idx);
        let Ok(disp) = (unsafe { sw.Item(&v_idx) }) else {
            continue;
        };
        let Ok(wb) = disp.cast::<IWebBrowserApp>() else {
            continue;
        };
        let Ok(hwnd_ptr) = (unsafe { wb.HWND() }) else {
            continue;
        };
        let hwnd_val = hwnd_ptr.0;
        if hwnd_val == 0 {
            continue;
        }

        let hwnd = HWND(hwnd_val as *mut _);
        if !is_explorer_folder_window(hwnd) {
            continue;
        }

        let url = unsafe { wb.LocationURL().map(|b| b.to_string()).unwrap_or_default() };
        let name = unsafe { wb.LocationName().map(|b| b.to_string()).unwrap_or_default() };

        let decoded_path = decode_file_url(&url);
        let label = if !name.trim().is_empty() {
            name.trim().to_string()
        } else if let Some(ref p) = decoded_path {
            p.rsplit('\\')
                .find(|s| !s.is_empty())
                .unwrap_or(p)
                .to_string()
        } else {
            continue;
        };

        let key = match mode {
            FolderDedupMode::SameName => label.to_ascii_lowercase(),
            FolderDedupMode::SamePath => {
                if let Some(p) = decoded_path {
                    p.trim_end_matches('\\').to_ascii_lowercase()
                } else {
                    format!("virtual:{}", label.to_ascii_lowercase())
                }
            }
        };

        if key.is_empty() {
            continue;
        }

        out.push(ExplorerEntry {
            hwnd: hwnd_val,
            key,
            label,
        });
    }

    out
}

fn is_explorer_folder_window(hwnd: HWND) -> bool {
    let mut buf = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return false;
    }
    let class_name = String::from_utf16_lossy(&buf[..len as usize]);
    class_name == "CabinetWClass"
}

fn activate_window(hwnd: HWND) {
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        // Brief topmost bounce reliably surfaces the existing folder window even under Win11 focus rules.
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE,
        );
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_NOTOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE,
        );
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
    }
}

fn decode_file_url(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("file:///")
        .or_else(|| url.strip_prefix("FILE:///"))?;
    let bytes = percent_decode(rest);
    let s = String::from_utf8(bytes).ok()?;
    Some(s.replace('/', "\\"))
}

fn percent_decode(input: &str) -> Vec<u8> {
    let raw = input.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let (Some(hi), Some(lo)) = (hex_val(raw[i + 1]), hex_val(raw[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(raw[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
