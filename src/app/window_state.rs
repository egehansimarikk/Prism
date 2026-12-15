//! The main window's size and maximized state, remembered between runs.

use serde::{Deserialize, Serialize};

pub const KEY: &str = "window_state";
pub const DEFAULT: WindowState = WindowState { width: 1366.0, height: 840.0, maximized: false };
const MIN: (f32, f32) = (960.0, 640.0);
const MAX: f32 = 16384.0;

/// Logical size (in device-independent pixels) of the restored window.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub maximized: bool,
}

impl WindowState {
    /// Sensible bounds, and the default for anything that is not a finite number.
    pub fn clamped(self) -> Self {
        let fix = |v: f32, min: f32, default: f32| if v.is_finite() { v.clamp(min, MAX) } else { default };
        Self { width: fix(self.width, MIN.0, DEFAULT.width), height: fix(self.height, MIN.1, DEFAULT.height), maximized: self.maximized }
    }

    /// Parse stored JSON; `None` when absent or damaged.
    pub fn parse(text: &str) -> Option<Self> {
        serde_json::from_str::<Self>(text).ok().map(Self::clamped)
    }

    pub fn to_json(self) -> String {
        serde_json::to_string(&self.clamped()).unwrap_or_default()
    }

    /// The saved state, or the default on a fresh install.
    pub fn load(stored: Option<&str>) -> Self {
        stored.and_then(Self::parse).unwrap_or(DEFAULT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let state = WindowState { width: 1500.0, height: 900.0, maximized: true };
        assert_eq!(WindowState::parse(&state.to_json()), Some(state));
    }

    #[test]
    fn small_and_huge_sizes_are_clamped() {
        let tiny = WindowState { width: 100.0, height: 50.0, maximized: false }.clamped();
        assert_eq!((tiny.width, tiny.height), (960.0, 640.0));
        let huge = WindowState { width: 1e9, height: 1e9, maximized: false }.clamped();
        assert_eq!((huge.width, huge.height), (16384.0, 16384.0));
        let nan = WindowState { width: f32::NAN, height: f32::INFINITY, maximized: true }.clamped();
        assert_eq!((nan.width, nan.height, nan.maximized), (1366.0, 840.0, true));
    }

    #[test]
    fn missing_or_damaged_state_gives_the_default() {
        assert_eq!(WindowState::load(None), DEFAULT);
        assert_eq!(WindowState::load(Some("not json")), DEFAULT);
        assert_eq!(WindowState::load(Some(r#"{"width":1200,"height":800}"#)), WindowState { width: 1200.0, height: 800.0, maximized: false });
    }
}
