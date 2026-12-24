//! Windows notification-area (system tray) integration for the HUD.
//!
//! The tray icon is created from the embedded multi-size `assets/commet.ico`
//! (parsing the ICO directory instead of assuming a fixed 22-byte header), is
//! re-added when Explorer restarts (`TaskbarCreated`), and owns the explicit
//! "Exit Commet" action and HUD recovery path.

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_ERROR,
    NIIF_INFO, NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NOTIFYICONDATAW,
    NOTIFYICON_VERSION_4,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    LoadIconW, PostMessageW, SetForegroundWindow, TrackPopupMenu, HICON, IDI_APPLICATION,
    LR_DEFAULTCOLOR, MF_SEPARATOR, MF_STRING, TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WM_APP, WM_NULL,
};

pub const WM_TRAYICON: u32 = WM_APP + 1;
pub const TRAY_UID: u32 = 1;

pub const MENU_SHOW: usize = 201;
pub const MENU_SETTINGS: usize = 202;
pub const MENU_HIDE: usize = 203;
pub const MENU_EXIT: usize = 204;

/// Embedded application icon bytes (also compiled into the exe resource).
pub static COMET_ICO: &[u8] = include_bytes!("../../assets/commet.ico");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IcoEntry {
    pub offset: usize,
    pub size: usize,
    pub width: u16,
    pub height: u16,
}

/// Parses an ICO directory and returns the largest valid image entry.
pub fn pick_ico_entry(bytes: &[u8]) -> Option<IcoEntry> {
    if bytes.len() < 6 {
        return None;
    }
    // ICONDIR: reserved(0), type(1 = icon), count.
    if bytes[0] != 0 || bytes[1] != 0 || bytes[2] != 1 || bytes[3] != 0 {
        return None;
    }
    let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
    if count == 0 {
        return None;
    }
    let dir_end = 6usize.checked_add(count.checked_mul(16)?)?;
    if bytes.len() < dir_end {
        return None;
    }
    let mut best: Option<IcoEntry> = None;
    for i in 0..count {
        let base = 6 + i * 16;
        let width = if bytes[base] == 0 {
            256u16
        } else {
            bytes[base] as u16
        };
        let height = if bytes[base + 1] == 0 {
            256u16
        } else {
            bytes[base + 1] as u16
        };
        let size = u32::from_le_bytes([
            bytes[base + 8],
            bytes[base + 9],
            bytes[base + 10],
            bytes[base + 11],
        ]) as usize;
        let offset = u32::from_le_bytes([
            bytes[base + 12],
            bytes[base + 13],
            bytes[base + 14],
            bytes[base + 15],
        ]) as usize;
        if size == 0 {
            continue;
        }
        let Some(end) = offset.checked_add(size) else {
            continue;
        };
        if end > bytes.len() {
            continue;
        }
        let area = u32::from(width) * u32::from(height);
        let better = match best {
            None => true,
            Some(prev) => area > u32::from(prev.width) * u32::from(prev.height),
        };
        if better {
            best = Some(IcoEntry {
                offset,
                size,
                width,
                height,
            });
        }
    }
    best
}

/// Loads the tray icon from the embedded ICO, falling back to the system
/// application icon so tray recovery is never silently disabled.
///
/// Returns `(icon, owned)`; `owned` is true when the caller must destroy the
/// icon with [`destroy_icon`] (shared system icons must not be destroyed).
pub unsafe fn load_icon() -> (HICON, bool) {
    if let Some(entry) = pick_ico_entry(COMET_ICO) {
        let data = &COMET_ICO[entry.offset..entry.offset + entry.size];
        let cx = i32::from(entry.width.max(1));
        let cy = i32::from(entry.height.max(1));
        if let Ok(icon) = CreateIconFromResourceEx(data, true, 0x0003_0000, cx, cy, LR_DEFAULTCOLOR)
        {
            if !icon.is_invalid() {
                return (icon, true);
            }
        }
    }
    (LoadIconW(None, IDI_APPLICATION).unwrap_or_default(), false)
}

fn base_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        ..Default::default()
    }
}

fn copy_wide<const N: usize>(dst: &mut [u16; N], text: &str) {
    if N == 0 {
        return;
    }
    dst.fill(0);
    let encoded: Vec<u16> = text.encode_utf16().take(N - 1).collect();
    dst[..encoded.len()].copy_from_slice(&encoded);
}

pub unsafe fn add(hwnd: HWND, icon: HICON, tooltip: &str) -> bool {
    let mut nid = base_data(hwnd);
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
    nid.uCallbackMessage = WM_TRAYICON;
    nid.hIcon = icon;
    copy_wide(&mut nid.szTip, tooltip);
    let added = Shell_NotifyIconW(NIM_ADD, &nid).as_bool();
    if added {
        // Opt into NOTIFYICON_VERSION_4 so click/balloon events carry the
        // icon id and anchor coordinates as documented by the shell.
        let mut version = base_data(hwnd);
        version.uFlags = NIF_MESSAGE;
        version.uCallbackMessage = WM_TRAYICON;
        version.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        let _ = Shell_NotifyIconW(NIM_SETVERSION, &version);
    }
    added
}

pub unsafe fn remove(hwnd: HWND) {
    let nid = base_data(hwnd);
    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
}

pub unsafe fn set_tooltip(hwnd: HWND, tooltip: &str) -> bool {
    let mut nid = base_data(hwnd);
    nid.uFlags = NIF_TIP | NIF_SHOWTIP;
    copy_wide(&mut nid.szTip, tooltip);
    Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool()
}

pub unsafe fn show_balloon(hwnd: HWND, title: &str, body: &str, kind: BalloonKind) {
    let mut nid = base_data(hwnd);
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = match kind {
        BalloonKind::Info => NIIF_INFO,
        BalloonKind::Warning => NIIF_WARNING,
        BalloonKind::Error => NIIF_ERROR,
    };
    copy_wide(&mut nid.szInfoTitle, title);
    copy_wide(&mut nid.szInfo, body);
    nid.Anonymous.uTimeout = 5000;
    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
}

#[derive(Clone, Copy)]
#[allow(dead_code)]
pub enum BalloonKind {
    Info,
    Warning,
    Error,
}

/// Shows the tray context menu and returns the chosen command id, if any.
pub unsafe fn show_context_menu(hwnd: HWND, hud_visible: bool) -> Option<usize> {
    let menu = CreatePopupMenu().ok()?;
    if hud_visible {
        let _ = AppendMenuW(menu, MF_STRING, MENU_HIDE, w!("Hide HUD to Tray"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_SETTINGS, w!("Settings..."));
    } else {
        let _ = AppendMenuW(menu, MF_STRING, MENU_SHOW, w!("Show HUD"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_SETTINGS, w!("Settings..."));
    }
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, MENU_EXIT, w!("Exit Commet"));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let selected = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_NONOTIFY,
        pt.x,
        pt.y,
        0,
        hwnd,
        None,
    );
    let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
    let cmd = selected.0 as usize;
    (cmd != 0).then_some(cmd)
}

/// Frees an icon created by [`load_icon`] when it is no longer used.
pub unsafe fn destroy_icon(icon: HICON) {
    if !icon.is_invalid() {
        let _ = DestroyIcon(icon);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_icon_directory_is_parsed() {
        let entry = pick_ico_entry(COMET_ICO).expect("embedded ICO must have an image");
        assert_eq!(entry.width, 64);
        assert_eq!(entry.height, 64);
        assert!(entry.offset >= 6 + 16);
        assert!(entry.offset + entry.size <= COMET_ICO.len());
        assert_eq!(
            &COMET_ICO[entry.offset..entry.offset + 8],
            b"\x89PNG\r\n\x1a\n"
        );
    }

    #[test]
    fn largest_valid_entry_wins_and_bad_entries_are_ignored() {
        let mut bytes = vec![0u8; 64 + 8];
        bytes[2] = 1;
        bytes[4..6].copy_from_slice(&2u16.to_le_bytes());
        // Entry 0: 16x16, offset 64, size 8
        bytes[6] = 16;
        bytes[7] = 16;
        bytes[6 + 8..6 + 12].copy_from_slice(&8u32.to_le_bytes());
        bytes[6 + 12..6 + 16].copy_from_slice(&64u32.to_le_bytes());
        // Entry 1: 0 means 256, invalid offset (out of range) -> skipped
        bytes[22] = 0;
        bytes[23] = 0;
        bytes[22 + 8..22 + 12].copy_from_slice(&8u32.to_le_bytes());
        bytes[22 + 12..22 + 16].copy_from_slice(&500u32.to_le_bytes());
        let entry = pick_ico_entry(&bytes).unwrap();
        assert_eq!((entry.width, entry.height), (16, 16));
        assert_eq!((entry.offset, entry.size), (64, 8));

        assert!(pick_ico_entry(&[]).is_none());
        assert!(pick_ico_entry(&[0, 0, 2, 0, 1, 0]).is_none());
        assert!(pick_ico_entry(&[0, 0, 1, 0, 2, 0]).is_none());
    }
}
