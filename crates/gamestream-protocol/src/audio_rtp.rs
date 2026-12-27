//! GameStream Audio RTP (`pt=97`), AES-128-CBC encryption (`SS_ENC_AUDIO`), and
//! RS(4, 2) Audio Forward Error Correction (`pt=127`, `AUDIO_FEC_HEADER`).

use bytes::{BufMut, BytesMut};

use crate::crypto::{aes_128_cbc_decrypt, aes_128_cbc_encrypt, audio_cbc_iv};
use crate::fec::ReedSolomonCodec;
use crate::video_rtp::{RtpHeader, RTP_HEADER_LEN};
use crate::ProtocolError;

pub const AUDIO_RTP_PAYLOAD_TYPE: u8 = 97; // 0x61
pub const AUDIO_FEC_PAYLOAD_TYPE: u8 = 127; // 0x7F (Moonlight RTP_PAYLOAD_TYPE_AUDIO_FEC)
pub const AUDIO_FEC_DATA_SHARDS: usize = 4;
pub const AUDIO_FEC_PARITY_SHARDS: usize = 2;
pub const AUDIO_FEC_HEADER_LEN: usize = 12;

/// 12-byte `AUDIO_FEC_HEADER` following the 12-byte RTP header in `pt=0xC7` packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFecHeader {
    pub fec_shard_index: u8,
    pub payload_type: u8,
    pub base_sequence_number: u16,
    pub base_timestamp: u32,
    pub ssrc: u32,
}

impl AudioFecHeader {
    pub fn write_to(&self, out: &mut BytesMut) {
        out.put_u8(self.fec_shard_index);
        out.put_u8(self.payload_type);
        out.put_u16(self.base_sequence_number);
        out.put_u32(self.base_timestamp);
        out.put_u32(self.ssrc);
    }

    pub fn parse(buf: &[u8]) -> Result<Self, ProtocolError> {
        if buf.len() < AUDIO_FEC_HEADER_LEN {
            return Err(ProtocolError::MalformedPacket(
                "AUDIO_FEC_HEADER too short".into(),
            ));
        }
        Ok(Self {
            fec_shard_index: buf[0],
            payload_type: buf[1],
            base_sequence_number: u16::from_be_bytes([buf[2], buf[3]]),
            base_timestamp: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
            ssrc: u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
        })
    }
}

/// Stateful GameStream audio packetizer producing RTP Opus packets and RS(4, 2) FEC parity packets.
pub struct AudioPacketizer {
    encryption: Option<([u8; 16], i32)>,
    fec_enabled: bool,
    rs: ReedSolomonCodec,
    seq: u16,
    ssrc: u32,
    block_base_seq: u16,
    block_base_ts: u32,
    block_payloads: Vec<Vec<u8>>,
}

impl AudioPacketizer {
    pub fn new(encryption: Option<([u8; 16], i32)>, fec_enabled: bool) -> Self {
        Self {
            encryption,
            fec_enabled,
            rs: ReedSolomonCodec::new(AUDIO_FEC_DATA_SHARDS, AUDIO_FEC_PARITY_SHARDS)
                .expect("RS(4,2) is valid"),
            seq: 0,
            ssrc: 0x1122_3344,
            block_base_seq: 0,
            block_base_ts: 0,
            block_payloads: Vec::with_capacity(AUDIO_FEC_DATA_SHARDS),
        }
    }

    pub fn ssrc(&self) -> u32 {
        self.ssrc
    }

    /// Packetize one Opus audio frame into 1 RTP data packet (+ 2 FEC parity packets every 4 frames).
    pub fn packetize_opus(
        &mut self,
        opus_packet: &[u8],
        rtp_timestamp_48khz: u32,
    ) -> Result<Vec<Vec<u8>>, ProtocolError> {
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);

        let payload = if let Some((key, rikeyid)) = &self.encryption {
            let iv = audio_cbc_iv(*rikeyid, seq);
            aes_128_cbc_encrypt(key, &iv, opus_packet)
        } else {
            opus_packet.to_vec()
        };

        let mut out = Vec::with_capacity(3);
        let mut data_pkt = BytesMut::with_capacity(RTP_HEADER_LEN + payload.len());
        let rtp = RtpHeader {
            header: 0x80,
            packet_type: AUDIO_RTP_PAYLOAD_TYPE,
            sequence_number: seq,
            timestamp: rtp_timestamp_48khz,
            ssrc: self.ssrc,
        };
        rtp.write_to(&mut data_pkt);
        data_pkt.put_slice(&payload);
        out.push(data_pkt.to_vec());

        if self.fec_enabled {
            if self.block_payloads.is_empty() {
                self.block_base_seq = seq;
                self.block_base_ts = rtp_timestamp_48khz;
            }
            self.block_payloads.push(payload);

            if self.block_payloads.len() == AUDIO_FEC_DATA_SHARDS {
                let max_len = self
                    .block_payloads
                    .iter()
                    .map(|p| p.len())
                    .max()
                    .unwrap_or(0);
                if max_len > 0 {
                    let padded: Vec<Vec<u8>> = self
                        .block_payloads
                        .iter()
                        .map(|p| {
                            let mut v = Vec::with_capacity(max_len);
                            v.extend_from_slice(p);
                            v.resize(max_len, 0);
                            v
                        })
                        .collect();
                    let refs: Vec<&[u8]> = padded.iter().map(|v| v.as_slice()).collect();
                    let mut parity = vec![Vec::new(); AUDIO_FEC_PARITY_SHARDS];
                    self.rs.encode(&refs, &mut parity)?;

                    for (idx, p_bytes) in parity.into_iter().enumerate() {
                        let mut fec_pkt = BytesMut::with_capacity(
                            RTP_HEADER_LEN + AUDIO_FEC_HEADER_LEN + p_bytes.len(),
                        );
                        let fec_rtp = RtpHeader {
                            header: 0x80,
                            packet_type: AUDIO_FEC_PAYLOAD_TYPE,
                            sequence_number: self.block_base_seq.wrapping_add(idx as u16),
                            timestamp: self.block_base_ts,
                            ssrc: self.ssrc,
                        };
                        fec_rtp.write_to(&mut fec_pkt);
                        let fec_hdr = AudioFecHeader {
                            fec_shard_index: idx as u8,
                            payload_type: AUDIO_RTP_PAYLOAD_TYPE,
                            base_sequence_number: self.block_base_seq,
                            base_timestamp: self.block_base_ts,
                            ssrc: self.ssrc,
                        };
                        fec_hdr.write_to(&mut fec_pkt);
                        fec_pkt.put_slice(&p_bytes);
                        out.push(fec_pkt.to_vec());
                    }
                }
                self.block_payloads.clear();
            }
        }

        Ok(out)
    }
}

/// Recover a 4-packet audio block from received data + FEC parity packets (for tests & verification).
pub fn recover_audio_block(
    packets: &[Vec<u8>],
    base_seq: u16,
    encryption: Option<(&[u8; 16], i32)>,
) -> Result<Vec<Vec<u8>>, ProtocolError> {
    let rs = ReedSolomonCodec::new(AUDIO_FEC_DATA_SHARDS, AUDIO_FEC_PARITY_SHARDS)?;
    let mut shards: Vec<Option<Vec<u8>>> =
        vec![None; AUDIO_FEC_DATA_SHARDS + AUDIO_FEC_PARITY_SHARDS];
    let mut shard_len = 0usize;

    for pkt in packets {
        let rtp = RtpHeader::parse(pkt)?;
        if rtp.packet_type == AUDIO_RTP_PAYLOAD_TYPE {
            let rel = rtp.sequence_number.wrapping_sub(base_seq) as usize;
            if rel < AUDIO_FEC_DATA_SHARDS {
                let payload = pkt[RTP_HEADER_LEN..].to_vec();
                shard_len = shard_len.max(payload.len());
                shards[rel] = Some(payload);
            }
        } else if rtp.packet_type == AUDIO_FEC_PAYLOAD_TYPE {
            let hdr = AudioFecHeader::parse(&pkt[RTP_HEADER_LEN..])?;
            let idx = AUDIO_FEC_DATA_SHARDS + hdr.fec_shard_index as usize;
            if hdr.base_sequence_number == base_seq && idx < shards.len() {
                let payload = pkt[RTP_HEADER_LEN + AUDIO_FEC_HEADER_LEN..].to_vec();
                shard_len = shard_len.max(payload.len());
                shards[idx] = Some(payload);
            }
        }
    }

    for s in shards.iter_mut().flatten() {
        if s.len() < shard_len {
            s.resize(shard_len, 0);
        }
    }

    rs.reconstruct(&mut shards)?;

    let mut out = Vec::with_capacity(AUDIO_FEC_DATA_SHARDS);
    for (i, slot) in shards.iter().enumerate().take(AUDIO_FEC_DATA_SHARDS) {
        let raw = slot
            .as_ref()
            .ok_or_else(|| ProtocolError::Fec(format!("missing audio shard {i}")))?;
        if let Some((key, rikeyid)) = encryption {
            let iv = audio_cbc_iv(rikeyid, base_seq.wrapping_add(i as u16));
            let dec = aes_128_cbc_decrypt(key, &iv, raw)?;
            out.push(dec);
        } else {
            out.push(raw.clone());
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_encryption_and_rs42_fec_recovery() {
        let key = [0x33u8; 16];
        let rikeyid = 12345;
        let mut p = AudioPacketizer::new(Some((key, rikeyid)), true);

        let frames = [
            vec![0xEC, 0x10, 0x20, 0x30, 0x40, 0x50],
            vec![0xEC, 0x11, 0x21, 0x31, 0x41, 0x51],
            vec![0xEC, 0x12, 0x22, 0x32, 0x42, 0x52],
            vec![0xEC, 0x13, 0x23, 0x33, 0x43, 0x53],
        ];

        let mut all_pkts = Vec::new();
        for (i, frame) in frames.iter().enumerate() {
            let pkts = p.packetize_opus(frame, (i as u32) * 240).unwrap();
            all_pkts.extend(pkts);
        }
        assert_eq!(all_pkts.len(), 6); // 4 data + 2 FEC parity

        // Drop 2 data packets (index 0 and index 2) -> recover using the 2 parity packets
        let received = vec![
            all_pkts[1].clone(),
            all_pkts[3].clone(),
            all_pkts[4].clone(),
            all_pkts[5].clone(),
        ];
        let recovered = recover_audio_block(&received, 0, Some((&key, rikeyid))).unwrap();
        for i in 0..4 {
            assert_eq!(recovered[i], frames[i]);
        }
    }
}
