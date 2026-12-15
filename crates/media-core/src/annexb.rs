//! Annex-B NAL unit & Access Unit parser for H.264 (AVC) and H.265 (HEVC).
//!
//! Handles start-code scanning (`0x000001` and `0x00000001`), NAL header decoding,
//! SPS/PPS/VPS caching, Access Unit splitting, and parameter-set injection before IDR frames.

use crate::video::{FrameType, VideoCodec};
use bytes::{BufMut, Bytes, BytesMut};

/// Common H.264 NAL unit types (RFC 6184 / ITU-T H.264 Table 7-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H264NalType {
    NonIdrSlice, // 1
    IdrSlice,    // 5
    Sei,         // 6
    Sps,         // 7
    Pps,         // 8
    Aud,         // 9
    Other(u8),
}

impl H264NalType {
    #[inline]
    pub const fn from_header(nal_header: u8) -> Self {
        match nal_header & 0x1F {
            1 => Self::NonIdrSlice,
            5 => Self::IdrSlice,
            6 => Self::Sei,
            7 => Self::Sps,
            8 => Self::Pps,
            9 => Self::Aud,
            other => Self::Other(other),
        }
    }

    #[inline]
    pub const fn is_vcl(self) -> bool {
        matches!(self, Self::NonIdrSlice | Self::IdrSlice)
    }
}

/// Common H.265 (HEVC) NAL unit types (ITU-T H.265 Table 7-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H265NalType {
    TrailN,    // 0
    TrailR,    // 1
    IdrWRadl,  // 19
    IdrNLp,    // 20
    CraNut,    // 21
    Vps,       // 32
    Sps,       // 33
    Pps,       // 34
    Aud,       // 35
    PrefixSei, // 39
    SuffixSei, // 40
    Other(u8),
}

impl H265NalType {
    #[inline]
    pub const fn from_header(nal_header_0: u8) -> Self {
        match (nal_header_0 >> 1) & 0x3F {
            0 => Self::TrailN,
            1 => Self::TrailR,
            19 => Self::IdrWRadl,
            20 => Self::IdrNLp,
            21 => Self::CraNut,
            32 => Self::Vps,
            33 => Self::Sps,
            34 => Self::Pps,
            35 => Self::Aud,
            39 => Self::PrefixSei,
            40 => Self::SuffixSei,
            other => Self::Other(other),
        }
    }

    #[inline]
    pub const fn is_vcl(self) -> bool {
        match self {
            Self::TrailN | Self::TrailR | Self::IdrWRadl | Self::IdrNLp | Self::CraNut => true,
            Self::Other(t) => t < 32,
            _ => false,
        }
    }

    #[inline]
    pub const fn is_irap(self) -> bool {
        match self {
            Self::IdrWRadl | Self::IdrNLp | Self::CraNut => true,
            Self::Other(t) => t >= 16 && t <= 21,
            _ => false,
        }
    }
}

/// A single NAL unit sliced from an Annex-B stream (without leading start code).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NalUnit {
    /// Length of the start code that preceded this NAL unit (3 or 4 bytes).
    pub start_code_len: usize,
    /// Raw NAL bytes starting with the NAL header byte.
    pub data: Bytes,
}

impl NalUnit {
    pub fn h264_type(&self) -> Option<H264NalType> {
        self.data.first().map(|&b| H264NalType::from_header(b))
    }

    pub fn h265_type(&self) -> Option<H265NalType> {
        self.data.first().map(|&b| H265NalType::from_header(b))
    }
}

/// A parsed video Access Unit (one complete displayable/decodable frame).
#[derive(Debug, Clone)]
pub struct AccessUnit {
    pub codec: VideoCodec,
    pub frame_type: FrameType,
    /// Full Annex-B encoded bytes (with 4-byte `00 00 00 01` start codes).
    pub annex_b: Bytes,
    pub has_parameter_sets: bool,
}

/// Caches the most recent VPS/SPS/PPS NAL units so IDR frames always carry valid headers.
#[derive(Debug, Default, Clone)]
pub struct ParameterSetCache {
    pub vps: Option<Bytes>,
    pub sps: Option<Bytes>,
    pub pps: Option<Bytes>,
}

impl ParameterSetCache {
    pub fn update_from_nal(&mut self, codec: VideoCodec, nal: &NalUnit) {
        match codec {
            VideoCodec::H264 => match nal.h264_type() {
                Some(H264NalType::Sps) => self.sps = Some(nal.data.clone()),
                Some(H264NalType::Pps) => self.pps = Some(nal.data.clone()),
                _ => {}
            },
            VideoCodec::H265 => match nal.h265_type() {
                Some(H265NalType::Vps) => self.vps = Some(nal.data.clone()),
                Some(H265NalType::Sps) => self.sps = Some(nal.data.clone()),
                Some(H265NalType::Pps) => self.pps = Some(nal.data.clone()),
                _ => {}
            },
        }
    }

    pub fn is_ready(&self, codec: VideoCodec) -> bool {
        match codec {
            VideoCodec::H264 => self.sps.is_some() && self.pps.is_some(),
            VideoCodec::H265 => self.vps.is_some() && self.sps.is_some() && self.pps.is_some(),
        }
    }
}

/// Stateful Annex-B parser that splits continuous bitstreams into Access Units and
/// ensures IDR frames contain up-to-date parameter sets.
#[derive(Debug, Clone)]
pub struct AnnexBParser {
    codec: VideoCodec,
    cache: ParameterSetCache,
}

impl AnnexBParser {
    pub fn new(codec: VideoCodec) -> Self {
        Self {
            codec,
            cache: ParameterSetCache::default(),
        }
    }

    pub fn cache(&self) -> &ParameterSetCache {
        &self.cache
    }

    /// Extract all NAL units from an Annex-B byte buffer.
    pub fn split_nals(buf: &[u8]) -> Vec<NalUnit> {
        let mut starts: Vec<(usize, usize)> = Vec::new();
        let mut i = 0usize;
        while i + 2 < buf.len() {
            if buf[i] == 0 && buf[i + 1] == 0 {
                if buf[i + 2] == 1 {
                    starts.push((i, 3));
                    i += 3;
                    continue;
                } else if i + 3 < buf.len() && buf[i + 2] == 0 && buf[i + 3] == 1 {
                    starts.push((i, 4));
                    i += 4;
                    continue;
                }
            }
            i += 1;
        }

        let mut nals = Vec::with_capacity(starts.len());
        for (idx, &(pos, sc_len)) in starts.iter().enumerate() {
            let nal_start = pos + sc_len;
            let nal_end = starts.get(idx + 1).map(|&(p, _)| p).unwrap_or(buf.len());
            if nal_start < nal_end {
                nals.push(NalUnit {
                    start_code_len: sc_len,
                    data: Bytes::copy_from_slice(&buf[nal_start..nal_end]),
                });
            }
        }
        nals
    }

    /// Normalize a single Access Unit buffer (already framing one frame), updating cached
    /// parameter sets and injecting cached VPS/SPS/PPS before IDR frames if absent.
    pub fn normalize_frame(&mut self, annex_b: &[u8]) -> Option<AccessUnit> {
        let nals = Self::split_nals(annex_b);
        if nals.is_empty() {
            return None;
        }

        let mut is_idr = false;
        let mut has_vps = false;
        let mut has_sps = false;
        let mut has_pps = false;
        let mut has_vcl = false;

        for nal in &nals {
            self.cache.update_from_nal(self.codec, nal);
            match self.codec {
                VideoCodec::H264 => match nal.h264_type() {
                    Some(H264NalType::IdrSlice) => {
                        is_idr = true;
                        has_vcl = true;
                    }
                    Some(H264NalType::NonIdrSlice) => has_vcl = true,
                    Some(H264NalType::Sps) => has_sps = true,
                    Some(H264NalType::Pps) => has_pps = true,
                    _ => {}
                },
                VideoCodec::H265 => match nal.h265_type() {
                    Some(t) if t.is_irap() => {
                        is_idr = true;
                        has_vcl = true;
                    }
                    Some(t) if t.is_vcl() => has_vcl = true,
                    Some(H265NalType::Vps) => has_vps = true,
                    Some(H265NalType::Sps) => has_sps = true,
                    Some(H265NalType::Pps) => has_pps = true,
                    _ => {}
                },
            }
        }

        if !has_vcl {
            return None;
        }

        let need_inject = is_idr
            && match self.codec {
                VideoCodec::H264 => !has_sps || !has_pps,
                VideoCodec::H265 => !has_vps || !has_sps || !has_pps,
            };

        let out_bytes = if need_inject {
            let mut out = BytesMut::with_capacity(annex_b.len() + 128);
            if self.codec == VideoCodec::H265 && !has_vps {
                if let Some(vps) = &self.cache.vps {
                    out.put_slice(&[0, 0, 0, 1]);
                    out.put_slice(vps);
                    has_vps = true;
                }
            }
            if !has_sps {
                if let Some(sps) = &self.cache.sps {
                    out.put_slice(&[0, 0, 0, 1]);
                    out.put_slice(sps);
                    has_sps = true;
                }
            }
            if !has_pps {
                if let Some(pps) = &self.cache.pps {
                    out.put_slice(&[0, 0, 0, 1]);
                    out.put_slice(pps);
                    has_pps = true;
                }
            }
            for nal in &nals {
                out.put_slice(&[0, 0, 0, 1]);
                out.put_slice(&nal.data);
            }
            out.freeze()
        } else {
            Bytes::copy_from_slice(annex_b)
        };

        let has_parameter_sets = match self.codec {
            VideoCodec::H264 => has_sps && has_pps,
            VideoCodec::H265 => has_vps && has_sps && has_pps,
        };

        Some(AccessUnit {
            codec: self.codec,
            frame_type: if is_idr {
                FrameType::Idr
            } else {
                FrameType::PFrame
            },
            annex_b: out_bytes,
            has_parameter_sets,
        })
    }

    /// Split a continuous Annex-B file/stream into discrete Access Units.
    pub fn parse_stream(&mut self, stream: &[u8]) -> Vec<AccessUnit> {
        let nals = Self::split_nals(stream);
        let mut units = Vec::new();
        let mut current = BytesMut::new();
        let mut seen_vcl_in_current = false;

        for nal in nals {
            let starts_new_au = match self.codec {
                VideoCodec::H264 => match nal.h264_type() {
                    Some(
                        H264NalType::Aud | H264NalType::Sps | H264NalType::Pps | H264NalType::Sei,
                    ) => seen_vcl_in_current,
                    Some(t) if t.is_vcl() => {
                        // First macroblock in slice == 0 (MSB of byte 1 is 1 in Exp-Golomb for 0)
                        let first_mb_zero =
                            nal.data.get(1).map(|b| (b & 0x80) != 0).unwrap_or(true);
                        seen_vcl_in_current && first_mb_zero
                    }
                    _ => false,
                },
                VideoCodec::H265 => match nal.h265_type() {
                    Some(
                        H265NalType::Aud
                        | H265NalType::Vps
                        | H265NalType::Sps
                        | H265NalType::Pps
                        | H265NalType::PrefixSei,
                    ) => seen_vcl_in_current,
                    Some(t) if t.is_vcl() => {
                        // first_slice_segment_in_pic_flag is MSB of byte 2 in HEVC slice header
                        let first_slice = nal.data.get(2).map(|b| (b & 0x80) != 0).unwrap_or(true);
                        seen_vcl_in_current && first_slice
                    }
                    _ => false,
                },
            };

            if starts_new_au && !current.is_empty() {
                if let Some(au) = self.normalize_frame(&current) {
                    units.push(au);
                }
                current.clear();
                seen_vcl_in_current = false;
            }

            current.put_slice(&[0, 0, 0, 1]);
            current.put_slice(&nal.data);

            let is_vcl = match self.codec {
                VideoCodec::H264 => nal.h264_type().map(|t| t.is_vcl()).unwrap_or(false),
                VideoCodec::H265 => nal.h265_type().map(|t| t.is_vcl()).unwrap_or(false),
            };
            if is_vcl {
                seen_vcl_in_current = true;
            }
        }

        if seen_vcl_in_current && !current.is_empty() {
            if let Some(au) = self.normalize_frame(&current) {
                units.push(au);
            }
        }

        units
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_splits_and_injects_sps_pps_before_idr() {
        let mut parser = AnnexBParser::new(VideoCodec::H264);
        // Frame 1: SPS + PPS + IDR
        let mut stream = Vec::new();
        stream.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1F]); // SPS
        stream.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]); // PPS
        stream.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00]); // IDR (first_mb=0)
                                                                         // Frame 2: P-frame
        stream.extend_from_slice(&[0, 0, 1, 0x41, 0x9A, 0x01, 0x02]); // Non-IDR
                                                                      // Frame 3: Bare IDR without SPS/PPS -> parser must inject cached SPS/PPS
        stream.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x99, 0xAA]);

        let aus = parser.parse_stream(&stream);
        assert_eq!(aus.len(), 3);
        assert_eq!(aus[0].frame_type, FrameType::Idr);
        assert!(aus[0].has_parameter_sets);
        assert_eq!(aus[1].frame_type, FrameType::PFrame);
        assert_eq!(aus[2].frame_type, FrameType::Idr);
        assert!(aus[2].has_parameter_sets);
        let injected_nals = AnnexBParser::split_nals(&aus[2].annex_b);
        assert_eq!(injected_nals.len(), 3);
        assert_eq!(injected_nals[0].h264_type(), Some(H264NalType::Sps));
        assert_eq!(injected_nals[1].h264_type(), Some(H264NalType::Pps));
        assert_eq!(injected_nals[2].h264_type(), Some(H264NalType::IdrSlice));
    }

    #[test]
    fn h265_splits_vps_sps_pps_and_irap() {
        let mut parser = AnnexBParser::new(VideoCodec::H265);
        let mut stream = Vec::new();
        stream.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0xAA]); // VPS (type 32 -> 32<<1 = 0x40)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x42, 0x01, 0xBB]); // SPS (type 33 -> 0x42)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xCC]); // PPS (type 34 -> 0x44)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xAF]); // IDR_W_RADL (type 19 -> 0x26, first_slice=1)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x02, 0x01, 0xD0]); // TRAIL_R (type 1 -> 0x02)

        let aus = parser.parse_stream(&stream);
        assert_eq!(aus.len(), 2);
        assert_eq!(aus[0].frame_type, FrameType::Idr);
        assert!(aus[0].has_parameter_sets);
        assert_eq!(aus[1].frame_type, FrameType::PFrame);
    }
}
