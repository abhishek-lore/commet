use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, TreeScope_Subtree, UIA_ButtonControlTypeId,
    UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId, UIA_EditControlTypeId,
    UIA_HyperlinkControlTypeId, UIA_ListItemControlTypeId, UIA_MenuItemControlTypeId,
    UIA_TabItemControlTypeId, UIA_CONTROLTYPE_ID,
};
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

#[allow(non_upper_case_globals)]
fn control_role(ct: UIA_CONTROLTYPE_ID) -> Option<&'static str> {
    match ct {
        UIA_ButtonControlTypeId => Some("Button"),
        UIA_EditControlTypeId => Some("Edit"),
        UIA_HyperlinkControlTypeId => Some("Link"),
        UIA_MenuItemControlTypeId => Some("Menu"),
        UIA_TabItemControlTypeId => Some("Tab"),
        UIA_ComboBoxControlTypeId => Some("Combo"),
        UIA_CheckBoxControlTypeId => Some("Check"),
        UIA_ListItemControlTypeId => Some("Item"),
        _ => None,
    }
}

fn format_element(role: &str, label: &str, cx: i32, cy: i32, focused: bool) -> String {
    let focus_tag = if focused { " FOCUSED" } else { "" };
    format!("[{role} \"{label}\" @({cx},{cy}){focus_tag}]")
}

fn force_focus_tag(mut item: String) -> String {
    if !item.ends_with(" FOCUSED]") {
        if item.ends_with(']') {
            item.pop();
        }
        item.push_str(" FOCUSED]");
    }
    item
}

/// Formats one interactive element and reports whether it currently owns
/// keyboard focus. The FOCUSED tag is essential for text fields whose only
/// response to a click is a blinking caret (Gmail Subject/To/Body, search
/// boxes): a static screenshot looks unchanged, so models otherwise click them
/// over and over instead of typing.
fn describe_element(
    el: &IUIAutomationElement,
    screen_w: f32,
    screen_h: f32,
) -> Option<(String, bool)> {
    unsafe {
        if el.CurrentIsOffscreen().map(|b| b.as_bool()).unwrap_or(true) {
            return None;
        }
        let role = control_role(el.CurrentControlType().ok()?)?;
        let name = el.CurrentName().map(|b| b.to_string()).unwrap_or_default();
        let name_trimmed = name.trim();
        if name_trimmed.is_empty() && role != "Edit" {
            return None;
        }
        let rect = el.CurrentBoundingRectangle().ok()?;
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        if w <= 2 || h <= 2 {
            return None;
        }
        let cx = (((rect.left + rect.right) as f32 * 0.5) / screen_w * 1000.0)
            .clamp(0.0, 1000.0)
            .round() as i32;
        let cy = (((rect.top + rect.bottom) as f32 * 0.5) / screen_h * 1000.0)
            .clamp(0.0, 1000.0)
            .round() as i32;
        let focused = el
            .CurrentHasKeyboardFocus()
            .map(|b| b.as_bool())
            .unwrap_or(false);
        let label: String = name_trimmed.chars().take(48).collect();
        Some((format_element(role, &label, cx, cy, focused), focused))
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

        // Surface the keyboard-focused element first-class even when Chrome/Gmail
        // exposes thousands of descendants and the focused compose field falls
        // past the element cap below.
        let focused_line = uia
            .GetFocusedElement()
            .ok()
            .and_then(|el| describe_element(&el, screen_w, screen_h))
            .map(|(item, _)| format!("FocusedElement: {}", force_focus_tag(item)));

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
        let mut elements = Vec::new();
        for i in 0..count {
            if elements.len() >= max_elements {
                break;
            }
            let Ok(el) = arr.GetElement(i) else {
                continue;
            };
            if let Some((item, _focused)) = describe_element(&el, screen_w, screen_h) {
                elements.push(item);
            }
        }

        let mut out = Vec::new();
        if !win_title.is_empty() {
            out.push(format!("ActiveWindow: \"{win_title}\""));
        }
        if let Some(line) = focused_line {
            out.push(line);
        }
        out.extend(elements);
        out.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn element_formatting_marks_keyboard_focus() {
        assert_eq!(
            format_element("Edit", "Subject", 731, 329, true),
            "[Edit \"Subject\" @(731,329) FOCUSED]"
        );
        assert_eq!(
            format_element("Button", "Send", 950, 700, false),
            "[Button \"Send\" @(950,700)]"
        );
    }

    #[test]
    fn focused_override_adds_missing_focus_tag_once() {
        assert_eq!(
            force_focus_tag("[Edit \"Subject\" @(731,329)]".to_string()),
            "[Edit \"Subject\" @(731,329) FOCUSED]"
        );
        assert_eq!(
            force_focus_tag("[Edit \"Subject\" @(731,329) FOCUSED]".to_string()),
            "[Edit \"Subject\" @(731,329) FOCUSED]"
        );
    }
}
