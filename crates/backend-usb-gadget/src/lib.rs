//! Linux USB OTG Gadget / Raw Gadget InputSink boundary for Nintendo Switch / Switch 2.
//!
//! Translates unified [`GamepadState`] into Switch-compatible HID reports.
//! Actual `/dev/hidg*` or USB Raw Gadget I/O is gated behind `linux-gadget` and awaits
//! physical PicoKVM OTG + Switch 2 verification.

use input_core::{GamepadButtons, GamepadState, InputError, InputSink};
use serde::{Deserialize, Serialize};

/// Target USB gamepad protocol profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UsbGamepadProfile {
    /// Standard Switch-compatible USB HID gamepad (HORI Pokken / Switch wired HID report).
    #[default]
    SwitchHid,
    /// Future USB Raw Gadget implementation for Nintendo Switch 2 Pro Controller protocol.
    Ns2ProRawGadget,
}

/// Configuration for the Linux USB Gadget input backend.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsbGadgetConfig {
    pub profile: UsbGamepadProfile,
    pub device_path: String,
    /// Swap A/B and X/Y labels between Xbox (Moonlight) and Nintendo layouts.
    pub nintendo_button_layout: bool,
}

impl Default for UsbGadgetConfig {
    fn default() -> Self {
        Self {
            profile: UsbGamepadProfile::SwitchHid,
            device_path: "/dev/hidg0".to_string(),
            nintendo_button_layout: true,
        }
    }
}

/// 8-byte standard Switch-compatible USB HID gamepad report (HORI / Pokken format).
/// Pure data conversion — testable on all platforms without USB hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchHidReport(pub [u8; 8]);

impl SwitchHidReport {
    /// Neutral report (no buttons, HAT centered `0x08`, sticks centered `0x80`).
    pub const NEUTRAL: Self = Self([0x00, 0x00, 0x08, 0x80, 0x80, 0x80, 0x80, 0x00]);

    pub fn from_gamepad(state: &GamepadState, nintendo_swap: bool) -> Self {
        if !state.connected {
            return Self::NEUTRAL;
        }
        let b = state.buttons;
        let mut buttons: u16 = 0;

        // Map Moonlight (Xbox-order) or Nintendo-swapped face buttons to Switch HID bits:
        // bit0=Y, bit1=B, bit2=A, bit3=X
        if nintendo_swap {
            if b.contains(GamepadButtons::X) {
                buttons |= 1 << 0;
            }
            if b.contains(GamepadButtons::A) {
                buttons |= 1 << 1;
            }
            if b.contains(GamepadButtons::B) {
                buttons |= 1 << 2;
            }
            if b.contains(GamepadButtons::Y) {
                buttons |= 1 << 3;
            }
        } else {
            if b.contains(GamepadButtons::Y) {
                buttons |= 1 << 0;
            }
            if b.contains(GamepadButtons::B) {
                buttons |= 1 << 1;
            }
            if b.contains(GamepadButtons::A) {
                buttons |= 1 << 2;
            }
            if b.contains(GamepadButtons::X) {
                buttons |= 1 << 3;
            }
        }

        if b.contains(GamepadButtons::LB) {
            buttons |= 1 << 4;
        }
        if b.contains(GamepadButtons::RB) {
            buttons |= 1 << 5;
        }
        if state.left_trigger > 64 {
            buttons |= 1 << 6;
        } // ZL
        if state.right_trigger > 64 {
            buttons |= 1 << 7;
        } // ZR
        if b.contains(GamepadButtons::BACK) {
            buttons |= 1 << 8;
        } // Minus
        if b.contains(GamepadButtons::START) {
            buttons |= 1 << 9;
        } // Plus
        if b.contains(GamepadButtons::LS_CLK) {
            buttons |= 1 << 10;
        }
        if b.contains(GamepadButtons::RS_CLK) {
            buttons |= 1 << 11;
        }
        if b.contains(GamepadButtons::SPECIAL) {
            buttons |= 1 << 12;
        } // Home
        if b.contains(GamepadButtons::MISC) {
            buttons |= 1 << 13;
        } // Capture

        let hat = match (
            b.contains(GamepadButtons::DPAD_UP),
            b.contains(GamepadButtons::DPAD_RIGHT),
            b.contains(GamepadButtons::DPAD_DOWN),
            b.contains(GamepadButtons::DPAD_LEFT),
        ) {
            (true, false, false, false) => 0x00,
            (true, true, false, false) => 0x01,
            (false, true, false, false) => 0x02,
            (false, true, true, false) => 0x03,
            (false, false, true, false) => 0x04,
            (false, false, true, true) => 0x05,
            (false, false, false, true) => 0x06,
            (true, false, false, true) => 0x07,
            _ => 0x08, // Center
        };

        // Moonlight stick Y is positive-up; USB HID Y is positive-down.
        let map_axis = |v: i16, invert: bool| -> u8 {
            let scaled = if invert {
                (-(v as i32)).clamp(-32768, 32767)
            } else {
                v as i32
            };
            ((scaled + 32768) >> 8).clamp(0, 255) as u8
        };

        let [lo, hi] = buttons.to_le_bytes();
        Self([
            lo,
            hi,
            hat,
            map_axis(state.left_stick_x, false),
            map_axis(state.left_stick_y, true),
            map_axis(state.right_stick_x, false),
            map_axis(state.right_stick_y, true),
            0x00,
        ])
    }
}

/// Hardware USB Gadget InputSink boundary.
pub struct UsbGadgetInputSink {
    config: UsbGadgetConfig,
}

impl UsbGadgetInputSink {
    pub fn new(config: UsbGadgetConfig) -> Result<Self, InputError> {
        #[cfg(not(all(target_os = "linux", feature = "linux-gadget")))]
        {
            let _ = config;
            Err(InputError::Unsupported(
                "backend-usb-gadget requires Linux target with `linux-gadget` feature and OTG hardware".into(),
            ))
        }
        #[cfg(all(target_os = "linux", feature = "linux-gadget"))]
        {
            Err(InputError::NotReady(format!(
                "USB Gadget {:?} on {} awaiting PicoKVM OTG + Switch 2 hardware verification",
                config.profile, config.device_path
            )))
        }
    }

    pub fn config(&self) -> &UsbGadgetConfig {
        &self.config
    }
}

impl InputSink for UsbGadgetInputSink {
    fn name(&self) -> &'static str {
        "usb-gadget"
    }

    fn on_gamepad_connected(&self, _controller_index: u8) -> Result<(), InputError> {
        Err(InputError::NotReady("USB Gadget not initialized".into()))
    }

    fn on_gamepad_disconnected(&self, _controller_index: u8) -> Result<(), InputError> {
        Err(InputError::NotReady("USB Gadget not initialized".into()))
    }

    fn update_gamepad(&self, _state: &GamepadState) -> Result<(), InputError> {
        Err(InputError::NotReady("USB Gadget not initialized".into()))
    }

    fn reset_all(&self) -> Result<(), InputError> {
        Err(InputError::NotReady("USB Gadget not initialized".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_hid_report_neutral_and_mapping() {
        let neutral = SwitchHidReport::from_gamepad(&GamepadState::neutral(0, false), true);
        assert_eq!(neutral, SwitchHidReport::NEUTRAL);

        let mut pad = GamepadState::neutral(0, true);
        pad.buttons = GamepadButtons(GamepadButtons::B | GamepadButtons::DPAD_UP);
        pad.left_trigger = 255;
        pad.left_stick_x = 32767;
        pad.left_stick_y = 32767;
        let report = SwitchHidReport::from_gamepad(&pad, true);
        // Nintendo swap: Moonlight B -> Switch A (bit 2 = 0x04), ZL (bit 6 = 0x40)
        assert_eq!(report.0[0], 0x04 | 0x40);
        assert_eq!(report.0[2], 0x00); // DPAD UP
        assert_eq!(report.0[3], 255); // LX right
        assert_eq!(report.0[4], 0); // LY inverted up
    }
}
