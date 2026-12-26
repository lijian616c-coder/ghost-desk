//! Desktop Folder Portals: borderless, sidebar-free embedded File Explorer views pinned to the
//! desktop, each permanently pointing at a configured folder.
//!
//! Built on the official `IExplorerBrowser` COM control (the same view used by File Explorer),
//! hosted inside a native Win32 popup owned by the desktop shell window:
//! - No navigation pane, ribbon, command bar or status bar (`EBO_SHOWFRAMES` intentionally off).
//! - Compact dark header: Back / Up / Home buttons + editable address bar + portal name.
//! - Full native file operations (open, drag & drop, rename F2, Delete, Ctrl+C/V, context menu).
//! - Pinned at desktop depth (stays below normal windows, survives Win+D), draggable & resizable,
//!   bounds persisted per portal. Hot-reloaded whenever `ghost-desk.toml` changes.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH,
    DRAW_TEXT_FORMAT, DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE,
    DT_VCENTER, DeleteObject, DrawTextW, EndPaint, FF_DONTCARE, FillRect, GetDC,
    GetTextExtentPoint32W, HBRUSH, HDC, HFONT, PAINTSTRUCT, ReleaseDC, SelectObject, SetBkColor,
    SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus, VK_ESCAPE, VK_RETURN};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    DefSubclassProc, EBO_NOBORDER, ExplorerBrowser, FOLDERSETTINGS, FVM_DETAILS, FVM_ICON,
    FVM_LIST, FVM_THUMBNAIL, FVM_TILE, FWF_NOWEBVIEW, IExplorerBrowser, IFolderView,
    IPersistFolder2, IShellView, SBSP_ABSOLUTE, SBSP_NAVIGATEBACK, SBSP_PARENT,
    SIGDN_DESKTOPABSOLUTEEDITING, SHGetNameFromIDList, SHParseDisplayName, SetWindowSubclass,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, ES_AUTOHSCROLL, GWLP_USERDATA, GetClientRect,
    GetShellWindow, GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    HMENU, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTLEFT, HTRIGHT, HTTOP,
    HTTOPLEFT, HTTOPRIGHT, HWND_BOTTOM, IDC_ARROW, IsChild, IsWindowVisible, KillTimer,
    LoadCursorW, MSG, MoveWindow, PostMessageW, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SendMessageW, SetTimer, SetWindowLongPtrW,
    SetWindowPos, SetWindowTextW, ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE, WINDOWPOS, WM_APP,
    WM_CHAR, WM_CTLCOLOREDIT, WM_DESTROY, WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_GETMINMAXINFO,
    WM_KEYDOWN, WM_KEYFIRST, WM_KEYLAST, WM_LBUTTONUP, WM_NCDESTROY, WM_NCHITTEST, WM_PAINT,
    WM_SETFONT, WM_SIZE, WM_TIMER, WM_WINDOWPOSCHANGING, WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN,
    WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
};
use windows::core::{HSTRING, Interface, PCWSTR, w};

use crate::config::{Config, PortalConfig, PortalView};
use crate::desktop::{DesktopMetrics, Rect};
use crate::layout::set_reserved_rect;
use crate::ui_state::{SavedRect, WidgetsState};

const WM_PORTAL_GO: u32 = WM_APP + 41;
const WM_PORTAL_ESC: u32 = WM_APP + 42;
const TIMER_ADDR_POLL: usize = 9401;
const IDC_ADDR_EDIT: usize = 2201;
const EM_SETMARGINS: u32 = 0x00D3;

// Dark header palette (BGR) — consistent with the monitor/note panel.
const BG_HEADER: u32 = 0x001B_1612; // #12161B
const BG_EDIT: u32 = 0x002C_241E; // #1E242C
const FG_TEXT: u32 = 0x00F3_EDE6; // #E6EDF3
const FG_BTN: u32 = 0x00C9_BDB2; // #B2BDC9
const FG_ACCENT: u32 = 0x00F2_C94C; // #4CC9F2

const BUTTONS: [&str; 3] = ["\u{E72B}", "\u{E74A}", "\u{E80F}"]; // Segoe MDL2: Back / Up / Home

#[repr(C)]
struct MinMaxInfo {
    pt_reserved: windows::Win32::Foundation::POINT,
    pt_max_size: windows::Win32::Foundation::POINT,
    pt_max_position: windows::Win32::Foundation::POINT,
    pt_min_track_size: windows::Win32::Foundation::POINT,
    pt_max_track_size: windows::Win32::Foundation::POINT,
}

struct PortalState {
    name: String,
    home_path: String,
    config_path: PathBuf,
    edit: Cell<HWND>,
    /// Parent-painted rounded address box (the EDIT sits vertically centered inside it).
    addr_box: Cell<RECT>,
    edit_line_h: i32,
    browser: RefCell<Option<IExplorerBrowser>>,
    last_path: RefCell<String>,
    header_h: i32,
    border: i32,
    btn_w: i32,
    name_w: i32,
    edit_font_px: i32,
    scale: f32,
    font_btn: HFONT,
    font_name: HFONT,
    font_edit: HFONT,
    hdr_brush: HBRUSH,
    edit_brush: HBRUSH,
}

fn reserved_key(name: &str) -> String {
    format!("portal:{name}")
}

fn state_of(hwnd: HWND) -> Option<&'static PortalState> {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const PortalState;
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { &*ptr })
    }
}

fn browser_of(st: &PortalState) -> Option<IExplorerBrowser> {
    // Clone (AddRef) and release the RefCell borrow before calling into COM (re-entrancy safe).
    st.browser.borrow().clone()
}

fn make_font(height_px: i32, weight: i32, face: PCWSTR) -> HFONT {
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
            face,
        )
    }
}

fn view_mode(view: PortalView) -> u32 {
    let m = match view {
        PortalView::Details => FVM_DETAILS,
        PortalView::Icons => FVM_ICON,
        PortalView::List => FVM_LIST,
        PortalView::Tiles => FVM_TILE,
        PortalView::Thumbnails => FVM_THUMBNAIL,
    };
    m.0 as u32
}

fn measure_text(font: HFONT, text: &str) -> i32 {
    if text.is_empty() {
        return 0;
    }
    unsafe {
        let hdc = GetDC(None);
        let old = SelectObject(hdc, font.into());
        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut sz = SIZE::default();
        let _ = GetTextExtentPoint32W(hdc, &wide, &mut sz);
        SelectObject(hdc, old);
        ReleaseDC(None, hdc);
        sz.cx
    }
}

fn measure_text_h(font: HFONT) -> i32 {
    unsafe {
        let hdc = GetDC(None);
        let old = SelectObject(hdc, font.into());
        let wide: Vec<u16> = "Ag工".encode_utf16().collect();
        let mut sz = SIZE::default();
        let _ = GetTextExtentPoint32W(hdc, &wide, &mut sz);
        SelectObject(hdc, old);
        ReleaseDC(None, hdc);
        sz.cy
    }
}

/// Navigate an explorer browser to an absolute filesystem path or shell parsing name.
fn navigate_to(eb: &IExplorerBrowser, path: &str) -> Result<()> {
    let target = path.trim().trim_matches('"');
    if target.is_empty() {
        anyhow::bail!("empty path");
    }
    unsafe {
        let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        SHParseDisplayName(
            &HSTRING::from(target),
            None::<&windows::Win32::System::Com::IBindCtx>,
            &mut pidl,
            0,
            None,
        )
        .with_context(|| format!("无法解析路径: {target}"))?;
        let res = eb.BrowseToIDList(pidl, SBSP_ABSOLUTE);
        CoTaskMemFree(Some(pidl as *const _));
        res.context("BrowseToIDList failed")
    }
}

/// Read the folder currently displayed by the embedded browser.
fn current_location(eb: &IExplorerBrowser) -> Option<String> {
    unsafe {
        let fv: IFolderView = eb.GetCurrentView().ok()?;
        let pf: IPersistFolder2 = fv.GetFolder().ok()?;
        let pidl = pf.GetCurFolder().ok()?;
        if pidl.is_null() {
            return None;
        }
        let name = SHGetNameFromIDList(pidl, SIGDN_DESKTOPABSOLUTEEDITING).ok();
        CoTaskMemFree(Some(pidl as *const _));
        let pw = name?;
        let s = pw.to_string().ok();
        CoTaskMemFree(Some(pw.0 as *const _));
        s
    }
}

fn set_edit_text(edit: HWND, text: &str) {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = SetWindowTextW(edit, PCWSTR(wide.as_ptr()));
    }
}

fn get_edit_text(edit: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(edit).max(0) as usize;
        let mut buf = vec![0u16; len + 2];
        let n = GetWindowTextW(edit, &mut buf);
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }
}

fn report_reserved(name: &str, hwnd: HWND) {
    let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
    let mut r = RECT::default();
    if visible && unsafe { GetWindowRect(hwnd, &mut r).is_ok() } {
        set_reserved_rect(
            &reserved_key(name),
            Some(Rect {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            }),
        );
    } else {
        set_reserved_rect(&reserved_key(name), None);
    }
}

/// Report any GhostDesk window's on-screen bounds so desktop icon layout avoids covering it.
pub fn report_window_rect(key: &str, hwnd: HWND) {
    let mut r = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut r).is_ok() } {
        set_reserved_rect(
            key,
            Some(Rect {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            }),
        );
    }
}

fn layout_children(hwnd: HWND) {
    let Some(st) = state_of(hwnd) else {
        return;
    };
    let mut cr = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut cr).is_err() } {
        return;
    }
    let w = cr.right - cr.left;
    let h = cr.bottom - cr.top;
    let gap = (4.0 * st.scale) as i32;

    let edit_x = st.border + st.btn_w * BUTTONS.len() as i32 + gap;
    let name_area = if st.name_w > 0 { st.name_w + gap * 2 } else { gap };
    let box_w = (w - edit_x - st.border - name_area).max(40);
    let box_h = (st.edit_font_px as f32 + 10.0 * st.scale) as i32;
    let box_y = ((st.header_h - box_h) / 2).max(1);
    st.addr_box.set(RECT {
        left: edit_x,
        top: box_y,
        right: edit_x + box_w,
        bottom: box_y + box_h,
    });
    let inner_pad = (6.0 * st.scale) as i32;
    let line_h = st.edit_line_h.min(box_h - 2);
    let edit_y = box_y + (box_h - line_h) / 2;

    unsafe {
        let _ = MoveWindow(
            st.edit.get(),
            edit_x + inner_pad,
            edit_y,
            (box_w - inner_pad * 2).max(20),
            line_h,
            true,
        );
        let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(hwnd), None, false);
    }

    if let Some(eb) = browser_of(st) {
        let rc = RECT {
            left: st.border,
            top: st.header_h,
            right: (w - st.border).max(st.border + 10),
            bottom: (h - st.border).max(st.header_h + 10),
        };
        unsafe {
            let _ = eb.SetRect(None, rc);
        }
    }
}

fn save_portal_rect(hwnd: HWND) {
    let Some(st) = state_of(hwnd) else {
        return;
    };
    let mut r = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut r).is_ok() } {
        let mut state = WidgetsState::load(&st.config_path);
        state.portal_rects.insert(
            st.name.clone(),
            SavedRect {
                x: r.left,
                y: r.top,
                w: r.right - r.left,
                h: r.bottom - r.top,
            },
        );
        state.save(&st.config_path);
    }
    report_reserved(&st.name, hwnd);
}

fn handle_button(hwnd: HWND, idx: usize) {
    let Some(st) = state_of(hwnd) else {
        return;
    };
    let Some(eb) = browser_of(st) else {
        return;
    };
    unsafe {
        match idx {
            0 => {
                let _ = eb.BrowseToIDList(std::ptr::null(), SBSP_NAVIGATEBACK);
            }
            1 => {
                let _ = eb.BrowseToIDList(std::ptr::null(), SBSP_PARENT);
            }
            _ => {
                let _ = navigate_to(&eb, &st.home_path);
            }
        }
    }
    poll_location(hwnd, true);
}

fn poll_location(hwnd: HWND, force: bool) {
    let Some(st) = state_of(hwnd) else {
        return;
    };
    let edit = st.edit.get();
    if !force && unsafe { GetFocus() } == edit {
        return; // never overwrite while the user is typing in the address bar
    }
    let Some(eb) = browser_of(st) else {
        return;
    };
    if let Some(loc) = current_location(&eb) {
        let changed = *st.last_path.borrow() != loc;
        if changed || force {
            *st.last_path.borrow_mut() = loc.clone();
            set_edit_text(edit, &loc);
        }
    }
}

unsafe extern "system" fn address_edit_subclass(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    parent: usize,
) -> LRESULT {
    match msg {
        WM_KEYDOWN if wparam.0 == VK_RETURN.0 as usize => {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(parent as *mut _)),
                    WM_PORTAL_GO,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 == VK_ESCAPE.0 as usize => {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(parent as *mut _)),
                    WM_PORTAL_ESC,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
            LRESULT(0)
        }
        // Swallow Enter/Esc characters to avoid the default "ding".
        WM_CHAR if wparam.0 == 0x0D || wparam.0 == 0x1B => LRESULT(0),
        _ => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn portal_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_WINDOWPOSCHANGING => {
            // Stay pinned at desktop depth, beneath every normal application window.
            let wp = lparam.0 as *mut WINDOWPOS;
            if !wp.is_null() && state_of(hwnd).is_some() {
                unsafe {
                    (*wp).hwndInsertAfter = HWND_BOTTOM;
                }
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_GETMINMAXINFO => {
            let mmi = lparam.0 as *mut MinMaxInfo;
            if let (false, Some(st)) = (mmi.is_null(), state_of(hwnd)) {
                unsafe {
                    (*mmi).pt_min_track_size.x = (240.0 * st.scale) as i32;
                    (*mmi).pt_min_track_size.y = st.header_h + (90.0 * st.scale) as i32;
                }
            }
            LRESULT(0)
        }
        WM_NCHITTEST => {
            let Some(st) = state_of(hwnd) else {
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            };
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut wr = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut wr).is_err() } {
                return LRESULT(HTCLIENT as isize);
            }
            let rx = x - wr.left;
            let ry = y - wr.top;
            let w = wr.right - wr.left;
            let h = wr.bottom - wr.top;
            let g = st.border.max(5);

            let left = rx < g;
            let right = rx >= w - g;
            let top = ry < g.min(4);
            let bottom = ry >= h - g;
            let code = match (left, right, top, bottom) {
                (true, _, true, _) => HTTOPLEFT,
                (_, true, true, _) => HTTOPRIGHT,
                (true, _, _, true) => HTBOTTOMLEFT,
                (_, true, _, true) => HTBOTTOMRIGHT,
                (true, _, _, _) => HTLEFT,
                (_, true, _, _) => HTRIGHT,
                (_, _, true, _) => HTTOP,
                (_, _, _, true) => HTBOTTOM,
                _ => {
                    if ry < st.header_h {
                        let btn_end = st.border + st.btn_w * BUTTONS.len() as i32;
                        if rx >= st.border && rx < btn_end {
                            HTCLIENT
                        } else {
                            HTCAPTION
                        }
                    } else {
                        HTCLIENT
                    }
                }
            };
            LRESULT(code as isize)
        }
        WM_LBUTTONUP => {
            if let Some(st) = state_of(hwnd) {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                if y < st.header_h && x >= st.border {
                    let idx = ((x - st.border) / st.btn_w.max(1)) as usize;
                    if idx < BUTTONS.len() {
                        handle_button(hwnd, idx);
                    }
                }
            }
            LRESULT(0)
        }
        WM_SIZE => {
            layout_children(hwnd);
            LRESULT(0)
        }
        WM_EXITSIZEMOVE => {
            save_portal_rect(hwnd);
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_ADDR_POLL {
                poll_location(hwnd, false);
            }
            LRESULT(0)
        }
        WM_PORTAL_GO => {
            if let Some(st) = state_of(hwnd) {
                let typed = get_edit_text(st.edit.get());
                if let Some(eb) = browser_of(st) {
                    match navigate_to(&eb, &typed) {
                        Ok(()) => {
                            unsafe {
                                let _ = SetFocus(Some(hwnd));
                            }
                            poll_location(hwnd, true);
                        }
                        Err(_) => {
                            // Restore the real location on invalid input.
                            let last = st.last_path.borrow().clone();
                            set_edit_text(st.edit.get(), &last);
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_PORTAL_ESC => {
            if let Some(st) = state_of(hwnd) {
                let last = st.last_path.borrow().clone();
                set_edit_text(st.edit.get(), &last);
                unsafe {
                    let _ = SetFocus(Some(hwnd));
                }
            }
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            if let Some(st) = state_of(hwnd) {
                let hdc = HDC(wparam.0 as *mut _);
                unsafe {
                    SetTextColor(hdc, COLORREF(FG_TEXT));
                    SetBkColor(hdc, COLORREF(BG_EDIT));
                }
                return LRESULT(st.edit_brush.0 as isize);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            if let Some(st) = state_of(hwnd) {
                unsafe { paint_portal(hdc, hwnd, st) };
            }
            unsafe {
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            if let Some(st) = state_of(hwnd) {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_ADDR_POLL);
                }
                let eb = st.browser.borrow_mut().take();
                if let Some(eb) = eb {
                    unsafe {
                        let _ = eb.Destroy();
                    }
                }
                set_reserved_rect(&reserved_key(&st.name), None);
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut PortalState;
            if !ptr.is_null() {
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    let st = Box::from_raw(ptr);
                    let _ = DeleteObject(st.font_btn.into());
                    let _ = DeleteObject(st.font_name.into());
                    let _ = DeleteObject(st.font_edit.into());
                    let _ = DeleteObject(st.hdr_brush.into());
                    let _ = DeleteObject(st.edit_brush.into());
                    drop(st);
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe fn paint_portal(hdc: HDC, hwnd: HWND, st: &PortalState) {
    let mut cr = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut cr) };
    unsafe {
        // Whole frame (header + thin border); the explorer view child is clipped out.
        FillRect(hdc, &cr, st.hdr_brush);
        SetBkMode(hdc, TRANSPARENT);
        // Rounded address box behind the borderless EDIT.
        let b = st.addr_box.get();
        if b.right > b.left {
            let old_brush = SelectObject(hdc, st.edit_brush.into());
            let old_pen = SelectObject(
                hdc,
                windows::Win32::Graphics::Gdi::GetStockObject(windows::Win32::Graphics::Gdi::NULL_PEN),
            );
            let r = (8.0 * st.scale) as i32;
            let _ = windows::Win32::Graphics::Gdi::RoundRect(hdc, b.left, b.top, b.right, b.bottom, r, r);
            SelectObject(hdc, old_pen);
            SelectObject(hdc, old_brush);
        }
    }

    for (i, glyph) in BUTTONS.iter().enumerate() {
        let left = st.border + st.btn_w * i as i32;
        let rc = RECT {
            left,
            top: 0,
            right: left + st.btn_w,
            bottom: st.header_h,
        };
        unsafe { draw_text(hdc, st.font_btn, FG_BTN, glyph, rc, DT_CENTER) };
    }

    if st.name_w > 0 {
        let gap = (4.0 * st.scale) as i32;
        let rc = RECT {
            left: cr.right - st.border - st.name_w - gap,
            top: 0,
            right: cr.right - st.border - gap,
            bottom: st.header_h,
        };
        unsafe { draw_text(hdc, st.font_name, FG_ACCENT, &st.name, rc, DT_RIGHT) };
    }
}

unsafe fn draw_text(hdc: HDC, font: HFONT, color: u32, text: &str, mut rc: RECT, align: DRAW_TEXT_FORMAT) {
    let old = unsafe { SelectObject(hdc, font.into()) };
    unsafe {
        SetTextColor(hdc, COLORREF(color));
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        DrawTextW(
            hdc,
            &mut wide,
            &mut rc,
            align | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        SelectObject(hdc, old);
    }
}

fn create_portal(
    config_path: &Path,
    spec: &PortalConfig,
    index: usize,
    metrics: &DesktopMetrics,
) -> Result<HWND> {
    let scale = (metrics.dpi as f32 / 96.0).max(1.0);
    let header_h = (30.0 * scale) as i32;
    let border = (4.0 * scale) as i32;
    let btn_w = (26.0 * scale) as i32;
    let edit_font_px = (12.5 * scale) as i32;

    let font_btn = make_font((12.0 * scale) as i32, 400, w!("Segoe MDL2 Assets"));
    let font_name = make_font((12.0 * scale) as i32, 700, w!("Microsoft YaHei UI"));
    let font_edit = make_font(edit_font_px, 400, w!("Microsoft YaHei UI"));
    let edit_line_h = {
        let probe = measure_text_h(font_edit);
        if probe > 0 { probe + 2 } else { (edit_font_px as f32 * 1.45) as i32 }
    };
    let name_w = if spec.name.trim().is_empty() {
        0
    } else {
        measure_text(font_name, spec.name.trim()).min((160.0 * scale) as i32)
    };

    let saved = WidgetsState::load(config_path)
        .portal_rects
        .get(&spec.name)
        .copied();
    let wa = metrics.work_area;
    let def_w = (540.0 * scale) as i32;
    let def_h = (360.0 * scale) as i32;
    let cascade = (36.0 * scale) as i32 * index as i32;
    let rect = saved.unwrap_or(SavedRect {
        x: wa.left + (wa.width() - def_w) / 2 + cascade,
        y: wa.top + (wa.height() - def_h) / 2 + cascade,
        w: def_w,
        h: def_h,
    });

    unsafe {
        let hinstance = GetModuleHandleW(None)?;
        let class_name = w!("GhostDeskPortalClass");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(portal_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let shell_owner = GetShellWindow();
        let owner = (!shell_owner.0.is_null()).then_some(shell_owner);
        let title = HSTRING::from(format!("GhostDesk Portal - {}", spec.name));

        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name,
            &title,
            WS_POPUP | WS_CLIPCHILDREN,
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            owner,
            None,
            Some(hinstance.into()),
            None,
        )
        .context("Failed to create folder portal window")?;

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

        let state = Box::new(PortalState {
            name: spec.name.clone(),
            home_path: spec.path.clone(),
            config_path: config_path.to_path_buf(),
            edit: Cell::new(HWND::default()),
            addr_box: Cell::new(RECT::default()),
            edit_line_h,
            browser: RefCell::new(None),
            last_path: RefCell::new(String::new()),
            header_h,
            border,
            btn_w,
            name_w,
            edit_font_px,
            scale,
            font_btn,
            font_name,
            font_edit,
            hdr_brush: CreateSolidBrush(COLORREF(BG_HEADER)),
            edit_brush: CreateSolidBrush(COLORREF(BG_EDIT)),
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
        let st = state_of(hwnd).context("portal state missing")?;

        // Address bar.
        let edit = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            PCWSTR::null(),
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | ES_AUTOHSCROLL as u32),
            0,
            0,
            10,
            10,
            Some(hwnd),
            Some(HMENU(IDC_ADDR_EDIT as *mut _)),
            Some(hinstance.into()),
            None,
        )
        .context("Failed to create portal address bar")?;
        let _ = SendMessageW(edit, WM_SETFONT, Some(WPARAM(font_edit.0 as usize)), Some(LPARAM(1)));
        let margin = (6.0 * scale) as isize;
        let _ = SendMessageW(
            edit,
            EM_SETMARGINS,
            Some(WPARAM(0x1 | 0x2)),
            Some(LPARAM(margin | (margin << 16))),
        );
        let _ = SetWindowSubclass(edit, Some(address_edit_subclass), 1, hwnd.0 as usize);
        st.edit.set(edit);

        // Embedded File Explorer view: no navigation pane / ribbon / status bar.
        let eb: IExplorerBrowser = CoCreateInstance(&ExplorerBrowser, None, CLSCTX_INPROC_SERVER)
            .context("Failed to create IExplorerBrowser")?;
        let fs = FOLDERSETTINGS {
            ViewMode: view_mode(spec.view),
            fFlags: FWF_NOWEBVIEW.0 as u32,
        };
        let initial = RECT {
            left: border,
            top: header_h,
            right: rect.w - border,
            bottom: rect.h - border,
        };
        eb.Initialize(hwnd, &initial, Some(&fs))
            .context("IExplorerBrowser::Initialize failed")?;
        let _ = eb.SetOptions(EBO_NOBORDER);
        *st.browser.borrow_mut() = Some(eb.clone());

        if navigate_to(&eb, &spec.path).is_err() {
            set_edit_text(edit, &format!("路径不存在: {}", spec.path));
        }

        layout_children(hwnd);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_BOTTOM),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetTimer(Some(hwnd), TIMER_ADDR_POLL, 400, None);
        poll_location(hwnd, true);
        report_reserved(&spec.name, hwnd);

        Ok(hwnd)
    }
}

// ---------------------------------------------------------------------------
// Portal manager (UI thread only)
// ---------------------------------------------------------------------------

struct PortalManager {
    config_path: PathBuf,
    metrics: DesktopMetrics,
    portals: Vec<(PortalConfig, HWND)>,
    last_mtime: Option<SystemTime>,
    hidden: bool,
}

thread_local! {
    static MANAGER: RefCell<Option<PortalManager>> = const { RefCell::new(None) };
    static PORTAL_HWNDS: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
}

fn with_manager<R>(f: impl FnOnce(&mut PortalManager) -> R) -> Option<R> {
    // Take the manager out so window creation/destruction can never re-borrow the RefCell.
    let mut mgr = MANAGER.with(|c| c.borrow_mut().take())?;
    let r = f(&mut mgr);
    let hwnds: Vec<HWND> = mgr.portals.iter().map(|(_, h)| *h).collect();
    PORTAL_HWNDS.with(|c| *c.borrow_mut() = hwnds);
    MANAGER.with(|c| *c.borrow_mut() = Some(mgr));
    Some(r)
}

fn config_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

impl PortalManager {
    fn sync(&mut self) {
        self.last_mtime = config_mtime(&self.config_path);
        let desired = Config::load_or_default(&self.config_path)
            .map(|c| c.portals)
            .unwrap_or_default();

        // Destroy portals removed or changed in config.
        let mut keep = Vec::new();
        for (spec, hwnd) in self.portals.drain(..) {
            if desired.contains(&spec) {
                keep.push((spec, hwnd));
            } else {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
        self.portals = keep;

        // Create newly added portals.
        for (idx, spec) in desired.iter().enumerate() {
            if spec.path.trim().is_empty() || self.portals.iter().any(|(s, _)| s == spec) {
                continue;
            }
            let created = create_portal(&self.config_path, spec, idx, &self.metrics);
            if let Err(err) = &created {
                eprintln!("[ghost-desk] portal '{}' failed: {err:#}", spec.name);
            }
            if let Ok(hwnd) = created {
                if self.hidden {
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    set_reserved_rect(&reserved_key(&spec.name), None);
                }
                self.portals.push((spec.clone(), hwnd));
            }
        }
    }
}

/// Create all configured portals (call once on the UI thread after COM/OLE init).
pub fn init_portals(config_path: PathBuf, metrics: DesktopMetrics) {
    MANAGER.with(|c| {
        *c.borrow_mut() = Some(PortalManager {
            config_path,
            metrics,
            portals: Vec::new(),
            last_mtime: None,
            hidden: false,
        })
    });
    with_manager(|m| m.sync());
}

/// Hot-reload portals if `ghost-desk.toml` changed on disk.
pub fn reload_if_config_changed() {
    with_manager(|m| {
        let mt = config_mtime(&m.config_path);
        if mt != m.last_mtime {
            m.sync();
        }
    });
}

/// Show / hide all folder portals.
pub fn toggle_portals() {
    with_manager(|m| {
        m.hidden = !m.hidden;
        for (spec, hwnd) in &m.portals {
            unsafe {
                let _ = ShowWindow(*hwnd, if m.hidden { SW_HIDE } else { SW_SHOWNOACTIVATE });
            }
            report_reserved(&spec.name, *hwnd);
        }
    });
}

pub fn destroy_portals() {
    with_manager(|m| {
        for (_, hwnd) in m.portals.drain(..) {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    });
}

/// Route keyboard shortcuts (F2, Delete, Ctrl+C/V/A, Enter, Backspace...) to the focused portal's
/// shell view. Returns true if the message was consumed.
pub fn translate_accelerator(msg: &MSG) -> bool {
    if msg.message < WM_KEYFIRST || msg.message > WM_KEYLAST || msg.hwnd.0.is_null() {
        return false;
    }
    let hwnds = PORTAL_HWNDS.with(|c| c.borrow().clone());
    for portal in hwnds {
        let inside = msg.hwnd == portal || unsafe { IsChild(portal, msg.hwnd).as_bool() };
        if !inside {
            continue;
        }
        let Some(st) = state_of(portal) else {
            return false;
        };
        if msg.hwnd == st.edit.get() {
            return false; // let the address bar handle its own typing
        }
        let Some(eb) = browser_of(st) else {
            return false;
        };
        let Ok(view) = (unsafe { eb.GetCurrentView::<IShellView>() }) else {
            return false;
        };
        let hr = unsafe {
            (Interface::vtable(&view).TranslateAccelerator)(Interface::as_raw(&view), msg as *const MSG)
        };
        return hr.0 == 0; // S_OK => handled
    }
    false
}
