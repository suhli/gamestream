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
#[cfg(any(test, all(target_os = "linux", feature = "linux-gadget")))]
use std::time::{Duration, Instant};
#[cfg(all(target_os = "linux", feature = "linux-gadget"))]
use tracing::debug;
#[cfg(any(test, all(target_os = "linux", feature = "linux-gadget")))]
use tracing::{info, warn};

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

/// Validated one-shot post-BLE-wake physical Switch A tap sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootATapCount {
    /// Single action tap (1 total).
    Once,
    /// Preliminary 1P controller-claim tap + settle gap + single action tap (2 total).
    OnceWithClaim,
    /// Triple unlock taps (3 total).
    Triple,
    /// Preliminary 1P controller-claim tap + settle gap + triple unlock taps (4 total).
    TripleWithClaim,
}

impl BootATapCount {
    /// Returns the total number of physical Switch A presses (`1`, `2`, `3`, or `4`).
    #[inline]
    pub const fn count(self) -> u8 {
        match self {
            Self::Once => 1,
            Self::OnceWithClaim => 2,
            Self::Triple => 3,
            Self::TripleWithClaim => 4,
        }
    }

    /// Whether the first tap is a preliminary controller-claim press followed by a settle gap.
    #[inline]
    pub const fn has_claim_tap(self) -> bool {
        matches!(self, Self::OnceWithClaim | Self::TripleWithClaim)
    }
}

/// 8-byte standard Switch-compatible USB HID gamepad report (HORI / Pokken format).
/// Pure data conversion — testable on all platforms without USB hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchHidReport(pub [u8; 8]);

impl SwitchHidReport {
    /// Neutral report (no buttons, HAT centered `0x08`, sticks centered `0x80`).
    pub const NEUTRAL: Self = Self([0x00, 0x00, 0x08, 0x80, 0x80, 0x80, 0x80, 0x00]);
    /// Physical Switch A button (bit 2 = `0x04`), independent of `nintendo_button_layout`.
    pub const PHYSICAL_SWITCH_A: Self = Self([0x04, 0x00, 0x08, 0x80, 0x80, 0x80, 0x80, 0x00]);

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

#[cfg(any(test, all(target_os = "linux", feature = "linux-gadget")))]
const POST_WAKE_WARMUP: Duration = Duration::from_millis(1000);
#[cfg(any(test, all(target_os = "linux", feature = "linux-gadget")))]
const POST_WAKE_HOLD: Duration = Duration::from_millis(180);
#[cfg(any(test, all(target_os = "linux", feature = "linux-gadget")))]
const POST_WAKE_CLAIM_GAP: Duration = Duration::from_millis(600);
#[cfg(any(test, all(target_os = "linux", feature = "linux-gadget")))]
const POST_WAKE_GAP: Duration = Duration::from_millis(250);
#[cfg(any(test, all(target_os = "linux", feature = "linux-gadget")))]
const POST_WAKE_COOLDOWN: Duration = Duration::from_millis(500);
#[cfg(any(test, all(target_os = "linux", feature = "linux-gadget")))]
const POST_WAKE_EXPIRY: Duration = Duration::from_secs(8);
#[cfg(any(test, all(target_os = "linux", feature = "linux-gadget")))]
const POST_WAKE_MAX_WARMUP_GAP: Duration = Duration::from_millis(250);

#[cfg(any(test, all(target_os = "linux", feature = "linux-gadget")))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PostWakePhase {
    /// Streams NEUTRAL for `duration` from first confirmed NEUTRAL write (`since`).
    /// Shared across warmup (`next_press=true`, 1000ms), inter-tap gap (`next_press=true`, 250ms),
    /// and final cooldown (`next_press=false`, 500ms).
    Neutral {
        since: Option<Instant>,
        duration: Duration,
        next_press: bool,
    },
    /// Holds physical Switch A (`0x04`) for `POST_WAKE_HOLD` from first confirmed A write.
    HoldA { since: Option<Instant> },
}

#[cfg(any(test, all(target_os = "linux", feature = "linux-gadget")))]
#[derive(Debug)]
struct PostWakeSequence {
    total_taps: u8,
    remaining_taps: u8,
    pressed_taps: u8,
    claim_tap_pending: bool,
    phase: PostWakePhase,
    deadline: Instant,
    last_ok_at: Option<Instant>,
    a_unreleased: bool,
}

#[cfg(any(test, all(target_os = "linux", feature = "linux-gadget")))]
impl PostWakeSequence {
    fn new(taps: BootATapCount, now: Instant) -> Self {
        Self {
            total_taps: taps.count(),
            remaining_taps: taps.count(),
            pressed_taps: 0,
            claim_tap_pending: taps.has_claim_tap(),
            phase: PostWakePhase::Neutral {
                since: None,
                duration: POST_WAKE_WARMUP,
                next_press: true,
            },
            deadline: now + POST_WAKE_EXPIRY,
            last_ok_at: None,
            a_unreleased: false,
        }
    }

    #[inline]
    fn ever_pressed(&self) -> bool {
        self.pressed_taps > 0
    }

    fn is_stalled(&self, now: Instant) -> bool {
        self.last_ok_at
            .is_some_and(|p| now.saturating_duration_since(p) > POST_WAKE_MAX_WARMUP_GAP)
    }

    fn finish_hold(&mut self, now: Instant) {
        let expired = now >= self.deadline;
        let stalled = self.is_stalled(now);
        let has_more = self.remaining_taps > 1 && !expired && !stalled;
        if self.remaining_taps > 1 && (expired || stalled) {
            warn!(
                remaining = self.remaining_taps - 1,
                expired,
                stalled,
                "post-BLE-wake A sequence stopping further taps after hold; releasing to neutral"
            );
            self.remaining_taps = 0;
        } else {
            self.remaining_taps = self.remaining_taps.saturating_sub(1);
        }
        let gap_duration = if has_more {
            if self.claim_tap_pending {
                self.claim_tap_pending = false;
                info!(
                    total = self.total_taps,
                    claim_gap_ms = POST_WAKE_CLAIM_GAP.as_millis() as u64,
                    "post-BLE-wake preliminary controller-claim tap done; settling before action tap(s)"
                );
                POST_WAKE_CLAIM_GAP
            } else {
                POST_WAKE_GAP
            }
        } else {
            POST_WAKE_COOLDOWN
        };
        self.phase = PostWakePhase::Neutral {
            since: None,
            duration: gap_duration,
            next_press: has_more,
        };
    }

    /// Returns the next report to attempt writing at `now`, or `None` once permanently finished.
    fn next_report(&mut self, now: Instant) -> Option<SwitchHidReport> {
        let expired = now >= self.deadline;
        let stalled = self.is_stalled(now);
        match self.phase {
            PostWakePhase::Neutral {
                since, next_press, ..
            } => {
                if next_press && (expired || (self.ever_pressed() && stalled)) {
                    if self.a_unreleased {
                        // Never abandon an unreleased A; cancel further taps and emit NEUTRAL.
                        warn!(
                            remaining = self.remaining_taps,
                            expired,
                            stalled,
                            "post-BLE-wake A sequence stopping further taps; releasing to neutral only"
                        );
                        self.remaining_taps = 0;
                        self.phase = PostWakePhase::Neutral {
                            since: None,
                            duration: POST_WAKE_COOLDOWN,
                            next_press: false,
                        };
                    } else if !self.ever_pressed() {
                        warn!(
                            remaining = self.remaining_taps,
                            "post-BLE-wake A sequence expired before press; cancelling"
                        );
                        return None;
                    } else {
                        warn!(
                            remaining = self.remaining_taps,
                            expired,
                            stalled,
                            "post-BLE-wake A sequence stopping further taps during gap; finishing neutral cooldown"
                        );
                        self.remaining_taps = 0;
                        if since.is_some_and(|t0| {
                            now.saturating_duration_since(t0) >= POST_WAKE_COOLDOWN
                        }) {
                            return None;
                        }
                        self.phase = PostWakePhase::Neutral {
                            since,
                            duration: POST_WAKE_COOLDOWN,
                            next_press: false,
                        };
                    }
                }
                Some(SwitchHidReport::NEUTRAL)
            }
            PostWakePhase::HoldA { since } => match since {
                None if expired => {
                    warn!(
                        remaining = self.remaining_taps,
                        "post-BLE-wake A sequence expired before starting tap; cancelling"
                    );
                    None
                }
                None if stalled => {
                    if !self.ever_pressed() {
                        warn!(
                            "post-BLE-wake warmup went stale before first press; re-arming neutral warmup"
                        );
                        self.last_ok_at = None;
                        self.phase = PostWakePhase::Neutral {
                            since: None,
                            duration: POST_WAKE_WARMUP,
                            next_press: true,
                        };
                        Some(SwitchHidReport::NEUTRAL)
                    } else {
                        warn!(
                            remaining = self.remaining_taps,
                            "post-BLE-wake stalled before subsequent tap; cancelling further taps"
                        );
                        self.remaining_taps = 0;
                        None
                    }
                }
                None => Some(SwitchHidReport::PHYSICAL_SWITCH_A),
                Some(t0) if expired || now.saturating_duration_since(t0) >= POST_WAKE_HOLD => {
                    self.finish_hold(now);
                    Some(SwitchHidReport::NEUTRAL)
                }
                Some(_) => Some(SwitchHidReport::PHYSICAL_SWITCH_A),
            },
        }
    }

    /// Advances the phase machine after a confirmed 8-byte write.
    /// Returns `true` while active, or `false` once permanently finished.
    fn on_write_ok(&mut self, report: SwitchHidReport, now: Instant) -> bool {
        let expired = now >= self.deadline;
        let stalled = self.is_stalled(now);
        self.last_ok_at = Some(now);
        match self.phase {
            PostWakePhase::Neutral {
                since,
                duration,
                next_press,
            } if report == SwitchHidReport::NEUTRAL => {
                let was_unreleased = self.a_unreleased;
                self.a_unreleased = false;

                // Reject prolonged EAGAIN stalls during warmup so a late single write never fires a stale tap.
                if !self.ever_pressed() && next_press && since.is_some() && stalled {
                    if expired {
                        warn!("post-BLE-wake A sequence expired after prolonged EAGAIN during warmup; cancelling");
                        return false;
                    }
                    warn!("post-BLE-wake warmup interrupted by prolonged EAGAIN; restarting neutral warmup");
                    self.phase = PostWakePhase::Neutral {
                        since: Some(now),
                        duration,
                        next_press: true,
                    };
                    return true;
                }

                let t0 = match since {
                    None => {
                        if was_unreleased {
                            info!(
                                tap = self.pressed_taps,
                                total = self.total_taps,
                                "post-BLE-wake neutral release write succeeded"
                            );
                        } else if !self.ever_pressed() {
                            info!(
                                total = self.total_taps,
                                "post-BLE-wake first USB neutral write succeeded; starting warmup"
                            );
                        }
                        now
                    }
                    Some(t) => t,
                };

                if next_press {
                    if expired || (self.ever_pressed() && stalled) {
                        if !self.ever_pressed() {
                            warn!("post-BLE-wake A sequence expired during warmup; cancelling");
                            return false;
                        }
                        self.remaining_taps = 0;
                        if now.saturating_duration_since(t0) >= POST_WAKE_COOLDOWN {
                            return false;
                        }
                        warn!(
                            expired,
                            stalled,
                            "post-BLE-wake A sequence stopping further taps; finishing neutral cooldown"
                        );
                        self.phase = PostWakePhase::Neutral {
                            since: Some(t0),
                            duration: POST_WAKE_COOLDOWN,
                            next_press: false,
                        };
                    } else if now.saturating_duration_since(t0) >= duration {
                        self.phase = PostWakePhase::HoldA { since: None };
                    } else {
                        self.phase = PostWakePhase::Neutral {
                            since: Some(t0),
                            duration,
                            next_press: true,
                        };
                    }
                    true
                } else if now.saturating_duration_since(t0) >= duration {
                    info!(
                        completed = self.pressed_taps,
                        total = self.total_taps,
                        "post-BLE-wake A sequence finished (neutral writes succeeded)"
                    );
                    false
                } else {
                    self.phase = PostWakePhase::Neutral {
                        since: Some(t0),
                        duration,
                        next_press: false,
                    };
                    true
                }
            }
            PostWakePhase::HoldA { since } if report == SwitchHidReport::PHYSICAL_SWITCH_A => {
                self.a_unreleased = true;
                let t0 = match since {
                    None => {
                        self.pressed_taps = self.pressed_taps.saturating_add(1);
                        info!(
                            tap = self.pressed_taps,
                            total = self.total_taps,
                            "post-BLE-wake Switch A (0x04) press write succeeded"
                        );
                        now
                    }
                    Some(t) => t,
                };
                if expired || now.saturating_duration_since(t0) >= POST_WAKE_HOLD {
                    self.finish_hold(now);
                } else {
                    self.phase = PostWakePhase::HoldA { since: Some(t0) };
                }
                true
            }
            _ => true,
        }
    }

    /// Handles a non-`WouldBlock` write error or short write.
    /// Returns `(keep_active, queue_safety_neutral)` so callers cancel without replay and
    /// preserve a pending safety neutral if A was held on a non-disconnect error.
    fn on_write_err(&mut self, now: Instant, is_disconnect: bool) -> (bool, bool) {
        if self.ever_pressed() {
            let need_neutral = !is_disconnect && self.a_unreleased;
            warn!(
                disconnect = is_disconnect,
                need_neutral,
                pressed = self.pressed_taps,
                remaining = self.remaining_taps,
                "post-BLE-wake A sequence cancelled on USB write failure after press"
            );
            return (false, need_neutral);
        }
        if now >= self.deadline {
            warn!("post-BLE-wake A sequence expired after USB write failure; cancelling");
            return (false, false);
        }
        match self.phase {
            PostWakePhase::Neutral { since: None, .. } => (true, false),
            PostWakePhase::Neutral { since: Some(_), .. } => {
                warn!(
                    disconnect = is_disconnect,
                    "post-BLE-wake USB failure during warmup; restarting neutral wait"
                );
                self.last_ok_at = None;
                self.phase = PostWakePhase::Neutral {
                    since: None,
                    duration: POST_WAKE_WARMUP,
                    next_press: true,
                };
                (true, false)
            }
            PostWakePhase::HoldA { .. } => {
                warn!(
                    disconnect = is_disconnect,
                    "post-BLE-wake USB failure starting first A tap; cancelling"
                );
                (false, false)
            }
        }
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
    /// Optional one-shot boot post-BLE-wake A tap sequence (`None` once idle/aborted/expired).
    post_wake: Option<PostWakeSequence>,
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

    fn cancel_post_wake(&mut self, reason: &'static str) {
        if let Some(pw) = self.post_wake.take() {
            // Reset dedup state so even a neutral real report (force=false) is queued
            // and written to release any in-progress automated Switch A hold.
            self.last_enqueued = None;
            info!(
                remaining = pw.remaining_taps,
                a_unreleased = pw.a_unreleased,
                reason,
                "post-BLE-wake A sequence aborted"
            );
        }
    }
}

#[cfg(all(target_os = "linux", feature = "linux-gadget"))]
fn is_disconnect_err(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::BrokenPipe | ErrorKind::NotConnected | ErrorKind::ConnectionReset
    ) || matches!(e.raw_os_error(), Some(5 | 19 | 108)) // EIO | ENODEV | ESHUTDOWN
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
        let mut auto_write: Option<std::io::Result<usize>> = None;
        let next_regular = {
            let (lock, cv) = &*shared;
            let mut st = match lock.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            loop {
                if let Some(front) = st.pending.front().copied() {
                    break Some((front, true, st.shutdown));
                }
                if st.shutdown {
                    st.post_wake = None;
                    return;
                }
                if st.streaming {
                    let elapsed = last_write_at.elapsed();
                    if elapsed >= HID_REFRESH_INTERVAL {
                        break Some((st.current_report, false, false));
                    }
                    let wait_for = HID_REFRESH_INTERVAL - elapsed;
                    let (guard, _) = match cv.wait_timeout(st, wait_for) {
                        Ok(res) => res,
                        Err(_) => return,
                    };
                    st = guard;
                } else if st.post_wake.is_some() {
                    let elapsed = last_write_at.elapsed();
                    if elapsed < HID_REFRESH_INTERVAL {
                        let wait_for = HID_REFRESH_INTERVAL - elapsed;
                        let (guard, _) = match cv.wait_timeout(st, wait_for) {
                            Ok(res) => res,
                            Err(_) => return,
                        };
                        st = guard;
                        continue;
                    }
                    let now = Instant::now();
                    let next_pw = st.post_wake.as_mut().and_then(|pw| pw.next_report(now));
                    let Some(pw_report) = next_pw else {
                        st.post_wake = None;
                        continue;
                    };
                    if file.is_none() {
                        break None;
                    }
                    // Rechecked under lock immediately before the nonblocking automated write:
                    // serialize only this O_NONBLOCK write with real-input cancellation so an
                    // obsolete automated A can never be written after preemption.
                    if let Some(f) = file.as_mut() {
                        let res = f.write(&pw_report.0);
                        match &res {
                            Ok(8) => {
                                let ok_now = Instant::now();
                                last_write_at = ok_now;
                                if let Some(pw) = st.post_wake.as_mut() {
                                    if !pw.on_write_ok(pw_report, ok_now) {
                                        st.post_wake = None;
                                    }
                                }
                            }
                            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                            Ok(_) | Err(_) => {
                                let is_disconnect = matches!(&res, Err(e) if is_disconnect_err(e));
                                let (keep, need_neutral) = st
                                    .post_wake
                                    .as_mut()
                                    .map(|pw| pw.on_write_err(Instant::now(), is_disconnect))
                                    .unwrap_or((false, false));
                                if !keep {
                                    st.post_wake = None;
                                    if need_neutral {
                                        st.last_enqueued = None;
                                        st.push_report(SwitchHidReport::NEUTRAL, true);
                                    }
                                }
                            }
                        }
                        auto_write = Some(res);
                        break None;
                    }
                } else {
                    st = match cv.wait(st) {
                        Ok(g) => g,
                        Err(_) => return,
                    };
                }
            }
        };

        let (report, from_queue, shutting_down, write_res) = if let Some(res) = auto_write {
            (None, false, false, res)
        } else {
            let shutting_down = next_regular.map(|(_, _, sd)| sd).unwrap_or(false);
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

            let Some((report, from_queue, shutting_down)) = next_regular else {
                continue;
            };
            let write_res = match file.as_mut() {
                Some(f) => f.write(&report.0),
                None => continue,
            };
            (Some(report), from_queue, shutting_down, write_res)
        };

        match write_res {
            Ok(8) => {
                consecutive_wouldblock = 0;
                consecutive_errors = 0;
                if let Some(report) = report {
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
                if consecutive_wouldblock == 50 || consecutive_wouldblock.is_multiple_of(500) {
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
                if is_disconnect_err(&e) {
                    file = None;
                }
                if consecutive_errors == 1 || consecutive_errors.is_multiple_of(100) {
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
            Self::new_internal(config, None)
        }
    }

    /// Initializes the USB HID gadget sink with a one-shot post-BLE-wake Switch A tap sequence
    /// executed directly on the existing dedicated HID writer thread.
    pub fn new_with_post_wake_a_taps(
        config: UsbGadgetConfig,
        taps: BootATapCount,
    ) -> Result<Self, InputError> {
        #[cfg(not(all(target_os = "linux", feature = "linux-gadget")))]
        {
            let _ = (config, taps);
            Err(InputError::Unsupported(
                "backend-usb-gadget requires Linux target with `linux-gadget` feature and OTG hardware".into(),
            ))
        }
        #[cfg(all(target_os = "linux", feature = "linux-gadget"))]
        {
            Self::new_internal(config, Some(PostWakeSequence::new(taps, Instant::now())))
        }
    }

    #[cfg(all(target_os = "linux", feature = "linux-gadget"))]
    fn new_internal(
        config: UsbGadgetConfig,
        post_wake: Option<PostWakeSequence>,
    ) -> Result<Self, InputError> {
        if config.profile != UsbGamepadProfile::SwitchHid {
            return Err(InputError::Unsupported(format!(
                "USB Gadget profile {:?} is not yet implemented (use switch-hid)",
                config.profile
            )));
        }
        let file = open_hidg_nonblock(&config.device_path)?;
        let post_wake_taps = post_wake.as_ref().map(|pw| pw.total_taps).unwrap_or(0);
        let mut initial_queue = VecDeque::with_capacity(MAX_PENDING_EDGES);
        let last_enqueued = if post_wake.is_none() {
            initial_queue.push_back(SwitchHidReport::NEUTRAL);
            Some(SwitchHidReport::NEUTRAL)
        } else {
            None
        };

        let shared = Arc::new((
            Mutex::new(HidQueueState {
                pending: initial_queue,
                current_report: SwitchHidReport::NEUTRAL,
                streaming: false,
                last_enqueued,
                last_logged_digital: [
                    SwitchHidReport::NEUTRAL.0[0],
                    SwitchHidReport::NEUTRAL.0[1],
                    SwitchHidReport::NEUTRAL.0[2],
                ],
                last_stick_active: false,
                post_wake,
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
            post_wake_a_taps = post_wake_taps,
            "Linux USB Gadget HID gamepad sink initialized (dedicated writer thread)"
        );
        Ok(Self {
            config,
            shared,
            writer_thread: Mutex::new(Some(handle)),
        })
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
        preempt_reason: &'static str,
    ) -> Result<(), InputError> {
        let (lock, cv) = &*self.shared;
        let mut st = lock
            .lock()
            .map_err(|_| InputError::Io("USB HID queue mutex poisoned".into()))?;
        st.cancel_post_wake(preempt_reason);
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
            st.cancel_post_wake("shutdown");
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
            self.enqueue_report(
                SwitchHidReport::NEUTRAL,
                true,
                Some(true),
                None,
                "gamepad_connected",
            )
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
            self.enqueue_report(
                SwitchHidReport::NEUTRAL,
                true,
                Some(false),
                None,
                "gamepad_disconnected",
            )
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
            self.enqueue_report(
                report,
                false,
                Some(state.connected),
                Some(state),
                "gamepad_update",
            )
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
            self.enqueue_report(
                SwitchHidReport::NEUTRAL,
                true,
                Some(false),
                None,
                "reset_all",
            )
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

    fn count_a_edges(reports: &[SwitchHidReport]) -> (usize, usize) {
        let mut rising = 0usize;
        let mut falling = 0usize;
        let mut prev_a = false;
        for r in reports {
            let is_a = *r == SwitchHidReport::PHYSICAL_SWITCH_A;
            if !prev_a && is_a {
                rising += 1;
            } else if prev_a && !is_a {
                falling += 1;
            }
            prev_a = is_a;
        }
        (rising, falling)
    }

    fn run_sequence_8ms(taps: BootATapCount) -> Vec<(Duration, SwitchHidReport)> {
        let start = Instant::now();
        let mut seq = PostWakeSequence::new(taps, start);
        let mut now = start;
        let mut written = Vec::new();
        for _ in 0..2000 {
            let Some(report) = seq.next_report(now) else {
                break;
            };
            written.push((now.duration_since(start), report));
            if !seq.on_write_ok(report, now) {
                break;
            }
            now += Duration::from_millis(8);
        }
        written
    }

    fn drive_continuous_neutral(
        seq: &mut PostWakeSequence,
        start: Instant,
        total: Duration,
    ) -> Instant {
        let mut t = start;
        let end = start + total + Duration::from_millis(8);
        while t <= end {
            assert_eq!(seq.next_report(t), Some(SwitchHidReport::NEUTRAL));
            assert!(seq.on_write_ok(SwitchHidReport::NEUTRAL, t));
            if matches!(seq.phase, PostWakePhase::HoldA { .. }) {
                return t;
            }
            t += Duration::from_millis(8);
        }
        t
    }

    #[test]
    fn post_wake_once_and_triple_exact_edges() {
        let once = run_sequence_8ms(BootATapCount::Once);
        let once_reports: Vec<_> = once.iter().map(|(_, r)| *r).collect();
        assert_eq!(once_reports.first(), Some(&SwitchHidReport::NEUTRAL));
        assert_eq!(once_reports.last(), Some(&SwitchHidReport::NEUTRAL));
        assert_eq!(count_a_edges(&once_reports), (1, 1));
        let first_a = once
            .iter()
            .find(|(_, r)| *r == SwitchHidReport::PHYSICAL_SWITCH_A)
            .unwrap()
            .0;
        let release = once
            .iter()
            .find(|(t, r)| *t > first_a && *r == SwitchHidReport::NEUTRAL)
            .unwrap()
            .0;
        assert!(first_a >= POST_WAKE_WARMUP);
        assert!(release - first_a >= POST_WAKE_HOLD);
        assert!(once.last().unwrap().0 - release >= POST_WAKE_COOLDOWN);

        let triple = run_sequence_8ms(BootATapCount::Triple);
        let triple_reports: Vec<_> = triple.iter().map(|(_, r)| *r).collect();
        assert_eq!(triple_reports.first(), Some(&SwitchHidReport::NEUTRAL));
        assert_eq!(triple_reports.last(), Some(&SwitchHidReport::NEUTRAL));
        assert_eq!(count_a_edges(&triple_reports), (3, 3));
        assert!(triple_reports
            .iter()
            .all(|r| *r == SwitchHidReport::NEUTRAL || *r == SwitchHidReport::PHYSICAL_SWITCH_A));

        // Fresh-connect controller-claim extra tap: OnceWithClaim = 2 taps with >= 600ms claim gap
        let once_claim = run_sequence_8ms(BootATapCount::OnceWithClaim);
        let once_claim_reports: Vec<_> = once_claim.iter().map(|(_, r)| *r).collect();
        assert_eq!(count_a_edges(&once_claim_reports), (2, 2));
        let tap1_start = once_claim
            .iter()
            .find(|(_, r)| *r == SwitchHidReport::PHYSICAL_SWITCH_A)
            .unwrap()
            .0;
        let tap1_end = once_claim
            .iter()
            .find(|(t, r)| *t > tap1_start && *r == SwitchHidReport::NEUTRAL)
            .unwrap()
            .0;
        let tap2_start = once_claim
            .iter()
            .find(|(t, r)| *t > tap1_end && *r == SwitchHidReport::PHYSICAL_SWITCH_A)
            .unwrap()
            .0;
        assert!(
            tap2_start - tap1_end >= POST_WAKE_CLAIM_GAP,
            "expected >= {:?} claim settle gap, got {:?}",
            POST_WAKE_CLAIM_GAP,
            tap2_start - tap1_end
        );

        // TripleWithClaim = 1 claim + 3 unlock = 4 taps
        let triple_claim = run_sequence_8ms(BootATapCount::TripleWithClaim);
        let triple_claim_reports: Vec<_> = triple_claim.iter().map(|(_, r)| *r).collect();
        assert_eq!(count_a_edges(&triple_claim_reports), (4, 4));
    }

    #[test]
    fn post_wake_requires_continuous_neutral_first() {
        let t0 = Instant::now();
        let mut seq = PostWakeSequence::new(BootATapCount::Once, t0);

        // Errors before first neutral never start warmup or emit A.
        for ms in [0u64, 400, 1200] {
            let now = t0 + Duration::from_millis(ms);
            assert_eq!(seq.next_report(now), Some(SwitchHidReport::NEUTRAL));
            assert_eq!(seq.on_write_err(now, true), (true, false));
        }

        // First neutral at 1500ms, then prolonged EAGAIN stall (1100ms) -> restarts warmup, no stale A!
        let t1 = t0 + Duration::from_millis(1500);
        assert!(seq.on_write_ok(SwitchHidReport::NEUTRAL, t1));
        let t_stalled = t1 + Duration::from_millis(1100);
        assert!(seq.on_write_ok(SwitchHidReport::NEUTRAL, t_stalled));
        assert_eq!(
            seq.next_report(t_stalled + Duration::from_millis(8)),
            Some(SwitchHidReport::NEUTRAL)
        );

        // Continuous neutral for 1000ms from t_stalled reaches HoldA.
        let ready_t = drive_continuous_neutral(
            &mut seq,
            t_stalled + Duration::from_millis(8),
            POST_WAKE_WARMUP,
        );
        assert_eq!(
            seq.next_report(ready_t + Duration::from_millis(8)),
            Some(SwitchHidReport::PHYSICAL_SWITCH_A)
        );
    }

    #[test]
    fn post_wake_eagain_stall_before_first_press_rearms_and_after_press_stops_triple() {
        let t0 = Instant::now();

        // 1) Stall >250ms while in HoldA { since: None } before first press -> re-arms warmup.
        let mut seq = PostWakeSequence::new(BootATapCount::Once, t0);
        let ready_t = drive_continuous_neutral(&mut seq, t0, POST_WAKE_WARMUP);
        assert_eq!(seq.phase, PostWakePhase::HoldA { since: None });
        let stale_t = ready_t + Duration::from_millis(300);
        assert_eq!(seq.next_report(stale_t), Some(SwitchHidReport::NEUTRAL));
        assert!(matches!(
            seq.phase,
            PostWakePhase::Neutral {
                since: None,
                next_press: true,
                ..
            }
        ));

        // 2) Stall >250ms during gap after tap 1 of triple -> no tap 2/3, finishes neutral cooldown.
        let mut seq = PostWakeSequence::new(BootATapCount::Triple, t0);
        let ready_t = drive_continuous_neutral(&mut seq, t0, POST_WAKE_WARMUP);
        let press_t = ready_t + Duration::from_millis(8);
        assert_eq!(
            seq.next_report(press_t),
            Some(SwitchHidReport::PHYSICAL_SWITCH_A)
        );
        assert!(seq.on_write_ok(SwitchHidReport::PHYSICAL_SWITCH_A, press_t));
        let rel_t = press_t + POST_WAKE_HOLD;
        assert_eq!(seq.next_report(rel_t), Some(SwitchHidReport::NEUTRAL));
        assert!(seq.on_write_ok(SwitchHidReport::NEUTRAL, rel_t));

        // Prolonged >250ms EAGAIN stall during gap -> must stay NEUTRAL (cooldown), never tap 2.
        let gap_stalled = rel_t + Duration::from_millis(300);
        assert_eq!(seq.next_report(gap_stalled), Some(SwitchHidReport::NEUTRAL));
        assert!(seq.on_write_ok(SwitchHidReport::NEUTRAL, gap_stalled));
        assert_eq!(seq.remaining_taps, 0);
        assert!(!seq.on_write_ok(SwitchHidReport::NEUTRAL, rel_t + POST_WAKE_COOLDOWN));

        // 3) Stall >250ms while waiting to press tap 2 of triple (HoldA { since: None }) -> cancels.
        let mut seq = PostWakeSequence::new(BootATapCount::Triple, t0);
        let ready_t = drive_continuous_neutral(&mut seq, t0, POST_WAKE_WARMUP);
        let press_t = ready_t + Duration::from_millis(8);
        assert!(seq.on_write_ok(SwitchHidReport::PHYSICAL_SWITCH_A, press_t));
        let rel_t = press_t + POST_WAKE_HOLD;
        assert_eq!(seq.next_report(rel_t), Some(SwitchHidReport::NEUTRAL));
        let tap2_ready = drive_continuous_neutral(&mut seq, rel_t, POST_WAKE_GAP);
        assert_eq!(seq.phase, PostWakePhase::HoldA { since: None });
        assert_eq!(
            seq.next_report(tap2_ready + Duration::from_millis(300)),
            None
        );
    }

    #[test]
    fn post_wake_expiry_blocks_new_a_and_keeps_release_neutral() {
        let t0 = Instant::now();

        // 1) Expiry before first neutral -> None, never emits A on late USB.
        let mut seq = PostWakeSequence::new(BootATapCount::Once, t0);
        assert_eq!(
            seq.next_report(t0 + Duration::from_millis(7999)),
            Some(SwitchHidReport::NEUTRAL)
        );
        assert_eq!(seq.next_report(t0 + POST_WAKE_EXPIRY), None);

        // 2) Tap 1 pressed at 7.95s, EAGAIN past 8s -> NEVER retries A past deadline,
        //    emits NEUTRAL even after 2.55s backpressure until neutral write succeeds!
        let mut seq = PostWakeSequence::new(BootATapCount::Triple, t0);
        let warmup_start = t0 + Duration::from_millis(6900);
        let ready_t = drive_continuous_neutral(&mut seq, warmup_start, POST_WAKE_WARMUP);
        let press_t = ready_t + Duration::from_millis(8);
        assert_eq!(
            seq.next_report(press_t),
            Some(SwitchHidReport::PHYSICAL_SWITCH_A)
        );
        assert!(seq.on_write_ok(SwitchHidReport::PHYSICAL_SWITCH_A, press_t));

        // Past 8s deadline (even <180ms after press) -> immediately NEUTRAL, never retries A.
        assert_eq!(
            seq.next_report(t0 + POST_WAKE_EXPIRY),
            Some(SwitchHidReport::NEUTRAL)
        );
        // Still emits NEUTRAL after 2.55s blocked FIFO (never abandons stuck A!).
        let unblocked = press_t + Duration::from_millis(2550);
        assert_eq!(seq.next_report(unblocked), Some(SwitchHidReport::NEUTRAL));
        assert!(seq.on_write_ok(SwitchHidReport::NEUTRAL, unblocked));
        // Finishes cooldown without ever starting tap 2/3.
        assert!(!seq.on_write_ok(SwitchHidReport::NEUTRAL, unblocked + POST_WAKE_COOLDOWN));
    }

    #[test]
    fn post_wake_failures_after_press_never_replay_and_signal_safety_neutral() {
        let t0 = Instant::now();

        // 1) Disconnect after press -> cancel immediately, no replay.
        let mut seq = PostWakeSequence::new(BootATapCount::Triple, t0);
        let ready_t = drive_continuous_neutral(&mut seq, t0, POST_WAKE_WARMUP);
        let press_t = ready_t + Duration::from_millis(8);
        assert!(seq.on_write_ok(SwitchHidReport::PHYSICAL_SWITCH_A, press_t));
        assert_eq!(
            seq.on_write_err(press_t + Duration::from_millis(20), true),
            (false, false)
        );

        // 2) Non-disconnect failure (e.g. short write) while A held -> cancel + queue safety neutral.
        let mut seq = PostWakeSequence::new(BootATapCount::Triple, t0);
        let ready_t = drive_continuous_neutral(&mut seq, t0, POST_WAKE_WARMUP);
        let press_t = ready_t + Duration::from_millis(8);
        assert!(seq.on_write_ok(SwitchHidReport::PHYSICAL_SWITCH_A, press_t));
        assert_eq!(
            seq.on_write_err(press_t + Duration::from_millis(20), false),
            (false, true)
        );
    }

    #[cfg(all(target_os = "linux", feature = "linux-gadget"))]
    #[test]
    fn queue_preemption_by_neutral_real_report_bypasses_stale_dedup() {
        let mut q = HidQueueState {
            pending: VecDeque::new(),
            current_report: SwitchHidReport::NEUTRAL,
            streaming: false,
            last_enqueued: Some(SwitchHidReport::NEUTRAL),
            last_logged_digital: [0, 0, 8],
            last_stick_active: false,
            post_wake: Some(PostWakeSequence::new(BootATapCount::Triple, Instant::now())),
            shutdown: false,
        };
        // Simulate automated A active while last_enqueued was NEUTRAL.
        q.post_wake.as_mut().unwrap().a_unreleased = true;

        q.cancel_post_wake("gamepad_update");
        q.push_report(SwitchHidReport::NEUTRAL, false);

        assert!(q.post_wake.is_none());
        assert_eq!(q.pending.len(), 1);
        assert_eq!(q.pending[0], SwitchHidReport::NEUTRAL);

        // Preemption by non-neutral user report preserves user state directly.
        q.post_wake = Some(PostWakeSequence::new(BootATapCount::Once, Instant::now()));
        let mut user_b = SwitchHidReport::NEUTRAL;
        user_b.0[0] = 0x02;
        q.cancel_post_wake("gamepad_update");
        q.push_report(user_b, false);
        assert_eq!(q.current_report, user_b);
        assert_eq!(q.pending.back(), Some(&user_b));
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
            post_wake: None,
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
        assert!(bytes.len() >= 24 && bytes.len().is_multiple_of(8));
        // First report is NEUTRAL, last report (from Drop) is NEUTRAL, and 0x04 button press was written
        assert_eq!(&bytes[0..8], &SwitchHidReport::NEUTRAL.0);
        assert_eq!(&bytes[bytes.len() - 8..], &SwitchHidReport::NEUTRAL.0);
        assert!(bytes.chunks_exact(8).any(|c| c[0] == 0x04));
    }
}
