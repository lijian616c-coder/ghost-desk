use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW,
    CreatePen, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH, DRAW_TEXT_FORMAT,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DeleteDC,
    DeleteObject, DrawTextW, EndPaint, FF_DONTCARE, FillRect, HBRUSH, HDC, HFONT, InvalidateRect,
    LineTo, MoveToEx, PAINTSTRUCT, PS_SOLID, SRCCOPY, SelectObject, SetBkColor, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, ES_AUTOVSCROLL, ES_MULTILINE, ES_WANTRETURN,
    GWL_EXSTYLE, GetClientRect, GetShellWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, HMENU, HTBOTTOM, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT,
    HTRIGHT, HWND_BOTTOM, HWND_TOPMOST, IsWindowVisible, KillTimer, LWA_ALPHA, MoveWindow,
    RegisterClassW, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SendMessageW, SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW,
    SetWindowPos, SetWindowTextW, ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE, WINDOWPOS, WM_COMMAND,
    WM_CTLCOLOREDIT, WM_DESTROY, WM_EXITSIZEMOVE, WM_GETMINMAXINFO, WM_NCHITTEST, WM_PAINT,
    WM_SETFONT, WM_SIZE, WM_TIMER, WM_WINDOWPOSCHANGING, WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN,
    WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

use crate::config::{Config, MonitorConfig, NoteConfig};
use crate::desktop::DesktopMetrics;
use crate::monitor::{HardwareMonitor, HardwareStats};
use crate::ui_state::{SavedRect, WidgetsState};

const IDC_PANEL_EDIT: usize = 2101;
const EN_CHANGE: u16 = 0x0300;
const TIMER_AUTOSAVE: usize = 9201;
const TIMER_TELEMETRY_REPAINT: usize = 9202;

// Cohesive dark obsidian palette (BGR)
const BG_HEADER: u32 = 0x001B_1612; // #12161B compact top monitor strip
const BG_BODY: u32 = 0x0021_1B17;   // #171B21 clean note area
const DIVIDER: u32 = 0x003D_322B;   // #2B323D subtle separator
const FG_TEXT: u32 = 0x00F3_EDE6;   // #E6EDF3 note text
const FG_MUTED: u32 = 0x00A3_958B;  // #8B95A3 secondary telemetry text
const ACCENT_GREEN: u32 = 0x007E_E05B;
const ACCENT_CYAN: u32 = 0x00F2_C94C;
const ACCENT_AMBER: u32 = 0x004B_B7F5;
const ACCENT_RED: u32 = 0x005B_5EF2;

#[repr(C)]
struct MinMaxInfo {
    pt_reserved: POINT,
    pt_max_size: POINT,
    pt_max_position: POINT,
    pt_min_track_size: POINT,
    pt_max_track_size: POINT,
}

struct UnifiedPanelRuntime {
    edit_hwnd: Option<HWND>,
    config_path: PathBuf,
    note_file: PathBuf,
    stats: Arc<Mutex<HardwareStats>>,
    show_monitor: bool,
    show_note: bool,
    topmost_hud: bool,
    /// Full desktop-mode height remembered when collapsing to compact Game HUD bar.
    expanded_height: i32,
    header_h: i32,
    pad_x: i32,
    pad_y: i32,
    scale: f32,
    font_main: HFONT,
    font_sub: HFONT,
    font_edit: HFONT,
    body_brush: HBRUSH,
}

thread_local! {
    static PANEL_STATE: RefCell<Option<UnifiedPanelRuntime>> = const { RefCell::new(None) };
}

/// Compact 2-in-1 Desktop Panel:
/// - Top strip: ultra-compact live FPS / GPU / CPU / RAM telemetry header (draggable).
/// - Bottom area: borderless dark sticky note (auto-saved, native IME, no white scrollbar).
/// - Game HUD toggle (`Ctrl+Alt+T`): collapses down to ONLY the compact top monitor strip,
///   becoming topmost + 100% mouse click-through while gaming.
pub struct UnifiedPanelHandle {
    pub hwnd: HWND,
}

impl UnifiedPanelHandle {
    pub fn create(
        config_path: PathBuf,
        note_cfg: &NoteConfig,
        mon_cfg: &MonitorConfig,
        metrics: &DesktopMetrics,
    ) -> Result<Self> {
        let show_monitor = mon_cfg.enabled;
        let show_note = note_cfg.enabled;

        let stats = Arc::new(Mutex::new(HardwareStats::default()));
        let refresh_ms = mon_cfg.refresh_ms.max(400);
        if show_monitor {
            let stats_bg = stats.clone();
            let enable_etw = mon_cfg.enable_etw_fps;
            std::thread::spawn(move || {
                let mut mon = HardwareMonitor::new(enable_etw);
                std::thread::sleep(Duration::from_millis(200));
                loop {
                    let sample = mon.sample();
                    if let Ok(mut guard) = stats_bg.lock() {
                        *guard = sample;
                    }
                    std::thread::sleep(Duration::from_millis(refresh_ms));
                }
            });
        }

        let note_file = Config::base_dir(&config_path).join(&note_cfg.file_name);
        if show_note && !note_file.exists() {
            let _ = std::fs::write(
                &note_file,
                "桌面便签（自动保存）\r\n- 点击直接编辑，拖动上方监控条移动，右下角改大小\r\n- Ctrl+Alt+T 切换置顶游戏 HUD · Ctrl+Alt+N 隐藏/显示\r\n",
            );
        }

        let scale = (metrics.dpi as f32 / 96.0).max(1.0);
        // Tight, compact header height (44px @ 100% DPI -> 66px @ 150% 4K DPI)
        let header_h = if show_monitor {
            (44.0 * scale) as i32
        } else {
            (22.0 * scale) as i32
        };
        let pad_x = (7.0 * scale) as i32;
        let pad_y = (5.0 * scale) as i32;

        let default_w = (348.0 * scale) as i32;
        let default_h = if show_note {
            header_h + (186.0 * scale) as i32
        } else {
            header_h
        };
        let wa = metrics.work_area;
        let default_x = wa.left + (wa.width() - default_w) / 2;
        let default_y = wa.top + (18.0 * scale) as i32;

        let saved_state = WidgetsState::load(&config_path);
        let rect = saved_state.panel_rect.unwrap_or(SavedRect {
            x: default_x,
            y: default_y,
            w: default_w,
            h: default_h,
        });
        let topmost_hud = saved_state.panel_topmost.unwrap_or(mon_cfg.topmost_hud);
        let expanded_height = rect.h.max(header_h + (80.0 * scale) as i32);
        let initial_h = if topmost_hud || !show_note {
            header_h
        } else {
            expanded_height
        };

        let opacity = mon_cfg.opacity.max(note_cfg.opacity);

        unsafe {
            let hinstance = GetModuleHandleW(None)?;
            let class_name = w!("GhostDeskPanelClass");

            let wc = WNDCLASSW {
                lpfnWndProc: Some(panel_wnd_proc),
                hInstance: hinstance.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let mut ex_style = WS_EX_TOOLWINDOW | WS_EX_LAYERED;
            if topmost_hud {
                ex_style |= WS_EX_TOPMOST | WS_EX_TRANSPARENT;
            }

            let shell_owner = GetShellWindow();
            let owner_opt = (!topmost_hud && !shell_owner.0.is_null()).then_some(shell_owner);

            let hwnd = CreateWindowExW(
                ex_style,
                class_name,
                w!("GhostDesk Panel"),
                WS_POPUP | WS_CLIPCHILDREN,
                rect.x,
                rect.y,
                rect.w,
                initial_h,
                owner_opt,
                None,
                Some(hinstance.into()),
                None,
            )
            .context("Failed to create unified GhostDesk panel window")?;

            // Native Windows 11 rounded corners + crisp dark slate border
            let corner: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &corner as *const _ as *const _,
                std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
            );
            let border_color: u32 = 0x004A_3B32;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                &border_color as *const _ as *const _,
                std::mem::size_of::<u32>() as u32,
            );

            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), opacity, LWA_ALPHA);

            let font_main = make_font((14.5 * scale) as i32, 700);
            let font_sub = make_font((10.5 * scale) as i32, 400);
            let font_edit = make_font((13.5 * scale) as i32, 400);
            let body_brush = CreateSolidBrush(COLORREF(BG_BODY));

            let edit_hwnd = if show_note {
                // Intentionally omit WS_VSCROLL to eliminate the stark white Win32 classic scrollbar.
                // ES_AUTOVSCROLL still scrolls smoothly via mouse wheel and keyboard.
                let edit_style = WINDOW_STYLE(
                    WS_CHILD.0
                        | if topmost_hud { 0 } else { WS_VISIBLE.0 }
                        | ES_MULTILINE as u32
                        | ES_AUTOVSCROLL as u32
                        | ES_WANTRETURN as u32,
                );
                let eh = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("EDIT"),
                    PCWSTR::null(),
                    edit_style,
                    pad_x,
                    header_h + pad_y,
                    (rect.w - pad_x * 2).max(40),
                    (expanded_height - header_h - pad_y * 2).max(32),
                    Some(hwnd),
                    Some(HMENU(IDC_PANEL_EDIT as *mut _)),
                    Some(hinstance.into()),
                    None,
                )
                .context("Failed to create sticky note EDIT control")?;

                let _ = SendMessageW(
                    eh,
                    WM_SETFONT,
                    Some(WPARAM(font_edit.0 as usize)),
                    Some(LPARAM(1)),
                );

                if let Ok(content) = std::fs::read_to_string(&note_file) {
                    let normalized = content.replace("\r\n", "\n").replace('\n', "\r\n");
                    let wide: Vec<u16> =
                        normalized.encode_utf16().chain(std::iter::once(0)).collect();
                    let _ = SetWindowTextW(eh, PCWSTR(wide.as_ptr()));
                }
                Some(eh)
            } else {
                None
            };

            PANEL_STATE.with(|cell| {
                *cell.borrow_mut() = Some(UnifiedPanelRuntime {
                    edit_hwnd,
                    config_path,
                    note_file,
                    stats,
                    show_monitor,
                    show_note,
                    topmost_hud,
                    expanded_height,
                    header_h,
                    pad_x,
                    pad_y,
                    scale,
                    font_main,
                    font_sub,
                    font_edit,
                    body_brush,
                });
            });

            let z = if topmost_hud {
                HWND_TOPMOST
            } else {
                HWND_BOTTOM
            };
            let _ = SetWindowPos(
                hwnd,
                Some(z),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            crate::portal_ui::report_window_rect("panel", hwnd);

            if show_monitor {
                let _ = SetTimer(
                    Some(hwnd),
                    TIMER_TELEMETRY_REPAINT,
                    refresh_ms as u32,
                    None,
                );
            }

            Ok(Self { hwnd })
        }
    }

    pub fn toggle_visible(&self) {
        unsafe {
            if IsWindowVisible(self.hwnd).as_bool() {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            } else {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                let is_topmost =
                    PANEL_STATE.with(|c| c.borrow().as_ref().is_some_and(|r| r.topmost_hud));
                let z = if is_topmost {
                    HWND_TOPMOST
                } else {
                    HWND_BOTTOM
                };
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(z),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }

    /// Toggle between:
    /// - Desktop Mode (`DESK`): full 2-in-1 Monitor + Note card pinned at desktop depth.
    /// - Game HUD Mode (`HUD`): collapses to ONLY the compact monitor strip, topmost & click-through.
    pub fn toggle_hud_mode(&self) {
        let mut wr = RECT::default();
        let _ = unsafe { GetWindowRect(self.hwnd, &mut wr) };
        let cur_w = (wr.right - wr.left).max(260);
        let cur_h = wr.bottom - wr.top;

        // Update state inside a short borrow, then release it BEFORE any Win32 call that may
        // synchronously re-enter panel_wnd_proc (SetWindowPos -> WM_WINDOWPOSCHANGING/WM_SIZE).
        let Some((topmost, target_h, edit_hwnd, config_path, expanded)) =
            PANEL_STATE.with(|cell| {
                let mut borrow = cell.borrow_mut();
                let rt = borrow.as_mut()?;
                if !rt.topmost_hud && rt.show_note && cur_h > rt.header_h + 20 {
                    rt.expanded_height = cur_h;
                }
                rt.topmost_hud = !rt.topmost_hud;
                let topmost = rt.topmost_hud;
                let target_h = if topmost || !rt.show_note {
                    rt.header_h
                } else {
                    rt.expanded_height.max(rt.header_h + 80)
                };
                Some((
                    topmost,
                    target_h,
                    rt.edit_hwnd,
                    rt.config_path.clone(),
                    rt.expanded_height,
                ))
            })
        else {
            return;
        };

        unsafe {
            if let Some(eh) = edit_hwnd {
                let _ = ShowWindow(eh, if topmost { SW_HIDE } else { SW_SHOW });
            }

            let mut ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) as u32;
            if topmost {
                ex |= WS_EX_TOPMOST.0 | WS_EX_TRANSPARENT.0;
            } else {
                ex &= !(WS_EX_TOPMOST.0 | WS_EX_TRANSPARENT.0);
            }
            let _ = SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, ex as isize);

            let z = if topmost { HWND_TOPMOST } else { HWND_BOTTOM };
            let _ = SetWindowPos(
                self.hwnd,
                Some(z),
                wr.left,
                wr.top,
                cur_w,
                target_h,
                SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
        crate::portal_ui::report_window_rect("panel", self.hwnd);

        let mut state = WidgetsState::load(&config_path);
        state.panel_topmost = Some(topmost);
        state.panel_rect = Some(SavedRect {
            x: wr.left,
            y: wr.top,
            w: cur_w,
            h: expanded,
        });
        state.save(&config_path);
    }

    pub fn destroy(&self) {
        save_note_now();
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_TELEMETRY_REPAINT);
            let _ = KillTimer(Some(self.hwnd), TIMER_AUTOSAVE);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

fn make_font(height_px: i32, weight: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -height_px.max(9),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            windows::Win32::Graphics::Gdi::OUT_DEFAULT_PRECIS,
            windows::Win32::Graphics::Gdi::CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            w!("Microsoft YaHei UI"),
        )
    }
}

fn temp_color(temp_c: f32) -> u32 {
    if temp_c >= 82.0 {
        ACCENT_RED
    } else if temp_c >= 68.0 {
        ACCENT_AMBER
    } else {
        ACCENT_GREEN
    }
}

fn fps_color(fps: u32) -> u32 {
    if fps >= 60 {
        ACCENT_GREEN
    } else if fps >= 30 {
        ACCENT_AMBER
    } else {
        ACCENT_CYAN
    }
}

fn save_note_now() {
    PANEL_STATE.with(|cell| {
        let borrow = cell.borrow();
        let Some(rt) = borrow.as_ref() else {
            return;
        };
        let Some(edit_hwnd) = rt.edit_hwnd else {
            return;
        };
        unsafe {
            let len = GetWindowTextLengthW(edit_hwnd);
            let mut buf = vec![0u16; (len.max(0) as usize) + 2];
            let copied = GetWindowTextW(edit_hwnd, &mut buf);
            let text = String::from_utf16_lossy(&buf[..copied as usize]);
            let _ = std::fs::write(&rt.note_file, text);
        }
    });
}

fn save_panel_rect(hwnd: HWND) {
    PANEL_STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(rt) = borrow.as_mut() else {
            return;
        };
        let mut r = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut r).is_ok() } {
            let w = (r.right - r.left).max(260);
            let h = r.bottom - r.top;
            if !rt.topmost_hud && rt.show_note {
                rt.expanded_height = h.max(rt.header_h + 60);
            }
            let mut state = WidgetsState::load(&rt.config_path);
            state.panel_rect = Some(SavedRect {
                x: r.left,
                y: r.top,
                w,
                h: rt.expanded_height,
            });
            state.save(&rt.config_path);
        }
    });
}

unsafe extern "system" fn panel_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_WINDOWPOSCHANGING => {
            let is_topmost =
                PANEL_STATE.with(|c| c.borrow().as_ref().is_some_and(|r| r.topmost_hud));
            let wp = lparam.0 as *mut WINDOWPOS;
            if !wp.is_null() {
                unsafe {
                    (*wp).hwndInsertAfter = if is_topmost {
                        HWND_TOPMOST
                    } else {
                        HWND_BOTTOM
                    };
                }
            }
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let mmi = lparam.0 as *mut MinMaxInfo;
            if !mmi.is_null() {
                PANEL_STATE.with(|cell| {
                    if let Some(rt) = cell.borrow().as_ref() {
                        unsafe {
                            (*mmi).pt_min_track_size.x = (270.0 * rt.scale) as i32;
                            (*mmi).pt_min_track_size.y = if rt.topmost_hud || !rt.show_note {
                                rt.header_h
                            } else {
                                rt.header_h + (56.0 * rt.scale) as i32
                            };
                        }
                    }
                });
            }
            LRESULT(0)
        }
        WM_NCHITTEST => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut wr = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut wr).is_ok() } {
                let rx = x - wr.left;
                let ry = y - wr.top;
                let w = wr.right - wr.left;
                let h = wr.bottom - wr.top;
                let grip = 8;

                let (header_h, show_note, topmost) = PANEL_STATE.with(|c| {
                    c.borrow()
                        .as_ref()
                        .map_or((48, true, false), |r| (r.header_h, r.show_note, r.topmost_hud))
                });

                if !topmost && show_note {
                    if rx >= w - grip && ry >= h - grip {
                        return LRESULT(HTBOTTOMRIGHT as isize);
                    }
                    if rx >= w - grip {
                        return LRESULT(HTRIGHT as isize);
                    }
                    if ry >= h - grip {
                        return LRESULT(HTBOTTOM as isize);
                    }
                }
                if ry <= header_h || !show_note {
                    return LRESULT(HTCAPTION as isize);
                }
            }
            LRESULT(HTCLIENT as isize)
        }
        WM_SIZE => {
            PANEL_STATE.with(|cell| {
                if let Some(rt) = cell.borrow().as_ref() {
                    if let Some(eh) = rt.edit_hwnd {
                        let mut cr = RECT::default();
                        if unsafe { GetClientRect(hwnd, &mut cr).is_ok() } {
                            let w = cr.right - cr.left;
                            let h = cr.bottom - cr.top;
                            let edit_h = (h - rt.header_h - rt.pad_y * 2).max(16);
                            let _ = unsafe {
                                MoveWindow(
                                    eh,
                                    rt.pad_x,
                                    rt.header_h + rt.pad_y,
                                    (w - rt.pad_x * 2).max(40),
                                    edit_h,
                                    true,
                                )
                            };
                        }
                    }
                }
            });
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_EXITSIZEMOVE => {
            save_panel_rect(hwnd);
            crate::portal_ui::report_window_rect("panel", hwnd);
            LRESULT(0)
        }
        WM_COMMAND => {
            let ctrl_id = (wparam.0 & 0xFFFF) as usize;
            let notif = ((wparam.0 >> 16) & 0xFFFF) as u16;
            if ctrl_id == IDC_PANEL_EDIT && notif == EN_CHANGE {
                unsafe {
                    let _ = SetTimer(Some(hwnd), TIMER_AUTOSAVE, 400, None);
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_AUTOSAVE {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_AUTOSAVE);
                }
                save_note_now();
            } else if wparam.0 == TIMER_TELEMETRY_REPAINT {
                // Only repaint the compact top monitor strip so the note EDIT never flickers.
                let hdr_h = PANEL_STATE.with(|c| c.borrow().as_ref().map_or(48, |r| r.header_h));
                let mut cr = RECT::default();
                if unsafe { GetClientRect(hwnd, &mut cr).is_ok() } {
                    cr.bottom = hdr_h + 1;
                    unsafe {
                        let _ = InvalidateRect(Some(hwnd), Some(&cr), false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut _);
            PANEL_STATE.with(|cell| {
                if let Some(rt) = cell.borrow().as_ref() {
                    unsafe {
                        SetTextColor(hdc, COLORREF(FG_TEXT));
                        SetBkColor(hdc, COLORREF(BG_BODY));
                    }
                    LRESULT(rt.body_brush.0 as isize)
                } else {
                    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
                }
            })
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            PANEL_STATE.with(|cell| {
                if let Some(rt) = cell.borrow().as_ref() {
                    let stats = rt.stats.lock().map(|g| g.clone()).unwrap_or_default();
                    unsafe { paint_panel(hdc, hwnd, rt, &stats) };
                }
            });
            unsafe {
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            save_note_now();
            PANEL_STATE.with(|cell| {
                if let Some(rt) = cell.borrow_mut().take() {
                    unsafe {
                        let _ = DeleteObject(rt.font_main.into());
                        let _ = DeleteObject(rt.font_sub.into());
                        let _ = DeleteObject(rt.font_edit.into());
                        let _ = DeleteObject(rt.body_brush.into());
                    }
                }
            });
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe fn paint_panel(hdc: HDC, hwnd: HWND, rt: &UnifiedPanelRuntime, s: &HardwareStats) {
    let mut cr = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut cr) };
    let w = (cr.right - cr.left).max(1);
    let h = (cr.bottom - cr.top).max(1);

    // Paint note body margins cleanly with BG_BODY (WS_CLIPCHILDREN keeps EDIT untouched).
    if h > rt.header_h {
        let body_rc = RECT {
            left: 0,
            top: rt.header_h,
            right: w,
            bottom: h,
        };
        unsafe { FillRect(hdc, &body_rc, rt.body_brush) };
    }

    // Double-buffered paint for the compact top monitor strip (zero flicker).
    let hdr_h = rt.header_h.min(h).max(1);
    let mem_dc = unsafe { CreateCompatibleDC(Some(hdc)) };
    let bmp = unsafe { CreateCompatibleBitmap(hdc, w, hdr_h) };
    let old_bmp = unsafe { SelectObject(mem_dc, bmp.into()) };

    let hdr_rc = RECT {
        left: 0,
        top: 0,
        right: w,
        bottom: hdr_h,
    };
    let hdr_brush = unsafe { CreateSolidBrush(COLORREF(BG_HEADER)) };
    unsafe { FillRect(mem_dc, &hdr_rc, hdr_brush) };
    let _ = unsafe { DeleteObject(hdr_brush.into()) };

    unsafe { SetBkMode(mem_dc, TRANSPARENT) };

    if rt.show_monitor {
        let pad = (7.0 * rt.scale) as i32;
        let col1_w = (w as f32 * 0.26) as i32;
        let col2_w = (w as f32 * 0.41) as i32;
        let x1 = 0;
        let x2 = col1_w;
        let x3 = col1_w + col2_w;

        // Subtle column dividers
        let pen = unsafe { CreatePen(PS_SOLID, 1, COLORREF(DIVIDER)) };
        let old_pen = unsafe { SelectObject(mem_dc, pen.into()) };
        let mut prev = POINT::default();
        let v_inset = (6.0 * rt.scale) as i32;
        unsafe {
            let _ = MoveToEx(mem_dc, x2, v_inset, Some(&mut prev));
            let _ = LineTo(mem_dc, x2, hdr_h - v_inset);
            let _ = MoveToEx(mem_dc, x3, v_inset, Some(&mut prev));
            let _ = LineTo(mem_dc, x3, hdr_h - v_inset);
            if !rt.topmost_hud && rt.show_note {
                let _ = MoveToEx(mem_dc, 0, hdr_h - 1, Some(&mut prev));
                let _ = LineTo(mem_dc, w, hdr_h - 1);
            }
            SelectObject(mem_dc, old_pen);
            let _ = DeleteObject(pen.into());
        }

        // Tight vertical bands: zero wasted gap between top row and sub row.
        let top_pad = (3.0 * rt.scale) as i32;
        let row1_bottom = (23.0 * rt.scale) as i32;
        let row2_top = (22.0 * rt.scale) as i32;
        let row2_bottom = hdr_h - (3.0 * rt.scale) as i32;

        // Col 1: FPS
        let (fps_text, fps_col, fps_sub) = if let Some(fps) = s.fps {
            let sub = s
                .fps_process
                .as_deref()
                .map(|p| p.trim_end_matches(".exe").to_string())
                .unwrap_or_else(|| "DXGI".to_string());
            (format!("{fps} FPS"), fps_color(fps), sub)
        } else if s.fps_needs_admin {
            ("-- FPS".to_string(), FG_MUTED, "需管理员".to_string())
        } else {
            ("-- FPS".to_string(), FG_MUTED, "待机".to_string())
        };

        unsafe {
            draw_text(
                mem_dc,
                rt.font_main,
                fps_col,
                &fps_text,
                RECT {
                    left: x1 + pad,
                    top: top_pad,
                    right: x2 - (4.0 * rt.scale) as i32,
                    bottom: row1_bottom,
                },
                DT_LEFT,
            );
            draw_text(
                mem_dc,
                rt.font_sub,
                FG_MUTED,
                &fps_sub,
                RECT {
                    left: x1 + pad,
                    top: row2_top,
                    right: x2 - (4.0 * rt.scale) as i32,
                    bottom: row2_bottom,
                },
                DT_LEFT,
            );
        }

        // Col 2: GPU
        let gpu_line1 = match (s.gpu_percent, s.gpu_temp_c) {
            (Some(u), Some(t)) => format!("GPU {u}% {t}°C"),
            (Some(u), None) => format!("GPU {u}%"),
            (None, Some(t)) => format!("GPU {t}°C"),
            _ => "GPU --".to_string(),
        };
        let gpu_col = s
            .gpu_temp_c
            .map(|t| temp_color(t as f32))
            .unwrap_or(FG_TEXT);
        let gpu_sub = match (s.gpu_vram_used_gb, s.gpu_vram_total_gb, s.gpu_power_w) {
            (Some(u), Some(t), Some(p)) => format!("{u:.1}/{t:.0}G · {p:.0}W"),
            (Some(u), Some(t), None) => format!("{u:.1}/{t:.0}G"),
            _ => s.gpu_name.clone().unwrap_or_else(|| "NVML".to_string()),
        };

        unsafe {
            draw_text(
                mem_dc,
                rt.font_main,
                gpu_col,
                &gpu_line1,
                RECT {
                    left: x2 + pad,
                    top: top_pad,
                    right: x3 - (4.0 * rt.scale) as i32,
                    bottom: row1_bottom,
                },
                DT_LEFT,
            );
            draw_text(
                mem_dc,
                rt.font_sub,
                FG_MUTED,
                &gpu_sub,
                RECT {
                    left: x2 + pad,
                    top: row2_top,
                    right: x3 - (4.0 * rt.scale) as i32,
                    bottom: row2_bottom,
                },
                DT_LEFT,
            );
        }

        // Col 3: CPU + RAM + compact mode badge
        let cpu_line1 = if let Some(t) = s.cpu_temp_c {
            format!("CPU {:.0}% {:.0}°C", s.cpu_percent, t)
        } else {
            format!("CPU {:.0}%", s.cpu_percent)
        };
        let cpu_col = s.cpu_temp_c.map(temp_color).unwrap_or(ACCENT_CYAN);
        let ram_sub = if s.ram_total_gb > 0.0 {
            format!("{:.1}/{:.0}G", s.ram_used_gb, s.ram_total_gb)
        } else {
            "RAM --".to_string()
        };
        let badge_w = (32.0 * rt.scale) as i32;

        unsafe {
            draw_text(
                mem_dc,
                rt.font_main,
                cpu_col,
                &cpu_line1,
                RECT {
                    left: x3 + pad,
                    top: top_pad,
                    right: w - pad,
                    bottom: row1_bottom,
                },
                DT_LEFT,
            );
            draw_text(
                mem_dc,
                rt.font_sub,
                FG_MUTED,
                &ram_sub,
                RECT {
                    left: x3 + pad,
                    top: row2_top,
                    right: w - badge_w - (4.0 * rt.scale) as i32,
                    bottom: row2_bottom,
                },
                DT_LEFT,
            );

            let badge = if rt.topmost_hud { "HUD" } else { "DESK" };
            let badge_col = if rt.topmost_hud { ACCENT_CYAN } else { FG_MUTED };
            draw_text(
                mem_dc,
                rt.font_sub,
                badge_col,
                badge,
                RECT {
                    left: w - badge_w - pad,
                    top: row2_top,
                    right: w - pad,
                    bottom: row2_bottom,
                },
                DT_RIGHT,
            );
        }
    } else {
        // Minimal drag grip if monitor is disabled and only sticky note is enabled.
        unsafe {
            draw_text(
                mem_dc,
                rt.font_sub,
                FG_MUTED,
                "便签",
                RECT {
                    left: rt.pad_x,
                    top: 0,
                    right: w - rt.pad_x,
                    bottom: hdr_h,
                },
                DT_LEFT,
            );
        }
    }

    unsafe {
        let _ = BitBlt(hdc, 0, 0, w, hdr_h, Some(mem_dc), 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem_dc);
    }
}

unsafe fn draw_text(
    hdc: HDC,
    font: HFONT,
    color: u32,
    text: &str,
    mut rect: RECT,
    align: DRAW_TEXT_FORMAT,
) {
    let old = unsafe { SelectObject(hdc, font.into()) };
    unsafe {
        SetTextColor(hdc, COLORREF(color));
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        DrawTextW(
            hdc,
            &mut wide,
            &mut rect,
            align | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        SelectObject(hdc, old);
    }
}
