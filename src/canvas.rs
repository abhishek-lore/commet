use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::thread;
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, Ellipse,
    EndPaint, FillRect, GetStockObject, InvalidateRect, LineTo, MoveToEx, Polygon, Rectangle,
    RoundRect, SelectObject, SetBkMode, SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    DEFAULT_CHARSET, DEFAULT_PITCH, DT_LEFT, DT_SINGLELINE, FF_SWISS, NULL_BRUSH,
    OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetSystemMetrics,
    GetWindowLongPtrW, PostMessageW, PostQuitMessage, RegisterClassW, SetLayeredWindowAttributes,
    SetWindowDisplayAffinity, SetWindowLongPtrW, ShowWindow, TranslateMessage, CREATESTRUCTW,
    CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, LWA_COLORKEY, MSG, SM_CXSCREEN, SM_CYSCREEN,
    SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WM_CLOSE, WM_CREATE, WM_DESTROY, WM_ERASEBKGND,
    WM_PAINT, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

const KEY_R: u8 = 3;
const KEY_G: u8 = 2;
const KEY_B: u8 = 1;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DrawAnnotation {
    Arrow {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        color: Option<String>,
    },
    Circle {
        x: f32,
        y: f32,
        #[serde(default = "default_radius")]
        r: f32,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        color: Option<String>,
    },
    Rect {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        color: Option<String>,
    },
    Text {
        x: f32,
        y: f32,
        text: String,
        #[serde(default)]
        color: Option<String>,
    },
}

fn default_radius() -> f32 {
    35.0
}

#[derive(Clone)]
pub struct CanvasHandle {
    items: Arc<Mutex<Vec<DrawAnnotation>>>,
    cursor: Arc<Mutex<Option<(f32, f32, bool)>>>,
    hwnd: Arc<Mutex<Option<isize>>>,
    screen_w: i32,
    screen_h: i32,
}

struct CanvasData {
    items: Arc<Mutex<Vec<DrawAnnotation>>>,
    cursor: Arc<Mutex<Option<(f32, f32, bool)>>>,
    screen_w: i32,
    screen_h: i32,
}

impl CanvasHandle {
    pub fn spawn() -> Self {
        let items: Arc<Mutex<Vec<DrawAnnotation>>> = Arc::new(Mutex::new(Vec::new()));
        let cursor: Arc<Mutex<Option<(f32, f32, bool)>>> =
            Arc::new(Mutex::new(Some((500.0, 500.0, false))));
        let hwnd_store: Arc<Mutex<Option<isize>>> = Arc::new(Mutex::new(None));
        let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN).max(1) };
        let screen_h = unsafe { GetSystemMetrics(SM_CYSCREEN).max(1) };

        let thread_items = Arc::clone(&items);
        let thread_cursor = Arc::clone(&cursor);
        let thread_hwnd = Arc::clone(&hwnd_store);

        thread::spawn(move || unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let class_name = w!("CommetAnnotationCanvasClass");

            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(canvas_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            RegisterClassW(&wc);

            let data = Box::new(CanvasData {
                items: thread_items,
                cursor: thread_cursor,
                screen_w,
                screen_h,
            });
            let data_ptr = Box::into_raw(data) as isize;

            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_LAYERED
                    | WS_EX_NOACTIVATE
                    | WS_EX_TRANSPARENT,
                class_name,
                w!("Commet Annotation Canvas"),
                WS_POPUP,
                0,
                0,
                screen_w,
                screen_h,
                None,
                None,
                hinst,
                Some(data_ptr as *const _),
            )
            .unwrap_or_default();

            if !hwnd.is_invalid() {
                let _ = SetLayeredWindowAttributes(hwnd, rgb(KEY_R, KEY_G, KEY_B), 0, LWA_COLORKEY);
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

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

        Self {
            items,
            cursor,
            hwnd: hwnd_store,
            screen_w,
            screen_h,
        }
    }

    pub fn set_cursor(&self, x: f32, y: f32, clicking: bool) {
        if let Ok(mut guard) = self.cursor.lock() {
            *guard = Some((x, y, clicking));
        }
        self.redraw();
    }

    #[allow(dead_code)]
    pub fn hide_cursor(&self) {
        if let Ok(mut guard) = self.cursor.lock() {
            if guard.is_none() {
                return;
            }
            *guard = None;
        }
        self.redraw();
    }

    pub fn set_annotations(&self, new_items: Vec<DrawAnnotation>) {
        if let Ok(mut guard) = self.items.lock() {
            *guard = new_items;
        }
        self.redraw();
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.items.lock() {
            if guard.is_empty() {
                return;
            }
            guard.clear();
        }
        self.redraw();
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

    fn redraw(&self) {
        if let Ok(guard) = self.hwnd.lock() {
            if let Some(raw) = *guard {
                unsafe {
                    let _ = InvalidateRect(HWND(raw as *mut _), None, false);
                }
            }
        }
        let _ = (self.screen_w, self.screen_h);
    }
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

fn parse_color(name: Option<&str>) -> COLORREF {
    match name.unwrap_or("gold").to_ascii_lowercase().as_str() {
        "red" | "attack" => rgb(239, 68, 68),
        "green" | "emerald" => rgb(34, 197, 94),
        "cyan" | "blue" => rgb(56, 189, 248),
        "white" => rgb(248, 250, 252),
        _ => rgb(250, 204, 21), // Holiday Gold
    }
}

fn norm_x(x: f32, screen_w: i32) -> i32 {
    ((x.clamp(0.0, 1000.0) / 1000.0) * screen_w as f32).round() as i32
}

fn norm_y(y: f32, screen_h: i32) -> i32 {
    ((y.clamp(0.0, 1000.0) / 1000.0) * screen_h as f32).round() as i32
}

unsafe fn draw_label_badge(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    x: i32,
    y: i32,
    text: &str,
    col: COLORREF,
) {
    if text.trim().is_empty() {
        return;
    }
    let pad_x = 8;
    let w = (text.chars().count() as i32 * 8 + pad_x * 2).clamp(60, 340);
    let h = 24;
    let left = x.max(4);
    let top = (y - h - 6).max(4);

    let bg = CreateSolidBrush(rgb(12, 22, 34));
    let pen = CreatePen(PS_SOLID, 2, col);
    let op = SelectObject(hdc, pen);
    let ob = SelectObject(hdc, bg);
    let _ = RoundRect(hdc, left, top, left + w, top + h, 10, 10);
    SelectObject(hdc, op);
    SelectObject(hdc, ob);
    let _ = DeleteObject(bg);
    let _ = DeleteObject(pen);

    SetTextColor(hdc, rgb(248, 250, 252));
    let mut wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let mut r = RECT {
        left: left + pad_x,
        top: top + 3,
        right: left + w - pad_x,
        bottom: top + h - 2,
    };
    DrawTextW(hdc, &mut wide, &mut r, DT_LEFT | DT_SINGLELINE);
}

unsafe extern "system" fn canvas_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);

            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const CanvasData;
            if ptr.is_null() {
                let _ = EndPaint(hwnd, &ps);
                return LRESULT(0);
            }
            let data = &*ptr;

            // Clear with transparent color key
            let key_brush = CreateSolidBrush(rgb(KEY_R, KEY_G, KEY_B));
            let full = RECT {
                left: 0,
                top: 0,
                right: data.screen_w,
                bottom: data.screen_h,
            };
            FillRect(hdc, &full, key_brush);
            let _ = DeleteObject(key_brush);

            let items = data.items.lock().map(|g| g.clone()).unwrap_or_default();
            let cursor_state = data.cursor.lock().ok().and_then(|g| *g);
            if !items.is_empty() || cursor_state.is_some() {
                let _ = SetBkMode(hdc, TRANSPARENT);
                let font = CreateFontW(
                    15,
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
                let old_font = SelectObject(hdc, font);
                let null_brush = GetStockObject(NULL_BRUSH);

                for item in &items {
                    match item {
                        DrawAnnotation::Arrow {
                            x1,
                            y1,
                            x2,
                            y2,
                            label,
                            color,
                        } => {
                            let col = parse_color(color.as_deref());
                            let px1 = norm_x(*x1, data.screen_w);
                            let py1 = norm_y(*y1, data.screen_h);
                            let px2 = norm_x(*x2, data.screen_w);
                            let py2 = norm_y(*y2, data.screen_h);

                            let pen = CreatePen(PS_SOLID, 4, col);
                            let op = SelectObject(hdc, pen);
                            let _ = MoveToEx(hdc, px1, py1, None);
                            let _ = LineTo(hdc, px2, py2);
                            SelectObject(hdc, op);
                            let _ = DeleteObject(pen);

                            // Arrowhead triangle
                            let dx = (px2 - px1) as f32;
                            let dy = (py2 - py1) as f32;
                            let angle = dy.atan2(dx);
                            let head_len = 18.0f32;
                            let spread = 0.45f32;
                            let p_left = POINT {
                                x: (px2 as f32 - head_len * (angle - spread).cos()).round() as i32,
                                y: (py2 as f32 - head_len * (angle - spread).sin()).round() as i32,
                            };
                            let p_right = POINT {
                                x: (px2 as f32 - head_len * (angle + spread).cos()).round() as i32,
                                y: (py2 as f32 - head_len * (angle + spread).sin()).round() as i32,
                            };
                            let tip = POINT { x: px2, y: py2 };

                            let brush = CreateSolidBrush(col);
                            let hpen = CreatePen(PS_SOLID, 1, col);
                            let ob = SelectObject(hdc, brush);
                            let ohp = SelectObject(hdc, hpen);
                            let _ = Polygon(hdc, &[tip, p_left, p_right]);
                            SelectObject(hdc, ob);
                            SelectObject(hdc, ohp);
                            let _ = DeleteObject(brush);
                            let _ = DeleteObject(hpen);

                            if let Some(lbl) = label {
                                draw_label_badge(hdc, px1, py1, lbl, col);
                            }
                        }
                        DrawAnnotation::Circle {
                            x,
                            y,
                            r,
                            label,
                            color,
                        } => {
                            let col = parse_color(color.as_deref());
                            let cx = norm_x(*x, data.screen_w);
                            let cy = norm_y(*y, data.screen_h);
                            let rad = ((r.clamp(8.0, 250.0) / 1000.0) * data.screen_w as f32)
                                .round() as i32;

                            let pen = CreatePen(PS_SOLID, 4, col);
                            let op = SelectObject(hdc, pen);
                            let ob = SelectObject(hdc, null_brush);
                            let _ = Ellipse(hdc, cx - rad, cy - rad, cx + rad, cy + rad);
                            SelectObject(hdc, op);
                            SelectObject(hdc, ob);
                            let _ = DeleteObject(pen);

                            if let Some(lbl) = label {
                                draw_label_badge(hdc, cx - rad, cy - rad, lbl, col);
                            }
                        }
                        DrawAnnotation::Rect {
                            x1,
                            y1,
                            x2,
                            y2,
                            label,
                            color,
                        } => {
                            let col = parse_color(color.as_deref());
                            let left = norm_x(x1.min(*x2), data.screen_w);
                            let top = norm_y(y1.min(*y2), data.screen_h);
                            let right = norm_x(x1.max(*x2), data.screen_w);
                            let bottom = norm_y(y1.max(*y2), data.screen_h);

                            let pen = CreatePen(PS_SOLID, 4, col);
                            let op = SelectObject(hdc, pen);
                            let ob = SelectObject(hdc, null_brush);
                            let _ = Rectangle(hdc, left, top, right, bottom);
                            SelectObject(hdc, op);
                            SelectObject(hdc, ob);
                            let _ = DeleteObject(pen);

                            if let Some(lbl) = label {
                                draw_label_badge(hdc, left, top, lbl, col);
                            }
                        }
                        DrawAnnotation::Text { x, y, text, color } => {
                            let col = parse_color(color.as_deref());
                            let px = norm_x(*x, data.screen_w);
                            let py = norm_y(*y, data.screen_h);
                            draw_label_badge(hdc, px, py, text, col);
                        }
                    }
                }

                if let Some((cx_n, cy_n, clicking)) = cursor_state {
                    let px = norm_x(cx_n, data.screen_w);
                    let py = norm_y(cy_n, data.screen_h);

                    // Classic arrow cursor shape (no circles or rings):
                    // Icy Cyan when idle/moving, Emerald Green when clicking.
                    let fill_col = if clicking {
                        rgb(34, 197, 94)
                    } else {
                        rgb(56, 189, 248)
                    };
                    let cur_fill = CreateSolidBrush(fill_col);
                    let cur_pen = CreatePen(PS_SOLID, 2, rgb(248, 250, 252));
                    let ob = SelectObject(hdc, cur_fill);
                    let op = SelectObject(hdc, cur_pen);
                    let pts = [
                        POINT { x: px, y: py },
                        POINT { x: px, y: py + 24 },
                        POINT {
                            x: px + 6,
                            y: py + 18,
                        },
                        POINT {
                            x: px + 11,
                            y: py + 27,
                        },
                        POINT {
                            x: px + 15,
                            y: py + 25,
                        },
                        POINT {
                            x: px + 10,
                            y: py + 16,
                        },
                        POINT {
                            x: px + 17,
                            y: py + 16,
                        },
                    ];
                    let _ = Polygon(hdc, &pts);
                    SelectObject(hdc, ob);
                    SelectObject(hdc, op);
                    let _ = DeleteObject(cur_fill);
                    let _ = DeleteObject(cur_pen);
                }

                SelectObject(hdc, old_font);
                let _ = DeleteObject(font);
            }

            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_CLOSE | WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
