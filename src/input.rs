use anyhow::{bail, Result};
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
    KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT, VIRTUAL_KEY,
    VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_F10, VK_F11, VK_F12,
    VK_F2, VK_F3, VK_F4, VK_F5, VK_F6, VK_F7, VK_F8, VK_F9, VK_HOME, VK_LEFT, VK_LWIN, VK_MENU,
    VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, SetWindowsHookExW, TranslateMessage, HHOOK,
    KBDLLHOOKSTRUCT, MSG, SW_SHOWNORMAL, WH_KEYBOARD_LL, WM_KEYDOWN, WM_SYSKEYDOWN,
};

static KILL_SWITCH_TRIGGERED: AtomicBool = AtomicBool::new(false);

pub fn enable_per_monitor_dpi() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Installs a global low-level keyboard hook (`WH_KEYBOARD_LL`) on a dedicated thread
/// so tapping `F12` or `Ctrl+Alt+X` terminates the agent immediately regardless of focus
/// or in-flight network requests.
pub fn spawn_kill_switch_hook() {
    std::thread::spawn(|| unsafe {
        let hmod = GetModuleHandleW(None).unwrap_or_default();
        let hook: HHOOK = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), hmod, 0)
            .unwrap_or_default();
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
            eprintln!("\n[commet] Emergency kill-switch triggered. Exiting immediately.");
            std::process::exit(0);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// Returns true if the emergency kill-switch (`F12` or `Ctrl+Alt+X`) was triggered.
pub fn is_kill_switch_pressed() -> bool {
    KILL_SWITCH_TRIGGERED.load(Ordering::SeqCst)
        || unsafe { (GetAsyncKeyState(VK_F12.0 as i32) as u16 & 0x8000) != 0 }
}

fn norm_to_abs(nx: f32, ny: f32) -> (i32, i32) {
    let x = ((nx.clamp(0.0, 1000.0) / 1000.0) * 65535.0).round() as i32;
    let y = ((ny.clamp(0.0, 1000.0) / 1000.0) * 65535.0).round() as i32;
    (x, y)
}

fn send_inputs(inputs: &[INPUT]) -> Result<()> {
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        bail!("SendInput sent {sent} of {} events", inputs.len());
    }
    Ok(())
}

fn mouse_event(dx: i32, dy: i32, mouse_data: u32, flags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS) -> INPUT {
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

pub fn move_mouse(nx: f32, ny: f32) -> Result<()> {
    let (dx, dy) = norm_to_abs(nx, ny);
    send_inputs(&[mouse_event(dx, dy, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE)])
}

pub fn left_click(nx: f32, ny: f32) -> Result<()> {
    let (dx, dy) = norm_to_abs(nx, ny);
    let abs_move = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE;
    send_inputs(&[
        mouse_event(dx, dy, 0, abs_move),
        mouse_event(dx, dy, 0, abs_move | MOUSEEVENTF_LEFTDOWN),
        mouse_event(dx, dy, 0, abs_move | MOUSEEVENTF_LEFTUP),
    ])
}

pub fn double_click(nx: f32, ny: f32) -> Result<()> {
    left_click(nx, ny)?;
    left_click(nx, ny)
}

pub fn right_click(nx: f32, ny: f32) -> Result<()> {
    let (dx, dy) = norm_to_abs(nx, ny);
    let abs_move = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE;
    send_inputs(&[
        mouse_event(dx, dy, 0, abs_move),
        mouse_event(dx, dy, 0, abs_move | MOUSEEVENTF_RIGHTDOWN),
        mouse_event(dx, dy, 0, abs_move | MOUSEEVENTF_RIGHTUP),
    ])
}

pub fn scroll(delta: i32) -> Result<()> {
    // Standard Windows wheel notch is 120 units.
    send_inputs(&[mouse_event(0, 0, (delta * 120) as u32, MOUSEEVENTF_WHEEL)])
}

pub fn type_text(text: &str) -> Result<()> {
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
    if inputs.is_empty() {
        return Ok(());
    }
    send_inputs(&inputs)
}

pub fn launch_target(target: &str, args: Option<&str>) -> Result<()> {
    let op: Vec<u16> = "open\0".encode_utf16().collect();
    let file: Vec<u16> = target.encode_utf16().chain(Some(0)).collect();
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
        bail!("ShellExecuteW failed to launch '{target}' (code {})", hinst.0 as isize);
    }
    Ok(())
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
        std::thread::sleep(std::time::Duration::from_millis(12));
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
        std::thread::sleep(std::time::Duration::from_millis(10));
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
