//! GameStream RTSP 1.0 request/response parser, SDP capability advertisement, and
//! `ANNOUNCE` parameter negotiation (`a=x-nv-*` and `a=x-ss-*`).

use crate::{encryption_flags, ProtocolError};
use media_core::VideoCodec;
use std::collections::HashMap;

/// Supported RTSP methods used by Moonlight clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtspMethod {
    Options,
    Describe,
    Setup,
    Announce,
    Play,
    Teardown,
}

impl RtspMethod {
    pub fn parse(s: &str) -> Result<Self, ProtocolError> {
        match s {
            "OPTIONS" => Ok(Self::Options),
            "DESCRIBE" => Ok(Self::Describe),
            "SETUP" => Ok(Self::Setup),
            "ANNOUNCE" => Ok(Self::Announce),
            "PLAY" => Ok(Self::Play),
            "TEARDOWN" => Ok(Self::Teardown),
            other => Err(ProtocolError::Rtsp(format!(
                "unsupported RTSP method: {other}"
            ))),
        }
    }
}

/// Parsed incoming RTSP 1.0 request.
#[derive(Debug, Clone)]
pub struct RtspRequest {
    pub method: RtspMethod,
    pub uri: String,
    pub version: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl RtspRequest {
    pub fn cseq(&self) -> u32 {
        self.header("cseq")
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(0)
    }

    pub fn header(&self, lower_name: &str) -> Option<&str> {
        self.headers.get(lower_name).map(|s| s.as_str())
    }

    /// Parse a single complete RTSP message from `buf`.
    /// Returns `Ok(Some((request, consumed_bytes)))`, `Ok(None)` if incomplete.
    pub fn parse(buf: &[u8]) -> Result<Option<(Self, usize)>, ProtocolError> {
        let Some(header_end) = find_header_end(buf) else {
            if buf.len() > 64 * 1024 {
                return Err(ProtocolError::Rtsp("RTSP headers exceed 64 KiB".into()));
            }
            return Ok(None);
        };

        let header_str = std::str::from_utf8(&buf[..header_end])
            .map_err(|e| ProtocolError::Rtsp(format!("invalid UTF-8 in RTSP header: {e}")))?;

        let mut lines = header_str.split("\r\n");
        let req_line = lines
            .next()
            .ok_or_else(|| ProtocolError::Rtsp("empty RTSP request".into()))?;
        let parts: Vec<&str> = req_line.split_whitespace().collect();
        if parts.len() != 3 {
            return Err(ProtocolError::Rtsp(format!(
                "malformed RTSP request line: {req_line}"
            )));
        }
        let method = RtspMethod::parse(parts[0])?;
        let uri = parts[1].to_string();
        let version = parts[2].to_string();

        let mut headers = HashMap::new();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }

        let content_len = headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        if content_len > 128 * 1024 {
            return Err(ProtocolError::Rtsp("RTSP body exceeds 128 KiB".into()));
        }

        let total_len = header_end + 4 + content_len;
        if buf.len() < total_len {
            return Ok(None);
        }

        let body = buf[header_end + 4..total_len].to_vec();
        Ok(Some((
            Self {
                method,
                uri,
                version,
                headers,
                body,
            },
            total_len,
        )))
    }
}

/// Outgoing RTSP 1.0 response.
#[derive(Debug, Clone)]
pub struct RtspResponse {
    pub status_code: u16,
    pub reason: String,
    pub cseq: u32,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl RtspResponse {
    pub fn ok(cseq: u32) -> Self {
        Self {
            status_code: 200,
            reason: "OK".into(),
            cseq,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn error(status_code: u16, reason: &str, cseq: u32) -> Self {
        Self {
            status_code,
            reason: reason.into(),
            cseq,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn with_header(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.headers.push((k.into(), v.into()));
        self
    }

    pub fn with_sdp_body(mut self, sdp: String) -> Self {
        self.headers
            .push(("Content-Type".into(), "application/sdp".into()));
        self.body = sdp.into_bytes();
        self
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = format!(
            "RTSP/1.0 {} {}\r\nCSeq: {}\r\n",
            self.status_code, self.reason, self.cseq
        );
        for (k, v) in &self.headers {
            out.push_str(&format!("{k}: {v}\r\n"));
        }
        if !self.body.is_empty() {
            out.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        }
        out.push_str("\r\n");
        let mut bytes = out.into_bytes();
        bytes.extend_from_slice(&self.body);
        bytes
    }
}

/// Capabilities actually supported by the host, used to build `DESCRIBE` SDP and clamp `ANNOUNCE`.
#[derive(Debug, Clone)]
pub struct HostRtspCapabilities {
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
    pub max_bitrate_kbps: u32,
    pub hevc_supported: bool,
    pub audio_enabled: bool,
    pub fec_percentage: u8,
    pub encryption_supported: u32,
    pub encryption_requested: u32,
}

impl Default for HostRtspCapabilities {
    fn default() -> Self {
        Self {
            max_width: 1920,
            max_height: 1080,
            max_fps: 60,
            max_bitrate_kbps: 20_000,
            hevc_supported: false,
            audio_enabled: true,
            fec_percentage: 20,
            encryption_supported: encryption_flags::ALL_SUPPORTED,
            encryption_requested: encryption_flags::CONTROL_V2 | encryption_flags::AUDIO,
        }
    }
}

/// Build the `DESCRIBE` SDP payload advertising ONLY capabilities truly supported by this host.
pub fn build_describe_sdp(caps: &HostRtspCapabilities) -> String {
    let mut sdp = String::new();
    // Required by moonlight-common-c RtspConnection.c to recognize H.264/HEVC host support
    sdp.push_str("a=fmtp:96 sprop-parameter-sets=AAAAAU\r\n");
    if caps.hevc_supported {
        sdp.push_str("sprop-parameter-sets=AAAAAU\r\n");
    }
    // Stereo 48kHz Opus configuration: channels=2, streams=1, coupled=1, mapping=0,1
    if caps.audio_enabled {
        sdp.push_str("a=fmtp:97 surround-params=21101\r\n");
    }
    // Sunshine general feature flags (0x01 = generic encryption/Sunshine capability marker)
    sdp.push_str("a=x-ss-general.featureFlags:1\r\n");
    sdp.push_str(&format!(
        "a=x-ss-general.encryptionSupported:{}\r\n",
        caps.encryption_supported
    ));
    sdp.push_str(&format!(
        "a=x-ss-general.encryptionRequested:{}\r\n",
        caps.encryption_requested
    ));
    sdp
}

/// Negotiated streaming parameters extracted from client `ANNOUNCE` SDP and clamped to host capabilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedStreamParams {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: VideoCodec,
    pub bitrate_kbps: u32,
    pub packet_size: usize,
    pub fec_enabled: bool,
    pub fec_percentage: u8,
    pub min_required_fec_packets: u32,
    pub audio_channels: u8,
    pub audio_packet_duration_ms: u32,
    pub encryption_flags: u32,
    pub feature_flags: u32,
    pub use_reliable_udp: u32,
}

impl Default for NegotiatedStreamParams {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 60,
            codec: VideoCodec::H264,
            bitrate_kbps: 10_000,
            packet_size: 1024,
            fec_enabled: true,
            fec_percentage: 20,
            min_required_fec_packets: 2,
            audio_channels: 2,
            audio_packet_duration_ms: 5,
            encryption_flags: encryption_flags::CONTROL_V2 | encryption_flags::AUDIO,
            feature_flags: 0,
            use_reliable_udp: 1,
        }
    }
}

/// Parse a Moonlight `ANNOUNCE` SDP body (`a=x-nv-*` and `a=x-ss-*`) and clamp to `caps`.
pub fn parse_announce_sdp(
    sdp: &str,
    caps: &HostRtspCapabilities,
) -> Result<NegotiatedStreamParams, ProtocolError> {
    let mut attrs: HashMap<&str, &str> = HashMap::new();
    for raw_line in sdp.lines() {
        let line = raw_line.trim();
        if let Some(attr) = line.strip_prefix("a=") {
            if let Some((k, v)) = attr.split_once(':') {
                attrs.insert(k.trim(), v.trim());
            }
        }
    }

    let get_u32 = |key: &str, default: u32| -> u32 {
        attrs
            .get(key)
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(default)
    };

    let req_width = get_u32("x-nv-video[0].clientViewportWd", 1280);
    let req_height = get_u32("x-nv-video[0].clientViewportHt", 720);
    let req_fps = get_u32("x-nv-video[0].maxFPS", 60);

    // Clamp to supported Phase 1 resolutions (720p/1080p) and host caps
    let width = req_width.clamp(640, caps.max_width);
    let height = req_height.clamp(360, caps.max_height);
    let fps = req_fps.clamp(15, caps.max_fps);

    let bitstream_fmt = get_u32("x-nv-vqos[0].bitStreamFormat", 0);
    let codec = match bitstream_fmt {
        0 => VideoCodec::H264,
        1 if caps.hevc_supported => VideoCodec::H265,
        1 => {
            return Err(ProtocolError::Rtsp(
                "client requested H.265/HEVC but host has H.265 disabled".into(),
            ));
        }
        other => {
            return Err(ProtocolError::Rtsp(format!(
                "unsupported bitStreamFormat: {other}"
            )));
        }
    };

    let req_bitrate = get_u32(
        "x-nv-vqos[0].bw.maximumBitrateKbps",
        get_u32("x-nv-video[0].initialBitrateKbps", 10_000),
    );
    let bitrate_kbps = req_bitrate.clamp(500, caps.max_bitrate_kbps);

    // Clamp RTP payload packet size to safe MTU bounds (512..=1392)
    let packet_size = (get_u32("x-nv-video[0].packetSize", 1024) as usize).clamp(512, 1392);
    let fec_enabled = get_u32("x-nv-vqos[0].fec.enable", 1) != 0;
    let min_required_fec_packets =
        get_u32("x-nv-vqos[0].fec.minRequiredFecPackets", 2).clamp(1, 16);

    let audio_channels = (get_u32("x-nv-audio.surround.numChannels", 2) as u8).clamp(1, 2);
    let audio_packet_duration_ms = get_u32("x-nv-aqos.packetDuration", 5).clamp(5, 20);
    let feature_flags = get_u32("x-nv-general.featureFlags", 0);
    let use_reliable_udp = get_u32("x-nv-general.useReliableUdp", 1);

    // Intersect client requested encryption flags with host supported flags.
    // If client didn't send x-ss-general.encryptionEnabled, check legacy NVFF_AUDIO_ENCRYPTION (0x20).
    let enc_enabled = if let Some(v) = attrs.get("x-ss-general.encryptionEnabled") {
        v.parse::<u32>().unwrap_or(caps.encryption_requested) & caps.encryption_supported
    } else {
        let mut flags = encryption_flags::NONE;
        if (feature_flags & 0x20) != 0 {
            flags |= encryption_flags::AUDIO;
        }
        flags & caps.encryption_supported
    };

    Ok(NegotiatedStreamParams {
        width,
        height,
        fps,
        codec,
        bitrate_kbps,
        packet_size,
        fec_enabled,
        fec_percentage: caps.fec_percentage,
        min_required_fec_packets,
        audio_channels,
        audio_packet_duration_ms,
        encryption_flags: enc_enabled,
        feature_flags,
        use_reliable_udp,
    })
}

/// Identify which stream track a `SETUP` URI refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupTrack {
    Video,
    Audio,
    Control,
}

impl SetupTrack {
    pub fn from_uri(uri: &str) -> Result<Self, ProtocolError> {
        let lower = uri.to_ascii_lowercase();
        if lower.contains("streamid=video") {
            Ok(Self::Video)
        } else if lower.contains("streamid=audio") {
            Ok(Self::Audio)
        } else if lower.contains("streamid=control") {
            Ok(Self::Control)
        } else {
            Err(ProtocolError::Rtsp(format!(
                "unknown SETUP track URI: {uri}"
            )))
        }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rtsp_announce_and_clamp_capabilities() {
        let sdp = "\
v=0\r\n\
o=android 0 14 IN IPv4 192.168.1.20\r\n\
s=NVIDIA Streaming Client\r\n\
a=x-nv-video[0].clientViewportWd:1920\r\n\
a=x-nv-video[0].clientViewportHt:1080\r\n\
a=x-nv-video[0].maxFPS:60\r\n\
a=x-nv-video[0].packetSize:1392\r\n\
a=x-nv-vqos[0].bw.maximumBitrateKbps:50000\r\n\
a=x-nv-vqos[0].bitStreamFormat:0\r\n\
a=x-nv-vqos[0].fec.enable:1\r\n\
a=x-nv-vqos[0].fec.minRequiredFecPackets:2\r\n\
a=x-nv-audio.surround.numChannels:6\r\n\
a=x-nv-general.featureFlags:167\r\n\
a=x-ss-general.encryptionEnabled:7\r\n";

        let raw = format!(
            "ANNOUNCE streamid=control/13/0 RTSP/1.0\r\nCSeq: 5\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{}",
            sdp.len(),
            sdp
        );
        let (req, consumed) = RtspRequest::parse(raw.as_bytes()).unwrap().unwrap();
        assert_eq!(consumed, raw.len());
        assert_eq!(req.method, RtspMethod::Announce);
        assert_eq!(req.cseq(), 5);

        let caps = HostRtspCapabilities {
            max_bitrate_kbps: 20_000,
            hevc_supported: false,
            ..Default::default()
        };
        let params = parse_announce_sdp(std::str::from_utf8(&req.body).unwrap(), &caps).unwrap();
        assert_eq!(params.width, 1920);
        assert_eq!(params.height, 1080);
        assert_eq!(params.fps, 60);
        assert_eq!(params.codec, VideoCodec::H264);
        assert_eq!(params.bitrate_kbps, 20_000); // clamped to host max
        assert_eq!(params.packet_size, 1392);
        assert_eq!(params.audio_channels, 2); // clamped to stereo
        assert_eq!(params.encryption_flags, encryption_flags::ALL_SUPPORTED);
    }

    #[test]
    fn reject_hevc_when_disabled() {
        let sdp = "a=x-nv-vqos[0].bitStreamFormat:1\r\n";
        let caps = HostRtspCapabilities {
            hevc_supported: false,
            ..Default::default()
        };
        assert!(parse_announce_sdp(sdp, &caps).is_err());

        let caps_hevc = HostRtspCapabilities {
            hevc_supported: true,
            ..Default::default()
        };
        let p = parse_announce_sdp(sdp, &caps_hevc).unwrap();
        assert_eq!(p.codec, VideoCodec::H265);
    }
}
