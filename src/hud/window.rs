//! Win32 window, message pump and event handling for the HUD.
//!
//! All UI work happens on a single dedicated GUI thread. Agent threads only
//! mutate `HudState` and post `WM_APP_UPDATE` to this thread, so there are no
//! cross-thread GDI calls and no UI-thread locks held across Win32 re-entrancy.

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::{Arc, Mutex};
use std::thread;

use tokio::sync::{mpsc, watch};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, GetMonitorInfoW, InvalidateRect,
    MonitorFromPoint, SetBkColor, SetTextColor, HBRUSH, HFONT, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTOPRIMARY, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE, VK_RETURN,
};
use windows::Win32::UI::Shell::{
    DefSubclassProc, SetWindowSubclass, NIN_BALLOONUSERCLICK, NIN_SELECT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    GetParent, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, IsWindowVisible, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SendMessageW, SetForegroundWindow, SetLayeredWindowAttributes,
    SetTimer, SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos, SetWindowTextW,
    ShowWindow, TranslateMessage, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, HICON,
    HMENU, HWND_TOPMOST, LWA_ALPHA, LWA_COLORKEY, MA_NOACTIVATE, MSG, SM_CXSCREEN, SM_CYSCREEN,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE,
    WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE, WM_COMMAND,
    WM_CONTEXTMENU, WM_CREATE, WM_CTLCOLOREDIT, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND,
    WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCDESTROY,
    WM_PAINT, WM_RBUTTONUP, WM_SETFONT, WM_TIMER, WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN,
    WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_TABSTOP,
};

/// `WM_MOUSELEAVE` is not exposed as a constant by the windows crate.
const WM_MOUSELEAVE: u32 = 0x02A3;

use super::layout::{Field, Hit, Layout, INPUT_FONT_PX};
use super::render::{self, PaintCache, RenderModel};
use super::state::{self, EndpointConfig, HudState, FIELD_BG, KEY_COLOR, PRESETS, TEXT_PRIMARY};
use super::tray::{self, WM_TRAYICON};

const CLASS_NAME: PCWSTR = w!("CommetSkydiveHudClass");
const WINDOW_TITLE: PCWSTR = w!("Commet");
const TIMER_ID: usize = 1;
const TIMER_INTERVAL_MS: u32 = 80;
/// While hidden to the tray, keep a low-frequency timer alive purely as a
/// watchdog that restores the tray icon if Explorer dropped it without a
/// `TaskbarCreated` broadcast. No animation ticks or paints happen while hidden.
const HIDDEN_TIMER_INTERVAL_MS: u32 = 2_000;
const SUBCLASS_ID: usize = 1;

pub(super) const WM_APP_UPDATE: u32 = WM_APP + 2;
const WM_APP_APPLY: u32 = WM_APP + 3;
const WM_APP_COLLAPSE: u32 = WM_APP + 4;

const EN_SETFOCUS: u32 = 0x0100;
const EN_KILLFOCUS: u32 = 0x0200;
const EN_CHANGE: u32 = 0x0300;
const ES_AUTOHSCROLL: u32 = 0x0080;
const ES_PASSWORD: u32 = 0x0020;

/// Stack-allocated bridge used only during `CreateWindowExW`. `attached`
/// tells the caller whether WM_CREATE took ownership of the boxed `WindowData`
/// (so a failed window creation can distinguish "never attached" from
/// "attached and already freed by WM_NCDESTROY").
struct CreateParams {
    data: *mut WindowData,
    attached: bool,
}

struct WindowData {
    hwnd: HWND,
    state: Arc<Mutex<HudState>>,
    config_tx: mpsc::UnboundedSender<EndpointConfig>,
    exit_tx: watch::Sender<bool>,
    layout: Layout,
    edits: [HWND; 3],
    edit_font: HFONT,
    edit_bg: HBRUSH,
    paint: PaintCache,
    tray_icon: HICON,
    tray_icon_owned: bool,
    tray_added: bool,
    taskbar_created_msg: u32,
    draft_preset: usize,
    draft_live: bool,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    focused: Option<Field>,
    form_error: Option<String>,
    mouse_tracked: bool,
    last_tip: String,
    balloon_shown: bool,
}

impl Drop for WindowData {
    fn drop(&mut self) {
        unsafe {
            if self.tray_added && !self.hwnd.is_invalid() {
                tray::remove(self.hwnd);
            }
            if self.tray_icon_owned && !self.tray_icon.is_invalid() {
                tray::destroy_icon(self.tray_icon);
            }
            if !self.edit_font.is_invalid() {
                let _ = DeleteObject(self.edit_font);
            }
            if !self.edit_bg.is_invalid() {
                let _ = DeleteObject(self.edit_bg);
            }
        }
    }
}

fn field_index(field: Field) -> usize {
    match field {
        Field::Endpoint => 0,
        Field::Model => 1,
        Field::ApiKey => 2,
    }
}

unsafe fn window_data<'a>(hwnd: HWND) -> Option<&'a mut WindowData> {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowData;
    if ptr.is_null() {
        None
    } else {
        Some(&mut *ptr)
    }
}

fn mouse_xy(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xFFFF) as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
    (x, y)
}

fn to_wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn field_edit(wd: &WindowData, field: Field) -> HWND {
    wd.edits[field_index(field)]
}

unsafe fn set_edit_text(edit: HWND, text: &str) {
    if edit.is_invalid() {
        return;
    }
    let wide = to_wide_null(text);
    let _ = SetWindowTextW(edit, PCWSTR(wide.as_ptr()));
}

unsafe fn read_control_text(edit: HWND) -> String {
    if edit.is_invalid() {
        return String::new();
    }
    let len = GetWindowTextLengthW(edit);
    let cap = (len.max(0) as usize + 1).clamp(2, 4096);
    let mut buf = vec![0u16; cap];
    let copied = GetWindowTextW(edit, &mut buf);
    if copied <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..copied as usize])
}

unsafe fn work_area() -> RECT {
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let monitor: HMONITOR = MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY);
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !monitor.is_invalid() && GetMonitorInfoW(monitor, &mut info).as_bool() {
        if info.rcWork.right > info.rcWork.left && info.rcWork.bottom > info.rcWork.top {
            return info.rcWork;
        }
    }
    RECT {
        left: 0,
        top: 0,
        right: GetSystemMetrics(SM_CXSCREEN).max(1),
        bottom: GetSystemMetrics(SM_CYSCREEN).max(1),
    }
}

unsafe fn position_window(hwnd: HWND, layout: &Layout, expanded: bool, recenter: bool) {
    let height = layout.height(expanded);
    let (x, y) = if recenter {
        let wa = work_area();
        let x = wa.left + ((wa.right - wa.left) - layout.width) / 2;
        (x.max(wa.left), wa.top)
    } else {
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_ok() {
            (rect.left, rect.top)
        } else {
            (0, 0)
        }
    };
    let _ = SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        x,
        y,
        layout.width,
        height,
        SWP_NOACTIVATE,
    );
}

/// Recomputes the DPI-aware layout, replaces the edit-control font, and
/// repositions the child edit controls.
unsafe fn set_dpi_layout(hwnd: HWND, wd: &mut WindowData, dpi: u32) {
    let new_layout = Layout::new(dpi.max(96));
    wd.layout = new_layout;
    let new_font = render::make_font(new_layout.scale, INPUT_FONT_PX, 500);
    for field in Field::ALL {
        let edit = field_edit(wd, field);
        if !edit.is_invalid() {
            SendMessageW(edit, WM_SETFONT, WPARAM(new_font.0 as usize), LPARAM(1));
        }
    }
    if !wd.edit_font.is_invalid() {
        let _ = DeleteObject(wd.edit_font);
    }
    wd.edit_font = new_font;
    position_edits(wd);
    let _ = InvalidateRect(hwnd, None, true);
}

unsafe fn position_edits(wd: &mut WindowData) {
    for field in Field::ALL {
        let edit = field_edit(wd, field);
        if edit.is_invalid() {
            continue;
        }
        let rect = wd.layout.field_edit(field);
        let _ = SetWindowPos(
            edit,
            None,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

unsafe fn show_edits(wd: &WindowData, show: bool) {
    let cmd = if show { SW_SHOW } else { SW_HIDE };
    for field in Field::ALL {
        let edit = field_edit(wd, field);
        if !edit.is_invalid() {
            let _ = ShowWindow(edit, cmd);
        }
    }
}

fn tray_tip(status: &str) -> String {
    let label = if status.trim().is_empty() {
        "Running"
    } else {
        status.trim()
    };
    format!("Commet - {label}")
}

unsafe fn refresh_tray_tip(hwnd: HWND, wd: &mut WindowData) {
    let status = {
        let state = super::lock_state(&wd.state);
        state.status.clone()
    };
    let tip = tray_tip(&status);
    if tip != wd.last_tip {
        if wd.tray_added {
            let _ = tray::set_tooltip(hwnd, &tip);
        }
        wd.last_tip = tip;
    }
}

unsafe fn expand_drawer(hwnd: HWND, wd: &mut WindowData, expand: bool) {
    // Take a snapshot while holding the lock, then release it before touching
    // child controls (SetWindowTextW can synchronously notify the parent).
    let (url, model, key, preset, live) = {
        let mut state = super::lock_state(&wd.state);
        state.expanded = expand;
        state.revision = state.revision.wrapping_add(1);
        (
            state.url.clone(),
            state.model.clone(),
            state.api_key.clone(),
            state.preset_idx,
            state.continuous_stream,
        )
    };

    if expand {
        wd.draft_preset = preset.min(PRESETS.len() - 1);
        wd.draft_live = live;
        wd.form_error = None;
        set_edit_text(field_edit(wd, Field::Endpoint), &url);
        set_edit_text(field_edit(wd, Field::Model), &model);
        set_edit_text(field_edit(wd, Field::ApiKey), &key);
        position_edits(wd);
        show_edits(wd, true);
        position_window(hwnd, &wd.layout, true, false);
    } else {
        if wd.focused.take().is_some() {
            let _ = SetFocus(hwnd);
        }
        show_edits(wd, false);
        wd.hover = None;
        wd.pressed = None;
        wd.form_error = None;
        position_window(hwnd, &wd.layout, false, false);
    }
    let _ = InvalidateRect(hwnd, None, true);
}

unsafe fn hide_to_tray(hwnd: HWND, wd: &mut WindowData) {
    // Never hide the HUD unless a tray icon is actually registered; otherwise
    // the user would have no way to bring it back.
    if !wd.tray_added && !wd.tray_icon.is_invalid() {
        let label = {
            let lock = super::lock_state(&wd.state);
            if lock.status.trim().is_empty() {
                "Running".to_string()
            } else {
                lock.status.trim().to_string()
            }
        };
        let tip = format!("Commet - {label}");
        if tray::add(hwnd, wd.tray_icon, &tip) {
            wd.tray_added = true;
            wd.last_tip = tip;
            crate::diagnostics::append_event("tray", "icon registered on hide");
        }
    }
    if !wd.tray_added {
        tracing::warn!("Tray icon unavailable; keeping HUD visible instead of hiding it");
        crate::diagnostics::append_event("tray", "hide refused: no tray icon");
        return;
    }
    let _ = ShowWindow(hwnd, SW_HIDE);
    wd.hover = None;
    wd.pressed = None;
    // Stop the 80 ms animation while hidden and switch to a slow tray watchdog.
    let _ = SetTimer(hwnd, TIMER_ID, HIDDEN_TIMER_INTERVAL_MS, None);
    if !wd.balloon_shown {
        wd.balloon_shown = true;
        tray::show_balloon(
            hwnd,
            "Commet is still running",
            "Click the tray icon to reopen the HUD, or right-click it for Exit.",
            tray::BalloonKind::Info,
        );
    }
    crate::diagnostics::append_event("hud", "hidden to tray");
}

unsafe fn show_hud(hwnd: HWND, wd: &mut WindowData, open_settings: bool) {
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    let _ = SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
    );
    let _ = SetTimer(hwnd, TIMER_ID, TIMER_INTERVAL_MS, None);
    if open_settings {
        expand_drawer(hwnd, wd, true);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(field_edit(wd, Field::Endpoint));
    }
    refresh_tray_tip(hwnd, wd);
    let _ = InvalidateRect(hwnd, None, true);
    crate::diagnostics::append_event(
        "hud",
        if open_settings {
            "shown with settings"
        } else {
            "shown"
        },
    );
}

unsafe fn apply_settings(hwnd: HWND, wd: &mut WindowData) {
    let url = read_control_text(field_edit(wd, Field::Endpoint))
        .trim()
        .to_string();
    let model = read_control_text(field_edit(wd, Field::Model))
        .trim()
        .to_string();
    let api_key = read_control_text(field_edit(wd, Field::ApiKey))
        .trim()
        .to_string();
    let preset = wd.draft_preset.min(PRESETS.len() - 1);
    let is_ws = preset == 3 || url.starts_with("ws://") || url.starts_with("wss://");

    if let Err(message) = state::validate_endpoint(is_ws, &url, &model) {
        wd.form_error = Some(message.to_string());
        let _ = InvalidateRect(hwnd, None, false);
        return;
    }
    if let Err(err) = crate::config::persist_endpoint(is_ws, wd.draft_live, &url, &model, &api_key)
    {
        wd.form_error = Some(format!("Could not save settings: {err:#}"));
        let _ = InvalidateRect(hwnd, None, false);
        return;
    }

    wd.form_error = None;
    if wd.focused.take().is_some() {
        let _ = SetFocus(hwnd);
    }
    {
        let mut state = super::lock_state(&wd.state);
        state.preset_idx = preset;
        state.is_ws = is_ws;
        state.continuous_stream = wd.draft_live;
        state.url = url.clone();
        state.model = model.clone();
        state.api_key = api_key.clone();
        state.status = "CONNECTED".to_string();
        state.message = format!("Switched to {model}");
        state.step_info = format!(
            "{} | {}",
            PRESETS[preset].label,
            if wd.draft_live {
                "Live stream"
            } else {
                "Snapshot"
            }
        );
        state.revision = state.revision.wrapping_add(1);
        state.expanded = false;
    }

    let config = EndpointConfig {
        is_ws,
        continuous_stream: wd.draft_live,
        url,
        model: model.clone(),
        api_key,
    };
    let _ = wd.config_tx.send(config);

    show_edits(wd, false);
    wd.focused = None;
    wd.hover = None;
    wd.pressed = None;
    position_window(hwnd, &wd.layout, false, false);
    refresh_tray_tip(hwnd, wd);
    let _ = InvalidateRect(hwnd, None, true);
    crate::diagnostics::append_event(
        "settings",
        &format!(
            "applied provider={} model={} stream_live={}",
            PRESETS[preset].label, model, wd.draft_live
        ),
    );
}

unsafe fn handle_hit(hwnd: HWND, wd: &mut WindowData, hit: Hit) {
    match hit {
        Hit::SettingsButton => {
            let expanded = super::lock_state(&wd.state).expanded;
            expand_drawer(hwnd, wd, !expanded);
            if !expanded {
                let _ = SetForegroundWindow(hwnd);
                let _ = SetFocus(field_edit(wd, Field::Endpoint));
            }
        }
        Hit::HideButton => hide_to_tray(hwnd, wd),
        Hit::Provider(idx) => {
            let idx = idx.min(PRESETS.len() - 1);
            wd.draft_preset = idx;
            set_edit_text(field_edit(wd, Field::Endpoint), PRESETS[idx].url);
            set_edit_text(field_edit(wd, Field::Model), PRESETS[idx].model);
            wd.form_error = None;
            let _ = InvalidateRect(hwnd, None, false);
        }
        Hit::StreamSnapshot => {
            wd.draft_live = false;
            let _ = InvalidateRect(hwnd, None, false);
        }
        Hit::StreamLive => {
            wd.draft_live = true;
            let _ = InvalidateRect(hwnd, None, false);
        }
        Hit::Apply => apply_settings(hwnd, wd),
    }
}

unsafe fn handle_menu(hwnd: HWND, wd: &mut WindowData, command: usize) {
    match command {
        tray::MENU_SHOW => show_hud(hwnd, wd, false),
        tray::MENU_SETTINGS => show_hud(hwnd, wd, true),
        tray::MENU_HIDE => hide_to_tray(hwnd, wd),
        tray::MENU_EXIT => {
            crate::diagnostics::append_event("exit", "requested from tray menu");
            let _ = wd.exit_tx.send(true);
            let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        _ => {}
    }
}

unsafe fn create_edit(
    parent: HWND,
    hinstance: HINSTANCE,
    layout: &Layout,
    field: Field,
    initial: &str,
    password: bool,
    font: HFONT,
) -> HWND {
    let mut style = WS_CHILD | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL);
    if password {
        style |= WINDOW_STYLE(ES_PASSWORD);
    }
    let rect = layout.field_edit(field);
    let text = to_wide_null(initial);
    let edit = CreateWindowExW(
        WINDOW_EX_STYLE::default(),
        w!("EDIT"),
        PCWSTR(text.as_ptr()),
        style,
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
        parent,
        HMENU(field.id() as *mut c_void),
        hinstance,
        None,
    )
    .unwrap_or_default();
    if !edit.is_invalid() {
        SendMessageW(edit, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
        let _ = SetWindowSubclass(edit, Some(edit_subclass_proc), SUBCLASS_ID, 0);
    }
    edit
}

unsafe extern "system" fn edit_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid: usize,
    _refdata: usize,
) -> LRESULT {
    if msg == WM_KEYDOWN {
        let vk = wparam.0 as u16;
        if vk == VK_RETURN.0 || vk == VK_ESCAPE.0 {
            if let Ok(parent) = GetParent(hwnd) {
                if !parent.is_invalid() {
                    let notification = if vk == VK_RETURN.0 {
                        WM_APP_APPLY
                    } else {
                        WM_APP_COLLAPSE
                    };
                    let _ = PostMessageW(parent, notification, WPARAM(0), LPARAM(0));
                }
            }
            return LRESULT(0);
        }
    }
    DefSubclassProc(hwnd, msg, wparam, lparam)
}

unsafe fn handle_taskbar_created(hwnd: HWND, msg: u32) -> bool {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowData;
    if ptr.is_null() {
        return false;
    }
    let wd = &mut *ptr;
    if wd.taskbar_created_msg == 0 || msg != wd.taskbar_created_msg {
        return false;
    }
    let status = {
        let state = super::lock_state(&wd.state);
        state.status.clone()
    };
    let tip = tray_tip(&status);
    if !wd.tray_icon.is_invalid() {
        wd.tray_added = tray::add(hwnd, wd.tray_icon, &tip);
        wd.last_tip = tip;
    }
    let _ = InvalidateRect(hwnd, None, false);
    true
}

pub(crate) fn spawn_thread(
    state: Arc<Mutex<HudState>>,
    config_tx: mpsc::UnboundedSender<EndpointConfig>,
    exit_tx: watch::Sender<bool>,
    exit_rx: watch::Receiver<bool>,
    hwnd_store: Arc<Mutex<Option<isize>>>,
) -> Option<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("commet-hud".to_string())
        .spawn(move || {
            let exit_for_panic = exit_tx.clone();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                run(state, config_tx, exit_tx, exit_rx, hwnd_store);
            }));
            if let Err(payload) = result {
                let message = if let Some(s) = payload.downcast_ref::<&str>() {
                    (*s).to_string()
                } else if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "non-string panic payload".to_string()
                };
                tracing::error!(%message, "HUD thread panicked");
                crate::diagnostics::append_event("hud_panic", &message);
                let _ = exit_for_panic.send(true);
            }
        })
        .ok()
}

unsafe fn run(
    state: Arc<Mutex<HudState>>,
    config_tx: mpsc::UnboundedSender<EndpointConfig>,
    exit_tx: watch::Sender<bool>,
    exit_rx: watch::Receiver<bool>,
    hwnd_store: Arc<Mutex<Option<isize>>>,
) {
    let hinstance: HINSTANCE = match GetModuleHandleW(None) {
        Ok(module) => module.into(),
        Err(_) => HINSTANCE::default(),
    };

    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance,
        lpszClassName: CLASS_NAME,
        ..Default::default()
    };
    let atom = RegisterClassW(&wc);
    if atom == 0 {
        let err = GetLastError();
        tracing::error!(?err, "Failed to register HUD window class");
        crate::diagnostics::append_event("hud_error", "RegisterClassW failed");
        let _ = exit_tx.send(true);
        return;
    }

    let initial_dpi = {
        let dpi = GetDpiForSystem();
        if dpi >= 96 {
            dpi
        } else {
            96
        }
    };
    let layout = Layout::new(initial_dpi);
    let edit_font = render::make_font(layout.scale, INPUT_FONT_PX, 500);
    let edit_bg = CreateSolidBrush(FIELD_BG.colorref());
    let taskbar_created_msg = RegisterWindowMessageW(w!("TaskbarCreated"));
    let initial_preset = {
        let st = super::lock_state(&state);
        state::preset_index(st.is_ws, &st.url)
    };
    let initial_tip = {
        let st = super::lock_state(&state);
        format!("Commet - {}", st.status)
    };

    let initial_live = {
        let st = super::lock_state(&state);
        st.continuous_stream
    };
    let boxed = Box::new(WindowData {
        hwnd: HWND::default(),
        state,
        config_tx,
        exit_tx: exit_tx.clone(),
        layout,
        edits: [HWND::default(); 3],
        edit_font,
        edit_bg,
        paint: PaintCache::new(),
        tray_icon: HICON::default(),
        tray_icon_owned: false,
        tray_added: false,
        taskbar_created_msg,
        draft_preset: initial_preset,
        draft_live: initial_live,
        hover: None,
        pressed: None,
        focused: None,
        form_error: None,
        mouse_tracked: false,
        last_tip: initial_tip,
        balloon_shown: false,
    });
    let data_ptr = Box::into_raw(boxed);
    let mut create_params = CreateParams {
        data: data_ptr,
        attached: false,
    };

    let wa = work_area();
    let x = wa.left + ((wa.right - wa.left) - layout.width) / 2;
    let y = wa.top;
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
        CLASS_NAME,
        WINDOW_TITLE,
        WS_POPUP | WS_CLIPCHILDREN,
        x.max(wa.left),
        y,
        layout.width,
        layout.compact_h,
        None,
        None,
        hinstance,
        Some(&mut create_params as *mut CreateParams as *const _),
    )
    .unwrap_or_default();

    if hwnd.is_invalid() {
        let err = GetLastError();
        tracing::error!(?err, "Failed to create HUD window");
        crate::diagnostics::append_event("hud_error", "CreateWindowExW failed");
        // If WM_CREATE never took ownership, reclaim the boxed state here.
        // When WM_CREATE ran and failed, Windows already sent WM_NCDESTROY,
        // which dropped the allocation.
        if !create_params.attached {
            drop(Box::from_raw(data_ptr));
        }
        let _ = exit_tx.send(true);
        return;
    }

    // WM_CREATE can run before Windows has assigned the window to a monitor
    // (GetDpiForWindow may report 0/96 there), and CreateWindowExW applies its
    // creation width/height after WM_CREATE returns, which overwrites any
    // SetWindowPos done inside the handler. Re-sync layout, fonts and child
    // controls to the real window DPI and always place the window once.
    let post_create_dpi = GetDpiForWindow(hwnd);
    let post_create_dpi = if post_create_dpi >= 96 {
        post_create_dpi
    } else {
        GetDpiForSystem().max(96)
    };
    let layout_dpi_after = {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowData;
        if ptr.is_null() {
            layout.dpi
        } else {
            let wd = &mut *ptr;
            if wd.layout.dpi != post_create_dpi {
                set_dpi_layout(hwnd, wd, post_create_dpi);
            }
            position_window(hwnd, &wd.layout, false, true);
            wd.layout.dpi
        }
    };
    crate::diagnostics::append_event(
        "hud",
        &format!("window created dpi={post_create_dpi} layout_dpi={layout_dpi_after}"),
    );

    let _ = SetLayeredWindowAttributes(hwnd, KEY_COLOR.colorref(), 246, LWA_COLORKEY | LWA_ALPHA);
    let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    let _ = SetTimer(hwnd, TIMER_ID, TIMER_INTERVAL_MS, None);

    if let Ok(mut guard) = hwnd_store.lock() {
        *guard = Some(hwnd.0 as isize);
    }

    if *exit_rx.borrow() {
        let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
    }

    let mut msg = MSG::default();
    loop {
        let ret = GetMessageW(&mut msg, None, 0, 0);
        if ret.0 == 0 || ret.0 == -1 {
            break;
        }
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    if let Ok(mut guard) = hwnd_store.lock() {
        *guard = None;
    }
    let _ = exit_tx.send(true);
    crate::diagnostics::append_event("hud", "window loop exited");
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Catch panics here so they never unwind across the Win32 callback
    // boundary (which would abort the process). A panic in the window
    // procedure is reported to diagnostics and converted into a graceful
    // shutdown request.
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        wnd_proc_inner(hwnd, msg, wparam, lparam)
    })) {
        Ok(result) => result,
        Err(payload) => {
            let message = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "non-string panic payload".to_string()
            };
            tracing::error!(%message, msg, "HUD window procedure panicked");
            crate::diagnostics::append_event(
                "hud_panic",
                &format!("wnd_proc msg=0x{msg:X}: {message}"),
            );
            if msg == WM_CREATE {
                return LRESULT(-1);
            }
            if msg == WM_NCDESTROY {
                return LRESULT(0);
            }
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowData;
            if !ptr.is_null() {
                let wd = &*ptr;
                let _ = wd.exit_tx.send(true);
            }
            let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }
}

unsafe fn wnd_proc_inner(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg != WM_CREATE && msg != WM_NCDESTROY && handle_taskbar_created(hwnd, msg) {
        return LRESULT(0);
    }

    match msg {
        WM_CREATE => {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            let params = &mut *(cs.lpCreateParams as *mut CreateParams);
            if params.data.is_null() {
                return LRESULT(-1);
            }
            let ptr = params.data;
            params.attached = true;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
            let wd = &mut *ptr;
            wd.hwnd = hwnd;

            let dpi = {
                let d = GetDpiForWindow(hwnd);
                if d >= 96 {
                    d
                } else {
                    GetDpiForSystem().max(96)
                }
            };
            wd.layout = Layout::new(dpi);
            // Keep the shared edit font in sync with the layout DPI before
            // creating the edit controls.
            let edit_font = render::make_font(wd.layout.scale, INPUT_FONT_PX, 500);
            if !wd.edit_font.is_invalid() {
                let _ = DeleteObject(wd.edit_font);
            }
            wd.edit_font = edit_font;
            let hinstance: HINSTANCE = GetModuleHandleW(None).map(Into::into).unwrap_or_default();

            let (url, model, key) = {
                let st = super::lock_state(&wd.state);
                (st.url.clone(), st.model.clone(), st.api_key.clone())
            };
            wd.edits[field_index(Field::Endpoint)] = create_edit(
                hwnd,
                hinstance,
                &wd.layout,
                Field::Endpoint,
                &url,
                false,
                wd.edit_font,
            );
            wd.edits[field_index(Field::Model)] = create_edit(
                hwnd,
                hinstance,
                &wd.layout,
                Field::Model,
                &model,
                false,
                wd.edit_font,
            );
            wd.edits[field_index(Field::ApiKey)] = create_edit(
                hwnd,
                hinstance,
                &wd.layout,
                Field::ApiKey,
                &key,
                true,
                wd.edit_font,
            );

            let (icon, owned) = tray::load_icon();
            wd.tray_icon = icon;
            wd.tray_icon_owned = owned;
            if !wd.tray_icon.is_invalid() {
                let tip = wd.last_tip.clone();
                wd.tray_added = tray::add(hwnd, wd.tray_icon, &tip);
                if wd.tray_added {
                    crate::diagnostics::append_event("tray", "icon registered");
                }
            }
            position_window(hwnd, &wd.layout, false, true);
            LRESULT(0)
        }
        WM_APP_UPDATE => {
            if let Some(wd) = window_data(hwnd) {
                refresh_tray_tip(hwnd, wd);
            }
            if IsWindowVisible(hwnd).as_bool() {
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_APP_APPLY => {
            if let Some(wd) = window_data(hwnd) {
                let expanded = super::lock_state(&wd.state).expanded;
                if expanded {
                    apply_settings(hwnd, wd);
                }
            }
            LRESULT(0)
        }
        WM_APP_COLLAPSE => {
            if let Some(wd) = window_data(hwnd) {
                let expanded = super::lock_state(&wd.state).expanded;
                if expanded {
                    expand_drawer(hwnd, wd, false);
                }
            }
            LRESULT(0)
        }
        WM_TRAYICON => {
            if let Some(wd) = window_data(hwnd) {
                let event = (lparam.0 as u32) & 0xFFFF;
                match event {
                    // Version 4 reports primary activation as NIN_SELECT; legacy
                    // versions report WM_LBUTTONUP inside WM_TRAYICON. A tray
                    // click always shows/reopens the HUD (hiding is explicit via
                    // the HUD hide button or the tray menu).
                    NIN_SELECT | WM_LBUTTONUP => show_hud(hwnd, wd, false),
                    // Version 4 carries WM_CONTEXTMENU (and legacy versions
                    // WM_RBUTTONUP) in the callback event, not as a separate
                    // window message. A direct WM_CONTEXTMENU handler also
                    // exists below for other input paths.
                    WM_RBUTTONUP | WM_CONTEXTMENU => {
                        let visible = IsWindowVisible(hwnd).as_bool();
                        if let Some(command) = tray::show_context_menu(hwnd, visible) {
                            handle_menu(hwnd, wd, command);
                        }
                    }
                    NIN_BALLOONUSERCLICK => show_hud(hwnd, wd, false),
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => {
            let expanded = window_data(hwnd)
                .map(|wd| super::lock_state(&wd.state).expanded)
                .unwrap_or(false);
            if expanded {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            } else {
                LRESULT(MA_NOACTIVATE as isize)
            }
        }
        WM_MOUSEMOVE => {
            if let Some(wd) = window_data(hwnd) {
                let (x, y) = mouse_xy(lparam);
                let expanded = super::lock_state(&wd.state).expanded;
                let hit = wd.layout.hit_test(expanded, x, y);
                if hit != wd.hover {
                    wd.hover = hit;
                    let _ = InvalidateRect(hwnd, None, false);
                }
                if !wd.mouse_tracked {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    if TrackMouseEvent(&mut tme).is_ok() {
                        wd.mouse_tracked = true;
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            if let Some(wd) = window_data(hwnd) {
                wd.mouse_tracked = false;
                if wd.hover.is_some() {
                    wd.hover = None;
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            if let Some(wd) = window_data(hwnd) {
                let (x, y) = mouse_xy(lparam);
                let expanded = super::lock_state(&wd.state).expanded;
                let hit = wd.layout.hit_test(expanded, x, y);
                if hit.is_some() {
                    wd.pressed = hit;
                    let _ = InvalidateRect(hwnd, None, false);
                } else if expanded {
                    let _ = SetFocus(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if let Some(wd) = window_data(hwnd) {
                let (x, y) = mouse_xy(lparam);
                let expanded = super::lock_state(&wd.state).expanded;
                let hit_now = wd.layout.hit_test(expanded, x, y);
                let pressed = wd.pressed.take();
                if pressed.is_some() && pressed == hit_now {
                    if let Some(hit) = hit_now {
                        handle_hit(hwnd, wd, hit);
                    }
                } else if pressed.is_some() {
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_CONTEXTMENU => {
            if let Some(wd) = window_data(hwnd) {
                let visible = IsWindowVisible(hwnd).as_bool();
                if let Some(command) = tray::show_context_menu(hwnd, visible) {
                    handle_menu(hwnd, wd, command);
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            if let Some(wd) = window_data(hwnd) {
                let visible = IsWindowVisible(hwnd).as_bool();
                if let Some(command) = tray::show_context_menu(hwnd, visible) {
                    handle_menu(hwnd, wd, command);
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 as u16 == VK_ESCAPE.0 {
                if let Some(wd) = window_data(hwnd) {
                    let expanded = super::lock_state(&wd.state).expanded;
                    if expanded {
                        expand_drawer(hwnd, wd, false);
                        return LRESULT(0);
                    }
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_COMMAND => {
            if let Some(wd) = window_data(hwnd) {
                let id = (wparam.0 & 0xFFFF) as usize;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
                if let Some(field) = Field::from_id(id) {
                    if code == EN_SETFOCUS {
                        wd.focused = Some(field);
                        let _ = InvalidateRect(hwnd, None, false);
                    } else if code == EN_KILLFOCUS {
                        if wd.focused == Some(field) {
                            wd.focused = None;
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                    } else if code == EN_CHANGE && wd.form_error.is_some() {
                        wd.form_error = None;
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            if let Some(wd) = window_data(hwnd) {
                let hdc = windows::Win32::Graphics::Gdi::HDC(wparam.0 as *mut c_void);
                let _ = SetBkColor(hdc, FIELD_BG.colorref());
                let _ = SetTextColor(hdc, TEXT_PRIMARY.colorref());
                return LRESULT(wd.edit_bg.0 as isize);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DPICHANGED => {
            if let Some(wd) = window_data(hwnd) {
                let dpi = (wparam.0 & 0xFFFF) as u32;
                set_dpi_layout(hwnd, wd, dpi);
                let expanded = super::lock_state(&wd.state).expanded;
                let mut x = 0;
                let mut y = 0;
                let suggested = lparam.0 as *const RECT;
                if !suggested.is_null() {
                    let rect = *suggested;
                    if rect.right > rect.left && rect.bottom > rect.top {
                        x = rect.left;
                        y = rect.top;
                    }
                }
                let mut current = RECT::default();
                if x == 0 && y == 0 && GetWindowRect(hwnd, &mut current).is_ok() {
                    x = current.left;
                    y = current.top;
                }
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    x,
                    y,
                    wd.layout.width,
                    wd.layout.height(expanded),
                    SWP_NOACTIVATE,
                );
                let _ = InvalidateRect(hwnd, None, true);
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_ID {
                if let Some(wd) = window_data(hwnd) {
                    let visible = IsWindowVisible(hwnd).as_bool();
                    let needs_tray = !wd.tray_added && !wd.tray_icon.is_invalid();
                    if visible {
                        let (tick, status) = {
                            let mut st = super::lock_state(&wd.state);
                            st.tick = st.tick.wrapping_add(1);
                            (st.tick, st.status.clone())
                        };
                        // Retry a failed tray registration every ~2 s while visible.
                        if needs_tray && tick % 25 == 0 {
                            let tip = tray_tip(&status);
                            if tray::add(hwnd, wd.tray_icon, &tip) {
                                wd.tray_added = true;
                                wd.last_tip = tip;
                                crate::diagnostics::append_event("tray", "icon re-registered");
                            }
                        }
                        let _ = InvalidateRect(hwnd, None, false);
                    } else if needs_tray {
                        // Hidden watchdog tick: the tray icon is our only way back,
                        // so re-register immediately on this slow timer if it vanished.
                        let status = {
                            let st = super::lock_state(&wd.state);
                            st.status.clone()
                        };
                        let tip = tray_tip(&status);
                        if tray::add(hwnd, wd.tray_icon, &tip) {
                            wd.tray_added = true;
                            wd.last_tip = tip;
                            crate::diagnostics::append_event(
                                "tray",
                                "icon re-registered while hidden",
                            );
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let screen_hdc = BeginPaint(hwnd, &mut ps);
            if !screen_hdc.is_invalid() {
                if let Some(wd) = window_data(hwnd) {
                    let snapshot = {
                        let st = super::lock_state(&wd.state);
                        st.clone()
                    };
                    let model = RenderModel {
                        state: &snapshot,
                        draft_preset: wd.draft_preset,
                        draft_live: wd.draft_live,
                        hover: wd.hover,
                        pressed: wd.pressed,
                        focused: wd.focused,
                        form_error: wd.form_error.as_deref(),
                    };
                    render::paint(screen_hdc, &mut wd.paint, &wd.layout, &model);
                }
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = KillTimer(hwnd, TIMER_ID);
            if let Some(wd) = window_data(hwnd) {
                tray::remove(hwnd);
                wd.tray_added = false;
                wd.hwnd = HWND::default();
            }
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_NCDESTROY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowData;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            if !ptr.is_null() {
                drop(Box::from_raw(ptr));
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
