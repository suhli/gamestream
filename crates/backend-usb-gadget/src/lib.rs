//! Linux USB OTG Gadget / Raw Gadget InputSink boundary for Nintendo Switch / Switch 2.
//!
//! Translates unified [`GamepadState`] into 8-byte Switch-compatible HID reports
//! (HORI Pokken wired controller layout) and delivers them via a dedicated Linux
//! writer thread to `/dev/hidg*` so:
//! - The ENet control loop never blocks on USB host polling intervals.
//! - Linux `f_hid` single-slot `EAGAIN` (`WouldBlock`) backpressure NEVER drops
//!   button presses, button releases, or final stick-centering (`NEUTRAL`) reports.
//! - High-rate analog stick updates conflate to the latest position (zero queue lag),
//!   while digital button/HAT transitions are preserved in order.

use input_core::{GamepadButtons, GamepadState, InputError, InputSink};
use serde::{Deserialize, Serialize};
#[cfg(all(target_os = "linux", feature = "linux-gadget"))]
use std::collections::VecDeque;
#[cfg(all(target_os = "linux", feature = "linux-gadget"))]
use std::fs::{File, OpenOptions};
#[cfg(all(target_os = "linux", feature = "linux-gadget"))]
use std::io::{ErrorKind, Write};
#[cfg(all(target_os = "linux", feature = "linux-gadget"))]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(all(target_os = "linux", feature = "linux-gadget"))]
use std::sync::{Arc, Condvar, Mutex};
#[cfg(all(target_os = "linux", feature = "linux-gadget"))]
use std::thread::{self, JoinHandle};
#[cfg(all(target_os = "linux", feature = "linux-gadget"))]
use std::time::{Duration, Instant};
#[cfg(all(target_os = "linux", feature = "linux-gadget"))]
use tracing::{debug, info, warn};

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
            device_path: "/run/gamestream/hidg-gamepad".to_string(),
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

    /// Returns true if two reports have identical digital buttons and HAT state.
    #[inline]
    pub const fn same_digital_state(self, other: Self) -> bool {
        self.0[0] == other.0[0] && self.0[1] == other.0[1] && self.0[2] == other.0[2]
    }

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

#[cfg(all(target_os = "linux", feature = "linux-gadget"))]
const MAX_PENDING_EDGES: usize = 8;

#[cfg(all(target_os = "linux", feature = "linux-gadget"))]
struct HidQueueState {
    /// Bounded queue of pending HID reports.
    /// Analog-only updates overwrite the tail in place (zero stick lag);
    /// digital button/HAT transitions append so quick taps are never coalesced away.
    pending: VecDeque<SwitchHidReport>,
    /// Most recent desired report; streamed continuously at 125 Hz while active
    /// to match real HORI Pokken USB hardware polling behavior.
    current_report: SwitchHidReport,
    /// True while a gamepad session is connected/active (or draining neutral reset).
    streaming: bool,
    last_enqueued: Option<SwitchHidReport>,
    last_logged_digital: [u8; 3],
    last_stick_active: bool,
    shutdown: bool,
}

#[cfg(all(target_os = "linux", feature = "linux-gadget"))]
impl HidQueueState {
    fn push_report(&mut self, report: SwitchHidReport, force: bool) {
        self.current_report = report;
        if !force && self.last_enqueued == Some(report) {
            return;
        }
        self.last_enqueued = Some(report);

        if force {
            // Safety reset / connect sync: supersede any queued stale reports immediately.
            self.pending.clear();
            self.pending.push_back(report);
            return;
        }

        if let Some(back) = self.pending.back_mut() {
            if back.same_digital_state(report) {
                // Conflate high-rate stick movement in place -> zero queuing lag!
                *back = report;
                return;
            }
        }

        if self.pending.len() >= MAX_PENDING_EDGES {
            self.pending.pop_front();
        }
        self.pending.push_back(report);
    }
}

#[cfg(all(target_os = "linux", feature = "linux-gadget"))]
fn open_hidg_nonblock(path: &str) -> Result<File, InputError> {
    // Linux O_NONBLOCK is 0o4000 (0x800) on x86, x86_64, ARMv7, and AArch64.
    const LINUX_O_NONBLOCK: i32 = 0x0800;
    OpenOptions::new()
        .write(true)
        .custom_flags(LINUX_O_NONBLOCK)
        .open(path)
        .map_err(|e| {
            InputError::NotReady(format!(
                "failed to open USB HID gadget device `{path}` (run `./usb-gamepad.sh enable` first): {e}"
            ))
        })
}

#[cfg(all(target_os = "linux", feature = "linux-gadget"))]
fn hid_writer_loop(
    device_path: String,
    initial_file: File,
    shared: Arc<(Mutex<HidQueueState>, Condvar)>,
) {
    // Match real HORI Pokken 125 Hz (8 ms) Interrupt IN refresh while a session is active,
    // while immediately flushing any state change as soon as it is enqueued.
    const HID_REFRESH_INTERVAL: Duration = Duration::from_millis(8);

    let mut file: Option<File> = Some(initial_file);
    let mut last_reopen_attempt: Option<Instant> = None;
    let mut consecutive_wouldblock: u32 = 0;
    let mut consecutive_errors: u32 = 0;
    let mut last_write_at = Instant::now() - HID_REFRESH_INTERVAL;
    let mut last_written_stick_active = false;

    loop {
        // Peek the next report to deliver without removing it until write succeeds,
        // so newer analog updates arriving during a 1ms WouldBlock retry still conflate cleanly.
        let (report, from_queue, shutting_down) = {
            let (lock, cv) = &*shared;
            let mut st = match lock.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            loop {
                if let Some(front) = st.pending.front().copied() {
                    break (front, true, st.shutdown);
                }
                if st.shutdown {
                    return;
                }
                if st.streaming {
                    let elapsed = last_write_at.elapsed();
                    if elapsed >= HID_REFRESH_INTERVAL {
                        break (st.current_report, false, false);
                    }
                    let wait_for = HID_REFRESH_INTERVAL - elapsed;
                    let (guard, _) = match cv.wait_timeout(st, wait_for) {
                        Ok(res) => res,
                        Err(_) => return,
                    };
                    st = guard;
                } else {
                    st = match cv.wait(st) {
                        Ok(g) => g,
                        Err(_) => return,
                    };
                }
            }
        };

        if file.is_none() {
            let now = Instant::now();
            let should_try = last_reopen_attempt
                .map(|t| now.duration_since(t) >= Duration::from_millis(500))
                .unwrap_or(true);
            if should_try {
                last_reopen_attempt = Some(now);
                match open_hidg_nonblock(&device_path) {
                    Ok(f) => {
                        info!(device = %device_path, "reopened USB HID gadget device");
                        file = Some(f);
                        consecutive_errors = 0;
                    }
                    Err(_) => {
                        if shutting_down {
                            return;
                        }
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                }
            } else {
                if shutting_down {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
                continue;
            }
        }

        let write_res = match file.as_mut() {
            Some(f) => f.write(&report.0),
            None => continue,
        };

        match write_res {
            Ok(8) => {
                consecutive_wouldblock = 0;
                consecutive_errors = 0;
                last_write_at = Instant::now();
                let stick_active = report.0[3] != 0x80
                    || report.0[4] != 0x80
                    || report.0[5] != 0x80
                    || report.0[6] != 0x80;
                if stick_active != last_written_stick_active {
                    last_written_stick_active = stick_active;
                    debug!(
                        stick_active,
                        hid_ls = format!("(0x{:02x},0x{:02x})", report.0[3], report.0[4]),
                        hid_rs = format!("(0x{:02x},0x{:02x})", report.0[5], report.0[6]),
                        "USB HID stick report written to kernel"
                    );
                }
                if from_queue {
                    let (lock, _) = &*shared;
                    if let Ok(mut st) = lock.lock() {
                        // Only pop if front wasn't already replaced by a newer same-digital update;
                        // if front changed while we were writing, keep it so the newest stick pos goes out next!
                        if st.pending.front().copied() == Some(report) {
                            st.pending.pop_front();
                        }
                    }
                }
            }
            Ok(n) => {
                warn!(device = %device_path, bytes = n, "short write to USB HID gadget");
                if shutting_down {
                    return;
                }
                thread::sleep(Duration::from_millis(2));
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                // Linux f_hid only queues 1 in-flight USB IN packet (`write_pending`).
                // Retry after 1ms (or 15ms if host appears asleep) — NEVER drop the report!
                consecutive_wouldblock = consecutive_wouldblock.saturating_add(1);
                if consecutive_wouldblock == 50 || consecutive_wouldblock % 500 == 0 {
                    warn!(
                        device = %device_path,
                        retries = consecutive_wouldblock,
                        "USB HID gadget host not polling IN endpoint (sleeping or disconnected)"
                    );
                }
                if shutting_down && consecutive_wouldblock >= 20 {
                    return;
                }
                let backoff = if consecutive_wouldblock < 30 {
                    Duration::from_millis(1)
                } else {
                    Duration::from_millis(15)
                };
                thread::sleep(backoff);
            }
            Err(e) => {
                consecutive_errors = consecutive_errors.saturating_add(1);
                let should_drop_fd = matches!(
                    e.kind(),
                    ErrorKind::BrokenPipe | ErrorKind::NotConnected | ErrorKind::ConnectionReset
                ) || matches!(e.raw_os_error(), Some(5 | 19 | 108)); // EIO | ENODEV | ESHUTDOWN
                if should_drop_fd {
                    file = None;
                }
                if consecutive_errors == 1 || consecutive_errors % 100 == 0 {
                    warn!(
                        device = %device_path,
                        count = consecutive_errors,
                        err = %e,
                        "USB HID gadget write failed"
                    );
                }
                if shutting_down {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

/// Hardware USB Gadget InputSink for Linux ConfigFS `/dev/hidg*` endpoints.
pub struct UsbGadgetInputSink {
    config: UsbGadgetConfig,
    #[cfg(all(target_os = "linux", feature = "linux-gadget"))]
    shared: Arc<(Mutex<HidQueueState>, Condvar)>,
    #[cfg(all(target_os = "linux", feature = "linux-gadget"))]
    writer_thread: Mutex<Option<JoinHandle<()>>>,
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
            if config.profile != UsbGamepadProfile::SwitchHid {
                return Err(InputError::Unsupported(format!(
                    "USB Gadget profile {:?} is not yet implemented (use switch-hid)",
                    config.profile
                )));
            }
            let file = open_hidg_nonblock(&config.device_path)?;
            let mut initial_queue = VecDeque::with_capacity(MAX_PENDING_EDGES);
            initial_queue.push_back(SwitchHidReport::NEUTRAL);

            let shared = Arc::new((
                Mutex::new(HidQueueState {
                    pending: initial_queue,
                    current_report: SwitchHidReport::NEUTRAL,
                    streaming: false,
                    last_enqueued: Some(SwitchHidReport::NEUTRAL),
                    last_logged_digital: [
                        SwitchHidReport::NEUTRAL.0[0],
                        SwitchHidReport::NEUTRAL.0[1],
                        SwitchHidReport::NEUTRAL.0[2],
                    ],
                    last_stick_active: false,
                    shutdown: false,
                }),
                Condvar::new(),
            ));

            let thread_shared = shared.clone();
            let thread_dev = config.device_path.clone();
            let handle = thread::Builder::new()
                .name("usb-hid-writer".into())
                .spawn(move || hid_writer_loop(thread_dev, file, thread_shared))
                .map_err(|e| InputError::Io(format!("failed to spawn usb-hid-writer: {e}")))?;

            info!(
                device = %config.device_path,
                profile = ?config.profile,
                nintendo_button_layout = config.nintendo_button_layout,
                "Linux USB Gadget HID gamepad sink initialized (dedicated writer thread)"
            );
            Ok(Self {
                config,
                shared,
                writer_thread: Mutex::new(Some(handle)),
            })
        }
    }

    pub fn config(&self) -> &UsbGadgetConfig {
        &self.config
    }

    #[cfg(all(target_os = "linux", feature = "linux-gadget"))]
    fn enqueue_report(
        &self,
        report: SwitchHidReport,
        force: bool,
        streaming: Option<bool>,
        moonlight_state: Option<&GamepadState>,
    ) -> Result<(), InputError> {
        let (lock, cv) = &*self.shared;
        let mut st = lock
            .lock()
            .map_err(|_| InputError::Io("USB HID queue mutex poisoned".into()))?;
        if let Some(active) = streaming {
            st.streaming = active;
        }
        let digital = [report.0[0], report.0[1], report.0[2]];
        let stick_active = report.0[3] != 0x80
            || report.0[4] != 0x80
            || report.0[5] != 0x80
            || report.0[6] != 0x80;
        if let Some(gs) = moonlight_state {
            if digital != st.last_logged_digital {
                st.last_logged_digital = digital;
                st.last_stick_active = stick_active;
                debug!(
                    moonlight_btns = format!("0x{:06x}", gs.buttons.0),
                    hid_b0 = format!("0x{:02x}", report.0[0]),
                    hid_b1 = format!("0x{:02x}", report.0[1]),
                    hid_hat = format!("0x{:02x}", report.0[2]),
                    ls = format!("({},{})", gs.left_stick_x, gs.left_stick_y),
                    hid_ls = format!("(0x{:02x},0x{:02x})", report.0[3], report.0[4]),
                    "USB HID digital state changed"
                );
            } else if stick_active != st.last_stick_active {
                st.last_stick_active = stick_active;
                debug!(
                    stick_active,
                    ls = format!("({},{})", gs.left_stick_x, gs.left_stick_y),
                    rs = format!("({},{})", gs.right_stick_x, gs.right_stick_y),
                    hid_ls = format!("(0x{:02x},0x{:02x})", report.0[3], report.0[4]),
                    hid_rs = format!("(0x{:02x},0x{:02x})", report.0[5], report.0[6]),
                    "USB HID stick active transition"
                );
            }
        } else if force {
            st.last_logged_digital = digital;
            st.last_stick_active = stick_active;
        }
        st.push_report(report, force);
        cv.notify_one();
        Ok(())
    }
}

#[cfg(all(target_os = "linux", feature = "linux-gadget"))]
impl Drop for UsbGadgetInputSink {
    fn drop(&mut self) {
        let (lock, cv) = &*self.shared;
        if let Ok(mut st) = lock.lock() {
            st.streaming = false;
            st.push_report(SwitchHidReport::NEUTRAL, true);
            st.shutdown = true;
            cv.notify_one();
        }
        if let Ok(mut guard) = self.writer_thread.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
    }
}

impl InputSink for UsbGadgetInputSink {
    fn name(&self) -> &'static str {
        "usb-gadget"
    }

    fn on_gamepad_connected(&self, controller_index: u8) -> Result<(), InputError> {
        if controller_index != 0 {
            return Ok(());
        }
        #[cfg(all(target_os = "linux", feature = "linux-gadget"))]
        {
            info!(
                controller_index,
                device = %self.config.device_path,
                "USB HID gamepad connected; syncing neutral state"
            );
            self.enqueue_report(SwitchHidReport::NEUTRAL, true, Some(true), None)
        }
        #[cfg(not(all(target_os = "linux", feature = "linux-gadget")))]
        {
            Err(InputError::NotReady("USB Gadget not initialized".into()))
        }
    }

    fn on_gamepad_disconnected(&self, controller_index: u8) -> Result<(), InputError> {
        if controller_index != 0 {
            return Ok(());
        }
        #[cfg(all(target_os = "linux", feature = "linux-gadget"))]
        {
            info!(
                controller_index,
                device = %self.config.device_path,
                "USB HID gamepad disconnected; emitting neutral safety report"
            );
            self.enqueue_report(SwitchHidReport::NEUTRAL, true, Some(false), None)
        }
        #[cfg(not(all(target_os = "linux", feature = "linux-gadget")))]
        {
            Err(InputError::NotReady("USB Gadget not initialized".into()))
        }
    }

    fn update_gamepad(&self, state: &GamepadState) -> Result<(), InputError> {
        if state.controller_index != 0 {
            return Ok(());
        }
        #[cfg(all(target_os = "linux", feature = "linux-gadget"))]
        {
            let report = SwitchHidReport::from_gamepad(state, self.config.nintendo_button_layout);
            self.enqueue_report(report, false, Some(state.connected), Some(state))
        }
        #[cfg(not(all(target_os = "linux", feature = "linux-gadget")))]
        {
            let _ = state;
            Err(InputError::NotReady("USB Gadget not initialized".into()))
        }
    }

    fn reset_all(&self) -> Result<(), InputError> {
        #[cfg(all(target_os = "linux", feature = "linux-gadget"))]
        {
            self.enqueue_report(SwitchHidReport::NEUTRAL, true, Some(false), None)
        }
        #[cfg(not(all(target_os = "linux", feature = "linux-gadget")))]
        {
            Err(InputError::NotReady("USB Gadget not initialized".into()))
        }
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

    #[test]
    fn switch_hid_report_all_dpad_and_system_buttons() {
        let mut pad = GamepadState::neutral(0, true);
        pad.buttons = GamepadButtons(
            GamepadButtons::DPAD_DOWN
                | GamepadButtons::DPAD_RIGHT
                | GamepadButtons::START
                | GamepadButtons::BACK
                | GamepadButtons::SPECIAL
                | GamepadButtons::MISC
                | GamepadButtons::LS_CLK
                | GamepadButtons::RS_CLK,
        );
        pad.right_trigger = 200;
        pad.right_stick_x = -32768;
        pad.right_stick_y = -32768;

        let report = SwitchHidReport::from_gamepad(&pad, false);
        assert_eq!(report.0[0], 1 << 7); // ZR
        assert_eq!(report.0[1], 0x3F); // Minus|Plus|LS|RS|Home|Capture
        assert_eq!(report.0[2], 0x03); // Down-Right
        assert_eq!(report.0[5], 0x00); // RX left
        assert_eq!(report.0[6], 0xFF); // RY inverted down
    }

    #[cfg(all(target_os = "linux", feature = "linux-gadget"))]
    #[test]
    fn queue_conflates_stick_moves_but_preserves_button_edges() {
        let mut q = HidQueueState {
            pending: VecDeque::new(),
            current_report: SwitchHidReport::NEUTRAL,
            streaming: false,
            last_enqueued: None,
            last_logged_digital: [0, 0, 8],
            last_stick_active: false,
            shutdown: false,
        };
        let mut stick1 = SwitchHidReport::NEUTRAL;
        stick1.0[3] = 0xC0;
        let mut stick2 = SwitchHidReport::NEUTRAL;
        stick2.0[3] = 0xFF;
        let mut btn_down = SwitchHidReport::NEUTRAL;
        btn_down.0[0] = 0x04;
        let btn_up = SwitchHidReport::NEUTRAL;

        q.push_report(stick1, false);
        q.push_report(stick2, false);
        // Same digital state -> conflated to latest stick2
        assert_eq!(q.pending.len(), 1);
        assert_eq!(q.pending[0], stick2);

        q.push_report(btn_down, false);
        q.push_report(btn_up, false);
        // Button edges preserved in order!
        assert_eq!(q.pending.len(), 3);
        assert_eq!(q.pending[1], btn_down);
        assert_eq!(q.pending[2], btn_up);
    }

    #[cfg(all(target_os = "linux", feature = "linux-gadget"))]
    #[test]
    fn linux_gadget_writes_and_resets_neutral_on_drop() {
        let path =
            std::env::temp_dir().join(format!("gamestream-hidg-test-{}.bin", std::process::id()));
        let _ = std::fs::File::create(&path).unwrap();
        let cfg = UsbGadgetConfig {
            profile: UsbGamepadProfile::SwitchHid,
            device_path: path.to_string_lossy().into_owned(),
            nintendo_button_layout: true,
        };
        {
            let sink = UsbGadgetInputSink::new(cfg).unwrap();
            let mut pad = GamepadState::neutral(0, true);
            pad.buttons = GamepadButtons(GamepadButtons::B);
            sink.update_gamepad(&pad).unwrap();
            // Duplicate report should be deduplicated
            sink.update_gamepad(&pad).unwrap();
            // Secondary controller index ignored
            let mut pad1 = GamepadState::neutral(1, true);
            pad1.buttons = GamepadButtons(GamepadButtons::A);
            sink.update_gamepad(&pad1).unwrap();
            // Allow background writer thread to flush before Drop force-reset
            thread::sleep(Duration::from_millis(20));
            sink.reset_all().unwrap();
            thread::sleep(Duration::from_millis(20));
        }
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(bytes.len() >= 24 && bytes.len() % 8 == 0);
        // First report is NEUTRAL, last report (from Drop) is NEUTRAL, and 0x04 button press was written
        assert_eq!(&bytes[0..8], &SwitchHidReport::NEUTRAL.0);
        assert_eq!(&bytes[bytes.len() - 8..], &SwitchHidReport::NEUTRAL.0);
        assert!(bytes.chunks_exact(8).any(|c| c[0] == 0x04));
    }
}
