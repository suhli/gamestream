//! Single-client GameStream session lifecycle manager.
//!
//! Enforces single-client streaming, tracks launch/resume/RTSP/active states,
//! supports timeout detection, clean reconnects, and server-initiated termination.

use std::net::IpAddr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gamestream_protocol::rtsp::NegotiatedStreamParams;
use gamestream_protocol::HDMI_APP_ID;
use rand::RngCore;
use serde::Serialize;

/// Lifecycle phase of the single active session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SessionPhase {
    Idle,
    Launched,
    Negotiated,
    Streaming,
}

/// Parameters of the active streaming session.
#[derive(Debug, Clone)]
pub struct ActiveSession {
    pub session_id: String,
    pub client_unique_id: String,
    pub client_fingerprint: String,
    pub client_ip: Option<IpAddr>,
    pub app_id: u32,
    pub rikey: [u8; 16],
    pub rikeyid: i32,
    pub requested_width: u32,
    pub requested_height: u32,
    pub requested_fps: u32,
    pub video_ping_payload: [u8; 16],
    pub audio_ping_payload: [u8; 16],
    pub control_connect_data: u32,
    pub negotiated: Option<NegotiatedStreamParams>,
    pub phase: SessionPhase,
    pub started_at_unix: u64,
    pub created_at: Instant,
    pub last_activity: Instant,
}

/// Non-sensitive negotiated stream parameters exposed to management/web APIs.
#[derive(Debug, Clone, Serialize)]
pub struct NegotiatedSessionSummary {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: String,
    pub bitrate_kbps: u32,
    pub packet_size: usize,
    pub fec_enabled: bool,
    pub fec_percentage: u8,
    pub encryption_flags: u32,
    pub video_encrypted: bool,
    pub audio_encrypted: bool,
    pub control_encrypted: bool,
    pub audio_packet_duration_ms: u32,
}

/// Non-sensitive detailed view of the active session (NEVER includes `rikey` or secrets).
#[derive(Debug, Clone, Serialize)]
pub struct ActiveSessionDetails {
    pub session_id: String,
    pub phase: SessionPhase,
    pub app_id: u32,
    pub client_unique_id: String,
    pub client_fingerprint: String,
    pub client_ip: Option<String>,
    pub started_at_unix: u64,
    pub elapsed_secs: u64,
    pub requested_width: u32,
    pub requested_height: u32,
    pub requested_fps: u32,
    pub negotiated: Option<NegotiatedSessionSummary>,
}

/// Summary exposed by status / management API.
#[derive(Debug, Clone, Serialize)]
pub struct SessionStatusSummary {
    pub phase: SessionPhase,
    pub app_id: Option<u32>,
    pub client_unique_id: Option<String>,
    pub elapsed_secs: Option<u64>,
}

/// Errors returned by [`SessionManager`].
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("invalid application id {0} (only HDMI Input app id 1 exists)")]
    InvalidAppId(u32),
    #[error("another client is already streaming")]
    Busy,
    #[error("no active session")]
    NoActiveSession,
    #[error("invalid rikey: {0}")]
    InvalidKey(String),
}

/// Manages the single active GameStream session.
pub struct SessionManager {
    active: Option<ActiveSession>,
    timeout: Duration,
}

impl SessionManager {
    pub fn new(timeout: Duration) -> Self {
        Self {
            active: None,
            timeout,
        }
    }

    pub fn current_game_id(&self) -> u32 {
        self.active.as_ref().map(|s| s.app_id).unwrap_or(0)
    }

    pub fn active(&self) -> Option<&ActiveSession> {
        self.active.as_ref()
    }

    pub fn active_details(&self) -> Option<ActiveSessionDetails> {
        use gamestream_protocol::encryption_flags;
        self.active.as_ref().map(|s| {
            let negotiated = s.negotiated.as_ref().map(|n| NegotiatedSessionSummary {
                width: n.width,
                height: n.height,
                fps: n.fps,
                codec: match n.codec {
                    media_core::VideoCodec::H264 => "h264".to_string(),
                    media_core::VideoCodec::H265 => "h265".to_string(),
                },
                bitrate_kbps: n.bitrate_kbps,
                packet_size: n.packet_size,
                fec_enabled: n.fec_enabled,
                fec_percentage: n.fec_percentage,
                encryption_flags: n.encryption_flags,
                video_encrypted: (n.encryption_flags & encryption_flags::VIDEO) != 0,
                audio_encrypted: (n.encryption_flags & encryption_flags::AUDIO) != 0,
                control_encrypted: (n.encryption_flags & encryption_flags::CONTROL_V2) != 0,
                audio_packet_duration_ms: n.audio_packet_duration_ms,
            });
            ActiveSessionDetails {
                session_id: s.session_id.clone(),
                phase: s.phase,
                app_id: s.app_id,
                client_unique_id: s.client_unique_id.clone(),
                client_fingerprint: s.client_fingerprint.clone(),
                client_ip: s.client_ip.map(|ip| ip.to_string()),
                started_at_unix: s.started_at_unix,
                elapsed_secs: s.created_at.elapsed().as_secs(),
                requested_width: s.requested_width,
                requested_height: s.requested_height,
                requested_fps: s.requested_fps,
                negotiated,
            }
        })
    }

    pub fn set_client_ip(&mut self, ip: IpAddr) {
        if let Some(s) = self.active.as_mut() {
            s.client_ip = Some(ip);
        }
    }

    pub fn status(&self) -> SessionStatusSummary {
        match &self.active {
            Some(s) => SessionStatusSummary {
                phase: s.phase,
                app_id: Some(s.app_id),
                client_unique_id: Some(s.client_unique_id.clone()),
                elapsed_secs: Some(s.created_at.elapsed().as_secs()),
            },
            None => SessionStatusSummary {
                phase: SessionPhase::Idle,
                app_id: None,
                client_unique_id: None,
                elapsed_secs: None,
            },
        }
    }

    /// Launch or resume a session for `client_fingerprint` (`is_resume = true` for `/resume`).
    /// Returns `(session, was_reconnect)`.
    #[allow(clippy::too_many_arguments)]
    pub fn launch_or_resume(
        &mut self,
        client_unique_id: String,
        client_fingerprint: String,
        app_id: u32,
        rikey_hex: &str,
        rikeyid: i32,
        width: u32,
        height: u32,
        fps: u32,
        is_resume: bool,
    ) -> Result<(ActiveSession, bool), SessionError> {
        if app_id != HDMI_APP_ID {
            return Err(SessionError::InvalidAppId(app_id));
        }

        // Expire stale session before checking single-client exclusivity
        self.expire_if_timed_out();

        let mut was_reconnect = false;
        if let Some(existing) = &self.active {
            if existing.client_fingerprint != client_fingerprint {
                return Err(SessionError::Busy);
            }
            was_reconnect = true;
        } else if is_resume {
            // Allow Moonlight resume even if previous session timed out/cleaned up
            was_reconnect = true;
        }

        let rikey_vec = hex::decode(rikey_hex)
            .map_err(|e| SessionError::InvalidKey(format!("hex decode failed: {e}")))?;
        if rikey_vec.len() != 16 {
            return Err(SessionError::InvalidKey(format!(
                "expected 16 bytes, got {}",
                rikey_vec.len()
            )));
        }
        let mut rikey = [0u8; 16];
        rikey.copy_from_slice(&rikey_vec);

        let mut video_ping_payload = [0u8; 16];
        let mut audio_ping_payload = [0u8; 16];
        let mut rng = rand::rngs::OsRng;
        rng.fill_bytes(&mut video_ping_payload);
        rng.fill_bytes(&mut audio_ping_payload);
        let control_connect_data = rng.next_u32();

        let now = Instant::now();
        let started_at_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let session = ActiveSession {
            session_id: format!("{:08X}", rng.next_u32()),
            client_unique_id,
            client_fingerprint,
            client_ip: None,
            app_id,
            rikey,
            rikeyid,
            requested_width: width,
            requested_height: height,
            requested_fps: fps,
            video_ping_payload,
            audio_ping_payload,
            control_connect_data,
            negotiated: None,
            phase: SessionPhase::Launched,
            started_at_unix,
            created_at: now,
            last_activity: now,
        };
        self.active = Some(session.clone());
        Ok((session, was_reconnect))
    }

    pub fn set_negotiated(
        &mut self,
        params: NegotiatedStreamParams,
    ) -> Result<ActiveSession, SessionError> {
        let s = self.active.as_mut().ok_or(SessionError::NoActiveSession)?;
        s.negotiated = Some(params);
        s.phase = SessionPhase::Negotiated;
        s.last_activity = Instant::now();
        Ok(s.clone())
    }

    pub fn mark_streaming(&mut self) -> Result<ActiveSession, SessionError> {
        let s = self.active.as_mut().ok_or(SessionError::NoActiveSession)?;
        s.phase = SessionPhase::Streaming;
        s.last_activity = Instant::now();
        Ok(s.clone())
    }

    pub fn touch(&mut self) {
        if let Some(s) = self.active.as_mut() {
            s.last_activity = Instant::now();
        }
    }

    /// Terminate the active session (client `/cancel`, disconnect, or server-initiated stop).
    pub fn terminate(&mut self) -> Option<ActiveSession> {
        self.active.take()
    }

    /// Terminate if the active session belongs to `unique_id` (used on `/unpair`).
    pub fn terminate_if_client(&mut self, unique_id: &str) -> Option<ActiveSession> {
        if self
            .active
            .as_ref()
            .map(|s| s.client_unique_id == unique_id)
            .unwrap_or(false)
        {
            self.active.take()
        } else {
            None
        }
    }

    /// Terminate ONLY if the active session matches `session_id` (prevents a stale PLAY rollback
    /// or late task from erasing a replacement session).
    pub fn terminate_if_session(&mut self, session_id: &str) -> Option<ActiveSession> {
        if self
            .active
            .as_ref()
            .map(|s| s.session_id == session_id)
            .unwrap_or(false)
        {
            self.active.take()
        } else {
            None
        }
    }

    /// Expire the session if inactive longer than `timeout`.
    pub fn expire_if_timed_out(&mut self) -> Option<ActiveSession> {
        if let Some(s) = &self.active {
            if s.last_activity.elapsed() > self.timeout {
                return self.active.take();
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_client_exclusivity_reconnect_and_cancel() {
        let mut mgr = SessionManager::new(Duration::from_secs(30));
        let key = "00112233445566778899aabbccddeeff";

        // Invalid app ID rejected
        assert!(matches!(
            mgr.launch_or_resume("u1".into(), "fp1".into(), 99, key, 1, 1280, 720, 60, false),
            Err(SessionError::InvalidAppId(99))
        ));

        // Client 1 launches
        let (s1, reconn) = mgr
            .launch_or_resume("u1".into(), "fp1".into(), 1, key, 1, 1280, 720, 60, false)
            .unwrap();
        assert!(!reconn);
        assert_eq!(s1.phase, SessionPhase::Launched);
        assert_eq!(mgr.current_game_id(), 1);

        // Client 2 rejected while client 1 active
        assert!(matches!(
            mgr.launch_or_resume("u2".into(), "fp2".into(), 1, key, 2, 1280, 720, 60, false),
            Err(SessionError::Busy)
        ));

        // Client 1 reconnects/resumes cleanly
        let (_, reconn2) = mgr
            .launch_or_resume("u1".into(), "fp1".into(), 1, key, 3, 1920, 1080, 60, true)
            .unwrap();
        assert!(reconn2);

        // Cancel clears session -> client 2 can now connect
        assert!(mgr.terminate().is_some());
        assert_eq!(mgr.current_game_id(), 0);
        assert!(mgr
            .launch_or_resume("u2".into(), "fp2".into(), 1, key, 4, 1280, 720, 60, false)
            .is_ok());
    }
}
