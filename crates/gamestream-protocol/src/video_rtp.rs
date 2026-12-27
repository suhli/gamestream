//! GameStream Video RTP packetization, `NV_VIDEO_PACKET`, `video_short_frame_header`,
//! multi-block Reed-Solomon FEC, and optional AES-128-GCM video encryption (`SS_ENC_VIDEO`).

use std::collections::HashMap;

use bytes::{BufMut, BytesMut};
use media_core::FrameType;

use crate::crypto::CachedAes128Gcm;
use crate::fec::ReedSolomonCodec;
use crate::ProtocolError;

pub const RTP_HEADER_LEN: usize = 12;
pub const RTP_FLAG_EXTENSION: u8 = 0x10;
pub const RTP_EXT_LEN: usize = 4;
pub const MAX_RTP_HEADER_LEN: usize = RTP_HEADER_LEN + RTP_EXT_LEN;
pub const NV_VIDEO_PACKET_LEN: usize = 16;
pub const SHORT_FRAME_HEADER_LEN: usize = 8;
pub const VIDEO_GCM_TAG_LEN: usize = 16;
/// Size of Moonlight/Sunshine outer per-packet `ENC_VIDEO_HEADER` (`iv[12] + frameNumber(4) + tag[16]`).
pub const ENC_VIDEO_HEADER_LEN: usize = 32;

/// Outer per-packet header prepended to every video UDP datagram (data & FEC parity)
/// when `SS_ENC_VIDEO` (`0x02`) is negotiated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncVideoHeader {
    pub iv: [u8; 12],
    pub frame_number: u32,
    pub tag: [u8; 16],
}

impl EncVideoHeader {
    pub fn write_to_slice(&self, out: &mut [u8]) {
        out[0..12].copy_from_slice(&self.iv);
        out[12..16].copy_from_slice(&self.frame_number.to_le_bytes());
        out[16..32].copy_from_slice(&self.tag);
    }

    pub fn parse(buf: &[u8]) -> Result<Self, ProtocolError> {
        if buf.len() < ENC_VIDEO_HEADER_LEN {
            return Err(ProtocolError::MalformedPacket(
                "encrypted video packet shorter than 32-byte ENC_VIDEO_HEADER".into(),
            ));
        }
        let mut iv = [0u8; 12];
        iv.copy_from_slice(&buf[0..12]);
        let frame_number = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
        let mut tag = [0u8; 16];
        tag.copy_from_slice(&buf[16..32]);
        Ok(Self {
            iv,
            frame_number,
            tag,
        })
    }
}

/// `NV_VIDEO_PACKET.flags` bitmasks (`moonlight-common-c/src/Video.h`).
pub const FLAG_CONTAINS_PIC_DATA: u8 = 0x01;
pub const FLAG_EOF: u8 = 0x02;
pub const FLAG_SOF: u8 = 0x04;

/// Maximum data shards per single FEC block.
/// Moonlight's `multiFecBlocks` natively supports up to 4 blocks per frame; capping normal blocks
/// at 48 shards keeps P-frames in 1 block while splitting large IDR frames across 2..=4 blocks,
/// cutting RS-FEC encoding work by ~3.5x and matrix initialization by >50x on single-core ARMv7.
pub const MAX_DATA_SHARDS_PER_BLOCK: usize = 48;

/// Standard 12-byte RTP header (big-endian).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeader {
    pub header: u8,
    pub packet_type: u8,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
}

impl RtpHeader {
    pub fn write_to(&self, out: &mut BytesMut) {
        out.put_u8(self.header);
        out.put_u8(self.packet_type);
        out.put_u16(self.sequence_number);
        out.put_u32(self.timestamp);
        out.put_u32(self.ssrc);
    }

    pub fn parse(buf: &[u8]) -> Result<Self, ProtocolError> {
        if buf.len() < RTP_HEADER_LEN {
            return Err(ProtocolError::MalformedPacket(
                "RTP header too short".into(),
            ));
        }
        Ok(Self {
            header: buf[0],
            packet_type: buf[1],
            sequence_number: u16::from_be_bytes([buf[2], buf[3]]),
            timestamp: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
            ssrc: u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
        })
    }
}

/// 16-byte GameStream `NV_VIDEO_PACKET` header (little-endian).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvVideoPacketHeader {
    pub stream_packet_index: u32,
    pub frame_index: u32,
    pub flags: u8,
    pub extra_flags: u8,
    pub multi_fec_flags: u8,
    pub multi_fec_blocks: u8,
    pub fec_info: u32,
}

impl NvVideoPacketHeader {
    #[inline]
    pub fn encode_fec_info(data_shards: usize, shard_index: usize, fec_percentage: u8) -> u32 {
        (((data_shards as u32) & 0x3FF) << 22)
            | (((shard_index as u32) & 0x3FF) << 12)
            | ((fec_percentage as u32) << 4)
    }

    #[inline]
    pub fn decode_fec_info(fec_info: u32) -> (usize, usize, u8) {
        let data_shards = ((fec_info >> 22) & 0x3FF) as usize;
        let shard_index = ((fec_info >> 12) & 0x3FF) as usize;
        let fec_percentage = ((fec_info >> 4) & 0xFF) as u8;
        (data_shards, shard_index, fec_percentage)
    }

    #[inline]
    pub fn encode_multi_fec_blocks(current_block: u8, last_block: u8) -> u8 {
        ((current_block & 0x03) << 4) | ((last_block & 0x03) << 6)
    }

    #[inline]
    pub fn decode_multi_fec_blocks(val: u8) -> (u8, u8) {
        ((val >> 4) & 0x03, (val >> 6) & 0x03)
    }

    pub fn write_to(&self, out: &mut BytesMut) {
        out.put_u32_le(self.stream_packet_index << 8);
        out.put_u32_le(self.frame_index);
        out.put_u8(self.flags);
        out.put_u8(self.extra_flags);
        out.put_u8(self.multi_fec_flags);
        out.put_u8(self.multi_fec_blocks);
        out.put_u32_le(self.fec_info);
    }

    pub fn parse(buf: &[u8]) -> Result<Self, ProtocolError> {
        if buf.len() < NV_VIDEO_PACKET_LEN {
            return Err(ProtocolError::MalformedPacket(
                "NV_VIDEO_PACKET too short".into(),
            ));
        }
        Ok(Self {
            stream_packet_index: u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) >> 8,
            frame_index: u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
            flags: buf[8],
            extra_flags: buf[9],
            multi_fec_flags: buf[10],
            multi_fec_blocks: buf[11],
            fec_info: u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]),
        })
    }
}

/// 8-byte Sunshine `video_short_frame_header_t` prepended at the start of each frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoShortFrameHeader {
    pub header_type: u8, // 0x01
    pub frame_type: u8,  // 1 = PFrame, 2 = IDR
    pub last_payload_len: u16,
    pub reserved: u16,
    pub frame_processing_latency_100us: u16,
}

impl VideoShortFrameHeader {
    /// Sunshine / `moonlight-common-c` exact 8-byte `video_short_frame_header_t` layout:
    /// `[0] headerType (0x01)`, `[1..3] frame_processing_latency (LE u16, 0.1ms)`,
    /// `[3] frameType (1=P, 2=IDR)`, `[4..6] lastPayloadLen (LE u16)`, `[6..8] unknown/reserved`.
    pub fn write_to(&self, out: &mut BytesMut) {
        out.put_u8(self.header_type);
        out.put_u16_le(self.frame_processing_latency_100us);
        out.put_u8(self.frame_type);
        out.put_u16_le(self.last_payload_len);
        out.put_u16_le(self.reserved);
    }

    pub fn parse(buf: &[u8]) -> Result<Self, ProtocolError> {
        if buf.len() < SHORT_FRAME_HEADER_LEN {
            return Err(ProtocolError::MalformedPacket(
                "video_short_frame_header too short".into(),
            ));
        }
        Ok(Self {
            header_type: buf[0],
            frame_processing_latency_100us: u16::from_le_bytes([buf[1], buf[2]]),
            frame_type: buf[3],
            last_payload_len: u16::from_le_bytes([buf[4], buf[5]]),
            reserved: u16::from_le_bytes([buf[6], buf[7]]),
        })
    }
}

/// Stateful GameStream video packetizer with FEC codec caching and buffer reuse.
pub struct VideoPacketizer {
    packet_size: usize,
    fec_enabled: bool,
    fec_percentage: u8,
    min_required_fec_packets: usize,
    cipher: Option<CachedAes128Gcm>,
    gcm_iv_counter: u64,
    rtp_seq: u16,
    stream_packet_index: u32,
    frame_index: u32,
    ssrc: u32,
    fec_cache: HashMap<(usize, usize), ReedSolomonCodec>,
}

impl VideoPacketizer {
    pub fn new(
        packet_size: usize,
        fec_enabled: bool,
        fec_percentage: u8,
        min_required_fec_packets: usize,
        encryption_key: Option<[u8; 16]>,
    ) -> Self {
        let cipher = encryption_key
            .as_ref()
            .and_then(|k| CachedAes128Gcm::new(k).ok());
        Self {
            packet_size: packet_size.clamp(512, 1392),
            fec_enabled,
            fec_percentage: fec_percentage.min(50),
            min_required_fec_packets: min_required_fec_packets.max(1),
            cipher,
            gcm_iv_counter: 0,
            rtp_seq: 0,
            stream_packet_index: 0,
            frame_index: 0,
            ssrc: 0,
            fec_cache: HashMap::new(),
        }
    }

    pub fn current_frame_index(&self) -> u32 {
        self.frame_index
    }

    /// Build a single outgoing UDP datagram (plaintext or `ENC_VIDEO_HEADER` AES-128-GCM wrapped).
    #[inline]
    fn build_datagram(
        &mut self,
        rtp: RtpHeader,
        nv_hdr: NvVideoPacketHeader,
        payload_slice: &[u8],
        frame_idx: u32,
    ) -> Result<Vec<u8>, ProtocolError> {
        let plain_len = MAX_RTP_HEADER_LEN + NV_VIDEO_PACKET_LEN + payload_slice.len();
        let prefix_len = if self.cipher.is_some() {
            ENC_VIDEO_HEADER_LEN
        } else {
            0
        };
        let mut pkt = BytesMut::with_capacity(prefix_len + plain_len);
        if prefix_len > 0 {
            pkt.put_bytes(0, ENC_VIDEO_HEADER_LEN);
        }
        rtp.write_to(&mut pkt);
        pkt.put_bytes(0, RTP_EXT_LEN);
        nv_hdr.write_to(&mut pkt);
        pkt.put_slice(payload_slice);

        let mut out = pkt.to_vec();
        if let Some(cipher) = &self.cipher {
            self.gcm_iv_counter = self.gcm_iv_counter.wrapping_add(1);
            let mut iv = [0u8; 12];
            iv[0..8].copy_from_slice(&self.gcm_iv_counter.to_le_bytes());
            iv[10] = b'H';
            iv[11] = b'V';
            let tag = cipher.encrypt_in_place(&iv, &mut out[ENC_VIDEO_HEADER_LEN..])?;
            EncVideoHeader {
                iv,
                frame_number: frame_idx,
                tag,
            }
            .write_to_slice(&mut out[..ENC_VIDEO_HEADER_LEN]);
        }
        Ok(out)
    }

    /// Packetize one encoded Access Unit into GameStream UDP datagrams (data + RS-FEC parity).
    ///
    /// `rtp_timestamp_90khz` is the 90kHz RTP presentation timestamp.
    /// `host_latency_us` is measured host capture+encode duration (reported in 0.1ms units).
    pub fn packetize_frame(
        &mut self,
        annex_b: &[u8],
        frame_type: FrameType,
        rtp_timestamp_90khz: u32,
        host_latency_us: u32,
    ) -> Result<Vec<Vec<u8>>, ProtocolError> {
        self.frame_index = self.frame_index.wrapping_add(1);
        let frame_idx = self.frame_index;
        let frame_body: &[u8] = annex_b;

        // Sunshine / moonlight-common-c wire sizing:
        // Negotiated `packetSize` = NV_VIDEO_PACKET (16B) + payload_block_size.
        // Total UDP datagram size = RTP_PACKET (12B, header=0x90) + reserved (4B) + packetSize.
        let payload_block_size = self.packet_size.saturating_sub(NV_VIDEO_PACKET_LEN).max(64);

        // Total payload carried across data shards = 8B short frame header + frame_body.
        let total_payload_len = SHORT_FRAME_HEADER_LEN
            .checked_add(frame_body.len())
            .ok_or_else(|| ProtocolError::MalformedPacket("video frame length overflow".into()))?;
        let total_data_shards = total_payload_len.div_ceil(payload_block_size).max(1);
        // `encode_fec_info` stores 10-bit shard counts (max 1023 per block) across up to 4 blocks.
        const MAX_SHARDS_PER_BLOCK_NO_FEC: usize = 1023;
        const MAX_FEC_BLOCKS: usize = 4;
        if total_data_shards > MAX_FEC_BLOCKS * MAX_SHARDS_PER_BLOCK_NO_FEC {
            return Err(ProtocolError::MalformedPacket(format!(
                "video frame too large for packetizer ({} bytes -> {} shards at payload_block_size={})",
                total_payload_len, total_data_shards, payload_block_size
            )));
        }
        let last_payload_len = total_payload_len - (total_data_shards - 1) * payload_block_size;

        let short_hdr = VideoShortFrameHeader {
            header_type: 0x01,
            frame_type: match frame_type {
                FrameType::PFrame => 1,
                FrameType::Idr => 2,
            },
            last_payload_len: last_payload_len as u16,
            reserved: 0,
            frame_processing_latency_100us: ((host_latency_us / 100).min(u16::MAX as u32)) as u16,
        };

        // Assemble contiguous zero-padded stream = short_hdr || frame_body || trailing_zero_pad
        // so every data shard is an exact `payload_block_size` slice without per-shard copies.
        let padded_total_len = total_data_shards * payload_block_size;
        let mut combined = BytesMut::with_capacity(padded_total_len);
        short_hdr.write_to(&mut combined);
        combined.put_slice(frame_body);
        if padded_total_len > total_payload_len {
            combined.put_bytes(0, padded_total_len - total_payload_len);
        }

        // Split into 1..=4 FEC blocks (matching Sunshine multiFecBlocks 2-bit block index)
        let block_count = total_data_shards
            .div_ceil(MAX_DATA_SHARDS_PER_BLOCK)
            .min(MAX_FEC_BLOCKS);
        let shards_per_block = total_data_shards.div_ceil(block_count);
        let last_block_idx = (block_count - 1) as u8;

        let mut packets = Vec::with_capacity(total_data_shards.saturating_add(block_count * 12));
        let mut global_data_idx = 0usize;

        for block_idx in 0..block_count {
            let block_data_shards = shards_per_block.min(total_data_shards - global_data_idx);
            if block_data_shards == 0 {
                break;
            }

            // GF(2^8) RS-FEC requires data_shards + parity_shards <= 255, and Moonlight infers
            // parity_shards directly from `fec_pct_field` as ceil(data_shards * fec_pct / 100).
            // Choose a representable percentage (1..=255) that satisfies `min_required_fec_packets`
            // where possible and fits within `255 - block_data_shards`, then derive `parity_shards`
            // from THAT EXACT wire percentage so sender and receiver never disagree.
            let (fec_pct_field, parity_shards) = if self.fec_enabled && self.fec_percentage > 0 {
                match 255usize.checked_sub(block_data_shards) {
                    Some(max_parity) if max_parity > 0 => {
                        let desired_parity = block_data_shards
                            .saturating_mul(self.fec_percentage as usize)
                            .div_ceil(100)
                            .max(self.min_required_fec_packets)
                            .min(max_parity);
                        let mut pct = self.fec_percentage.max(1) as usize;
                        if desired_parity > 0
                            && block_data_shards.saturating_mul(pct).div_ceil(100) < desired_parity
                        {
                            pct = ((desired_parity - 1).saturating_mul(100) / block_data_shards
                                + 1)
                            .min(255);
                        }
                        while pct > 0
                            && block_data_shards.saturating_mul(pct).div_ceil(100) > max_parity
                        {
                            pct -= 1;
                        }
                        if pct > 0 {
                            let actual_parity = block_data_shards.saturating_mul(pct).div_ceil(100);
                            (pct as u8, actual_parity)
                        } else {
                            (0, 0)
                        }
                    }
                    _ => (0, 0),
                }
            } else {
                (0, 0)
            };
            let multi_fec_blocks =
                NvVideoPacketHeader::encode_multi_fec_blocks(block_idx as u8, last_block_idx);

            // Slice fixed-size payload shards directly from `combined` (zero per-shard copy) so
            // every data and parity UDP datagram has exact Sunshine wire size:
            //   RTP (12B, 0x90) + ext/reserved (4B) + NV_VIDEO_PACKET (16B) + payload_block_size
            //   == MAX_RTP_HEADER_LEN (16B) + negotiated packetSize.
            let mut shard_refs: Vec<&[u8]> = Vec::with_capacity(block_data_shards);

            for local_idx in 0..block_data_shards {
                let is_first = global_data_idx == 0;
                let is_last = global_data_idx + 1 == total_data_shards;
                let mut flags = FLAG_CONTAINS_PIC_DATA;
                if is_first {
                    flags |= FLAG_SOF;
                }
                if is_last {
                    flags |= FLAG_EOF;
                }

                let nv_hdr = NvVideoPacketHeader {
                    stream_packet_index: self.stream_packet_index,
                    frame_index: frame_idx,
                    flags,
                    extra_flags: 0,
                    multi_fec_flags: 0x10,
                    multi_fec_blocks,
                    fec_info: NvVideoPacketHeader::encode_fec_info(
                        block_data_shards,
                        local_idx,
                        fec_pct_field,
                    ),
                };

                let slice_start = global_data_idx * payload_block_size;
                let payload_slice = &combined[slice_start..slice_start + payload_block_size];

                // Full UDP datagram = [ENC_VIDEO_HEADER (32B) if encrypted] +
                // RTP (12B, 0x90) + reserved (4B) + NV_VIDEO_PACKET (16B) + payload
                let rtp = RtpHeader {
                    header: 0x80 | RTP_FLAG_EXTENSION,
                    packet_type: 0x00,
                    sequence_number: self.rtp_seq,
                    timestamp: rtp_timestamp_90khz,
                    ssrc: self.ssrc,
                };
                packets.push(self.build_datagram(rtp, nv_hdr, payload_slice, frame_idx)?);

                shard_refs.push(payload_slice);
                self.rtp_seq = self.rtp_seq.wrapping_add(1);
                self.stream_packet_index = self.stream_packet_index.wrapping_add(1) & 0x00FF_FFFF;
                global_data_idx += 1;
            }

            if parity_shards > 0 {
                let codec = match self.fec_cache.entry((block_data_shards, parity_shards)) {
                    std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::hash_map::Entry::Vacant(e) => {
                        let rs = ReedSolomonCodec::new(block_data_shards, parity_shards)?;
                        e.insert(rs)
                    }
                };

                let mut parity_bufs = vec![Vec::new(); parity_shards];
                codec.encode(&shard_refs, &mut parity_bufs)?;

                for (p_idx, p_payload) in parity_bufs.into_iter().enumerate() {
                    let shard_idx = block_data_shards + p_idx;
                    // Parity shards advance `rtp_seq`, NOT `stream_packet_index`: Moonlight's
                    // `VideoDepacketizer.c` expects strictly contiguous `streamPacketIndex`
                    // across all data packets of a frame (including across multi-FEC blocks).
                    let nv_hdr = NvVideoPacketHeader {
                        stream_packet_index: 0,
                        frame_index: frame_idx,
                        flags: 0,
                        extra_flags: 0,
                        multi_fec_flags: 0x10,
                        multi_fec_blocks,
                        fec_info: NvVideoPacketHeader::encode_fec_info(
                            block_data_shards,
                            shard_idx,
                            fec_pct_field,
                        ),
                    };

                    // Parity datagram has identical wire length (and identical outer ENC_VIDEO_HEADER if encrypted)
                    let rtp = RtpHeader {
                        header: 0x80 | RTP_FLAG_EXTENSION,
                        packet_type: 0x00,
                        sequence_number: self.rtp_seq,
                        timestamp: rtp_timestamp_90khz,
                        ssrc: self.ssrc,
                    };
                    packets.push(self.build_datagram(rtp, nv_hdr, &p_payload, frame_idx)?);

                    self.rtp_seq = self.rtp_seq.wrapping_add(1);
                }
            }
        }

        Ok(packets)
    }
}

/// Reconstructed video frame returned by [`reconstruct_video_frame`] (for tests & verification).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconstructedVideoFrame {
    pub frame_index: u32,
    pub frame_type: FrameType,
    pub rtp_timestamp: u32,
    pub annex_b: Vec<u8>,
}

/// Depacketize & RS-FEC-recover a single video frame from received UDP datagrams (with loss).
pub fn reconstruct_video_frame(
    received_packets: &[Vec<u8>],
    encryption_key: Option<&[u8; 16]>,
) -> Result<ReconstructedVideoFrame, ProtocolError> {
    if received_packets.is_empty() {
        return Err(ProtocolError::MalformedPacket("no video packets".into()));
    }

    // Group shards by FEC block index
    struct BlockAcc {
        data_shards: usize,
        fec_percentage: u8,
        shards: HashMap<usize, Vec<u8>>,
    }

    let mut frame_index = 0u32;
    let mut rtp_timestamp = 0u32;
    let mut last_block = 0u8;
    let mut blocks: HashMap<u8, BlockAcc> = HashMap::new();

    let mut shard_payload_len = 0usize;
    let cipher = match encryption_key {
        Some(key) => Some(CachedAes128Gcm::new(key)?),
        None => None,
    };

    for raw_pkt in received_packets {
        let decrypted_storage: Vec<u8>;
        let pkt: &[u8] = if let Some(cipher) = &cipher {
            let enc_hdr = EncVideoHeader::parse(raw_pkt)?;
            decrypted_storage = cipher.decrypt_to_vec(
                &enc_hdr.iv,
                &raw_pkt[ENC_VIDEO_HEADER_LEN..],
                &enc_hdr.tag,
            )?;
            &decrypted_storage
        } else {
            raw_pkt.as_slice()
        };

        let rtp = RtpHeader::parse(pkt)?;
        let rtp_len = if (rtp.header & RTP_FLAG_EXTENSION) != 0 {
            MAX_RTP_HEADER_LEN
        } else {
            RTP_HEADER_LEN
        };
        if pkt.len() < rtp_len + NV_VIDEO_PACKET_LEN {
            return Err(ProtocolError::MalformedPacket(
                "video packet shorter than RTP + NV_VIDEO_PACKET".into(),
            ));
        }
        let nv = NvVideoPacketHeader::parse(&pkt[rtp_len..])?;
        frame_index = nv.frame_index;
        rtp_timestamp = rtp.timestamp;

        let (data_shards, shard_idx, fec_pct) = NvVideoPacketHeader::decode_fec_info(nv.fec_info);
        let (cur_blk, last_blk) = NvVideoPacketHeader::decode_multi_fec_blocks(nv.multi_fec_blocks);
        last_block = last_blk;

        let acc = blocks.entry(cur_blk).or_insert_with(|| BlockAcc {
            data_shards,
            fec_percentage: fec_pct,
            shards: HashMap::new(),
        });

        let payload_bytes = pkt[rtp_len + NV_VIDEO_PACKET_LEN..].to_vec();
        shard_payload_len = payload_bytes.len();
        acc.shards.insert(shard_idx, payload_bytes);
    }

    let mut assembled_payload = Vec::new();
    let mut short_hdr: Option<VideoShortFrameHeader> = None;

    for blk_idx in 0..=last_block {
        let acc = blocks
            .remove(&blk_idx)
            .ok_or_else(|| ProtocolError::Fec(format!("missing FEC block {blk_idx}")))?;

        let max_shard_idx = acc.shards.keys().copied().max().unwrap_or(0);
        let mut parity_shards = if acc.fec_percentage > 0 {
            let est = (acc.data_shards * acc.fec_percentage as usize).div_ceil(100);
            est.max(max_shard_idx + 1 - acc.data_shards.min(max_shard_idx + 1))
        } else {
            0
        };
        if max_shard_idx >= acc.data_shards {
            parity_shards = parity_shards.max(max_shard_idx + 1 - acc.data_shards);
        }

        let mut shard_slots: Vec<Option<Vec<u8>>> = vec![None; acc.data_shards + parity_shards];
        for (idx, data) in acc.shards {
            if idx < shard_slots.len() {
                shard_slots[idx] = Some(data);
            }
        }

        let missing_data = shard_slots
            .iter()
            .take(acc.data_shards)
            .any(|slot| slot.is_none());
        if parity_shards > 0 && missing_data {
            let rs = ReedSolomonCodec::new(acc.data_shards, parity_shards)?;
            rs.reconstruct(&mut shard_slots)?;
        }

        for (i, slot) in shard_slots.iter().enumerate().take(acc.data_shards) {
            let payload = slot
                .as_ref()
                .ok_or_else(|| ProtocolError::Fec(format!("unrecovered shard {i}")))?;
            if blk_idx == 0 && i == 0 {
                short_hdr = Some(VideoShortFrameHeader::parse(payload)?);
                assembled_payload.extend_from_slice(&payload[SHORT_FRAME_HEADER_LEN..]);
            } else {
                assembled_payload.extend_from_slice(payload);
            }
        }
    }

    let hdr =
        short_hdr.ok_or_else(|| ProtocolError::MalformedPacket("missing SOF header".into()))?;
    // Trim trailing FEC zero padding from the last shard using `last_payload_len`
    let trailing_pad = shard_payload_len.saturating_sub(hdr.last_payload_len as usize);
    if trailing_pad > 0 && assembled_payload.len() >= trailing_pad {
        assembled_payload.truncate(assembled_payload.len() - trailing_pad);
    }

    Ok(ReconstructedVideoFrame {
        frame_index,
        frame_type: if hdr.frame_type == 2 {
            FrameType::Idr
        } else {
            FrameType::PFrame
        },
        rtp_timestamp,
        annex_b: assembled_payload,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_packetize_fec_loss_recovery_and_encryption() {
        let key = [0x5Au8; 16];
        // Negotiated packetSize with SS_ENC_VIDEO enabled is 1024 - 32 = 992
        let mut packetizer = VideoPacketizer::new(992, true, 20, 2, Some(key));

        // 8.5 KiB simulated IDR frame
        let frame_data: Vec<u8> = (0..8700).map(|i| ((i * 29 + 3) & 0xFF) as u8).collect();
        let packets = packetizer
            .packetize_frame(&frame_data, FrameType::Idr, 90_000, 1_500)
            .unwrap();
        assert!(packets.len() >= 11); // >=9 data + >=2 parity

        // Verify ENC_VIDEO_HEADER wire layout (32B outer header + 16B RTP + 992B = 1040B)
        let mut seen_ivs = std::collections::HashSet::new();
        for pkt in &packets {
            assert_eq!(pkt.len(), ENC_VIDEO_HEADER_LEN + MAX_RTP_HEADER_LEN + 992);
            let hdr = EncVideoHeader::parse(pkt).unwrap();
            assert_eq!(hdr.frame_number, 1);
            assert!(
                seen_ivs.insert(hdr.iv),
                "every encrypted video packet must use a unique GCM IV"
            );
        }

        // Simulate losing 2 data packets (packet 0 with SOF header + packet 4)
        let mut received: Vec<Vec<u8>> = packets
            .into_iter()
            .enumerate()
            .filter(|(i, _)| *i != 0 && *i != 4)
            .map(|(_, p)| p)
            .collect();

        let rec = reconstruct_video_frame(&received, Some(&key)).unwrap();
        assert_eq!(rec.frame_index, 1);
        assert_eq!(rec.frame_type, FrameType::Idr);
        assert_eq!(rec.rtp_timestamp, 90_000);
        assert_eq!(rec.annex_b, frame_data);

        // Wrong decryption key or tampered byte must fail GCM auth
        let bad_key = [0x01u8; 16];
        assert!(reconstruct_video_frame(&received, Some(&bad_key)).is_err());
        let mut tampered = received.clone();
        tampered[0][ENC_VIDEO_HEADER_LEN + 5] ^= 0x01;
        assert!(reconstruct_video_frame(&tampered, Some(&key)).is_err());

        // Plaintext mode check
        received.clear();
        let mut plain_pkt = VideoPacketizer::new(1024, true, 20, 2, None);
        let pkts2 = plain_pkt
            .packetize_frame(&frame_data[..2500], FrameType::PFrame, 91_500, 500)
            .unwrap();
        assert_eq!(pkts2[0].len(), MAX_RTP_HEADER_LEN + 1024);
        let rec2 = reconstruct_video_frame(&pkts2[1..], None).unwrap();
        assert_eq!(rec2.frame_type, FrameType::PFrame);
        assert_eq!(rec2.annex_b, &frame_data[..2500]);
    }

    #[test]
    fn large_idr_frames_never_panic_with_fec_enabled() {
        // 512 KiB IDR at 512-byte packets (1025 shards across 4 blocks = 257/block > GF256 255)
        let big_512k = vec![0x65u8; 512 * 1024];
        let mut p512 = VideoPacketizer::new(512, true, 20, 2, None);
        let pkts_512 = p512
            .packetize_frame(&big_512k, FrameType::Idr, 90_000, 2_000)
            .expect("512 KiB IDR at 512B MTU must not panic");
        let rec_512 = reconstruct_video_frame(&pkts_512, None).unwrap();
        assert_eq!(rec_512.annex_b.len(), big_512k.len());

        // 1 MiB IDR at 1024-byte packets (1025 shards across 4 blocks)
        let big_1m = vec![0x41u8; 1024 * 1024];
        let mut p1024 = VideoPacketizer::new(1024, true, 20, 2, None);
        let pkts_1m = p1024
            .packetize_frame(&big_1m, FrameType::Idr, 180_000, 3_000)
            .expect("1 MiB IDR at 1024B MTU must not panic");
        let rec_1m = reconstruct_video_frame(&pkts_1m, None).unwrap();
        assert_eq!(rec_1m.annex_b.len(), big_1m.len());

        // Unrepresentably huge frame (> 4 * 1023 shards) returns Err cleanly instead of panicking
        let huge = vec![0xAAu8; 4 * 1024 * 512];
        assert!(p512
            .packetize_frame(&huge, FrameType::Idr, 270_000, 4_000)
            .is_err());

        // M4 regression: small 1-shard frame with min_required_fec_packets=2 must advertise a
        // wire fec_percentage whose ceil(data_shards * wire_pct / 100) equals exact emitted parity.
        let mut small_pkt = VideoPacketizer::new(1024, true, 20, 2, None);
        let small_frame = vec![0x41u8; 400];
        let small_pkts = small_pkt
            .packetize_frame(&small_frame, FrameType::PFrame, 360_000, 100)
            .unwrap();
        let first_nv = NvVideoPacketHeader::parse(&small_pkts[0][MAX_RTP_HEADER_LEN..]).unwrap();
        let (ds, _si, wire_pct) = NvVideoPacketHeader::decode_fec_info(first_nv.fec_info);
        assert_eq!(ds, 1);
        let wire_implied_parity = ds.saturating_mul(wire_pct as usize).div_ceil(100);
        let actual_emitted_parity = small_pkts.len() - ds;
        assert_eq!(wire_implied_parity, actual_emitted_parity);
        assert!(actual_emitted_parity >= 2);
        // Verify RS recovery works when the single data packet is lost
        let lossy: Vec<Vec<u8>> = small_pkts.into_iter().skip(1).collect();
        let rec = reconstruct_video_frame(&lossy, None).unwrap();
        assert_eq!(rec.annex_b, small_frame);
    }

    #[test]
    fn multi_block_fec_keeps_contiguous_stream_packet_index() {
        // 250 KiB IDR at 1392B packetSize -> ~186 data shards -> 4 FEC blocks
        let idr: Vec<u8> = (0..250_000).map(|i| ((i * 17 + 5) & 0xFF) as u8).collect();
        let mut p = VideoPacketizer::new(1392, true, 20, 2, None);
        let pkts = p
            .packetize_frame(&idr, FrameType::Idr, 90_000, 12_000)
            .unwrap();

        let mut expected_rtp_seq = 0u16;
        let mut expected_spi = 0u32;
        let mut data_count = 0usize;
        let mut max_block = 0u8;

        for pkt in &pkts {
            assert_eq!(pkt.len(), MAX_RTP_HEADER_LEN + 1392);
            let rtp = RtpHeader::parse(pkt).unwrap();
            assert_eq!(rtp.sequence_number, expected_rtp_seq);
            expected_rtp_seq = expected_rtp_seq.wrapping_add(1);

            let nv = NvVideoPacketHeader::parse(&pkt[MAX_RTP_HEADER_LEN..]).unwrap();
            let (ds, si, _) = NvVideoPacketHeader::decode_fec_info(nv.fec_info);
            let (cur_blk, last_blk) =
                NvVideoPacketHeader::decode_multi_fec_blocks(nv.multi_fec_blocks);
            max_block = max_block.max(cur_blk);
            assert!(last_blk >= 2, "250 KiB IDR should span multiple FEC blocks");

            if si < ds {
                assert_eq!(
                    nv.stream_packet_index, expected_spi,
                    "data packet stream_packet_index must remain contiguous across FEC blocks"
                );
                expected_spi += 1;
                data_count += 1;
            }
        }
        assert!(max_block >= 2);
        assert!(data_count > 100);

        // Drop 1 data packet from block 0 and 1 from block 2 -> RS-FEC recovers full IDR
        let lossy: Vec<Vec<u8>> = pkts
            .into_iter()
            .enumerate()
            .filter(|(i, _)| *i != 5 && *i != 120)
            .map(|(_, p)| p)
            .collect();
        let rec = reconstruct_video_frame(&lossy, None).unwrap();
        assert_eq!(rec.annex_b, idr);
    }
}
