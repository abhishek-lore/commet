//! GDI renderer for the Skydive-style dark-glass HUD.
//!
//! Rendering is double-buffered into a reusable compatible bitmap and all
//! GDI objects (fonts, pens, brushes) are cached for the lifetime of the HUD
//! thread, so repainting the animated waveform does not churn GDI handles.

use std::collections::HashMap;

use windows::core::w;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen, CreateSolidBrush,
    DeleteDC, DeleteObject, DrawTextW, Ellipse, FillRect, GetStockObject, LineTo, MoveToEx,
    RoundRect, SelectObject, SetBkMode, SetTextColor, ANTIALIASED_QUALITY, CLIP_DEFAULT_PRECIS,
    DEFAULT_CHARSET, DEFAULT_PITCH, DRAW_TEXT_FORMAT, DT_BOTTOM, DT_CENTER, DT_END_ELLIPSIS,
    DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, FF_SWISS, FW_BOLD, FW_NORMAL,
    FW_SEMIBOLD, HBITMAP, HBRUSH, HDC, HFONT, HGDIOBJ, HPEN, NULL_PEN, OUT_DEFAULT_PRECIS,
    PS_SOLID, SRCCOPY, TRANSPARENT,
};

use super::layout::{
    Field, Hit, Layout, DESIGN_W, DRAWER_DIVIDER_Y, DRAWER_RADIUS, PILL_RADIUS, SIDE,
};
use super::state::{
    classify_status, HudState, Rgb, Tone, BORDER, CHIP_BG, CHIP_HOVER, DRAWER_BG, FIELD_BG,
    FIELD_BORDER, KEY_COLOR, PANEL_BG, PRESETS, TEXT_DARK, TEXT_LABEL, TEXT_MUTED, TEXT_PRIMARY,
    TEXT_SECONDARY, WHITE,
};

#[derive(Clone, Copy)]
pub struct RenderModel<'a> {
    pub state: &'a HudState,
    pub draft_preset: usize,
    pub draft_live: bool,
    pub hover: Option<Hit>,
    pub pressed: Option<Hit>,
    pub focused: Option<Field>,
    pub form_error: Option<&'a str>,
}

#[derive(Clone, Copy)]
struct UiFonts {
    status: HFONT,
    message: HFONT,
    secondary: HFONT,
    label: HFONT,
    chip: HFONT,
    button: HFONT,
    header: HFONT,
    input: HFONT,
}

impl UiFonts {
    unsafe fn new(scale: f32) -> Self {
        Self {
            status: make_font(scale, 9.5, FW_BOLD.0 as i32),
            message: make_font(scale, 12.5, FW_SEMIBOLD.0 as i32),
            secondary: make_font(scale, 9.5, FW_NORMAL.0 as i32),
            label: make_font(scale, 9.0, FW_BOLD.0 as i32),
            chip: make_font(scale, 10.5, FW_SEMIBOLD.0 as i32),
            button: make_font(scale, 11.5, FW_BOLD.0 as i32),
            header: make_font(scale, 13.5, FW_BOLD.0 as i32),
            input: make_font(scale, super::layout::INPUT_FONT_PX, 500),
        }
    }

    unsafe fn delete(self) {
        for font in [
            self.status,
            self.message,
            self.secondary,
            self.label,
            self.chip,
            self.button,
            self.header,
            self.input,
        ] {
            if !font.is_invalid() {
                let _ = DeleteObject(font);
            }
        }
    }
}

/// Creates a Segoe UI font sized in logical pixels for the given HUD scale.
/// Uses grayscale antialiasing so glyphs blend cleanly on the layered surface.
pub unsafe fn make_font(scale: f32, logical_px: f32, weight: i32) -> HFONT {
    let height = -((logical_px * scale).round() as i32).max(1);
    CreateFontW(
        height,
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET.0 as u32,
        OUT_DEFAULT_PRECIS.0 as u32,
        CLIP_DEFAULT_PRECIS.0 as u32,
        ANTIALIASED_QUALITY.0 as u32,
        (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
        w!("Segoe UI"),
    )
}

/// Cached GDI resources owned by the HUD thread.
pub struct PaintCache {
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    width: i32,
    height: i32,
    dpi: u32,
    fonts: Option<UiFonts>,
    pens: HashMap<(u32, i32), HPEN>,
    brushes: HashMap<u32, HBRUSH>,
}

impl PaintCache {
    pub fn new() -> Self {
        Self {
            mem_dc: HDC::default(),
            bitmap: HBITMAP::default(),
            old_bitmap: HGDIOBJ::default(),
            width: 0,
            height: 0,
            dpi: 0,
            fonts: None,
            pens: HashMap::new(),
            brushes: HashMap::new(),
        }
    }

    /// Ensures the back buffer and fonts match the layout's DPI and size.
    pub unsafe fn ensure(&mut self, screen_hdc: HDC, layout: &Layout) -> bool {
        if layout.width <= 0 || layout.expanded_h <= 0 {
            return false;
        }
        if self.fonts.is_none() || self.dpi != layout.dpi {
            if let Some(old) = self.fonts.take() {
                old.delete();
            }
            self.fonts = Some(UiFonts::new(layout.scale));
            self.dpi = layout.dpi;
        }
        if self.mem_dc.is_invalid() {
            let dc = CreateCompatibleDC(screen_hdc);
            if dc.is_invalid() {
                return false;
            }
            self.mem_dc = dc;
        }
        if self.bitmap.is_invalid()
            || self.width != layout.width
            || self.height != layout.expanded_h
        {
            let bitmap = CreateCompatibleBitmap(screen_hdc, layout.width, layout.expanded_h);
            if bitmap.is_invalid() {
                return false;
            }
            if !self.bitmap.is_invalid() {
                SelectObject(self.mem_dc, self.old_bitmap);
                let _ = DeleteObject(self.bitmap);
            }
            self.old_bitmap = SelectObject(self.mem_dc, bitmap);
            self.bitmap = bitmap;
            self.width = layout.width;
            self.height = layout.expanded_h;
        }
        true
    }

    unsafe fn brush(&mut self, color: Rgb) -> HBRUSH {
        let key = color.colorref().0;
        *self
            .brushes
            .entry(key)
            .or_insert_with(|| CreateSolidBrush(color.colorref()))
    }

    unsafe fn pen(&mut self, color: Rgb, width: i32) -> HPEN {
        let key = (color.colorref().0, width.max(1));
        *self
            .pens
            .entry(key)
            .or_insert_with(|| CreatePen(PS_SOLID, key.1, color.colorref()))
    }
}

impl Drop for PaintCache {
    fn drop(&mut self) {
        unsafe {
            if let Some(fonts) = self.fonts.take() {
                fonts.delete();
            }
            if !self.mem_dc.is_invalid() {
                if !self.bitmap.is_invalid() {
                    SelectObject(self.mem_dc, self.old_bitmap);
                }
                let _ = DeleteDC(self.mem_dc);
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap);
            }
            for (_, pen) in self.pens.drain() {
                if !pen.is_invalid() {
                    let _ = DeleteObject(pen);
                }
            }
            for (_, brush) in self.brushes.drain() {
                if !brush.is_invalid() {
                    let _ = DeleteObject(brush);
                }
            }
        }
    }
}

unsafe fn fill_round(cache: &mut PaintCache, hdc: HDC, rect: RECT, radius: i32, fill: Rgb) {
    let brush = cache.brush(fill);
    let old_brush = SelectObject(hdc, brush);
    let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
    let diameter = (radius * 2).max(1);
    let _ = RoundRect(
        hdc,
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
        diameter,
        diameter,
    );
    SelectObject(hdc, old_pen);
    SelectObject(hdc, old_brush);
}

unsafe fn fill_round_stroke(
    cache: &mut PaintCache,
    hdc: HDC,
    rect: RECT,
    radius: i32,
    fill: Rgb,
    stroke: Rgb,
    stroke_width: i32,
) {
    let brush = cache.brush(fill);
    let pen = cache.pen(stroke, stroke_width.max(1));
    let old_brush = SelectObject(hdc, brush);
    let old_pen = SelectObject(hdc, pen);
    let diameter = (radius * 2).max(1);
    let _ = RoundRect(
        hdc,
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
        diameter,
        diameter,
    );
    SelectObject(hdc, old_pen);
    SelectObject(hdc, old_brush);
}

unsafe fn fill_circle_stroke(
    cache: &mut PaintCache,
    hdc: HDC,
    rect: RECT,
    fill: Rgb,
    stroke: Rgb,
    stroke_width: i32,
) {
    let brush = cache.brush(fill);
    let pen = cache.pen(stroke, stroke_width.max(1));
    let old_brush = SelectObject(hdc, brush);
    let old_pen = SelectObject(hdc, pen);
    let _ = Ellipse(hdc, rect.left, rect.top, rect.right, rect.bottom);
    SelectObject(hdc, old_pen);
    SelectObject(hdc, old_brush);
}

unsafe fn fill_circle(cache: &mut PaintCache, hdc: HDC, rect: RECT, fill: Rgb) {
    let brush = cache.brush(fill);
    let old_brush = SelectObject(hdc, brush);
    let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
    let _ = Ellipse(hdc, rect.left, rect.top, rect.right, rect.bottom);
    SelectObject(hdc, old_pen);
    SelectObject(hdc, old_brush);
}

unsafe fn draw_line(
    cache: &mut PaintCache,
    hdc: HDC,
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    color: Rgb,
    width: i32,
) {
    let pen = cache.pen(color, width.max(1));
    let old_pen = SelectObject(hdc, pen);
    let _ = MoveToEx(hdc, x1, y1, None);
    let _ = LineTo(hdc, x2, y2);
    SelectObject(hdc, old_pen);
}

unsafe fn draw_text(
    hdc: HDC,
    font: HFONT,
    text: &str,
    mut rect: RECT,
    color: Rgb,
    flags: DRAW_TEXT_FORMAT,
) {
    if text.is_empty() || font.is_invalid() {
        return;
    }
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    let old_font = SelectObject(hdc, font);
    let _ = SetBkMode(hdc, TRANSPARENT);
    let _ = SetTextColor(hdc, color.colorref());
    let _ = DrawTextW(hdc, &mut wide, &mut rect, flags | DT_NOPREFIX);
    SelectObject(hdc, old_font);
}

fn inflate(rect: RECT, by: i32) -> RECT {
    RECT {
        left: rect.left - by,
        top: rect.top - by,
        right: rect.right + by,
        bottom: rect.bottom + by,
    }
}

fn inset(rect: RECT, by: i32) -> RECT {
    RECT {
        left: rect.left + by,
        top: rect.top + by,
        right: rect.right - by,
        bottom: rect.bottom - by,
    }
}

fn center(rect: RECT) -> (i32, i32) {
    ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2)
}

unsafe fn draw_badge_icon(
    cache: &mut PaintCache,
    hdc: HDC,
    layout: &Layout,
    rect: RECT,
    tone: Tone,
    tick: u32,
) {
    let accent = tone.accent();
    let (cx, cy) = center(rect);
    let s = |v: f32| layout.s(v);
    match tone {
        Tone::Success => {
            let w = layout.s(2.3).max(2);
            draw_line(
                cache,
                hdc,
                cx + s(-6.0),
                cy + s(0.0),
                cx + s(-2.0),
                cy + s(4.5),
                accent,
                w,
            );
            draw_line(
                cache,
                hdc,
                cx + s(-2.0),
                cy + s(4.5),
                cx + s(6.5),
                cy + s(-5.0),
                accent,
                w,
            );
        }
        Tone::Danger => {
            let w = layout.s(2.3).max(2);
            let d = s(5.0);
            draw_line(cache, hdc, cx - d, cy - d, cx + d, cy + d, accent, w);
            draw_line(cache, hdc, cx + d, cy - d, cx - d, cy + d, accent, w);
        }
        Tone::Warning => {
            let w = layout.s(2.4).max(2);
            draw_line(cache, hdc, cx, cy - s(6.0), cx, cy + s(1.5), accent, w);
            let dot = s(1.6).max(1);
            fill_circle(
                cache,
                hdc,
                RECT {
                    left: cx - dot,
                    top: cy + s(4.2) - dot,
                    right: cx + dot,
                    bottom: cy + s(4.2) + dot,
                },
                accent,
            );
        }
        _ => {
            // Restrained five-bar activity waveform.
            let bars = 5i32;
            let bar_w = s(2.2).max(1);
            let gap = s(1.8).max(1);
            let total = bars * bar_w + (bars - 1) * gap;
            let start_x = cx - total / 2;
            let t = tick as f32;
            let energy = tone.energy();
            let tempo = tone.tempo();
            for i in 0..bars {
                let phase = t * 0.16 * tempo + i as f32 * 0.95;
                let wave = (phase.sin() * 0.5 + 0.5).clamp(0.0, 1.0);
                let logical_h = 3.2 + wave * 9.5 * energy + 1.6 * energy;
                let h = s(logical_h)
                    .max(s(2.6))
                    .min(rect.bottom - rect.top - s(6.0));
                let x = start_x + i * (bar_w + gap);
                let bar = RECT {
                    left: x,
                    top: cy - h / 2,
                    right: x + bar_w,
                    bottom: cy + h / 2,
                };
                fill_round(cache, hdc, bar, bar_w / 2, accent);
            }
        }
    }
}

unsafe fn draw_settings_icon(
    cache: &mut PaintCache,
    hdc: HDC,
    layout: &Layout,
    rect: RECT,
    color: Rgb,
) {
    let (cx, cy) = center(rect);
    let s = |v: f32| layout.s(v);
    let w = layout.s(1.6).max(1);
    for (dy, knob_dx) in [(-4.5f32, -3.0f32), (0.0, 2.6), (4.5, -1.2)] {
        let y = cy + s(dy);
        draw_line(cache, hdc, cx + s(-6.0), y, cx + s(6.0), y, color, w);
        let r = s(2.0).max(1);
        let kx = cx + s(knob_dx);
        let knob = RECT {
            left: kx - r,
            top: y - r,
            right: kx + r,
            bottom: y + r,
        };
        fill_circle_stroke(cache, hdc, knob, PANEL_BG, color, w);
    }
}

unsafe fn draw_tray_icon(
    cache: &mut PaintCache,
    hdc: HDC,
    layout: &Layout,
    rect: RECT,
    color: Rgb,
) {
    let (cx, cy) = center(rect);
    let s = |v: f32| layout.s(v);
    let w = layout.s(1.6).max(1);
    // Download chevron above a tray shelf.
    draw_line(cache, hdc, cx, cy + s(-5.5), cx, cy + s(1.2), color, w);
    draw_line(
        cache,
        hdc,
        cx + s(-3.6),
        cy + s(-2.0),
        cx,
        cy + s(1.7),
        color,
        w,
    );
    draw_line(
        cache,
        hdc,
        cx + s(3.6),
        cy + s(-2.0),
        cx,
        cy + s(1.7),
        color,
        w,
    );
    draw_line(
        cache,
        hdc,
        cx + s(-6.0),
        cy + s(4.5),
        cx + s(6.0),
        cy + s(4.5),
        color,
        w,
    );
}

unsafe fn draw_chip(
    cache: &mut PaintCache,
    hdc: HDC,
    layout: &Layout,
    rect: RECT,
    label: &str,
    selected: bool,
    hovered: bool,
    accent: Rgb,
    font: HFONT,
) {
    let radius = layout.s(14.0);
    let (fill, border, text) = if selected {
        (accent, accent, TEXT_DARK)
    } else if hovered {
        (CHIP_HOVER, FIELD_BORDER, TEXT_PRIMARY)
    } else {
        (CHIP_BG, BORDER, Rgb(203, 217, 234))
    };
    fill_round_stroke(cache, hdc, rect, radius, fill, border, layout.s(1.0).max(1));
    draw_text(
        hdc,
        font,
        label,
        rect,
        text,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
    );
}

unsafe fn draw_field_frame(
    cache: &mut PaintCache,
    hdc: HDC,
    layout: &Layout,
    rect: RECT,
    focused: bool,
    invalid: bool,
    accent: Rgb,
) {
    let border = if invalid {
        Tone::Danger.accent()
    } else if focused {
        accent
    } else {
        FIELD_BORDER
    };
    let width = if focused || invalid {
        layout.s(1.6).max(1)
    } else {
        layout.s(1.0).max(1)
    };
    fill_round_stroke(cache, hdc, rect, layout.s(9.0), FIELD_BG, border, width);
}

/// Keeps the compact pill's step readout short enough not to crowd the status
/// badge: long agent strings such as "Step 3/30 | Capture 45ms | Press F12"
/// collapse to their leading segment ("Step 3/30").
fn compact_step_info(info: &str) -> &str {
    let trimmed = info.trim();
    if trimmed.starts_with("Step ") {
        trimmed.split(" | ").next().unwrap_or(trimmed).trim()
    } else {
        trimmed
    }
}

/// Renders the current HUD snapshot into the cached back buffer and blits it
/// to the layered window DC.
pub unsafe fn paint(
    screen_hdc: HDC,
    cache: &mut PaintCache,
    layout: &Layout,
    model: &RenderModel<'_>,
) {
    if !cache.ensure(screen_hdc, layout) {
        return;
    }
    let hdc = cache.mem_dc;
    let width = layout.width;
    let height = layout.height(model.state.expanded);
    let s = |v: f32| layout.s(v);

    // Transparent color-key background.
    let key_brush = cache.brush(KEY_COLOR);
    let full = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    let _ = FillRect(hdc, &full, key_brush);

    let tone = classify_status(&model.state.status);
    let accent = tone.accent();
    let pill = layout.pill_rect();
    let pill_radius = s(PILL_RADIUS);

    // Soft outer state glow (three translucent-looking rings).
    let glow_base = Rgb::new(8, 14, 24);
    for (grow, mix_amount) in [(3.5f32, 0.08f32), (2.0, 0.16), (0.8, 0.30)] {
        let ring = inflate(pill, s(grow));
        fill_round(
            cache,
            hdc,
            ring,
            pill_radius + s(grow),
            glow_base.mix(accent, mix_amount),
        );
    }

    // Main glass pill.
    fill_round_stroke(
        cache,
        hdc,
        pill,
        pill_radius,
        PANEL_BG,
        accent.mix(glow_base, 0.18),
        s(2.0).max(1),
    );
    // Subtle inner highlight.
    fill_round_stroke(
        cache,
        hdc,
        inset(pill, s(1.5)),
        pill_radius - s(1.5),
        PANEL_BG,
        PANEL_BG.mix(WHITE, 0.07),
        s(1.0).max(1),
    );

    // Left activity badge.
    let badge_rect = layout.badge_rect();
    fill_circle_stroke(
        cache,
        hdc,
        badge_rect,
        PANEL_BG.mix(accent, 0.16),
        accent.mix(PANEL_BG, 0.15),
        s(1.5).max(1),
    );
    draw_badge_icon(cache, hdc, layout, badge_rect, tone, model.state.tick);

    // Text column: status + compact step readout on top, headline beneath.
    let fonts = cache.fonts;

    if let Some(fonts) = fonts {
        draw_text(
            hdc,
            fonts.status,
            &model.state.status,
            layout.status_rect(),
            accent,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
        draw_text(
            hdc,
            fonts.secondary,
            compact_step_info(&model.state.step_info),
            layout.step_rect(),
            TEXT_SECONDARY,
            DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        );

        let headline = if model.state.message.trim().is_empty() {
            model.state.step_info.as_str()
        } else {
            model.state.message.as_str()
        };
        draw_text(
            hdc,
            fonts.message,
            headline,
            layout.message_rect(),
            TEXT_PRIMARY,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
    }

    // Header controls: settings and hide-to-tray (vector icons, custom hover).
    let buttons = [
        (layout.btn_settings(), Hit::SettingsButton),
        (layout.btn_hide(), Hit::HideButton),
    ];
    for (button_rect, hit) in buttons {
        let hovered = model.hover == Some(hit);
        let pressed = model.pressed == Some(hit);
        if hovered || pressed {
            let fill = if pressed {
                PANEL_BG.mix(accent, 0.30)
            } else {
                PANEL_BG.mix(accent, 0.16)
            };
            fill_circle_stroke(
                cache,
                hdc,
                button_rect,
                fill,
                accent.mix(PANEL_BG, 0.25),
                s(1.0).max(1),
            );
        }
        let icon_color = if hovered || pressed {
            accent
        } else {
            TEXT_SECONDARY
        };
        match hit {
            Hit::SettingsButton => draw_settings_icon(cache, hdc, layout, button_rect, icon_color),
            Hit::HideButton => draw_tray_icon(cache, hdc, layout, button_rect, icon_color),
            _ => {}
        }
    }

    // Expanded settings drawer.
    if model.state.expanded {
        let drawer = layout.drawer_rect();
        fill_round_stroke(
            cache,
            hdc,
            drawer,
            s(DRAWER_RADIUS),
            DRAWER_BG,
            BORDER,
            s(1.0).max(1),
        );
        // Top inner highlight.
        draw_line(
            cache,
            hdc,
            drawer.left + s(12.0),
            drawer.top + s(1.0),
            drawer.right - s(12.0),
            drawer.top + s(1.0),
            DRAWER_BG.mix(WHITE, 0.08),
            s(1.0).max(1),
        );

        if let Some(fonts) = fonts {
            // Header row.
            let header_rect = layout.drawer_header_rect();
            draw_text(
                hdc,
                fonts.header,
                "Connection",
                header_rect,
                TEXT_PRIMARY,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            draw_text(
                hdc,
                fonts.secondary,
                "Live hot-swap",
                header_rect,
                TEXT_SECONDARY,
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
            );

            // Divider.
            draw_line(
                cache,
                hdc,
                s(SIDE),
                s(DRAWER_DIVIDER_Y),
                s(DESIGN_W - SIDE),
                s(DRAWER_DIVIDER_Y),
                BORDER,
                s(1.0).max(1),
            );

            // Provider section.
            draw_text(
                hdc,
                fonts.label,
                "PROVIDER",
                layout.provider_label_rect(),
                TEXT_LABEL,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            let selected_preset = model.draft_preset.min(PRESETS.len() - 1);
            for (idx, preset) in PRESETS.iter().enumerate() {
                let chip = layout.provider_chip(idx);
                draw_chip(
                    cache,
                    hdc,
                    layout,
                    chip,
                    preset.label,
                    idx == selected_preset,
                    model.hover == Some(Hit::Provider(idx)),
                    accent,
                    fonts.chip,
                );
            }

            // Endpoint, model, and API key fields (native EDIT children sit in
            // the inset rectangles; we draw the rounded frame and labels).
            let field_labels = [
                (Field::Endpoint, "ENDPOINT", None),
                (Field::Model, "MODEL", None),
                (Field::ApiKey, "API KEY", Some("Stored locally on this PC")),
            ];
            for (field, title, hint) in field_labels {
                let outer = layout.field_outer(field);
                let label_rect = RECT {
                    left: outer.left,
                    top: outer.top - s(12.0),
                    right: outer.right,
                    bottom: outer.top - s(1.0),
                };
                draw_text(
                    hdc,
                    fonts.label,
                    title,
                    label_rect,
                    TEXT_LABEL,
                    DT_LEFT | DT_BOTTOM | DT_SINGLELINE,
                );
                if let Some(hint) = hint {
                    draw_text(
                        hdc,
                        fonts.secondary,
                        hint,
                        label_rect,
                        TEXT_MUTED,
                        DT_RIGHT | DT_BOTTOM | DT_SINGLELINE,
                    );
                }
                draw_field_frame(
                    cache,
                    hdc,
                    layout,
                    outer,
                    model.focused == Some(field),
                    model.form_error.is_some(),
                    accent,
                );
            }

            // Bottom row: stream mode chips + Apply button.
            let screen_label = layout.stream_label();
            draw_text(
                hdc,
                fonts.label,
                "SCREEN",
                screen_label,
                TEXT_LABEL,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            draw_chip(
                cache,
                hdc,
                layout,
                layout.stream_snapshot(),
                "Snapshot",
                !model.draft_live,
                model.hover == Some(Hit::StreamSnapshot),
                accent,
                fonts.chip,
            );
            draw_chip(
                cache,
                hdc,
                layout,
                layout.stream_live(),
                "Live stream",
                model.draft_live,
                model.hover == Some(Hit::StreamLive),
                accent,
                fonts.chip,
            );

            let apply = layout.apply_button();
            let apply_fill = if model.pressed == Some(Hit::Apply) {
                accent.mix(Rgb::new(0, 0, 0), 0.14)
            } else if model.hover == Some(Hit::Apply) {
                accent.mix(WHITE, 0.14)
            } else {
                accent
            };
            fill_round_stroke(
                cache,
                hdc,
                apply,
                s(14.0),
                apply_fill,
                apply_fill,
                s(1.0).max(1),
            );
            draw_text(
                hdc,
                fonts.button,
                "Apply & Connect",
                apply,
                TEXT_DARK,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );

            // Footer / validation error.
            let footer = layout.footer_rect();
            if let Some(error) = model.form_error {
                draw_text(
                    hdc,
                    fonts.secondary,
                    error,
                    footer,
                    Tone::Danger.accent(),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
            } else {
                draw_text(
                    hdc,
                    fonts.secondary,
                    "Apply saves settings locally and reconnects the session.",
                    footer,
                    TEXT_MUTED,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
            }
        }
    }

    let _ = BitBlt(screen_hdc, 0, 0, width, height, hdc, 0, 0, SRCCOPY);
}
