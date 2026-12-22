use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, TreeScope_Subtree, UIA_ButtonControlTypeId,
    UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId, UIA_EditControlTypeId,
    UIA_HyperlinkControlTypeId, UIA_ListItemControlTypeId, UIA_MenuItemControlTypeId,
    UIA_TabItemControlTypeId,
};
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetSystemMetrics, GetWindowTextW, SM_CXSCREEN, SM_CYSCREEN,
};

static SNAPSHOT_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct InFlightGuard;

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        SNAPSHOT_IN_FLIGHT.store(false, Ordering::Release);
    }
}

/// Extracts a compact list of visible interactive UI elements from the foreground window
/// using Windows UI Automation (`IUIAutomation`), mapped to normalized `[0..1000]` coordinates.
/// Mirrors how Skydive pairs Screen Recording with macOS `AXUIElement` for exact click targets.
#[allow(non_upper_case_globals)]
pub fn snapshot_foreground_ui(max_elements: usize) -> String {
    // If a previous UIA walk is still stuck on a hung app, skip spawning more blocked threads.
    if SNAPSHOT_IN_FLIGHT.swap(true, Ordering::AcqRel) {
        return String::new();
    }
    let _in_flight = InFlightGuard;

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

        let screen_w = GetSystemMetrics(SM_CXSCREEN).max(1) as f32;
        let screen_h = GetSystemMetrics(SM_CYSCREEN).max(1) as f32;

        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return String::new();
        }

        let mut title_buf = [0u16; 256];
        let tlen = GetWindowTextW(hwnd, &mut title_buf);
        let win_title = String::from_utf16_lossy(&title_buf[..tlen as usize]);

        let Ok(uia): Result<IUIAutomation, _> =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
        else {
            return String::new();
        };

        let Ok(root) = uia.ElementFromHandle(hwnd) else {
            return String::new();
        };
        let Ok(true_cond) = uia.CreateTrueCondition() else {
            return String::new();
        };
        let Ok(arr) = root.FindAll(TreeScope_Subtree, &true_cond) else {
            return String::new();
        };

        let count = arr.Length().unwrap_or(0).min(300);
        let mut out = Vec::new();
        if !win_title.is_empty() {
            out.push(format!("ActiveWindow: \"{win_title}\""));
        }

        for i in 0..count {
            if out.len() > max_elements {
                break;
            }
            let Ok(el) = arr.GetElement(i) else {
                continue;
            };
            if el.CurrentIsOffscreen().map(|b| b.as_bool()).unwrap_or(true) {
                continue;
            }
            let Ok(ct) = el.CurrentControlType() else {
                continue;
            };
            let role = match ct {
                UIA_ButtonControlTypeId => "Button",
                UIA_EditControlTypeId => "Edit",
                UIA_HyperlinkControlTypeId => "Link",
                UIA_MenuItemControlTypeId => "Menu",
                UIA_TabItemControlTypeId => "Tab",
                UIA_ComboBoxControlTypeId => "Combo",
                UIA_CheckBoxControlTypeId => "Check",
                UIA_ListItemControlTypeId => "Item",
                _ => continue,
            };

            let name = el
                .CurrentName()
                .map(|b| b.to_string())
                .unwrap_or_default();
            let name_trimmed = name.trim();
            if name_trimmed.is_empty() && role != "Edit" {
                continue;
            }

            let Ok(rect) = el.CurrentBoundingRectangle() else {
                continue;
            };
            let w = rect.right - rect.left;
            let h = rect.bottom - rect.top;
            if w <= 2 || h <= 2 {
                continue;
            }

            let cx = (((rect.left + rect.right) as f32 * 0.5) / screen_w * 1000.0)
                .clamp(0.0, 1000.0)
                .round() as i32;
            let cy = (((rect.top + rect.bottom) as f32 * 0.5) / screen_h * 1000.0)
                .clamp(0.0, 1000.0)
                .round() as i32;

            let label: String = name_trimmed.chars().take(48).collect();
            out.push(format!("[{role} \"{label}\" @({cx},{cy})]"));
        }

        out.join("\n")
    }
}
