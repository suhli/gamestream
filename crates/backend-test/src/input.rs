//! Test input sinks: structured real-time logger and thread-safe assertion sink.

use std::sync::Mutex;

use input_core::{GamepadState, InputError, InputSink, KeyboardEvent, MouseEvent};
use tracing::info;

/// Logs gamepad connection, state transitions, and safety resets.
#[derive(Debug, Default)]
pub struct LogInputSink {
    last_state: Mutex<Option<GamepadState>>,
}

impl LogInputSink {
    pub fn new() -> Self {
        Self::default()
    }
}

impl InputSink for LogInputSink {
    fn name(&self) -> &'static str {
        "test-log-input"
    }

    fn on_gamepad_connected(&self, controller_index: u8) -> Result<(), InputError> {
        info!(controller_index, "gamepad connected");
        Ok(())
    }

    fn on_gamepad_disconnected(&self, controller_index: u8) -> Result<(), InputError> {
        info!(controller_index, "gamepad disconnected");
        if let Ok(mut last) = self.last_state.lock() {
            *last = Some(GamepadState::neutral(controller_index, false));
        }
        Ok(())
    }

    fn update_gamepad(&self, state: &GamepadState) -> Result<(), InputError> {
        if let Ok(mut last) = self.last_state.lock() {
            if last.as_ref() != Some(state) {
                info!(%state, "gamepad state updated");
                *last = Some(*state);
            }
        }
        Ok(())
    }

    fn reset_all(&self) -> Result<(), InputError> {
        info!("gamepad safety reset: all controls cleared to neutral");
        if let Ok(mut last) = self.last_state.lock() {
            *last = Some(GamepadState::neutral(0, false));
        }
        Ok(())
    }
}

/// Recorded input event stored by [`AssertInputSink`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedInputEvent {
    Connected(u8),
    Disconnected(u8),
    State(GamepadState),
    Keyboard(KeyboardEvent),
    Mouse(MouseEvent),
    ResetAll,
}

/// Thread-safe assertion backend for unit and integration tests.
#[derive(Debug, Default)]
pub struct AssertInputSink {
    events: Mutex<Vec<RecordedInputEvent>>,
    current_state: Mutex<GamepadState>,
}

impl AssertInputSink {
    pub fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            current_state: Mutex::new(GamepadState::neutral(0, false)),
        }
    }

    pub fn events(&self) -> Vec<RecordedInputEvent> {
        self.events.lock().unwrap().clone()
    }

    pub fn current_state(&self) -> GamepadState {
        *self.current_state.lock().unwrap()
    }

    pub fn reset_count(&self) -> usize {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, RecordedInputEvent::ResetAll))
            .count()
    }
}

impl InputSink for AssertInputSink {
    fn name(&self) -> &'static str {
        "test-assert-input"
    }

    fn on_gamepad_connected(&self, controller_index: u8) -> Result<(), InputError> {
        self.events
            .lock()
            .unwrap()
            .push(RecordedInputEvent::Connected(controller_index));
        Ok(())
    }

    fn on_gamepad_disconnected(&self, controller_index: u8) -> Result<(), InputError> {
        self.events
            .lock()
            .unwrap()
            .push(RecordedInputEvent::Disconnected(controller_index));
        *self.current_state.lock().unwrap() = GamepadState::neutral(controller_index, false);
        Ok(())
    }

    fn update_gamepad(&self, state: &GamepadState) -> Result<(), InputError> {
        self.events
            .lock()
            .unwrap()
            .push(RecordedInputEvent::State(*state));
        *self.current_state.lock().unwrap() = *state;
        Ok(())
    }

    fn on_keyboard(&self, event: KeyboardEvent) -> Result<(), InputError> {
        self.events
            .lock()
            .unwrap()
            .push(RecordedInputEvent::Keyboard(event));
        Ok(())
    }

    fn on_mouse(&self, event: MouseEvent) -> Result<(), InputError> {
        self.events
            .lock()
            .unwrap()
            .push(RecordedInputEvent::Mouse(event));
        Ok(())
    }

    fn reset_all(&self) -> Result<(), InputError> {
        self.events
            .lock()
            .unwrap()
            .push(RecordedInputEvent::ResetAll);
        *self.current_state.lock().unwrap() = GamepadState::neutral(0, false);
        Ok(())
    }
}
