//! Low-latency Web Preview gamepad input bridge onto the existing `InputSink` (`UsbGadgetInputSink`).
//!
//! Safety & coexistence guarantees:
//! - Never interferes with an active Moonlight / VoidLink GameStream session: if a GameStream
//!   session is active, Web input is rejected and `input_sink` is left completely untouched.
//! - Translates logical Nintendo Switch button names (`a`, `b`, `x`, `y`, D-pad, `l`, `r`, `zl`,
//!   `zr`, `minus`, `plus`, `home`, `capture`, `l3`, `r3`) into [`GamepadState`] while compensating
//!   for `config.input.nintendo_button_layout` so Nintendo `A` always hits Switch physical `A`.
//! - Sets `connected = false` on neutral release so `UsbGadgetInputSink`'s writer thread delivers
//!   the neutral report immediately and then sleeps at 0% idle CPU.
//! - Tracks active WebSocket viewer ownership so closing or dropping a preview connection always
//!   releases any held buttons cleanly.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use gamestream_server::ServerState;
use input_core::{GamepadButtons, GamepadState};
use serde::Deserialize;
use tracing::{debug, warn};

/// Keep streaming 125 Hz NEUTRAL USB HID reports briefly after a button release so Switch / Switch 2
/// always observes clean release frames before the HID writer sleeps at 0% idle CPU.
const NEUTRAL_COOLDOWN_MS: u64 = 150;

/// Maximum allowed number of simultaneous buttons in one Web input packet.
const MAX_WEB_BUTTONS: usize = 18;

/// Payload for WebSocket `{"input": ...}` state updates.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct WebGamepadInput {
    #[serde(default)]
    pub buttons: Vec<String>,
    #[serde(default)]
    pub lx: i16,
    #[serde(default)]
    pub ly: i16,
    #[serde(default)]
    pub rx: i16,
    #[serde(default)]
    pub ry: i16,
}

#[derive(Default)]
struct InputOwnerState {
    owner_viewer: Option<u64>,
    holding: bool,
}

/// Shared Web Preview input controller backed by `ServerState.backend_factory.input_sink()`.
pub struct WebInputController {
    server_state: Arc<ServerState>,
    owner: StdMutex<InputOwnerState>,
    generation: AtomicU64,
}

impl WebInputController {
    pub fn new(server_state: Arc<ServerState>) -> Arc<Self> {
        Arc::new(Self {
            server_state,
            owner: StdMutex::new(InputOwnerState::default()),
            generation: AtomicU64::new(0),
        })
    }

    pub fn sink_name(&self) -> &'static str {
        self.server_state.backend_factory.input_sink().name()
    }

    async fn is_gamestream_active(&self) -> bool {
        self.server_state.sessions.lock().await.active().is_some()
    }

    /// Apply a live gamepad state update from an authenticated HDMI Preview WebSocket/WebRTC viewer.
    pub async fn apply_ws_state(
        self: &Arc<Self>,
        viewer_id: u64,
        input: &WebGamepadInput,
    ) -> Result<(), String> {
        if self.is_gamestream_active().await {
            return Err("Moonlight/GameStream session is active; Web input is locked".into());
        }

        let swap = self.server_state.config.input.nintendo_button_layout;
        let state = switch_input_to_gamepad(input, swap)?;
        let is_holding = !state.is_neutral();

        let gen = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        if let Ok(mut guard) = self.owner.lock() {
            if is_holding {
                guard.owner_viewer = Some(viewer_id);
                guard.holding = true;
            } else if guard.owner_viewer == Some(viewer_id) {
                guard.owner_viewer = None;
                guard.holding = false;
            }
        }

        let sink = self.server_state.backend_factory.input_sink();
        if is_holding {
            sink.update_gamepad(&state)
                .map_err(|e| format!("HID input failed: {e}"))?;
        } else {
            // Stream 125Hz NEUTRAL frames briefly before entering 0% CPU idle so Switch never misses release.
            sink.update_gamepad(&GamepadState::neutral(0, true))
                .map_err(|e| format!("HID neutral release failed: {e}"))?;
            self.schedule_idle_disconnect(gen);
        }
        debug!(viewer_id, %state, "applied Web preview gamepad state");
        Ok(())
    }

    fn schedule_idle_disconnect(self: &Arc<Self>, gen: u64) {
        let ctrl = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(NEUTRAL_COOLDOWN_MS)).await;
            if ctrl.generation.load(Ordering::Acquire) == gen && !ctrl.is_gamestream_active().await
            {
                let sink = ctrl.server_state.backend_factory.input_sink();
                let _ = sink.update_gamepad(&GamepadState::neutral(0, false));
            }
        });
    }

    /// Perform a bounded single-button tap (or `"unlock"` 3x A sequence).
    /// Safe against concurrent newer inputs via generation guard.
    pub async fn tap_button(
        self: &Arc<Self>,
        button: &str,
        duration_ms: u64,
    ) -> Result<String, String> {
        if self.is_gamestream_active().await {
            return Err("Moonlight/GameStream session is active; Web input is locked".into());
        }

        let norm = button.trim().to_ascii_lowercase();
        let hold_ms = duration_ms.clamp(35, 500);
        let swap = self.server_state.config.input.nintendo_button_layout;

        if norm == "unlock" {
            let press_state = switch_input_to_gamepad(
                &WebGamepadInput {
                    buttons: vec!["a".to_string()],
                    ..Default::default()
                },
                swap,
            )?;
            let sink = self.server_state.backend_factory.input_sink();
            for i in 0..3 {
                if self.is_gamestream_active().await {
                    return Err("Moonlight/GameStream session started; aborted Web unlock".into());
                }
                let gen = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
                sink.update_gamepad(&press_state)
                    .map_err(|e| format!("HID unlock press failed: {e}"))?;
                tokio::time::sleep(Duration::from_millis(hold_ms)).await;
                if self.generation.load(Ordering::Acquire) == gen
                    && !self.is_gamestream_active().await
                {
                    let _ = sink.update_gamepad(&GamepadState::neutral(0, true));
                    if i == 2 {
                        self.schedule_idle_disconnect(gen);
                    }
                }
                if i < 2 {
                    tokio::time::sleep(Duration::from_millis(160)).await;
                }
            }
            return Ok("Sent 3x A unlock sequence".into());
        }

        let press_state = switch_input_to_gamepad(
            &WebGamepadInput {
                buttons: vec![norm.clone()],
                ..Default::default()
            },
            swap,
        )?;
        let gen = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let sink = self.server_state.backend_factory.input_sink();
        sink.update_gamepad(&press_state)
            .map_err(|e| format!("HID button press failed: {e}"))?;

        tokio::time::sleep(Duration::from_millis(hold_ms)).await;

        if self.generation.load(Ordering::Acquire) == gen && !self.is_gamestream_active().await {
            if let Err(e) = sink.update_gamepad(&GamepadState::neutral(0, true)) {
                warn!(error = %e, "HID button release failed");
            } else {
                self.schedule_idle_disconnect(gen);
            }
        }
        Ok(format!("Sent button `{norm}`"))
    }

    /// Release any buttons held by `viewer_id` (async path on clean WS/WebRTC close).
    pub async fn release_for_viewer(self: &Arc<Self>, viewer_id: u64) {
        let should_release = match self.owner.lock() {
            Ok(mut guard) => {
                if guard.owner_viewer == Some(viewer_id) {
                    let was_holding = guard.holding;
                    guard.owner_viewer = None;
                    guard.holding = false;
                    was_holding
                } else {
                    false
                }
            }
            Err(_) => false,
        };
        if !should_release {
            return;
        }
        if self.is_gamestream_active().await {
            return;
        }
        let gen = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let sink = self.server_state.backend_factory.input_sink();
        let _ = sink.update_gamepad(&GamepadState::neutral(0, true));
        self.schedule_idle_disconnect(gen);
        debug!(viewer_id, "released held Web preview gamepad buttons");
    }

    /// Synchronous best-effort safety release for `Drop` guards if a WS task is cancelled.
    pub fn release_for_viewer_sync(&self, viewer_id: u64) {
        let should_release = match self.owner.lock() {
            Ok(mut guard) => {
                if guard.owner_viewer == Some(viewer_id) {
                    let was_holding = guard.holding;
                    guard.owner_viewer = None;
                    guard.holding = false;
                    was_holding
                } else {
                    false
                }
            }
            Err(_) => false,
        };
        if !should_release {
            return;
        }
        if let Ok(sess) = self.server_state.sessions.try_lock() {
            if sess.active().is_some() {
                return;
            }
        } else {
            // Session lock busy; avoid racing with a starting Moonlight pipeline.
            return;
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
        let sink = self.server_state.backend_factory.input_sink();
        let _ = sink.update_gamepad(&GamepadState::neutral(0, false));
    }
}

/// Convert logical Nintendo Switch button names and sticks into a [`GamepadState`].
///
/// When `nintendo_button_layout` is `true`, `UsbGadgetInputSink` swaps A<->B and X<->Y
/// (because Moonlight sends Xbox-layout face buttons). Here we pre-compensate so logical
/// Switch `"a"` ALWAYS maps to Switch physical `A` (HID bit 2), `"b"` to `B` (bit 1),
/// `"x"` to `X` (bit 3), and `"y"` to `Y` (bit 0).
pub fn switch_input_to_gamepad(
    input: &WebGamepadInput,
    nintendo_button_layout: bool,
) -> Result<GamepadState, String> {
    if input.buttons.len() > MAX_WEB_BUTTONS {
        return Err(format!(
            "too many buttons in request (max {MAX_WEB_BUTTONS})"
        ));
    }

    let mut mask: u32 = 0;
    let mut lt: u8 = 0;
    let mut rt: u8 = 0;

    for raw in &input.buttons {
        match raw.trim().to_ascii_lowercase().as_str() {
            "a" => {
                mask |= if nintendo_button_layout {
                    GamepadButtons::B
                } else {
                    GamepadButtons::A
                };
            }
            "b" => {
                mask |= if nintendo_button_layout {
                    GamepadButtons::A
                } else {
                    GamepadButtons::B
                };
            }
            "x" => {
                mask |= if nintendo_button_layout {
                    GamepadButtons::Y
                } else {
                    GamepadButtons::X
                };
            }
            "y" => {
                mask |= if nintendo_button_layout {
                    GamepadButtons::X
                } else {
                    GamepadButtons::Y
                };
            }
            "up" | "dpad_up" => mask |= GamepadButtons::DPAD_UP,
            "down" | "dpad_down" => mask |= GamepadButtons::DPAD_DOWN,
            "left" | "dpad_left" => mask |= GamepadButtons::DPAD_LEFT,
            "right" | "dpad_right" => mask |= GamepadButtons::DPAD_RIGHT,
            "l" | "lb" => mask |= GamepadButtons::LB,
            "r" | "rb" => mask |= GamepadButtons::RB,
            "zl" | "lt" => lt = 255,
            "zr" | "rt" => rt = 255,
            "minus" | "back" => mask |= GamepadButtons::BACK,
            "plus" | "start" => mask |= GamepadButtons::START,
            "home" | "guide" => mask |= GamepadButtons::SPECIAL,
            "capture" | "misc" => mask |= GamepadButtons::MISC,
            "l3" | "ls" => mask |= GamepadButtons::LS_CLK,
            "r3" | "rs" => mask |= GamepadButtons::RS_CLK,
            other => {
                return Err(format!("unsupported Switch button `{other}`"));
            }
        }
    }

    let mut state = GamepadState {
        controller_index: 0,
        connected: true,
        buttons: GamepadButtons(mask),
        left_trigger: lt,
        right_trigger: rt,
        left_stick_x: input.lx,
        left_stick_y: input.ly,
        right_stick_x: input.rx,
        right_stick_y: input.ry,
    };
    if state.is_neutral() {
        state.connected = false;
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn face_button_mapping_compensates_nintendo_swap() {
        // When nintendo_button_layout = true (default on PicoKVM), UsbGadgetInputSink swaps
        // A<->B and X<->Y, so logical Switch "a" must emit GamepadButtons::B.
        let sw_a = switch_input_to_gamepad(
            &WebGamepadInput {
                buttons: vec!["a".into()],
                ..Default::default()
            },
            true,
        )
        .unwrap();
        assert!(sw_a.connected);
        assert_eq!(sw_a.buttons.0, GamepadButtons::B);

        let sw_b = switch_input_to_gamepad(
            &WebGamepadInput {
                buttons: vec!["b".into()],
                ..Default::default()
            },
            true,
        )
        .unwrap();
        assert_eq!(sw_b.buttons.0, GamepadButtons::A);

        // When nintendo_button_layout = false, logical Switch "a" emits GamepadButtons::A directly.
        let direct_a = switch_input_to_gamepad(
            &WebGamepadInput {
                buttons: vec!["a".into()],
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(direct_a.buttons.0, GamepadButtons::A);
    }

    #[test]
    fn neutral_state_clears_connected_for_zero_idle_cpu() {
        let neutral = switch_input_to_gamepad(&WebGamepadInput::default(), true).unwrap();
        assert!(neutral.is_neutral());
        assert!(!neutral.connected);
    }

    #[test]
    fn multi_button_and_triggers_work_and_unknown_rejected() {
        let combo = switch_input_to_gamepad(
            &WebGamepadInput {
                buttons: vec![
                    "up".into(),
                    "l".into(),
                    "r".into(),
                    "zl".into(),
                    "zr".into(),
                    "home".into(),
                    "capture".into(),
                    "minus".into(),
                    "plus".into(),
                ],
                ..Default::default()
            },
            true,
        )
        .unwrap();
        assert!(combo.connected);
        assert!(combo.buttons.contains(GamepadButtons::DPAD_UP));
        assert!(combo.buttons.contains(GamepadButtons::LB));
        assert!(combo.buttons.contains(GamepadButtons::RB));
        assert!(combo.buttons.contains(GamepadButtons::SPECIAL));
        assert!(combo.buttons.contains(GamepadButtons::MISC));
        assert!(combo.buttons.contains(GamepadButtons::BACK));
        assert!(combo.buttons.contains(GamepadButtons::START));
        assert_eq!(combo.left_trigger, 255);
        assert_eq!(combo.right_trigger, 255);

        assert!(switch_input_to_gamepad(
            &WebGamepadInput {
                buttons: vec!["invalid_btn".into()],
                ..Default::default()
            },
            true
        )
        .is_err());
    }
}
