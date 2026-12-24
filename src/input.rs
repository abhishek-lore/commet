use anyhow::{bail, Context, Result};
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, CREATE_NO_WINDOW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::HiDpi::{
    AreDpiAwarenessContextsEqual, GetThreadDpiAwarenessContext, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
    KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT, VIRTUAL_KEY,
    VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_F10, VK_F11, VK_F12,
    VK_F2, VK_F3, VK_F4, VK_F5, VK_F6, VK_F7, VK_F8, VK_F9, VK_HOME, VK_LEFT, VK_LWIN, VK_MENU,
    VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CallNextHookEx, DispatchMessageW, EnumWindows, GetCursorPos,
    GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindow, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, SetCursorPos,
    SetForegroundWindow, SetWindowsHookExW, ShowWindow, SwitchToThisWindow, TranslateMessage,
    GW_OWNER, HHOOK, KBDLLHOOKSTRUCT, MSG, SM_CXSCREEN, SM_CYSCREEN, SW_MINIMIZE, SW_RESTORE,
    SW_SHOW, SW_SHOWNORMAL, WH_KEYBOARD_LL, WM_KEYDOWN, WM_SYSKEYDOWN,
};

static KILL_SWITCH_TRIGGERED: AtomicBool = AtomicBool::new(false);

/// Pointer motion is sampled at ~90 Hz. Intermediate absolute mouse moves are
/// what make hover, drag, freehand drawing, and scroll-under-pointer reliable.
const MOVE_TICK_MS: u64 = 11;
const APPROACH_SETTLE_MS: u64 = 65;
const CLICK_HOLD_MS: u64 = 45;
const DOUBLE_CLICK_GAP_MS: u64 = 85;
const DRAG_HOLD_MS: u64 = 60;

/// Ensures the process is per-monitor DPI aware. The embedded application
/// manifest declares Per-Monitor V2 at process start (before any dependency
/// can create a window); this runtime call is a fallback for builds or hosts
/// where the manifest was not applied, and the return value reports whether
/// the calling thread really is PMv2 aware afterwards.
pub fn enable_per_monitor_dpi() -> bool {
    unsafe {
        let current = GetThreadDpiAwarenessContext();
        let already_pmv2 =
            AreDpiAwarenessContextsEqual(current, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
                .as_bool();
        if already_pmv2 {
            return true;
        }
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_ok() {
            return true;
        }
        AreDpiAwarenessContextsEqual(
            GetThreadDpiAwarenessContext(),
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        )
        .as_bool()
    }
}

/// Installs a global low-level keyboard hook (`WH_KEYBOARD_LL`) on a dedicated thread
/// so tapping `F12` or `Ctrl+Alt+X` terminates the agent immediately regardless of focus
/// or in-flight network requests.
pub fn spawn_kill_switch_hook() {
    std::thread::spawn(|| unsafe {
        let hmod = GetModuleHandleW(None).unwrap_or_default();
        let hook: HHOOK =
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), hmod, 0).unwrap_or_default();
        if hook.is_invalid() {
            return;
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
}

unsafe extern "system" fn ll_keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && (wparam.0 as u32 == WM_KEYDOWN || wparam.0 as u32 == WM_SYSKEYDOWN) {
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let is_f12 = kb.vkCode == VK_F12.0 as u32;
        let ctrl_down = (GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
        let alt_down = (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0;
        let is_ctrl_alt_x = kb.vkCode == b'X' as u32 && ctrl_down && alt_down;

        if is_f12 || is_ctrl_alt_x {
            KILL_SWITCH_TRIGGERED.store(true, Ordering::SeqCst);
            release_held_inputs();
            // Request cooperative shutdown instead of calling process::exit
            // from inside the hook: the HUD/message loop and tray icon are
            // torn down cleanly and in-flight awaits are cancelled by select!.
            crate::hud::request_shutdown();
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// Best-effort release of mouse buttons/modifiers that could be left down if the
/// kill-switch fires mid-drag or mid-hotkey before the process exits.
unsafe fn release_held_inputs() {
    let mut inputs = vec![
        mouse_event(0, 0, 0, MOUSEEVENTF_LEFTUP),
        mouse_event(0, 0, 0, MOUSEEVENTF_RIGHTUP),
    ];
    for vk in [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN] {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) as u16,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
}

/// Returns true if the emergency kill-switch (`F12` or `Ctrl+Alt+X`) was triggered.
pub fn is_kill_switch_pressed() -> bool {
    KILL_SWITCH_TRIGGERED.load(Ordering::SeqCst)
        || unsafe { (GetAsyncKeyState(VK_F12.0 as i32) as u16 & 0x8000) != 0 }
}

fn cancel_requested() -> bool {
    is_kill_switch_pressed() || crate::hud::shutdown_requested()
}

fn sleep_ms(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn primary_size() -> (i32, i32) {
    let w = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(1);
    let h = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(1);
    (w, h)
}

/// Converts normalized `[0..1000]` model coordinates to the primary monitor's
/// pixel grid. Using `size - 1` matches the last pixel instead of overshooting
/// the screen edge by one pixel.
fn norm_to_pixel(nx: f32, ny: f32, w: i32, h: i32) -> (i32, i32) {
    let w = w.max(1);
    let h = h.max(1);
    let px = ((nx.clamp(0.0, 1000.0) / 1000.0) * (w - 1).max(1) as f32).round() as i32;
    let py = ((ny.clamp(0.0, 1000.0) / 1000.0) * (h - 1).max(1) as f32).round() as i32;
    (px.clamp(0, w - 1), py.clamp(0, h - 1))
}

fn pixel_to_abs(px: i32, py: i32, w: i32, h: i32) -> (i32, i32) {
    let w = w.max(1);
    let h = h.max(1);
    let ax = ((px.clamp(0, w - 1) as f32 / (w - 1).max(1) as f32) * 65535.0).round() as i32;
    let ay = ((py.clamp(0, h - 1) as f32 / (h - 1).max(1) as f32) * 65535.0).round() as i32;
    (ax, ay)
}

fn send_inputs(inputs: &[INPUT]) -> Result<()> {
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        bail!("SendInput sent {sent} of {} events", inputs.len());
    }
    Ok(())
}

fn mouse_event(
    dx: i32,
    dy: i32,
    mouse_data: u32,
    flags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS,
) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn abs_mouse_flags() -> windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS {
    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE
}

fn send_pixel_move(px: i32, py: i32) -> Result<()> {
    let (w, h) = primary_size();
    let (dx, dy) = pixel_to_abs(px, py, w, h);
    send_inputs(&[mouse_event(dx, dy, 0, abs_mouse_flags())])
}

fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Computes a human-like travel time from pixel distance: short hops remain
/// snappy, while long jumps ease across the screen instead of teleporting.
fn travel_ms(from: (i32, i32), to: (i32, i32), base_ms: u64, ms_per_px: f32, cap_ms: u64) -> u64 {
    let dx = (to.0 - from.0) as f64;
    let dy = (to.1 - from.1) as f64;
    let dist = (dx * dx + dy * dy).sqrt() as f32;
    (base_ms as f32 + dist * ms_per_px).clamp(base_ms as f32, cap_ms.max(base_ms) as f32) as u64
}

fn glide_linear(from: (i32, i32), to: (i32, i32), duration_ms: u64) -> Result<()> {
    let dx = (to.0 - from.0) as f64;
    let dy = (to.1 - from.1) as f64;
    if (dx * dx + dy * dy).sqrt() < 1.0 {
        return send_pixel_move(to.0, to.1);
    }
    let steps = ((duration_ms / MOVE_TICK_MS).max(6).min(96)) as i32;
    for i in 1..=steps {
        if cancel_requested() {
            bail!("Pointer motion interrupted");
        }
        let t = i as f32 / steps as f32;
        let eased = smoothstep(t);
        let px = from.0 + ((to.0 - from.0) as f32 * eased).round() as i32;
        let py = from.1 + ((to.1 - from.1) as f32 * eased).round() as i32;
        send_pixel_move(px, py)?;
        if i < steps {
            sleep_ms(MOVE_TICK_MS);
        }
    }
    Ok(())
}

/// Smoothly glides the real pointer to a normalized target and waits a moment
/// for hover/focus states to settle before any click or drag starts.
fn move_pointer_to(nx: f32, ny: f32) -> Result<()> {
    let (w, h) = primary_size();
    let target = norm_to_pixel(nx, ny, w, h);
    let from = get_cursor_pos()
        .map(|p| (p.x.clamp(0, w - 1), p.y.clamp(0, h - 1)))
        .unwrap_or(target);
    let duration = travel_ms(from, target, 190, 0.14, 460);
    glide_linear(from, target, duration)?;
    sleep_ms(APPROACH_SETTLE_MS);
    Ok(())
}

/// Smoothly moves the pointer to normalized coordinates and leaves it there.
#[allow(dead_code)]
pub fn move_mouse(nx: f32, ny: f32) -> Result<()> {
    move_pointer_to(nx, ny)
}

fn press_release_at(
    nx: f32,
    ny: f32,
    down: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS,
    up: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS,
    hold_ms: u64,
) -> Result<()> {
    if cancel_requested() {
        bail!("Pointer click interrupted");
    }
    let (w, h) = primary_size();
    let (px, py) = norm_to_pixel(nx, ny, w, h);
    let (dx, dy) = pixel_to_abs(px, py, w, h);
    let flags = abs_mouse_flags();
    let down_res = send_inputs(&[mouse_event(dx, dy, 0, flags | down)]);
    sleep_ms(hold_ms);
    let up_res = send_inputs(&[mouse_event(dx, dy, 0, flags | up)]);
    down_res?;
    up_res
}

pub fn left_click(nx: f32, ny: f32) -> Result<()> {
    let saved = get_cursor_pos();
    let result = (|| -> Result<()> {
        move_pointer_to(nx, ny)?;
        press_release_at(
            nx,
            ny,
            MOUSEEVENTF_LEFTDOWN,
            MOUSEEVENTF_LEFTUP,
            CLICK_HOLD_MS,
        )
    })();
    restore_cursor_pos(saved);
    result
}

pub fn double_click(nx: f32, ny: f32) -> Result<()> {
    let saved = get_cursor_pos();
    let result = (|| -> Result<()> {
        move_pointer_to(nx, ny)?;
        for i in 0..2 {
            press_release_at(
                nx,
                ny,
                MOUSEEVENTF_LEFTDOWN,
                MOUSEEVENTF_LEFTUP,
                CLICK_HOLD_MS,
            )?;
            if i == 0 {
                sleep_ms(DOUBLE_CLICK_GAP_MS);
            }
        }
        Ok(())
    })();
    restore_cursor_pos(saved);
    result
}

pub fn right_click(nx: f32, ny: f32) -> Result<()> {
    let saved = get_cursor_pos();
    let result = (|| -> Result<()> {
        move_pointer_to(nx, ny)?;
        press_release_at(
            nx,
            ny,
            MOUSEEVENTF_RIGHTDOWN,
            MOUSEEVENTF_RIGHTUP,
            CLICK_HOLD_MS,
        )
    })();
    restore_cursor_pos(saved);
    result
}

/// Smoothly presses at `(x1,y1)`, drags along an interpolated path in small
/// steps (so Paint draws the whole stroke and sliders move continuously), then
/// releases at `(x2,y2)`.
pub fn drag(x1: f32, y1: f32, x2: f32, y2: f32) -> Result<()> {
    let saved = get_cursor_pos();
    let result = (|| -> Result<()> {
        move_pointer_to(x1, y1)?;
        if cancel_requested() {
            bail!("Pointer drag interrupted");
        }
        let (w, h) = primary_size();
        let start = norm_to_pixel(x1, y1, w, h);
        let end = norm_to_pixel(x2, y2, w, h);
        let (sx, sy) = pixel_to_abs(start.0, start.1, w, h);
        let (ex, ey) = pixel_to_abs(end.0, end.1, w, h);
        let flags = abs_mouse_flags();

        send_inputs(&[mouse_event(sx, sy, 0, flags | MOUSEEVENTF_LEFTDOWN)])?;
        sleep_ms(DRAG_HOLD_MS);
        let duration = travel_ms(start, end, 260, 0.35, 1400);
        let trace = glide_linear(start, end, duration);
        sleep_ms(35);
        let up = send_inputs(&[mouse_event(ex, ey, 0, flags | MOUSEEVENTF_LEFTUP)]);
        trace?;
        up
    })();
    restore_cursor_pos(saved);
    result
}

fn dedupe_points(points: &[(i32, i32)]) -> Vec<(i32, i32)> {
    let mut out = Vec::with_capacity(points.len());
    for &p in points {
        if out.last() != Some(&p) {
            out.push(p);
        }
    }
    out
}

/// Builds a smooth Catmull-Rom polyline through model-supplied points.
/// Two-point strokes remain straight lines (useful for Paint's line tool).
fn catmull_rom_path(points: &[(i32, i32)]) -> Vec<(i32, i32)> {
    let pts = dedupe_points(points);
    if pts.len() <= 2 {
        return pts;
    }
    let mut out = Vec::with_capacity(pts.len() * 8);
    out.push(pts[0]);
    for i in 0..pts.len() - 1 {
        let p0 = pts[i.saturating_sub(1)];
        let p1 = pts[i];
        let p2 = pts[i + 1];
        let p3 = pts[(i + 2).min(pts.len() - 1)];
        let dx = (p2.0 - p1.0) as f32;
        let dy = (p2.1 - p1.1) as f32;
        let dist = (dx * dx + dy * dy).sqrt();
        let subdivisions = ((dist / 7.0).ceil() as usize).clamp(4, 28);
        for s in 1..=subdivisions {
            let t = s as f32 / subdivisions as f32;
            let t2 = t * t;
            let t3 = t2 * t;
            let interp = |a: f32, b: f32, c: f32, d: f32| {
                0.5 * ((2.0 * b)
                    + (-a + c) * t
                    + (2.0 * a - 5.0 * b + 4.0 * c - d) * t2
                    + (-a + 3.0 * b - 3.0 * c + d) * t3)
            };
            let x = interp(p0.0 as f32, p1.0 as f32, p2.0 as f32, p3.0 as f32);
            let y = interp(p0.1 as f32, p1.1 as f32, p2.1 as f32, p3.1 as f32);
            out.push((x.round() as i32, y.round() as i32));
        }
    }
    out
}

/// Tracks a dense pixel path at steady speed, emitting one move per ~11 ms so
/// Paint receives a continuous freehand stroke rather than two endpoints.
fn trace_path(path: &[(i32, i32)], duration_ms: u64) -> Result<()> {
    if path.len() < 2 {
        return Ok(());
    }
    let (w, h) = primary_size();
    let mut cumulative: Vec<f64> = Vec::with_capacity(path.len());
    cumulative.push(0.0);
    for pair in path.windows(2) {
        let dx = (pair[1].0 - pair[0].0) as f64;
        let dy = (pair[1].1 - pair[0].1) as f64;
        let last = cumulative.last().copied().unwrap_or(0.0);
        cumulative.push(last + (dx * dx + dy * dy).sqrt());
    }
    let total = cumulative.last().copied().unwrap_or(0.0);
    if total < 0.5 {
        return Ok(());
    }
    let steps = ((duration_ms / MOVE_TICK_MS).max(8).min(220)) as i32;
    let mut seg = 0usize;
    for i in 1..=steps {
        if cancel_requested() {
            bail!("Pointer motion interrupted");
        }
        let target = total * i as f64 / steps as f64;
        while seg + 1 < cumulative.len() - 1 && cumulative[seg + 1] < target {
            seg += 1;
        }
        let seg_len = cumulative[seg + 1] - cumulative[seg];
        let f = if seg_len > 0.0 {
            ((target - cumulative[seg]) / seg_len).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let px = path[seg].0 as f64 + (path[seg + 1].0 - path[seg].0) as f64 * f;
        let py = path[seg].1 as f64 + (path[seg + 1].1 - path[seg].1) as f64 * f;
        send_pixel_move(
            (px.round() as i32).clamp(0, w - 1),
            (py.round() as i32).clamp(0, h - 1),
        )?;
        if i < steps {
            sleep_ms(MOVE_TICK_MS);
        }
    }
    let last = *path.last().unwrap();
    send_pixel_move(last.0, last.1)
}

/// Draws a smooth freehand stroke through normalized `[0..1000]` points.
pub fn stroke(points: &[(f32, f32)]) -> Result<()> {
    if points.len() < 2 {
        bail!("Stroke requires at least two points");
    }
    let points = if points.len() > 96 {
        &points[..96]
    } else {
        points
    };
    let saved = get_cursor_pos();
    let result = (|| -> Result<()> {
        move_pointer_to(points[0].0, points[0].1)?;
        if cancel_requested() {
            bail!("Pointer stroke interrupted");
        }
        let (w, h) = primary_size();
        let pixel_points: Vec<(i32, i32)> = points
            .iter()
            .map(|(x, y)| norm_to_pixel(*x, *y, w, h))
            .collect();
        let path = catmull_rom_path(&pixel_points);
        if path.len() < 2 {
            return Ok(());
        }
        let start = path[0];
        let (sx, sy) = pixel_to_abs(start.0, start.1, w, h);
        let flags = abs_mouse_flags();
        send_inputs(&[mouse_event(sx, sy, 0, flags | MOUSEEVENTF_LEFTDOWN)])?;
        sleep_ms(DRAG_HOLD_MS);

        let mut length = 0.0f32;
        for pair in path.windows(2) {
            let dx = (pair[1].0 - pair[0].0) as f32;
            let dy = (pair[1].1 - pair[0].1) as f32;
            length += (dx * dx + dy * dy).sqrt();
        }
        let duration = (280.0 + length * 0.45).clamp(320.0, 2200.0) as u64;
        let trace = trace_path(&path, duration);
        sleep_ms(35);
        let last = *path.last().unwrap();
        let (ex, ey) = pixel_to_abs(last.0, last.1, w, h);
        let up = send_inputs(&[mouse_event(ex, ey, 0, flags | MOUSEEVENTF_LEFTUP)]);
        trace?;
        up
    })();
    restore_cursor_pos(saved);
    result
}

pub fn get_cursor_pos() -> Option<POINT> {
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_ok() {
        Some(pt)
    } else {
        None
    }
}

pub fn restore_cursor_pos(pt: Option<POINT>) {
    if let Some(p) = pt {
        unsafe {
            let _ = SetCursorPos(p.x, p.y);
        }
    }
}

pub fn minimize_foreground() -> Result<()> {
    unsafe {
        let self_pid = std::process::id();
        let fg = GetForegroundWindow();
        if !fg.is_invalid() {
            let mut fg_pid = 0u32;
            GetWindowThreadProcessId(fg, Some(&mut fg_pid));
            if fg_pid != self_pid {
                let _ = ShowWindow(fg, SW_MINIMIZE);
                return Ok(());
            }
        }

        // Foreground was Commet's own HUD (e.g., right after clicking Settings/Apply);
        // find the topmost visible non-Commet app window and minimize that instead.
        unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let self_pid = lparam.0 as u32;
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return BOOL(1);
            }
            if GetWindowTextLengthW(hwnd) == 0 {
                return BOOL(1);
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != self_pid {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
                return BOOL(0);
            }
            BOOL(1)
        }

        let _ = EnumWindows(Some(enum_proc), LPARAM(self_pid as isize));
    }
    Ok(())
}

pub async fn run_shell(command: &str) -> Result<()> {
    use std::process::Stdio;
    use tokio::process::Command;

    let mut child = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            command,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0)
        .kill_on_drop(true)
        .spawn()
        .context("Failed to spawn PowerShell")?;

    match tokio::time::timeout(Duration::from_secs(45), child.wait()).await {
        Ok(status_res) => {
            let status = status_res.context("Failed to wait for PowerShell")?;
            if !status.success() {
                bail!("PowerShell command failed with status: {status}");
            }
            Ok(())
        }
        Err(_) => {
            let _ = child.kill().await;
            bail!("PowerShell command timed out after 45s");
        }
    }
}

/// Smoothly scrolls the mouse wheel. When `nx`/`ny` are supplied, the pointer
/// glides to that pane first (without the old "jump to screen center" hack),
/// emits wheel notches at a human-like cadence, then restores the user's cursor.
/// Without coordinates it scrolls wherever the pointer currently rests.
pub fn scroll(delta: i32, nx: Option<f32>, ny: Option<f32>) -> Result<()> {
    let delta = delta.clamp(-12, 12);
    if delta == 0 {
        return Ok(());
    }
    let saved = get_cursor_pos();
    let moved = matches!((nx, ny), (Some(_), Some(_)));
    let result = (|| -> Result<()> {
        if let (Some(x), Some(y)) = (nx, ny) {
            move_pointer_to(x, y)?;
        }
        let notches = delta.abs();
        let wheel_data = (delta.signum() * 120) as u32;
        for i in 0..notches {
            if cancel_requested() {
                bail!("Scroll interrupted");
            }
            send_inputs(&[mouse_event(0, 0, wheel_data, MOUSEEVENTF_WHEEL)])?;
            if i + 1 < notches {
                sleep_ms(30);
            }
        }
        Ok(())
    })();
    if moved {
        restore_cursor_pos(saved);
    }
    result
}

fn build_text_inputs(text: &str) -> Vec<INPUT> {
    let mut inputs = Vec::with_capacity(text.len() * 2);
    for code_unit in text.encode_utf16() {
        if code_unit == b'\n' as u16 || code_unit == b'\r' as u16 {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_RETURN,
                        wScan: 0,
                        dwFlags: Default::default(),
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_RETURN,
                        wScan: 0,
                        dwFlags: KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
            continue;
        }
        if code_unit == b'\t' as u16 {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_TAB,
                        wScan: 0,
                        dwFlags: Default::default(),
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_TAB,
                        wScan: 0,
                        dwFlags: KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
            continue;
        }
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: code_unit,
                    dwFlags: KEYEVENTF_UNICODE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: code_unit,
                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    inputs
}

pub fn type_text(text: &str) -> Result<()> {
    let inputs = build_text_inputs(text);
    if inputs.is_empty() {
        return Ok(());
    }
    send_inputs(&inputs)
}

/// Returns true when `target` names one of the common GUI apps handled by
/// [`app_identity`]. Used to route simple `shell` launch commands through
/// [`launch_target`] so they gain the same no-duplicate-window behavior.
pub fn is_known_app_target(target: &str) -> bool {
    let lower = target.trim().trim_matches('"').to_ascii_lowercase();
    let base = lower.rsplit(['\\', '/']).next().unwrap_or(&lower);
    let stem = base
        .strip_suffix(".exe")
        .unwrap_or(base)
        .trim_end_matches(':');
    known_app(stem).is_some()
}

fn known_app(stem: &str) -> Option<(&'static [&'static str], &'static [&'static str])> {
    let pair: (&'static [&'static str], &'static [&'static str]) = match stem {
        "paint" | "mspaint" | "ms-paint" | "ms paint" | "microsoft paint" => {
            (&["mspaint.exe", "paint.exe", "paintapp.exe"], &["paint"])
        }
        "chrome" | "google chrome" | "googlechrome" => {
            (&["chrome.exe", "chromium.exe"], &["google chrome"])
        }
        "edge" | "msedge" | "microsoft edge" => (&["msedge.exe"], &["microsoft edge"]),
        "firefox" | "mozilla firefox" => (&["firefox.exe"], &["mozilla firefox"]),
        "notepad" | "microsoft notepad" => (&["notepad.exe"], &["notepad"]),
        "explorer" | "file explorer" | "fileexplorer" | "windows explorer" | "this pc"
        | "my pc" => (&["explorer.exe"], &["file explorer"]),
        "code" | "vscode" | "vs code" | "visual studio code" => {
            (&["code.exe"], &["visual studio code"])
        }
        "cmd" | "command prompt" => (&["cmd.exe"], &["command prompt"]),
        "powershell" | "pwsh" | "windows powershell" => (
            &["powershell.exe", "pwsh.exe"],
            &["windows powershell", "powershell"],
        ),
        "calc" | "calculator" => (
            &["calculatorapp.exe", "calculator.exe", "calc.exe"],
            &["calculator"],
        ),
        "settings" | "windows settings" => {
            (&["systemsettings.exe"], &["settings", "windows settings"])
        }
        "taskmgr" | "task manager" => (&["taskmgr.exe"], &["task manager"]),
        "spotify" => (&["spotify.exe"], &["spotify"]),
        "discord" => (&["discord.exe"], &["discord"]),
        "vlc" => (&["vlc.exe"], &["vlc media player", "vlc"]),
        "word" | "microsoft word" | "winword" => (&["winword.exe"], &["microsoft word", "word"]),
        "excel" | "microsoft excel" => (&["excel.exe"], &["microsoft excel", "excel"]),
        "powerpoint" | "microsoft powerpoint" | "powerpnt" => {
            (&["powerpnt.exe"], &["microsoft powerpoint", "powerpoint"])
        }
        _ => return None,
    };
    Some(pair)
}

fn app_identity(target: &str) -> (Vec<String>, Vec<String>) {
    let lower = target.trim().trim_matches('"').to_ascii_lowercase();
    let base = lower.rsplit(['\\', '/']).next().unwrap_or(&lower);
    let stem = base
        .strip_suffix(".exe")
        .unwrap_or(base)
        .trim_end_matches(':');
    if let Some((exes, titles)) = known_app(stem) {
        return (
            exes.iter().map(|s| s.to_string()).collect(),
            titles.iter().map(|s| s.to_string()).collect(),
        );
    }
    if stem.is_empty() || lower.starts_with("http://") || lower.starts_with("https://") {
        return (Vec::new(), Vec::new());
    }
    (vec![format!("{stem}.exe")], vec![stem.to_string()])
}

fn process_exe_name(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        Some(
            path.rsplit(['\\', '/'])
                .next()
                .unwrap_or(&path)
                .to_ascii_lowercase(),
        )
    }
}

/// Matches an app name only as a whole window-title token ("Paint",
/// "Untitled - Paint", "Page - Google Chrome") instead of a loose substring, so
/// an unrelated window titled "How to paint..." is never mistaken for the app.
fn title_matches_app(title: &str, app_name: &str) -> bool {
    let app = app_name.trim().to_ascii_lowercase();
    if app.is_empty() {
        return false;
    }
    let title = title
        .trim()
        .trim_end_matches('*')
        .trim()
        .to_ascii_lowercase();
    if title == app {
        return true;
    }
    let Some(prefix) = title.strip_suffix(&app) else {
        return false;
    };
    let prefix = prefix.trim_end();
    let Some((before, separator)) = prefix.char_indices().next_back() else {
        return false;
    };
    matches!(separator, '-' | '–' | '—') && !prefix[..before].trim_end().is_empty()
}

struct FocusSearch {
    exes: Vec<String>,
    titles: Vec<String>,
    allow_title_fallback: bool,
    own_pid: u32,
    found: HWND,
}

unsafe extern "system" fn focus_enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let search = &mut *(lparam.0 as *mut FocusSearch);
    if !IsWindowVisible(hwnd).as_bool() {
        return BOOL(1);
    }
    // Only top-level app windows (not owned dialogs/popups).
    if let Ok(owner) = GetWindow(hwnd, GW_OWNER) {
        if !owner.is_invalid() {
            return BOOL(1);
        }
    }
    let len = GetWindowTextLengthW(hwnd);
    if len <= 0 {
        return BOOL(1);
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == 0 || pid == search.own_pid {
        return BOOL(1);
    }
    let mut title_buf = vec![0u16; (len as usize + 1).min(512)];
    let copied = GetWindowTextW(hwnd, &mut title_buf).max(0) as usize;
    let title = String::from_utf16_lossy(&title_buf[..copied]).to_ascii_lowercase();
    let mut matched = false;
    if let Some(exe) = process_exe_name(pid) {
        matched = search.exes.iter().any(|name| name == &exe);
    }
    if !matched && search.allow_title_fallback {
        matched = search
            .titles
            .iter()
            .any(|needle| title_matches_app(&title, needle));
    }
    if matched {
        search.found = hwnd;
        return BOOL(0);
    }
    BOOL(1)
}

/// Focuses an already-running app window instead of spawning another instance.
/// This is what stops repeated `launch mspaint` steps from opening Paint again
/// and again when a Paint window is already on screen.
pub fn focus_existing_app(target: &str) -> bool {
    unsafe {
        let (exes, titles) = app_identity(target);
        if exes.is_empty() && titles.is_empty() {
            return false;
        }
        let mut search = FocusSearch {
            exes,
            titles,
            allow_title_fallback: false,
            own_pid: std::process::id(),
            found: HWND::default(),
        };
        // Prefer an exact process match over window-title keywords (a browser tab
        // titled "how to paint..." must not shadow the actual Paint process).
        let _ = EnumWindows(
            Some(focus_enum_proc),
            LPARAM(&mut search as *mut FocusSearch as isize),
        );
        if search.found.is_invalid() {
            search.allow_title_fallback = true;
            let _ = EnumWindows(
                Some(focus_enum_proc),
                LPARAM(&mut search as *mut FocusSearch as isize),
            );
        }
        if search.found.is_invalid() {
            return false;
        }
        if IsIconic(search.found).as_bool() {
            let _ = ShowWindow(search.found, SW_RESTORE);
        } else {
            let _ = ShowWindow(search.found, SW_SHOW);
        }
        let _ = BringWindowToTop(search.found);
        if !SetForegroundWindow(search.found).as_bool() {
            SwitchToThisWindow(search.found, true);
        }
        true
    }
}

/// Resolves a Store/MSIX app execution alias (e.g. `notepad.exe` under
/// `%LOCALAPPDATA%\Microsoft\WindowsApps`) so `ShellExecuteW` doesn't fall back
/// to a bare `System32` binary missing its packaged runtime DLLs.
fn resolve_app_execution_alias(target: &str) -> Option<String> {
    let trimmed = target.trim().trim_matches('"');
    if trimmed.is_empty() || trimmed.contains(['\\', '/', ':']) {
        return None;
    }
    let stem = trimmed
        .strip_suffix(".exe")
        .or_else(|| trimmed.strip_suffix(".EXE"))
        .unwrap_or(trimmed);
    let local = std::env::var_os("LOCALAPPDATA")?;
    let candidate = std::path::PathBuf::from(local)
        .join("Microsoft")
        .join("WindowsApps")
        .join(format!("{stem}.exe"));
    candidate
        .exists()
        .then(|| candidate.to_string_lossy().into_owned())
}

/// Launches a target, or focuses an existing top-level window for that app.
/// Returns `Ok(true)` when an existing app window was focused and no new
/// process/window was spawned, `Ok(false)` when `ShellExecuteW` launched it.
pub fn launch_target(target: &str, args: Option<&str>) -> Result<bool> {
    let resolved_target = match target.trim().to_ascii_lowercase().as_str() {
        "mspaint" | "paint" | "ms paint" | "microsoft paint" => "ms-paint:",
        "notepad" | "microsoft notepad" => "notepad",
        "music" | "my music" => "shell:My Music",
        "downloads" => "shell:Downloads",
        "documents" => "shell:Personal",
        "my pc" | "this pc" | "file explorer" => "explorer.exe",
        _ => target.trim(),
    };

    let has_args = args.is_some_and(|a| !a.trim().is_empty());
    // With explicit arguments (e.g. Chrome + a URL, Paint + a file) the new
    // document/URL must be launched. Without args, reuse an open window.
    if !has_args && focus_existing_app(target) {
        return Ok(true);
    }

    let launch_file =
        resolve_app_execution_alias(resolved_target).unwrap_or_else(|| resolved_target.to_string());
    let op: Vec<u16> = "open\0".encode_utf16().collect();
    let file: Vec<u16> = launch_file.encode_utf16().chain(Some(0)).collect();
    let params: Option<Vec<u16>> = args
        .filter(|a| !a.trim().is_empty())
        .map(|a| a.encode_utf16().chain(Some(0)).collect());

    let hinst = unsafe {
        ShellExecuteW(
            None,
            windows::core::PCWSTR(op.as_ptr()),
            windows::core::PCWSTR(file.as_ptr()),
            params
                .as_ref()
                .map(|p| windows::core::PCWSTR(p.as_ptr()))
                .unwrap_or(windows::core::PCWSTR::null()),
            windows::core::PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };

    if (hinst.0 as isize) <= 32 {
        bail!(
            "ShellExecuteW failed to launch '{launch_file}' (code {})",
            hinst.0 as isize
        );
    }
    Ok(false)
}

fn is_extended_vk(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_LWIN
            | VK_UP
            | VK_DOWN
            | VK_LEFT
            | VK_RIGHT
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_DELETE
    )
}

pub fn hotkey(keys: &[String]) -> Result<()> {
    let vks: Vec<VIRTUAL_KEY> = keys
        .iter()
        .map(|k| parse_vk(k))
        .collect::<Result<Vec<_>>>()?;

    for &vk in &vks {
        let scan = unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) as u16 };
        let mut flags = Default::default();
        if is_extended_vk(vk) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        send_inputs(&[INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }])?;
        sleep_ms(12);
    }
    for &vk in vks.iter().rev() {
        let scan = unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) as u16 };
        let mut flags = KEYEVENTF_KEYUP;
        if is_extended_vk(vk) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        send_inputs(&[INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }])?;
        sleep_ms(10);
    }
    Ok(())
}

fn parse_vk(name: &str) -> Result<VIRTUAL_KEY> {
    let lower = name.trim().to_ascii_lowercase();
    let vk = match lower.as_str() {
        "ctrl" | "control" => VK_CONTROL,
        "alt" => VK_MENU,
        "shift" => VK_SHIFT,
        "win" | "super" | "meta" => VK_LWIN,
        "enter" | "return" => VK_RETURN,
        "tab" => VK_TAB,
        "esc" | "escape" => VK_ESCAPE,
        "space" => VK_SPACE,
        "backspace" => VK_BACK,
        "delete" | "del" => VK_DELETE,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" => VK_PRIOR,
        "pagedown" => VK_NEXT,
        "f1" => VK_F1,
        "f2" => VK_F2,
        "f3" => VK_F3,
        "f4" => VK_F4,
        "f5" => VK_F5,
        "f6" => VK_F6,
        "f7" => VK_F7,
        "f8" => VK_F8,
        "f9" => VK_F9,
        "f10" => VK_F10,
        "f11" => VK_F11,
        "f12" => VK_F12,
        s if s.len() == 1 => {
            let b = s.as_bytes()[0];
            if b.is_ascii_alphanumeric() {
                VIRTUAL_KEY(b.to_ascii_uppercase() as u16)
            } else {
                bail!("Unsupported key: {name}");
            }
        }
        _ => bail!("Unsupported key: {name}"),
    };
    Ok(vk)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_coordinates_cover_exact_screen_edges() {
        assert_eq!(norm_to_pixel(0.0, 0.0, 1920, 1080), (0, 0));
        assert_eq!(norm_to_pixel(1000.0, 1000.0, 1920, 1080), (1919, 1079));
        assert_eq!(norm_to_pixel(500.0, 500.0, 1920, 1080), (960, 540));
        let (ax, ay) = pixel_to_abs(1919, 1079, 1920, 1080);
        assert_eq!(ax, 65535);
        assert_eq!(ay, 65535);
    }

    #[test]
    fn smoothstep_eases_in_and_out() {
        assert_eq!(smoothstep(0.0), 0.0);
        assert_eq!(smoothstep(0.5), 0.5);
        assert_eq!(smoothstep(1.0), 1.0);
        assert_eq!(smoothstep(-1.0), 0.0);
        assert_eq!(smoothstep(2.0), 1.0);
    }

    #[test]
    fn travel_time_scales_with_distance_and_caps() {
        let zero = travel_ms((0, 0), (0, 0), 190, 0.14, 460);
        let near = travel_ms((0, 0), (10, 10), 190, 0.14, 460);
        let far = travel_ms((0, 0), (1000, 500), 190, 0.14, 460);
        let capped = travel_ms((0, 0), (5000, 5000), 190, 0.14, 460);
        assert_eq!(zero, 190);
        assert!(near > zero && near < far);
        assert!(far > near && far <= 460);
        assert_eq!(capped, 460);
    }

    #[test]
    fn catmull_rom_keeps_endpoints_and_smooths_multi_point_paths() {
        let straight = catmull_rom_path(&[(10, 10), (20, 10), (30, 10)]);
        assert_eq!(straight.first(), Some(&(10, 10)));
        assert_eq!(straight.last(), Some(&(30, 10)));
        assert!(straight.len() > 3);
        let two = catmull_rom_path(&[(5, 5), (400, 300)]);
        assert_eq!(two, vec![(5, 5), (400, 300)]);
        let deduped = catmull_rom_path(&[(5, 5), (5, 5), (50, 5)]);
        assert_eq!(deduped.first(), Some(&(5, 5)));
        assert_eq!(deduped.last(), Some(&(50, 5)));
    }

    #[test]
    fn type_text_builds_exactly_one_down_up_pair_per_character() {
        let inputs = build_text_inputs("hello");
        assert_eq!(inputs.len(), 10, "each character is one keydown/keyup pair");
        let pairs: Vec<(u16, bool, bool)> = inputs
            .chunks_exact(2)
            .map(|pair| unsafe {
                let down = &pair[0].Anonymous.ki;
                let up = &pair[1].Anonymous.ki;
                (
                    down.wScan,
                    down.dwFlags.contains(KEYEVENTF_UNICODE),
                    up.dwFlags.contains(KEYEVENTF_KEYUP) && up.dwFlags.contains(KEYEVENTF_UNICODE),
                )
            })
            .collect();
        let expected: Vec<u16> = "hello".encode_utf16().collect();
        assert_eq!(pairs.len(), expected.len());
        for (i, (scan, down_unicode, up_unicode)) in pairs.iter().enumerate() {
            assert_eq!(*scan, expected[i]);
            assert!(*down_unicode);
            assert!(*up_unicode);
            // Never inject the same character twice in a row from a single call.
            if i > 0 {
                assert_eq!(pairs[i - 1].0 == *scan, expected[i - 1] == expected[i]);
            }
        }
    }

    #[test]
    fn app_identity_maps_common_launch_aliases() {
        let (paint_exes, paint_titles) = app_identity("mspaint");
        assert!(paint_exes.iter().any(|s| s == "mspaint.exe"));
        assert!(paint_titles.iter().any(|s| s == "paint"));
        let (chrome_exes, _) =
            app_identity("C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe");
        assert!(chrome_exes.iter().any(|s| s == "chrome.exe"));
        let (custom_exes, custom_titles) = app_identity("C:\\Tools\\MyApp.exe");
        assert_eq!(custom_exes, vec!["myapp.exe".to_string()]);
        assert_eq!(custom_titles, vec!["myapp".to_string()]);
        let (url_exes, url_titles) = app_identity("https://example.com");
        assert!(url_exes.is_empty() && url_titles.is_empty());
    }

    #[test]
    fn window_title_matching_requires_whole_app_suffix() {
        assert!(title_matches_app("Paint", "paint"));
        assert!(title_matches_app("Untitled - Paint", "paint"));
        assert!(title_matches_app("drawing* – Paint", "paint"));
        assert!(title_matches_app(
            "New Tab - Google Chrome",
            "google chrome"
        ));
        assert!(title_matches_app("Report.docx - Word", "word"));
        assert!(!title_matches_app(
            "How to paint in 5 minutes - Google Chrome",
            "paint"
        ));
        assert!(!title_matches_app("mypaint", "paint"));
        assert!(!title_matches_app("Paint tips - Notepad", "paint"));
        assert!(!title_matches_app("", "paint"));
    }

    #[test]
    #[ignore]
    fn live_notepad_launch_reuses_existing_window() {
        assert!(!focus_existing_app("notepad"));
        let first = launch_target("notepad", None).expect("first launch");
        assert!(!first, "first launch should spawn Notepad");
        std::thread::sleep(Duration::from_secs(3));
        assert!(
            focus_existing_app("notepad"),
            "Notepad window should be discoverable"
        );
        let second = launch_target("notepad", None).expect("second launch");
        assert!(second, "second launch should focus existing Notepad");
    }
}
