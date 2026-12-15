//! Hardware-agnostic input domain types and [`InputSink`] trait.
//!
//! Phase 1 actively handles a single gamepad (controller index 0) while reserving
//! protocol-compatible types and sink hooks for rumble feedback, keyboard, and mouse.

use serde::{Deserialize, Serialize};
use std::fmt;
use thiserror::Error;

/// Error returned by an [`InputSink`] backend.
#[derive(Debug, Error)]
pub enum InputError {
    #[error("input backend not ready: {0}")]
    NotReady(String),
    #[error("unsupported input operation: {0}")]
    Unsupported(String),
    #[error("input I/O error: {0}")]
    Io(String),
}

/// Bitmask constants matching Moonlight `Limelight.h` gamepad button flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GamepadButtons(pub u32);

impl GamepadButtons {
    pub const DPAD_UP: u32 = 0x0001;
    pub const DPAD_DOWN: u32 = 0x0002;
    pub const DPAD_LEFT: u32 = 0x0004;
    pub const DPAD_RIGHT: u32 = 0x0008;
    pub const START: u32 = 0x0010; // PLAY_FLAG / Plus
    pub const BACK: u32 = 0x0020; // BACK_FLAG / Minus
    pub const LS_CLK: u32 = 0x0040;
    pub const RS_CLK: u32 = 0x0080;
    pub const LB: u32 = 0x0100;
    pub const RB: u32 = 0x0200;
    pub const SPECIAL: u32 = 0x0400; // Home / Guide
    pub const A: u32 = 0x1000;
    pub const B: u32 = 0x2000;
    pub const X: u32 = 0x4000;
    pub const Y: u32 = 0x8000;
    // Extended Sunshine / Moonlight flags (upper 16 bits in buttonFlags2)
    pub const PADDLE1: u32 = 0x010000;
    pub const PADDLE2: u32 = 0x020000;
    pub const PADDLE3: u32 = 0x040000;
    pub const PADDLE4: u32 = 0x080000;
    pub const TOUCHPAD: u32 = 0x100000;
    pub const MISC: u32 = 0x200000; // Capture / Share

    pub const EMPTY: Self = Self(0);

    #[inline]
    pub const fn contains(self, flag: u32) -> bool {
        (self.0 & flag) == flag
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// Unified gamepad state for a single controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GamepadState {
    /// Zero-based controller slot (Phase 1 handles controller 0).
    pub controller_index: u8,
    /// Whether this controller is currently connected/active.
    pub connected: bool,
    /// Pressed digital buttons bitmask.
    pub buttons: GamepadButtons,
    /// Left analog trigger (`0..=255`).
    pub left_trigger: u8,
    /// Right analog trigger (`0..=255`).
    pub right_trigger: u8,
    /// Left stick X axis (`-32768..=32767`).
    pub left_stick_x: i16,
    /// Left stick Y axis (`-32768..=32767`).
    pub left_stick_y: i16,
    /// Right stick X axis (`-32768..=32767`).
    pub right_stick_x: i16,
    /// Right stick Y axis (`-32768..=32767`).
    pub right_stick_y: i16,
}

impl GamepadState {
    /// Returns a neutral (all released, sticks centered) state for `controller_index`.
    #[inline]
    pub const fn neutral(controller_index: u8, connected: bool) -> Self {
        Self {
            controller_index,
            connected,
            buttons: GamepadButtons::EMPTY,
            left_trigger: 0,
            right_trigger: 0,
            left_stick_x: 0,
            left_stick_y: 0,
            right_stick_x: 0,
            right_stick_y: 0,
        }
    }

    /// Returns `true` if all buttons, triggers, and sticks are in neutral resting position.
    #[inline]
    pub const fn is_neutral(&self) -> bool {
        self.buttons.0 == 0
            && self.left_trigger == 0
            && self.right_trigger == 0
            && self.left_stick_x == 0
            && self.left_stick_y == 0
            && self.right_stick_x == 0
            && self.right_stick_y == 0
    }
}

impl fmt::Display for GamepadState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "pad[{}] conn={} btns=0x{:06x} LT={} RT={} LS=({},{}) RS=({},{})",
            self.controller_index,
            self.connected,
            self.buttons.0,
            self.left_trigger,
            self.right_trigger,
            self.left_stick_x,
            self.left_stick_y,
            self.right_stick_x,
            self.right_stick_y
        )
    }
}

/// Rumble feedback command from host/console back to client (reserved interface).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RumbleCommand {
    pub controller_index: u16,
    pub low_frequency_motor: u16,
    pub high_frequency_motor: u16,
}

/// Reserved keyboard event parsed from GameStream control channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyboardEvent {
    pub key_code: u16,
    pub modifiers: u8,
    pub pressed: bool,
}

/// Reserved mouse event parsed from GameStream control channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseEvent {
    RelativeMove {
        dx: i16,
        dy: i16,
    },
    AbsoluteMove {
        x: i16,
        y: i16,
        width: i16,
        height: i16,
    },
    Button {
        button: u8,
        pressed: bool,
    },
    Scroll {
        clicks: i16,
    },
    HorizontalScroll {
        clicks: i16,
    },
}

/// Unified input event dispatched from the control channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputEvent {
    GamepadConnected { controller_index: u8 },
    GamepadDisconnected { controller_index: u8 },
    GamepadState(GamepadState),
    Keyboard(KeyboardEvent),
    Mouse(MouseEvent),
}

/// Abstraction for input output sinks (test logger, test assertions, Linux USB Gadget, etc.).
pub trait InputSink: Send + Sync {
    /// Human-readable backend name.
    fn name(&self) -> &'static str;

    /// Called when a gamepad connects (active bit transitions `0 -> 1`).
    fn on_gamepad_connected(&self, controller_index: u8) -> Result<(), InputError>;

    /// Called when a gamepad disconnects (active bit transitions `1 -> 0`).
    fn on_gamepad_disconnected(&self, controller_index: u8) -> Result<(), InputError>;

    /// Apply a full gamepad state update.
    fn update_gamepad(&self, state: &GamepadState) -> Result<(), InputError>;

    /// Optional keyboard hook (reserved; ignored by default in Phase 1).
    fn on_keyboard(&self, _event: KeyboardEvent) -> Result<(), InputError> {
        Ok(())
    }

    /// Optional mouse hook (reserved; ignored by default in Phase 1).
    fn on_mouse(&self, _event: MouseEvent) -> Result<(), InputError> {
        Ok(())
    }

    /// Poll optional rumble feedback from physical host/console (reserved).
    fn poll_rumble(&self) -> Option<RumbleCommand> {
        None
    }

    /// **Mandatory safety reset**: clears all pressed buttons, triggers, and sticks to neutral
    /// and marks active controllers disconnected. Must be called on client disconnect,
    /// timeout, or abnormal session termination.
    fn reset_all(&self) -> Result<(), InputError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gamepad_neutral_invariants() {
        let state = GamepadState::neutral(0, false);
        assert!(state.is_neutral());
        assert!(!state.connected);

        let mut active = GamepadState::neutral(0, true);
        active.buttons = GamepadButtons(GamepadButtons::A | GamepadButtons::RB);
        assert!(!active.is_neutral());
        assert!(active.buttons.contains(GamepadButtons::A));
        assert!(active.buttons.contains(GamepadButtons::RB));
        assert!(!active.buttons.contains(GamepadButtons::B));
    }
}
