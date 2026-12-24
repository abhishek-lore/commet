//! DPI-aware layout geometry shared by rendering and hit-testing.
//! All coordinates are expressed at 96 DPI ("logical pixels") and converted
//! through [`Layout::s`] / [`Layout::r`].
//!
//! The HUD is intentionally compact: a 360x68 logical pill that expands into
//! a 360x360 settings drawer (450x85 / 450x450 physical at 125% scaling).

use windows::Win32::Foundation::RECT;

pub const DESIGN_W: f32 = 360.0;
pub const PILL_TOP: f32 = 8.0;
pub const PILL_LEFT: f32 = 8.0;
pub const PILL_RIGHT: f32 = 8.0;
pub const PILL_H: f32 = 52.0;
pub const PILL_RADIUS: f32 = 26.0;
pub const COMPACT_H: f32 = 68.0;

pub const DRAWER_TOP: f32 = 66.0;
pub const DRAWER_H: f32 = 288.0;
pub const DRAWER_X: f32 = 8.0;
pub const DRAWER_RADIUS: f32 = 18.0;
pub const DRAWER_BOTTOM_PAD: f32 = 6.0;
pub const EXPANDED_H: f32 = DRAWER_TOP + DRAWER_H + DRAWER_BOTTOM_PAD;

pub const SIDE: f32 = 20.0;
pub const CONTENT_W: f32 = DESIGN_W - 2.0 * SIDE; // 320
pub const FIELD_H: f32 = 28.0;
pub const FIELD_INSET: f32 = 2.0;
pub const FIELD_TEXT_PAD: f32 = 9.0;
pub const CHIP_H: f32 = 28.0;
pub const INPUT_FONT_PX: f32 = 12.0;

pub const BTN_SIZE: f32 = 28.0;
pub const BADGE_RADIUS: f32 = 13.0;

// Vertical anchors inside the expanded drawer (all logical pixels).
pub const DRAWER_HEADER_TOP: f32 = DRAWER_TOP + 9.0;
pub const DRAWER_HEADER_BOTTOM: f32 = DRAWER_TOP + 27.0;
pub const DRAWER_DIVIDER_Y: f32 = DRAWER_TOP + 34.0;
pub const PROVIDER_LABEL_TOP: f32 = DRAWER_TOP + 38.0;
pub const PROVIDER_LABEL_BOTTOM: f32 = DRAWER_TOP + 50.0;
pub const PROVIDER_CHIP_TOP: f32 = DRAWER_TOP + 52.0;
pub const FIELD_TOP: f32 = DRAWER_TOP + 99.0;
pub const FIELD_STRIDE: f32 = 45.0;
pub const BOTTOM_ROW_TOP: f32 = DRAWER_TOP + 232.0;
pub const FOOTER_TOP: f32 = DRAWER_TOP + 267.0;
pub const FOOTER_BOTTOM: f32 = DRAWER_TOP + 281.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Endpoint,
    Model,
    ApiKey,
}

impl Field {
    pub const ALL: [Field; 3] = [Field::Endpoint, Field::Model, Field::ApiKey];

    pub const fn index(self) -> usize {
        match self {
            Field::Endpoint => 0,
            Field::Model => 1,
            Field::ApiKey => 2,
        }
    }

    pub const fn id(self) -> usize {
        match self {
            Field::Endpoint => 104,
            Field::Model => 105,
            Field::ApiKey => 106,
        }
    }

    pub fn from_id(id: usize) -> Option<Self> {
        match id {
            104 => Some(Field::Endpoint),
            105 => Some(Field::Model),
            106 => Some(Field::ApiKey),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    SettingsButton,
    HideButton,
    Provider(usize),
    StreamSnapshot,
    StreamLive,
    Apply,
}

#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub dpi: u32,
    pub scale: f32,
    pub width: i32,
    pub compact_h: i32,
    pub expanded_h: i32,
}

impl Layout {
    pub fn new(dpi: u32) -> Self {
        let dpi = if dpi < 96 { 96 } else { dpi };
        let scale = dpi as f32 / 96.0;
        Self {
            dpi,
            scale,
            width: (DESIGN_W * scale).round() as i32,
            compact_h: (COMPACT_H * scale).round() as i32,
            expanded_h: (EXPANDED_H * scale).round() as i32,
        }
    }

    #[inline]
    pub fn s(&self, logical: f32) -> i32 {
        (logical * self.scale).round() as i32
    }

    pub fn r(&self, x: f32, y: f32, w: f32, h: f32) -> RECT {
        let left = self.s(x);
        let top = self.s(y);
        RECT {
            left,
            top,
            right: left + self.s(w).max(1),
            bottom: top + self.s(h).max(1),
        }
    }

    pub fn height(&self, expanded: bool) -> i32 {
        if expanded {
            self.expanded_h
        } else {
            self.compact_h
        }
    }

    pub fn pill_rect(&self) -> RECT {
        self.r(
            PILL_LEFT,
            PILL_TOP,
            DESIGN_W - PILL_LEFT - PILL_RIGHT,
            PILL_H,
        )
    }

    pub fn badge_rect(&self) -> RECT {
        let pill = self.pill_rect();
        let r = self.s(BADGE_RADIUS);
        let cx = pill.left + self.s(28.0);
        let cy = pill.top + self.s(PILL_H / 2.0);
        RECT {
            left: cx - r,
            top: cy - r,
            right: cx + r,
            bottom: cy + r,
        }
    }

    pub fn btn_settings(&self) -> RECT {
        self.r(
            DESIGN_W - 80.0,
            PILL_TOP + (PILL_H - BTN_SIZE) / 2.0,
            BTN_SIZE,
            BTN_SIZE,
        )
    }

    pub fn btn_hide(&self) -> RECT {
        self.r(
            DESIGN_W - 46.0,
            PILL_TOP + (PILL_H - BTN_SIZE) / 2.0,
            BTN_SIZE,
            BTN_SIZE,
        )
    }

    pub fn status_rect(&self) -> RECT {
        let pill = self.pill_rect();
        let left = pill.left + self.s(46.0);
        let right = self.btn_settings().left - self.s(8.0);
        let top = pill.top + self.s(6.0);
        let bottom = pill.top + self.s(20.0);
        RECT {
            left,
            top,
            // Never let the status text collide with the step readout.
            right: (left + self.s(108.0)).min(right),
            bottom,
        }
    }

    pub fn step_rect(&self) -> RECT {
        let pill = self.pill_rect();
        let right = self.btn_settings().left - self.s(8.0);
        let status_right = (pill.left + self.s(46.0) + self.s(108.0)).min(right);
        RECT {
            left: (status_right + self.s(6.0)).min(right),
            top: pill.top + self.s(6.0),
            right,
            bottom: pill.top + self.s(20.0),
        }
    }

    pub fn message_rect(&self) -> RECT {
        let pill = self.pill_rect();
        RECT {
            left: pill.left + self.s(46.0),
            top: pill.top + self.s(23.0),
            right: self.btn_settings().left - self.s(8.0),
            bottom: pill.top + self.s(45.0),
        }
    }

    pub fn drawer_rect(&self) -> RECT {
        self.r(DRAWER_X, DRAWER_TOP, DESIGN_W - 2.0 * DRAWER_X, DRAWER_H)
    }

    pub fn drawer_header_rect(&self) -> RECT {
        self.r(
            SIDE,
            DRAWER_HEADER_TOP,
            CONTENT_W,
            DRAWER_HEADER_BOTTOM - DRAWER_HEADER_TOP,
        )
    }

    pub fn provider_label_rect(&self) -> RECT {
        self.r(
            SIDE,
            PROVIDER_LABEL_TOP,
            CONTENT_W,
            PROVIDER_LABEL_BOTTOM - PROVIDER_LABEL_TOP,
        )
    }

    pub fn provider_chip(&self, idx: usize) -> RECT {
        let gap = 6.0;
        let w = (CONTENT_W - gap * 3.0) / 4.0;
        let x = SIDE + idx as f32 * (w + gap);
        self.r(x, PROVIDER_CHIP_TOP, w, CHIP_H)
    }

    pub fn stream_label(&self) -> RECT {
        self.r(SIDE, BOTTOM_ROW_TOP, 38.0, CHIP_H)
    }

    pub fn stream_snapshot(&self) -> RECT {
        self.r(SIDE + 42.0, BOTTOM_ROW_TOP, 66.0, CHIP_H)
    }

    pub fn stream_live(&self) -> RECT {
        self.r(SIDE + 42.0 + 66.0 + 6.0, BOTTOM_ROW_TOP, 78.0, CHIP_H)
    }

    pub fn apply_button(&self) -> RECT {
        self.r(DESIGN_W - SIDE - 112.0, BOTTOM_ROW_TOP, 112.0, CHIP_H)
    }

    pub fn footer_rect(&self) -> RECT {
        self.r(SIDE, FOOTER_TOP, CONTENT_W, FOOTER_BOTTOM - FOOTER_TOP)
    }

    pub fn field_outer(&self, field: Field) -> RECT {
        let y = FIELD_TOP + field.index() as f32 * FIELD_STRIDE;
        self.r(SIDE, y, CONTENT_W, FIELD_H)
    }

    pub fn field_edit(&self, field: Field) -> RECT {
        let outer = self.field_outer(field);
        let inset_y = self.s(FIELD_INSET);
        // Leave comfortable horizontal padding inside the drawn field frame so
        // the native EDIT text/caret never touches the rounded border.
        let inset_x = self.s(FIELD_TEXT_PAD).max(self.s(FIELD_INSET));
        RECT {
            left: outer.left + inset_x,
            top: outer.top + inset_y,
            right: (outer.right - inset_x).max(outer.left + inset_x + 1),
            bottom: (outer.bottom - inset_y).max(outer.top + inset_y + 1),
        }
    }

    pub fn hit_test(&self, expanded: bool, x: i32, y: i32) -> Option<Hit> {
        let inside = |r: RECT| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
        if inside(self.btn_settings()) {
            return Some(Hit::SettingsButton);
        }
        if inside(self.btn_hide()) {
            return Some(Hit::HideButton);
        }
        if expanded {
            for idx in 0..4 {
                if inside(self.provider_chip(idx)) {
                    return Some(Hit::Provider(idx));
                }
            }
            if inside(self.stream_snapshot()) {
                return Some(Hit::StreamSnapshot);
            }
            if inside(self.stream_live()) {
                return Some(Hit::StreamLive);
            }
            if inside(self.apply_button()) {
                return Some(Hit::Apply);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_metrics_at_96_dpi() {
        let l = Layout::new(96);
        assert_eq!(l.width, 360);
        assert_eq!(l.compact_h, 68);
        assert_eq!(l.expanded_h, 360);
        assert_eq!(l.height(false), 68);
        assert_eq!(l.height(true), 360);
    }

    #[test]
    fn metrics_scale_with_dpi() {
        let l = Layout::new(192);
        assert_eq!(l.width, 720);
        assert_eq!(l.compact_h, 136);
        assert_eq!(l.expanded_h, 720);
        let pill = l.pill_rect();
        assert_eq!(pill.left, 16);
        assert_eq!(pill.right - pill.left, 688);
        assert_eq!(pill.bottom - pill.top, 104);
    }

    #[test]
    fn hit_testing_respects_expanded_state() {
        let l = Layout::new(96);
        let settings = l.btn_settings();
        let sx = (settings.left + settings.right) / 2;
        let sy = (settings.top + settings.bottom) / 2;
        assert_eq!(l.hit_test(false, sx, sy), Some(Hit::SettingsButton));
        assert_eq!(l.hit_test(true, sx, sy), Some(Hit::SettingsButton));

        let chip = l.provider_chip(2);
        let cx = (chip.left + chip.right) / 2;
        let cy = (chip.top + chip.bottom) / 2;
        assert_eq!(l.hit_test(false, cx, cy), None);
        assert_eq!(l.hit_test(true, cx, cy), Some(Hit::Provider(2)));

        let apply = l.apply_button();
        let ax = (apply.left + apply.right) / 2;
        let ay = (apply.top + apply.bottom) / 2;
        assert_eq!(l.hit_test(true, ax, ay), Some(Hit::Apply));

        let live = l.stream_live();
        assert_eq!(
            l.hit_test(true, live.left + 2, live.top + 2),
            Some(Hit::StreamLive)
        );
        let snap = l.stream_snapshot();
        assert_eq!(
            l.hit_test(true, snap.left + 2, snap.top + 2),
            Some(Hit::StreamSnapshot)
        );
    }

    #[test]
    fn pill_text_columns_do_not_overlap_or_clip() {
        let l = Layout::new(96);
        let pill = l.pill_rect();
        let badge = l.badge_rect();
        let status = l.status_rect();
        let step = l.step_rect();
        let message = l.message_rect();
        assert!(badge.left >= pill.left && badge.right < status.left);
        assert!(status.left < status.right && status.right < step.left);
        assert!(step.left < step.right && step.right <= l.btn_settings().left);
        assert!(message.left == status.left && message.right == step.right);
        assert!(message.bottom < pill.bottom);
    }

    #[test]
    fn drawer_controls_fit_inside_drawer() {
        let l = Layout::new(96);
        let drawer = l.drawer_rect();
        for field in Field::ALL {
            let outer = l.field_outer(field);
            let edit = l.field_edit(field);
            assert!(outer.left >= drawer.left && outer.right <= drawer.right);
            assert!(outer.top >= drawer.top && outer.bottom <= drawer.bottom);
            assert!(edit.left > outer.left && edit.right < outer.right);
            assert!(edit.top > outer.top && edit.bottom < outer.bottom);
        }
        for i in 0..4 {
            let r = l.provider_chip(i);
            assert!(r.left >= drawer.left && r.right <= drawer.right);
            if i > 0 {
                assert!(l.provider_chip(i - 1).right < r.left);
            }
        }
        let a = l.apply_button();
        let live = l.stream_live();
        let snap = l.stream_snapshot();
        let label = l.stream_label();
        assert!(snap.left > label.right);
        assert!(live.left > snap.right);
        assert!(live.right < a.left);
        assert!(a.right <= drawer.right);
        assert!(snap.bottom <= drawer.bottom);
        assert!(l.footer_rect().bottom < drawer.bottom);
    }
}
