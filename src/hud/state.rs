//! Pure HUD data model: endpoint config, status -> visual tone mapping, and
//! shared color/preset constants. No Win32 calls live here, so this module is
//! fully unit-testable.

use windows::Win32::Foundation::COLORREF;

/// Live endpoint settings shared between the HUD and the agent runtime.
#[derive(Clone, Debug)]
pub struct EndpointConfig {
    pub is_ws: bool,
    pub continuous_stream: bool,
    pub url: String,
    pub model: String,
    pub api_key: String,
}

/// High-level visual tone derived from an agent status string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Listening,
    Thinking,
    Active,
    Success,
    Warning,
    Danger,
    Neutral,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self(r, g, b)
    }

    /// Linear blend from `self` toward `other`; `t` is clamped to 0..=1.
    pub fn mix(self, other: Rgb, t: f32) -> Rgb {
        let t = t.clamp(0.0, 1.0);
        let lerp = |a: u8, b: u8| -> u8 {
            (a as f32 + (b as f32 - a as f32) * t)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        Rgb(
            lerp(self.0, other.0),
            lerp(self.1, other.1),
            lerp(self.2, other.2),
        )
    }

    pub const fn colorref(self) -> COLORREF {
        COLORREF((self.0 as u32) | ((self.1 as u32) << 8) | ((self.2 as u32) << 16))
    }
}

// Core palette (Skydive-style dark glass).
pub const PANEL_BG: Rgb = Rgb(13, 23, 38);
pub const DRAWER_BG: Rgb = Rgb(10, 18, 32);
pub const FIELD_BG: Rgb = Rgb(10, 20, 36);
pub const CHIP_BG: Rgb = Rgb(20, 36, 58);
pub const CHIP_HOVER: Rgb = Rgb(27, 48, 75);
pub const BORDER: Rgb = Rgb(30, 48, 71);
pub const FIELD_BORDER: Rgb = Rgb(36, 56, 80);
pub const TEXT_PRIMARY: Rgb = Rgb(241, 245, 249);
pub const TEXT_SECONDARY: Rgb = Rgb(148, 163, 184);
pub const TEXT_LABEL: Rgb = Rgb(140, 158, 180);
pub const TEXT_MUTED: Rgb = Rgb(110, 128, 150);
pub const TEXT_DARK: Rgb = Rgb(6, 18, 30);
pub const WHITE: Rgb = Rgb(255, 255, 255);
pub const KEY_COLOR: Rgb = Rgb(3, 2, 1);

impl Tone {
    pub const fn accent(self) -> Rgb {
        match self {
            Tone::Listening => Rgb(56, 189, 248), // cyan
            Tone::Thinking => Rgb(251, 191, 36),  // amber
            Tone::Active => Rgb(96, 165, 250),    // blue
            Tone::Success => Rgb(52, 211, 153),   // emerald
            Tone::Warning => Rgb(251, 146, 60),   // orange
            Tone::Danger => Rgb(248, 113, 113),   // red
            Tone::Neutral => Rgb(148, 163, 184),  // slate
        }
    }

    /// Relative waveform energy (0..=1) used by the activity badge.
    pub const fn energy(self) -> f32 {
        match self {
            Tone::Listening => 0.42,
            Tone::Thinking => 0.95,
            Tone::Active => 0.8,
            Tone::Success => 0.16,
            Tone::Warning => 0.55,
            Tone::Danger => 0.24,
            Tone::Neutral => 0.16,
        }
    }

    /// Animation speed multiplier for the waveform bars.
    pub const fn tempo(self) -> f32 {
        match self {
            Tone::Listening => 0.9,
            Tone::Thinking => 2.1,
            Tone::Active => 1.7,
            Tone::Success | Tone::Danger | Tone::Neutral => 0.5,
            Tone::Warning => 1.2,
        }
    }
}

/// Maps any agent status label to a deterministic visual tone.
/// Order matters: failure/warning tokens are checked before success tokens so
/// e.g. `"NOT DONE"` and `"CONNECT ERROR"` never render as green.
pub fn classify_status(status: &str) -> Tone {
    let s = status.trim().to_ascii_uppercase();
    let has = |needle: &str| s.contains(needle);
    if has("ERROR") || has("FAIL") || has("ABORT") || has("BLOCK") {
        Tone::Danger
    } else if has("NOT DONE") || has("WARN") {
        Tone::Warning
    } else if has("THINK") || has("TRANSCRIB") || has("VERIF") {
        Tone::Thinking
    } else if has("DONE") || has("CONNECTED") || has("UPDATED") || has("SUCCESS") {
        Tone::Success
    } else if has("EXECUT") || has("GOAL") || has("SHOWING") || has("RUNNING") {
        Tone::Active
    } else if has("LISTEN") {
        Tone::Listening
    } else {
        Tone::Neutral
    }
}

pub struct Preset {
    pub label: &'static str,
    pub url: &'static str,
    pub model: &'static str,
}

pub const PRESETS: [Preset; 4] = [
    Preset {
        label: "Ollama",
        url: "http://localhost:11434/v1/chat/completions",
        model: "qwen2.5vl:3b",
    },
    Preset {
        label: "Gemini",
        url: "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
        model: "gemini-3.5-flash-lite",
    },
    Preset {
        label: "OpenAI",
        url: "https://api.openai.com/v1/chat/completions",
        model: "gpt-4o",
    },
    Preset {
        label: "WebSocket",
        url: "ws://127.0.0.1:8080/ws",
        model: "gemini-3.5-flash-lite",
    },
];

pub fn preset_index(is_ws: bool, url: &str) -> usize {
    if is_ws || url.starts_with("ws://") || url.starts_with("wss://") {
        3
    } else if url.contains("generativelanguage.googleapis.com") {
        1
    } else if url.contains("api.openai.com") {
        2
    } else {
        0
    }
}

/// Sanity-checks a URL against the selected transport before it is persisted.
pub fn validate_endpoint(is_ws: bool, url: &str, model: &str) -> Result<(), &'static str> {
    let url = url.trim();
    let model = model.trim();
    if url.is_empty() {
        return Err("Endpoint URL is required.");
    }
    if model.is_empty() {
        return Err("Model name is required.");
    }
    if is_ws {
        if !(url.starts_with("ws://") || url.starts_with("wss://")) {
            return Err("WebSocket endpoints must start with ws:// or wss://.");
        }
    } else if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("HTTP endpoints must start with http:// or https://.");
    }
    Ok(())
}

/// Shared UI state guarded by a mutex between the agent and HUD threads.
#[derive(Clone, Debug)]
pub struct HudState {
    pub status: String,
    pub message: String,
    pub step_info: String,
    pub tick: u32,
    pub revision: u64,
    pub expanded: bool,
    pub preset_idx: usize,
    pub is_ws: bool,
    pub continuous_stream: bool,
    pub url: String,
    pub model: String,
    pub api_key: String,
}

impl Default for HudState {
    fn default() -> Self {
        Self {
            status: "LISTENING".to_string(),
            message: String::new(),
            step_info: String::new(),
            tick: 0,
            revision: 0,
            expanded: false,
            preset_idx: 0,
            is_ws: false,
            continuous_stream: false,
            url: String::new(),
            model: String::new(),
            api_key: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tone_classification_is_precedence_safe() {
        assert_eq!(classify_status("LISTENING..."), Tone::Listening);
        assert_eq!(classify_status("TRANSCRIBING..."), Tone::Thinking);
        assert_eq!(classify_status("THINKING..."), Tone::Thinking);
        assert_eq!(classify_status("VERIFYING..."), Tone::Thinking);
        assert_eq!(classify_status("EXECUTING"), Tone::Active);
        assert_eq!(classify_status("GOAL"), Tone::Active);
        assert_eq!(classify_status("SHOWING"), Tone::Active);
        assert_eq!(classify_status("DONE"), Tone::Success);
        assert_eq!(classify_status("CONNECTED"), Tone::Success);
        assert_eq!(classify_status("UPDATED"), Tone::Success);
        assert_eq!(classify_status("NOT DONE"), Tone::Warning);
        assert_eq!(classify_status("CONNECT ERROR"), Tone::Danger);
        assert_eq!(classify_status("ERROR"), Tone::Danger);
        assert_eq!(classify_status("FAILED"), Tone::Danger);
        assert_eq!(classify_status("ABORTED"), Tone::Danger);
        assert_eq!(classify_status("BLOCKED"), Tone::Danger);
        assert_eq!(classify_status("CLOSING"), Tone::Neutral);
        assert_eq!(classify_status("STOPPED"), Tone::Neutral);
        assert_eq!(classify_status(""), Tone::Neutral);
    }

    #[test]
    fn rgb_mix_clamps_and_interpolates() {
        let black = Rgb(0, 0, 0);
        let white = Rgb(255, 255, 255);
        assert_eq!(black.mix(white, 0.0), black);
        assert_eq!(black.mix(white, 1.0), white);
        assert_eq!(black.mix(white, 0.5), Rgb(128, 128, 128));
        assert_eq!(black.mix(white, 2.0), white);
        assert_eq!(black.mix(white, -1.0), black);
    }

    #[test]
    fn preset_index_detects_provider() {
        assert_eq!(preset_index(false, PRESETS[0].url), 0);
        assert_eq!(preset_index(false, PRESETS[1].url), 1);
        assert_eq!(preset_index(false, PRESETS[2].url), 2);
        assert_eq!(preset_index(false, PRESETS[3].url), 3);
        assert_eq!(preset_index(true, "https://example.test/v1"), 3);
        assert_eq!(preset_index(false, "wss://example.test/ws"), 3);
    }

    #[test]
    fn endpoint_validation_matches_transport() {
        assert!(validate_endpoint(false, "https://example.test/v1", "m").is_ok());
        assert!(validate_endpoint(false, "http://localhost:11434/v1", "m").is_ok());
        assert!(validate_endpoint(true, "ws://127.0.0.1:8080/ws", "m").is_ok());
        assert!(validate_endpoint(true, "wss://example.test/ws", "m").is_ok());
        assert!(validate_endpoint(false, "ws://example.test/ws", "m").is_err());
        assert!(validate_endpoint(true, "https://example.test/ws", "m").is_err());
        assert!(validate_endpoint(false, " ", "m").is_err());
        assert!(validate_endpoint(false, "https://example.test/v1", " ").is_err());
    }
}
