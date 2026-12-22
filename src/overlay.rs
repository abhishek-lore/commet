use std::sync::{Arc, Mutex};
use std::thread;
use tokio::sync::mpsc;
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
    CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, Ellipse, EndPaint, FillRect,
    InvalidateRect, LineTo, MoveToEx, Polygon, RoundRect, SelectObject, SetBkMode, SetTextColor,
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DT_END_ELLIPSIS,
    DT_LEFT, DT_SINGLELINE, FF_SWISS, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, SRCCOPY,
    TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics,
    GetWindowLongPtrW, GetWindowTextW, IsWindowVisible, KillTimer, PostMessageW, PostQuitMessage,
    RegisterClassW, SendMessageW, SetForegroundWindow, SetLayeredWindowAttributes, SetTimer,
    SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow,
    TrackPopupMenu, TranslateMessage, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, HICON,
    HWND_TOPMOST, LR_DEFAULTCOLOR, LWA_ALPHA, LWA_COLORKEY, MF_STRING, MSG, SM_CXSCREEN,
    SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, TPM_BOTTOMALIGN,
    TPM_RIGHTBUTTON, WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_DESTROY,
    WM_ERASEBKGND, WM_LBUTTONUP, WM_PAINT, WM_RBUTTONUP, WM_SETFONT, WM_TIMER, WNDCLASSW,
    WS_BORDER, WS_CHILD, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_TABSTOP,
    WS_VISIBLE,
};

const HUD_WIDTH: i32 = 540;
const PILL_TOP: i32 = 22;
const PILL_HEIGHT: i32 = 54;
const HUD_COMPACT_H: i32 = PILL_TOP + PILL_HEIGHT + 6; // 82px
const HUD_EXPANDED_H: i32 = HUD_COMPACT_H + 242; // 324px
const MARGIN_TOP: i32 = 12;
const TIMER_ID: usize = 1;

const ID_BTN_SETTINGS: usize = 101;
const ID_BTN_CLOSE: usize = 102;
const ID_COMBO_PRESET: usize = 103;
const ID_EDIT_URL: usize = 104;
const ID_EDIT_MODEL: usize = 105;
const ID_EDIT_KEY: usize = 106;
const ID_BTN_APPLY: usize = 107;
const ID_COMBO_STREAM: usize = 108;
const ID_TRAY_TOGGLE: usize = 201;
const ID_TRAY_SETTINGS: usize = 202;
const ID_TRAY_EXIT: usize = 203;
const WM_TRAYICON: u32 = WM_APP + 1;
const TRAY_UID: u32 = 1;

static COMET_ICO_BYTES: &[u8] = include_bytes!("../assets/commet.ico");

// Transparent color key (never used in visible UI)
const KEY_R: u8 = 3;
const KEY_G: u8 = 2;
const KEY_B: u8 = 1;

// Standard Win32 control styles & messages
const BS_PUSHBUTTON: u32 = 0x0000_0000;
const CBS_DROPDOWNLIST: u32 = 0x0003;
const CBN_SELCHANGE: u32 = 1;
const CB_ADDSTRING: u32 = 0x0143;
const CB_GETCURSEL: u32 = 0x0147;
const CB_SETCURSEL: u32 = 0x014E;
const ES_PASSWORD: u32 = 0x0020;
const ES_AUTOHSCROLL: u32 = 0x0080;

#[derive(Clone, Debug)]
pub struct EndpointConfig {
    pub is_ws: bool,
    pub continuous_stream: bool,
    pub url: String,
    pub model: String,
    pub api_key: String,
}

#[derive(Clone, Default)]
struct HudState {
    status: String,
    message: String,
    step_info: String,
    tick: u32,
    expanded: bool,
    preset_idx: usize,
    continuous_stream: bool,
    url: String,
    model: String,
    api_key: String,
}

struct WindowData {
    state: Arc<Mutex<HudState>>,
    config_tx: mpsc::UnboundedSender<EndpointConfig>,
    tray_icon: HICON,
    btn_settings: HWND,
    btn_close: HWND,
    combo_preset: HWND,
    combo_stream: HWND,
    edit_url: HWND,
    edit_model: HWND,
    edit_key: HWND,
    btn_apply: HWND,
}

#[derive(Clone)]
pub struct HudHandle {
    state: Arc<Mutex<HudState>>,
    hwnd: Arc<Mutex<Option<isize>>>,
}

impl HudHandle {
    pub fn spawn(
        goal: &str,
        initial_cfg: EndpointConfig,
    ) -> (Self, mpsc::UnboundedReceiver<EndpointConfig>) {
        let (config_tx, config_rx) = mpsc::unbounded_channel();

        let preset_idx = if initial_cfg.is_ws {
            3
        } else if initial_cfg.url.contains("generativelanguage.googleapis.com") {
            1
        } else if initial_cfg.url.contains("api.openai.com") {
            2
        } else {
            0
        };

        let state = Arc::new(Mutex::new(HudState {
            status: "LISTENING".to_string(),
            message: goal.to_string(),
            step_info: "F12 to abort".to_string(),
            tick: 0,
            expanded: false,
            preset_idx,
            continuous_stream: initial_cfg.continuous_stream,
            url: initial_cfg.url,
            model: initial_cfg.model,
            api_key: initial_cfg.api_key,
        }));
        let hwnd_store: Arc<Mutex<Option<isize>>> = Arc::new(Mutex::new(None));

        let thread_state = Arc::clone(&state);
        let thread_hwnd = Arc::clone(&hwnd_store);

        thread::spawn(move || unsafe {
            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            let class_name = w!("CommetWinterPillHudClass");

            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinstance.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            RegisterClassW(&wc);

            let screen_w = GetSystemMetrics(SM_CXSCREEN);
            let x = ((screen_w - HUD_WIDTH) / 2).max(0);
            let y = MARGIN_TOP;

            let wdata = Box::new(WindowData {
                state: thread_state,
                config_tx,
                tray_icon: HICON::default(),
                btn_settings: HWND::default(),
                btn_close: HWND::default(),
                combo_preset: HWND::default(),
                combo_stream: HWND::default(),
                edit_url: HWND::default(),
                edit_model: HWND::default(),
                edit_key: HWND::default(),
                btn_apply: HWND::default(),
            });
            let data_ptr = Box::into_raw(wdata) as isize;

            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                class_name,
                w!("Commet Winter HUD"),
                WS_POPUP,
                x,
                y,
                HUD_WIDTH,
                HUD_COMPACT_H,
                None,
                None,
                hinstance,
                Some(data_ptr as *const _),
            )
            .unwrap_or_default();

            if !hwnd.is_invalid() {
                let _ = SetLayeredWindowAttributes(
                    hwnd,
                    rgb(KEY_R, KEY_G, KEY_B),
                    242,
                    LWA_COLORKEY | LWA_ALPHA,
                );
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                SetTimer(hwnd, TIMER_ID, 110, None);

                if let Ok(mut guard) = thread_hwnd.lock() {
                    *guard = Some(hwnd.0 as isize);
                }

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        });

        (
            Self {
                state,
                hwnd: hwnd_store,
            },
            config_rx,
        )
    }

    pub fn update(&self, status: &str, message: &str, step_info: &str) {
        if let Ok(mut s) = self.state.lock() {
            s.status = status.to_string();
            s.message = message.to_string();
            s.step_info = step_info.to_string();
        }
        if let Ok(guard) = self.hwnd.lock() {
            if let Some(raw) = *guard {
                unsafe {
                    let _ = InvalidateRect(HWND(raw as *mut _), None, false);
                }
            }
        }
    }

    pub fn close(&self) {
        if let Ok(guard) = self.hwnd.lock() {
            if let Some(raw) = *guard {
                unsafe {
                    let _ = PostMessageW(HWND(raw as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        }
    }
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

/// Maps the current agent status to a dynamic glowing border color.
fn state_border_color(status: &str) -> (u8, u8, u8) {
    let s = status.to_ascii_uppercase();
    if s.contains("LISTEN") {
        (56, 189, 248) // Icy Cyan
    } else if s.contains("THINK") || s.contains("TRANSCRIB") {
        (250, 204, 21) // Holiday Gold
    } else if s.contains("EXECUT") || s.contains("GOAL") {
        (34, 197, 94) // Festive Emerald Green
    } else if s.contains("DONE") || s.contains("CONNECT") || s.contains("UPDATED") {
        (74, 222, 128) // Bright Mint
    } else if s.contains("ERROR") || s.contains("ABORT") || s.contains("STOP") {
        (239, 68, 68) // Cranberry Red
    } else {
        (96, 165, 250) // Frost Blue
    }
}

unsafe fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

unsafe fn read_window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let len = GetWindowTextW(hwnd, &mut buf);
    String::from_utf16_lossy(&buf[..len as usize])
}

unsafe fn set_drawer_visibility(wd: &WindowData, show: bool) {
    let cmd = if show { SW_SHOW } else { SW_HIDE };
    let _ = ShowWindow(wd.combo_preset, cmd);
    let _ = ShowWindow(wd.combo_stream, cmd);
    let _ = ShowWindow(wd.edit_url, cmd);
    let _ = ShowWindow(wd.edit_model, cmd);
    let _ = ShowWindow(wd.edit_key, cmd);
    let _ = ShowWindow(wd.btn_apply, cmd);
}

unsafe fn apply_preset(wd: &WindowData, idx: usize) {
    let (url, model) = match idx {
        0 => ("http://localhost:11434/v1/chat/completions", "qwen2.5vl:3b"),
        1 => (
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
            "gemini-3.5-flash-lite",
        ),
        2 => ("https://api.openai.com/v1/chat/completions", "gpt-4o"),
        _ => ("ws://127.0.0.1:8080/ws", "gemini-3.5-flash-lite"),
    };
    let u_w = to_wide(url);
    let m_w = to_wide(model);
    let _ = SetWindowTextW(wd.edit_url, windows::core::PCWSTR(u_w.as_ptr()));
    let _ = SetWindowTextW(wd.edit_model, windows::core::PCWSTR(m_w.as_ptr()));
}

unsafe fn resize_hud_window(hwnd: HWND, expanded: bool) {
    let new_h = if expanded {
        HUD_EXPANDED_H
    } else {
        HUD_COMPACT_H
    };
    let screen_w = GetSystemMetrics(SM_CXSCREEN);
    let x = ((screen_w - HUD_WIDTH) / 2).max(0);
    let y = MARGIN_TOP;
    let _ = SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        x,
        y,
        HUD_WIDTH,
        new_h,
        SWP_NOACTIVATE | SWP_NOZORDER,
    );
}

unsafe fn create_comet_hicon() -> HICON {
    // ICO header (6 bytes) + 1 directory entry (16 bytes) = 22 bytes before PNG payload
    if COMET_ICO_BYTES.len() > 22 {
        if let Ok(icon) = CreateIconFromResourceEx(
            &COMET_ICO_BYTES[22..],
            true,
            0x0003_0000,
            32,
            32,
            LR_DEFAULTCOLOR,
        ) {
            return icon;
        }
    }
    HICON::default()
}

unsafe fn tray_add(hwnd: HWND, icon: HICON) {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAYICON,
        hIcon: icon,
        ..Default::default()
    };
    let tip: Vec<u16> = "Commet - AI Computer-Use Agent".encode_utf16().collect();
    let n = tip.len().min(nid.szTip.len().saturating_sub(1));
    nid.szTip[..n].copy_from_slice(&tip[..n]);
    let _ = Shell_NotifyIconW(NIM_ADD, &nid);
}

unsafe fn tray_remove(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        ..Default::default()
    };
    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            let wd = &mut *(cs.lpCreateParams as *mut WindowData);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);

            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let ui_font = CreateFontW(
                14,
                0,
                0,
                0,
                400,
                0,
                0,
                0,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                CLEARTYPE_QUALITY.0 as u32,
                (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                w!("Segoe UI"),
            );

            let snapshot = wd.state.lock().map(|g| g.clone()).unwrap_or_default();

            // Circular-style 'O' Settings button on the right of the pill
            wd.btn_settings = CreateWindowExW(
                Default::default(),
                w!("BUTTON"),
                w!("O"),
                WS_CHILD
                    | WS_VISIBLE
                    | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_PUSHBUTTON),
                HUD_WIDTH - 72,
                PILL_TOP + 15,
                26,
                24,
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::HMENU(ID_BTN_SETTINGS as *mut _),
                hinst,
                None,
            )
            .unwrap_or_default();

            // Compact 'X' close button next to it
            wd.btn_close = CreateWindowExW(
                Default::default(),
                w!("BUTTON"),
                w!("X"),
                WS_CHILD
                    | WS_VISIBLE
                    | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_PUSHBUTTON),
                HUD_WIDTH - 42,
                PILL_TOP + 15,
                22,
                24,
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::HMENU(ID_BTN_CLOSE as *mut _),
                hinst,
                None,
            )
            .unwrap_or_default();

            let drawer_top = HUD_COMPACT_H + 10;
            wd.combo_preset = CreateWindowExW(
                Default::default(),
                w!("COMBOBOX"),
                w!(""),
                WS_CHILD
                    | WS_TABSTOP
                    | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(CBS_DROPDOWNLIST),
                110,
                drawer_top,
                HUD_WIDTH - 134,
                160,
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::HMENU(ID_COMBO_PRESET as *mut _),
                hinst,
                None,
            )
            .unwrap_or_default();

            for label in [
                w!("Local Ollama (HTTP)"),
                w!("Gemini API (HTTP)"),
                w!("OpenAI API (HTTP)"),
                w!("WebSocket Stream (WS)"),
            ] {
                SendMessageW(
                    wd.combo_preset,
                    CB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(label.as_ptr() as isize),
                );
            }
            SendMessageW(
                wd.combo_preset,
                CB_SETCURSEL,
                WPARAM(snapshot.preset_idx),
                LPARAM(0),
            );

            let url_w = to_wide(&snapshot.url);
            wd.edit_url = CreateWindowExW(
                Default::default(),
                w!("EDIT"),
                windows::core::PCWSTR(url_w.as_ptr()),
                WS_CHILD
                    | WS_BORDER
                    | WS_TABSTOP
                    | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(ES_AUTOHSCROLL),
                110,
                drawer_top + 36,
                HUD_WIDTH - 134,
                24,
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::HMENU(ID_EDIT_URL as *mut _),
                hinst,
                None,
            )
            .unwrap_or_default();

            let model_w = to_wide(&snapshot.model);
            wd.edit_model = CreateWindowExW(
                Default::default(),
                w!("EDIT"),
                windows::core::PCWSTR(model_w.as_ptr()),
                WS_CHILD
                    | WS_BORDER
                    | WS_TABSTOP
                    | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(ES_AUTOHSCROLL),
                110,
                drawer_top + 70,
                HUD_WIDTH - 134,
                24,
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::HMENU(ID_EDIT_MODEL as *mut _),
                hinst,
                None,
            )
            .unwrap_or_default();

            let key_w = to_wide(&snapshot.api_key);
            wd.edit_key = CreateWindowExW(
                Default::default(),
                w!("EDIT"),
                windows::core::PCWSTR(key_w.as_ptr()),
                WS_CHILD
                    | WS_BORDER
                    | WS_TABSTOP
                    | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(
                        ES_AUTOHSCROLL | ES_PASSWORD,
                    ),
                110,
                drawer_top + 104,
                HUD_WIDTH - 134,
                24,
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::HMENU(ID_EDIT_KEY as *mut _),
                hinst,
                None,
            )
            .unwrap_or_default();

            wd.combo_stream = CreateWindowExW(
                Default::default(),
                w!("COMBOBOX"),
                w!(""),
                WS_CHILD
                    | WS_TABSTOP
                    | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(CBS_DROPDOWNLIST),
                110,
                drawer_top + 138,
                HUD_WIDTH - 134,
                100,
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::HMENU(ID_COMBO_STREAM as *mut _),
                hinst,
                None,
            )
            .unwrap_or_default();

            for label in [w!("Per-Step Snapshot"), w!("Continuous Stream (Live)")] {
                SendMessageW(
                    wd.combo_stream,
                    CB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(label.as_ptr() as isize),
                );
            }
            SendMessageW(
                wd.combo_stream,
                CB_SETCURSEL,
                WPARAM(if snapshot.continuous_stream { 1 } else { 0 }),
                LPARAM(0),
            );

            wd.btn_apply = CreateWindowExW(
                Default::default(),
                w!("BUTTON"),
                w!("Apply & Connect"),
                WS_CHILD
                    | WS_TABSTOP
                    | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_PUSHBUTTON),
                HUD_WIDTH - 156,
                drawer_top + 178,
                132,
                32,
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::HMENU(ID_BTN_APPLY as *mut _),
                hinst,
                None,
            )
            .unwrap_or_default();

            for ctrl in [
                wd.btn_settings,
                wd.btn_close,
                wd.combo_preset,
                wd.combo_stream,
                wd.edit_url,
                wd.edit_model,
                wd.edit_key,
                wd.btn_apply,
            ] {
                SendMessageW(ctrl, WM_SETFONT, WPARAM(ui_font.0 as usize), LPARAM(1));
            }
            set_drawer_visibility(wd, false);
            wd.tray_icon = create_comet_hicon();
            if !wd.tray_icon.is_invalid() {
                tray_add(hwnd, wd.tray_icon);
            }

            LRESULT(0)
        }
        WM_TRAYICON => {
            let ev = lparam.0 as u32;
            if ev == WM_LBUTTONUP {
                let visible = IsWindowVisible(hwnd).as_bool();
                let _ = ShowWindow(hwnd, if visible { SW_HIDE } else { SW_SHOWNOACTIVATE });
            } else if ev == WM_RBUTTONUP {
                if let Ok(menu) = CreatePopupMenu() {
                    let _ = AppendMenuW(menu, MF_STRING, ID_TRAY_TOGGLE, w!("Show / Hide HUD"));
                    let _ = AppendMenuW(menu, MF_STRING, ID_TRAY_SETTINGS, w!("Settings"));
                    let _ = AppendMenuW(menu, MF_STRING, ID_TRAY_EXIT, w!("Exit Commet"));
                    let mut pt = windows::Win32::Foundation::POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    let _ = SetForegroundWindow(hwnd);
                    let _ = TrackPopupMenu(menu, TPM_BOTTOMALIGN | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, None);
                    let _ = DestroyMenu(menu);
                }
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowData;
            if ptr.is_null() {
                return LRESULT(0);
            }
            let wd = &*ptr;
            let id = (wparam.0 & 0xFFFF) as usize;
            let code = ((wparam.0 >> 16) & 0xFFFF) as u32;

            match id {
                ID_BTN_CLOSE | ID_TRAY_EXIT => {
                    tray_remove(hwnd);
                    eprintln!("\n[commet] Closed from HUD/Tray.");
                    std::process::exit(0);
                }
                ID_TRAY_TOGGLE => {
                    let visible = IsWindowVisible(hwnd).as_bool();
                    let _ = ShowWindow(hwnd, if visible { SW_HIDE } else { SW_SHOWNOACTIVATE });
                }
                ID_TRAY_SETTINGS => {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    if let Ok(mut s) = wd.state.lock() {
                        s.expanded = true;
                    }
                    resize_hud_window(hwnd, true);
                    set_drawer_visibility(wd, true);
                    let _ = InvalidateRect(hwnd, None, true);
                }
                ID_BTN_SETTINGS => {
                    let expanded = if let Ok(mut s) = wd.state.lock() {
                        s.expanded = !s.expanded;
                        s.expanded
                    } else {
                        false
                    };
                    resize_hud_window(hwnd, expanded);
                    set_drawer_visibility(wd, expanded);
                    let _ = InvalidateRect(hwnd, None, true);
                }
                ID_COMBO_PRESET if code == CBN_SELCHANGE => {
                    let idx = SendMessageW(wd.combo_preset, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0
                        as usize;
                    apply_preset(wd, idx);
                }
                ID_BTN_APPLY => {
                    let idx = SendMessageW(wd.combo_preset, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0
                        as usize;
                    let stream_idx =
                        SendMessageW(wd.combo_stream, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0 as usize;
                    let continuous_stream = stream_idx == 1;
                    let url = read_window_text(wd.edit_url);
                    let model = read_window_text(wd.edit_model);
                    let api_key = read_window_text(wd.edit_key);
                    let is_ws = idx == 3 || url.starts_with("ws://") || url.starts_with("wss://");

                    if let Ok(mut s) = wd.state.lock() {
                        s.preset_idx = idx;
                        s.continuous_stream = continuous_stream;
                        s.url = url.clone();
                        s.model = model.clone();
                        s.api_key = api_key.clone();
                        s.expanded = false;
                        s.status = "CONNECTED".to_string();
                        s.step_info = format!(
                            "{} • {}",
                            model,
                            if continuous_stream { "Live Stream" } else { "Snapshot" }
                        );
                    }

                    // Persist endpoint + API key so restarting Commet keeps the user's setup.
                    crate::config::persist_endpoint(
                        is_ws,
                        continuous_stream,
                        &url,
                        &model,
                        &api_key,
                    );

                    let _ = wd.config_tx.send(EndpointConfig {
                        is_ws,
                        continuous_stream,
                        url,
                        model,
                        api_key,
                    });

                    resize_hud_window(hwnd, false);
                    set_drawer_visibility(wd, false);
                    let _ = InvalidateRect(hwnd, None, true);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_TIMER => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WindowData;
            if !ptr.is_null() {
                if let Ok(mut s) = (*ptr).state.lock() {
                    s.tick = s.tick.wrapping_add(1);
                }
            }
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let screen_hdc = BeginPaint(hwnd, &mut ps);

            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WindowData;
            let snapshot = if !ptr.is_null() {
                (*ptr).state.lock().map(|g| g.clone()).unwrap_or_default()
            } else {
                HudState::default()
            };

            let cur_h = if snapshot.expanded {
                HUD_EXPANDED_H
            } else {
                HUD_COMPACT_H
            };

            // Offscreen double-buffer to eliminate all GDI flicker
            let hdc = CreateCompatibleDC(screen_hdc);
            let mem_bmp = CreateCompatibleBitmap(screen_hdc, HUD_WIDTH, cur_h);
            let old_bmp = SelectObject(hdc, mem_bmp);

            // Clear entire window with transparent color key
            let key_brush = CreateSolidBrush(rgb(KEY_R, KEY_G, KEY_B));
            let full_rect = RECT {
                left: 0,
                top: 0,
                right: HUD_WIDTH,
                bottom: cur_h,
            };
            FillRect(hdc, &full_rect, key_brush);
            let _ = DeleteObject(key_brush);

            let (br, bg, bb) = state_border_color(&snapshot.status);

            // Expanded Settings Drawer Card (drawn behind the pill)
            if snapshot.expanded {
                let drawer_pen = CreatePen(PS_SOLID, 2, rgb(br, bg, bb));
                let drawer_brush = CreateSolidBrush(rgb(13, 24, 36));
                let op = SelectObject(hdc, drawer_pen);
                let ob = SelectObject(hdc, drawer_brush);
                let _ = RoundRect(
                    hdc,
                    16,
                    PILL_TOP + PILL_HEIGHT / 2,
                    HUD_WIDTH - 16,
                    HUD_EXPANDED_H - 4,
                    22,
                    22,
                );
                SelectObject(hdc, op);
                SelectObject(hdc, ob);
                let _ = DeleteObject(drawer_pen);
                let _ = DeleteObject(drawer_brush);
            }

            // Main Pill Bar with Dynamic Glowing State Border
            let pill_pen = CreatePen(PS_SOLID, 3, rgb(br, bg, bb));
            let pill_brush = CreateSolidBrush(rgb(14, 24, 38));
            let old_pen = SelectObject(hdc, pill_pen);
            let old_brush = SelectObject(hdc, pill_brush);
            let _ = RoundRect(
                hdc,
                8,
                PILL_TOP,
                HUD_WIDTH - 8,
                PILL_TOP + PILL_HEIGHT,
                PILL_HEIGHT,
                PILL_HEIGHT,
            );
            SelectObject(hdc, old_pen);
            SelectObject(hdc, old_brush);
            let _ = DeleteObject(pill_pen);
            let _ = DeleteObject(pill_brush);

            // Animated Audio / Activity Equalizer Bars on the left inside the pill
            let bar_brush = CreateSolidBrush(rgb(br, bg, bb));
            let bar_pen = CreatePen(PS_SOLID, 1, rgb(br, bg, bb));
            let obp = SelectObject(hdc, bar_pen);
            let obb = SelectObject(hdc, bar_brush);
            for i in 0..4 {
                let bx = 34 + i * 7;
                let phase = ((snapshot.tick as i32 + i * 3) % 8 - 4).abs();
                let bar_h = 8 + phase * 3;
                let cy = PILL_TOP + PILL_HEIGHT / 2;
                let _ = RoundRect(hdc, bx, cy - bar_h / 2, bx + 4, cy + bar_h / 2, 3, 3);
            }
            SelectObject(hdc, obp);
            SelectObject(hdc, obb);
            let _ = DeleteObject(bar_brush);
            let _ = DeleteObject(bar_pen);

            // Drifting Snowflakes inside the pill (like '*' in the sketch)
            let snow_pen = CreatePen(PS_SOLID, 1, rgb(225, 244, 255));
            let snow_brush = CreateSolidBrush(rgb(225, 244, 255));
            let osp = SelectObject(hdc, snow_pen);
            let osb = SelectObject(hdc, snow_brush);
            for i in 0..6 {
                let sx = 120 + (i * 58 + (snapshot.tick as i32)) % 320;
                let sy = PILL_TOP + 8 + ((snapshot.tick as i32 / 2 + i * 11) % (PILL_HEIGHT - 16));
                let _ = Ellipse(hdc, sx - 1, sy - 1, sx + 2, sy + 2);
            }
            SelectObject(hdc, osp);
            SelectObject(hdc, osb);
            let _ = DeleteObject(snow_pen);
            let _ = DeleteObject(snow_brush);

            // Santa Hat perched on the top-left corner of the pill (matching sketch!)
            let red_brush = CreateSolidBrush(rgb(212, 38, 52));
            let red_pen = CreatePen(PS_SOLID, 1, rgb(160, 22, 34));
            let orp = SelectObject(hdc, red_pen);
            let orb = SelectObject(hdc, red_brush);
            let hat_pts = [
                POINT { x: 22, y: PILL_TOP + 4 },
                POINT { x: 54, y: PILL_TOP + 2 },
                POINT { x: 28, y: 4 },
            ];
            let _ = Polygon(hdc, &hat_pts);
            SelectObject(hdc, orp);
            SelectObject(hdc, orb);
            let _ = DeleteObject(red_brush);
            let _ = DeleteObject(red_pen);

            // White fluffy hat brim & pom-pom
            let white_brush = CreateSolidBrush(rgb(248, 250, 252));
            let white_pen = CreatePen(PS_SOLID, 1, rgb(203, 213, 225));
            let owp = SelectObject(hdc, white_pen);
            let owb = SelectObject(hdc, white_brush);
            let _ = RoundRect(hdc, 18, PILL_TOP - 1, 58, PILL_TOP + 9, 8, 8);
            let _ = Ellipse(hdc, 18, 2, 29, 13);
            SelectObject(hdc, owp);
            SelectObject(hdc, owb);
            let _ = DeleteObject(white_brush);
            let _ = DeleteObject(white_pen);

            let _ = SetBkMode(hdc, TRANSPARENT);

            let status_font = CreateFontW(
                16,
                0,
                0,
                0,
                700,
                0,
                0,
                0,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                CLEARTYPE_QUALITY.0 as u32,
                (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                w!("Segoe UI"),
            );
            let msg_font = CreateFontW(
                14,
                0,
                0,
                0,
                400,
                0,
                0,
                0,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                CLEARTYPE_QUALITY.0 as u32,
                (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                w!("Segoe UI"),
            );

            // Status & Message inside the pill
            let old_font = SelectObject(hdc, status_font);
            SetTextColor(hdc, rgb(br, bg, bb));
            let mut status_w = to_wide(&snapshot.status);
            let mut r_status = RECT {
                left: 70,
                top: PILL_TOP + 7,
                right: HUD_WIDTH - 82,
                bottom: PILL_TOP + 27,
            };
            DrawTextW(
                hdc,
                &mut status_w,
                &mut r_status,
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
            );

            SelectObject(hdc, msg_font);
            SetTextColor(hdc, rgb(240, 247, 255));
            let sub = if snapshot.message.is_empty() {
                snapshot.step_info.clone()
            } else {
                format!("{}  •  {}", snapshot.message, snapshot.step_info)
            };
            let mut msg_w = to_wide(&sub);
            let mut r_msg = RECT {
                left: 70,
                top: PILL_TOP + 27,
                right: HUD_WIDTH - 82,
                bottom: PILL_TOP + 47,
            };
            DrawTextW(
                hdc,
                &mut msg_w,
                &mut r_msg,
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
            );

            if snapshot.expanded {
                let drawer_top = HUD_COMPACT_H + 10;
                let div_pen = CreatePen(PS_SOLID, 1, rgb(36, 62, 86));
                let odp = SelectObject(hdc, div_pen);
                let _ = MoveToEx(hdc, 28, HUD_COMPACT_H + 2, None);
                let _ = LineTo(hdc, HUD_WIDTH - 28, HUD_COMPACT_H + 2);
                SelectObject(hdc, odp);
                let _ = DeleteObject(div_pen);

                SetTextColor(hdc, rgb(180, 220, 245));
                for (lbl, y_pos) in [
                    ("Provider:", drawer_top + 3),
                    ("Endpoint:", drawer_top + 39),
                    ("Model:", drawer_top + 73),
                    ("API Key:", drawer_top + 107),
                    ("Screen:", drawer_top + 141),
                ] {
                    let mut lw = to_wide(lbl);
                    let mut rl = RECT {
                        left: 28,
                        top: y_pos,
                        right: 106,
                        bottom: y_pos + 22,
                    };
                    DrawTextW(hdc, &mut lw, &mut rl, DT_LEFT | DT_SINGLELINE);
                }
            }

            SelectObject(hdc, old_font);
            let _ = DeleteObject(status_font);
            let _ = DeleteObject(msg_font);

            let _ = BitBlt(screen_hdc, 0, 0, HUD_WIDTH, cur_h, hdc, 0, 0, SRCCOPY);
            SelectObject(hdc, old_bmp);
            let _ = DeleteObject(mem_bmp);
            let _ = DeleteDC(hdc);

            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_CLOSE | WM_DESTROY => {
            let _ = KillTimer(hwnd, TIMER_ID);
            tray_remove(hwnd);
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowData;
            if !ptr.is_null() && !(*ptr).tray_icon.is_invalid() {
                let _ = DestroyIcon((*ptr).tray_icon);
            }
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
