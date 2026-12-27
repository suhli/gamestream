//! Lightweight pure-Rust ENet UDP server protocol compatible with `moonlight-common-c`'s ENet client.
//!
//! Zero C FFI dependencies — works identically on Windows, macOS, Linux, and ARMv7 Buildroot.
//! Implements wire-compatible ENet framing: `CONNECT` / `VERIFY_CONNECT`, `ACKNOWLEDGE`,
//! `PING`, `SEND_RELIABLE`, `SEND_UNRELIABLE`, `SEND_UNSEQUENCED`, `DISCONNECT`,
//! `BANDWIDTH_LIMIT`, and `THROTTLE_CONFIGURE`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use bytes::{BufMut, BytesMut};

use crate::ProtocolError;

const MAX_FRAGMENT_TOTAL_LEN: usize = 64 * 1024;
const MAX_FRAGMENT_COUNT: usize = 64;

#[derive(Debug)]
struct FragmentAssembly {
    buf: Vec<u8>,
    received: Vec<bool>,
    remaining: usize,
}

pub const ENET_PROTOCOL_HEADER_FLAG_COMPRESSED: u16 = 1 << 14;
pub const ENET_PROTOCOL_HEADER_FLAG_SENT_TIME: u16 = 1 << 15;
pub const ENET_PROTOCOL_HEADER_SESSION_SHIFT: u16 = 12;
pub const ENET_PROTOCOL_HEADER_SESSION_MASK: u16 = 3 << 12;
pub const ENET_PROTOCOL_MAXIMUM_PEER_ID: u16 = 0x0FFF;

pub const ENET_CMD_FLAG_ACKNOWLEDGE: u8 = 1 << 7;
pub const ENET_CMD_FLAG_UNSEQUENCED: u8 = 1 << 6;
pub const ENET_CMD_MASK: u8 = 0x0F;

pub const CMD_ACKNOWLEDGE: u8 = 1;
pub const CMD_CONNECT: u8 = 2;
pub const CMD_VERIFY_CONNECT: u8 = 3;
pub const CMD_DISCONNECT: u8 = 4;
pub const CMD_PING: u8 = 5;
pub const CMD_SEND_RELIABLE: u8 = 6;
pub const CMD_SEND_UNRELIABLE: u8 = 7;
pub const CMD_SEND_FRAGMENT: u8 = 8;
pub const CMD_SEND_UNSEQUENCED: u8 = 9;
pub const CMD_BANDWIDTH_LIMIT: u8 = 10;
pub const CMD_THROTTLE_CONFIGURE: u8 = 11;

/// Events emitted by [`EnetServer`] when processing an incoming UDP datagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnetEvent {
    Connected {
        addr: SocketAddr,
        connect_data: u32,
        channel_count: u32,
    },
    Packet {
        channel_id: u8,
        payload: Vec<u8>,
    },
    Disconnected {
        reason: u32,
    },
}

/// Active single-peer ENet connection state.
#[derive(Debug)]
#[allow(dead_code)]
struct PeerState {
    addr: SocketAddr,
    remote_peer_id: u16,
    local_peer_id: u16,
    incoming_session_id: u8,
    outgoing_session_id: u8,
    connect_id: u32,
    channel_count: usize,
    mtu: u32,
    outgoing_reliable_seq: Vec<u16>,
    outgoing_unreliable_seq: Vec<u16>,
    incoming_reliable_window: Vec<Option<(u16, u64)>>,
    fragments: HashMap<(u8, u16), FragmentAssembly>,
    last_received: Instant,
    connected: bool,
}

impl PeerState {
    /// Track per-channel incoming ENet reliable sequence numbers with a 64-entry sliding window.
    /// Returns `true` if this sequence number is new, `false` if it is a duplicate retransmit.
    fn mark_incoming_reliable_seq(&mut self, channel_id: u8, seq: u16) -> bool {
        let ch_idx = channel_id as usize;
        if ch_idx >= self.incoming_reliable_window.len() {
            return true;
        }
        match self.incoming_reliable_window[ch_idx] {
            None => {
                self.incoming_reliable_window[ch_idx] = Some((seq, 1u64));
                true
            }
            Some((max_seq, mask)) => {
                // Signed 16-bit modular difference handles u16 wraparound
                let diff = seq.wrapping_sub(max_seq) as i16;
                if diff > 0 {
                    let shift = diff as u32;
                    let new_mask = if shift >= 64 {
                        1u64
                    } else {
                        (mask << shift) | 1u64
                    };
                    self.incoming_reliable_window[ch_idx] = Some((seq, new_mask));
                    true
                } else {
                    let back = (-diff) as u32;
                    if back >= 64 {
                        return false;
                    }
                    let bit = 1u64 << back;
                    if (mask & bit) != 0 {
                        return false;
                    }
                    self.incoming_reliable_window[ch_idx] = Some((max_seq, mask | bit));
                    true
                }
            }
        }
    }
}

/// Outgoing UDP replies and decoded ENet events produced by handling one datagram.
pub type EnetDatagramOutcome = (Vec<(SocketAddr, Vec<u8>)>, Vec<EnetEvent>);

/// Single-client pure-Rust ENet server state machine (sans-I/O for easy unit testing & async driving).
pub struct EnetServer {
    peer: Option<PeerState>,
    peer_timeout: Duration,
    start_instant: Instant,
}

impl EnetServer {
    pub fn new(peer_timeout: Duration) -> Self {
        Self {
            peer: None,
            peer_timeout,
            start_instant: Instant::now(),
        }
    }

    pub fn is_connected(&self) -> bool {
        self.peer.as_ref().map(|p| p.connected).unwrap_or(false)
    }

    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer.as_ref().map(|p| p.addr)
    }

    pub fn reset(&mut self) {
        self.peer = None;
    }

    fn current_enet_time(&self) -> u16 {
        (self.start_instant.elapsed().as_millis() & 0xFFFF) as u16
    }

    /// Check if the active peer has timed out (no packets received within `peer_timeout`).
    pub fn check_timeout(&mut self) -> bool {
        if let Some(peer) = &self.peer {
            if peer.last_received.elapsed() > self.peer_timeout {
                self.peer = None;
                return true;
            }
        }
        false
    }

    /// Process a single incoming UDP datagram from `from`.
    /// Returns `(outgoing_datagrams_to_send, decoded_events)`.
    pub fn handle_datagram(
        &mut self,
        from: SocketAddr,
        datagram: &[u8],
    ) -> Result<EnetDatagramOutcome, ProtocolError> {
        if datagram.len() < 2 {
            return Err(ProtocolError::MalformedPacket(
                "ENet datagram too short".into(),
            ));
        }

        let header_word = u16::from_be_bytes([datagram[0], datagram[1]]);
        let has_sent_time = (header_word & ENET_PROTOCOL_HEADER_FLAG_SENT_TIME) != 0;
        let peer_id = header_word & ENET_PROTOCOL_MAXIMUM_PEER_ID;
        let session_id = ((header_word & ENET_PROTOCOL_HEADER_SESSION_MASK)
            >> ENET_PROTOCOL_HEADER_SESSION_SHIFT) as u8;

        let (sent_time, mut offset) = if has_sent_time {
            if datagram.len() < 4 {
                return Err(ProtocolError::MalformedPacket(
                    "ENet datagram missing sent_time".into(),
                ));
            }
            (u16::from_be_bytes([datagram[2], datagram[3]]), 4usize)
        } else {
            (0u16, 2usize)
        };

        let mut replies = Vec::new();
        let mut events = Vec::new();
        let mut acks_to_send: Vec<(u8, u16, u16)> = Vec::new();

        while offset + 4 <= datagram.len() {
            let cmd_byte = datagram[offset];
            let cmd = cmd_byte & ENET_CMD_MASK;
            let needs_ack = (cmd_byte & ENET_CMD_FLAG_ACKNOWLEDGE) != 0;
            let channel_id = datagram[offset + 1];
            let reliable_seq = u16::from_be_bytes([datagram[offset + 2], datagram[offset + 3]]);
            offset += 4;

            if needs_ack && cmd != CMD_CONNECT {
                acks_to_send.push((channel_id, reliable_seq, sent_time));
            }

            match cmd {
                CMD_ACKNOWLEDGE => {
                    if offset + 4 > datagram.len() {
                        break;
                    }
                    offset += 4;
                    if let Some(peer) = &mut self.peer {
                        if peer.addr == from {
                            peer.last_received = Instant::now();
                            peer.connected = true;
                        }
                    }
                }
                CMD_CONNECT => {
                    // ENetProtocolConnect body = 44 bytes after 4B command header
                    if offset + 44 > datagram.len() {
                        return Err(ProtocolError::MalformedPacket(
                            "ENet CONNECT truncated".into(),
                        ));
                    }
                    let outgoing_peer_id =
                        u16::from_be_bytes([datagram[offset], datagram[offset + 1]]);
                    let incoming_session = datagram[offset + 2];
                    let outgoing_session = datagram[offset + 3];
                    let mtu = u32::from_be_bytes([
                        datagram[offset + 4],
                        datagram[offset + 5],
                        datagram[offset + 6],
                        datagram[offset + 7],
                    ])
                    .clamp(576, 4096);
                    let window_size = u32::from_be_bytes([
                        datagram[offset + 8],
                        datagram[offset + 9],
                        datagram[offset + 10],
                        datagram[offset + 11],
                    ]);
                    let channel_count = u32::from_be_bytes([
                        datagram[offset + 12],
                        datagram[offset + 13],
                        datagram[offset + 14],
                        datagram[offset + 15],
                    ])
                    .clamp(1, 32);
                    let incoming_bw = u32::from_be_bytes([
                        datagram[offset + 16],
                        datagram[offset + 17],
                        datagram[offset + 18],
                        datagram[offset + 19],
                    ]);
                    let outgoing_bw = u32::from_be_bytes([
                        datagram[offset + 20],
                        datagram[offset + 21],
                        datagram[offset + 22],
                        datagram[offset + 23],
                    ]);
                    let throttle_interval = u32::from_be_bytes([
                        datagram[offset + 24],
                        datagram[offset + 25],
                        datagram[offset + 26],
                        datagram[offset + 27],
                    ]);
                    let throttle_accel = u32::from_be_bytes([
                        datagram[offset + 28],
                        datagram[offset + 29],
                        datagram[offset + 30],
                        datagram[offset + 31],
                    ]);
                    let throttle_decel = u32::from_be_bytes([
                        datagram[offset + 32],
                        datagram[offset + 33],
                        datagram[offset + 34],
                        datagram[offset + 35],
                    ]);
                    let connect_id = u32::from_be_bytes([
                        datagram[offset + 36],
                        datagram[offset + 37],
                        datagram[offset + 38],
                        datagram[offset + 39],
                    ]);
                    let connect_data = u32::from_be_bytes([
                        datagram[offset + 40],
                        datagram[offset + 41],
                        datagram[offset + 42],
                        datagram[offset + 43],
                    ]);
                    offset += 44;

                    let local_peer_id = 0u16;
                    let ch_n = channel_count as usize;
                    let next_in_sess = incoming_session.wrapping_add(1) & 0x03;
                    let next_out_sess = outgoing_session.wrapping_add(1) & 0x03;

                    self.peer = Some(PeerState {
                        addr: from,
                        remote_peer_id: outgoing_peer_id,
                        local_peer_id,
                        incoming_session_id: next_in_sess,
                        outgoing_session_id: next_out_sess,
                        connect_id,
                        channel_count: ch_n,
                        mtu,
                        outgoing_reliable_seq: vec![1; ch_n],
                        outgoing_unreliable_seq: vec![0; ch_n],
                        incoming_reliable_window: vec![None; ch_n],
                        fragments: HashMap::new(),
                        last_received: Instant::now(),
                        connected: true,
                    });

                    // Build VERIFY_CONNECT packet (with ACKNOWLEDGE flag)
                    let mut pkt = BytesMut::with_capacity(64);
                    let hdr = ENET_PROTOCOL_HEADER_FLAG_SENT_TIME
                        | ((next_out_sess as u16) << ENET_PROTOCOL_HEADER_SESSION_SHIFT)
                        | (outgoing_peer_id & ENET_PROTOCOL_MAXIMUM_PEER_ID);
                    pkt.put_u16(hdr);
                    pkt.put_u16(self.current_enet_time());
                    // Command header
                    pkt.put_u8(CMD_VERIFY_CONNECT | ENET_CMD_FLAG_ACKNOWLEDGE);
                    pkt.put_u8(0xFF); // channel = 0xFF (control)
                    pkt.put_u16(1); // reliable sequence number 1
                                    // ENetProtocolVerifyConnect body (40 bytes)
                    pkt.put_u16(local_peer_id);
                    pkt.put_u8(next_in_sess);
                    pkt.put_u8(next_out_sess);
                    pkt.put_u32(mtu);
                    pkt.put_u32(window_size.max(32768));
                    pkt.put_u32(channel_count);
                    pkt.put_u32(incoming_bw);
                    pkt.put_u32(outgoing_bw);
                    pkt.put_u32(throttle_interval);
                    pkt.put_u32(throttle_accel);
                    pkt.put_u32(throttle_decel);
                    pkt.put_u32(connect_id);

                    replies.push((from, pkt.to_vec()));
                    events.push(EnetEvent::Connected {
                        addr: from,
                        connect_data,
                        channel_count,
                    });
                }
                CMD_PING => {
                    if let Some(peer) = &mut self.peer {
                        if peer.addr == from {
                            peer.last_received = Instant::now();
                        }
                    }
                }
                CMD_DISCONNECT => {
                    let reason = if offset + 4 <= datagram.len() {
                        let r = u32::from_be_bytes([
                            datagram[offset],
                            datagram[offset + 1],
                            datagram[offset + 2],
                            datagram[offset + 3],
                        ]);
                        offset += 4;
                        r
                    } else {
                        0
                    };
                    if self.peer.as_ref().map(|p| p.addr == from).unwrap_or(false) {
                        self.peer = None;
                        events.push(EnetEvent::Disconnected { reason });
                    }
                }
                CMD_SEND_RELIABLE => {
                    if offset + 2 > datagram.len() {
                        return Err(ProtocolError::MalformedPacket(
                            "ENet SEND_RELIABLE length truncated".into(),
                        ));
                    }
                    let data_len =
                        u16::from_be_bytes([datagram[offset], datagram[offset + 1]]) as usize;
                    offset += 2;
                    if offset + data_len > datagram.len() {
                        return Err(ProtocolError::MalformedPacket(
                            "ENet SEND_RELIABLE payload truncated".into(),
                        ));
                    }
                    let payload = datagram[offset..offset + data_len].to_vec();
                    offset += data_len;
                    if let Some(peer) = &mut self.peer {
                        if peer.addr == from {
                            peer.last_received = Instant::now();
                            if peer.mark_incoming_reliable_seq(channel_id, reliable_seq) {
                                events.push(EnetEvent::Packet {
                                    channel_id,
                                    payload,
                                });
                            }
                        }
                    }
                }
                CMD_SEND_FRAGMENT => {
                    // ENetProtocolSendFragment body = 20 bytes after 4B command header
                    if offset + 20 > datagram.len() {
                        return Err(ProtocolError::MalformedPacket(
                            "ENet SEND_FRAGMENT header truncated".into(),
                        ));
                    }
                    let start_seq = u16::from_be_bytes([datagram[offset], datagram[offset + 1]]);
                    let data_len =
                        u16::from_be_bytes([datagram[offset + 2], datagram[offset + 3]]) as usize;
                    let frag_count = u32::from_be_bytes([
                        datagram[offset + 4],
                        datagram[offset + 5],
                        datagram[offset + 6],
                        datagram[offset + 7],
                    ]) as usize;
                    let frag_num = u32::from_be_bytes([
                        datagram[offset + 8],
                        datagram[offset + 9],
                        datagram[offset + 10],
                        datagram[offset + 11],
                    ]) as usize;
                    let total_len = u32::from_be_bytes([
                        datagram[offset + 12],
                        datagram[offset + 13],
                        datagram[offset + 14],
                        datagram[offset + 15],
                    ]) as usize;
                    let frag_offset = u32::from_be_bytes([
                        datagram[offset + 16],
                        datagram[offset + 17],
                        datagram[offset + 18],
                        datagram[offset + 19],
                    ]) as usize;
                    offset += 20;
                    if offset + data_len > datagram.len() {
                        return Err(ProtocolError::MalformedPacket(
                            "ENet SEND_FRAGMENT payload truncated".into(),
                        ));
                    }
                    let frag_data = &datagram[offset..offset + data_len];
                    offset += data_len;

                    if frag_count == 0
                        || frag_count > MAX_FRAGMENT_COUNT
                        || frag_num >= frag_count
                        || total_len == 0
                        || total_len > MAX_FRAGMENT_TOTAL_LEN
                        || frag_offset.saturating_add(data_len) > total_len
                    {
                        return Err(ProtocolError::MalformedPacket(
                            "ENet SEND_FRAGMENT invalid bounds".into(),
                        ));
                    }

                    if let Some(peer) = &mut self.peer {
                        if peer.addr == from {
                            peer.last_received = Instant::now();
                            if peer.fragments.len() >= 16
                                && !peer.fragments.contains_key(&(channel_id, start_seq))
                            {
                                peer.fragments.clear();
                            }
                            let key = (channel_id, start_seq);
                            let entry =
                                peer.fragments
                                    .entry(key)
                                    .or_insert_with(|| FragmentAssembly {
                                        buf: vec![0u8; total_len],
                                        received: vec![false; frag_count],
                                        remaining: frag_count,
                                    });
                            if entry.buf.len() == total_len
                                && entry.received.len() == frag_count
                                && !entry.received[frag_num]
                            {
                                entry.buf[frag_offset..frag_offset + data_len]
                                    .copy_from_slice(frag_data);
                                entry.received[frag_num] = true;
                                entry.remaining -= 1;
                            }
                            let done = entry.remaining == 0;
                            if done {
                                if let Some(asm) = peer.fragments.remove(&key) {
                                    events.push(EnetEvent::Packet {
                                        channel_id,
                                        payload: asm.buf,
                                    });
                                }
                            }
                        }
                    }
                }
                CMD_SEND_UNRELIABLE => {
                    if offset + 4 > datagram.len() {
                        return Err(ProtocolError::MalformedPacket(
                            "ENet SEND_UNRELIABLE header truncated".into(),
                        ));
                    }
                    let _unrel_seq = u16::from_be_bytes([datagram[offset], datagram[offset + 1]]);
                    let data_len =
                        u16::from_be_bytes([datagram[offset + 2], datagram[offset + 3]]) as usize;
                    offset += 4;
                    if offset + data_len > datagram.len() {
                        return Err(ProtocolError::MalformedPacket(
                            "ENet SEND_UNRELIABLE payload truncated".into(),
                        ));
                    }
                    let payload = datagram[offset..offset + data_len].to_vec();
                    offset += data_len;
                    if let Some(peer) = &mut self.peer {
                        if peer.addr == from {
                            peer.last_received = Instant::now();
                            // Unreliable packets carry the channel's last reliable sequence number
                            // (constant across bursts of gamepad/input updates) and must NEVER be
                            // filtered or recorded in `incoming_reliable_window`.
                            events.push(EnetEvent::Packet {
                                channel_id,
                                payload,
                            });
                        }
                    }
                }
                CMD_SEND_UNSEQUENCED => {
                    if offset + 4 > datagram.len() {
                        return Err(ProtocolError::MalformedPacket(
                            "ENet SEND_UNSEQUENCED header truncated".into(),
                        ));
                    }
                    let _group = u16::from_be_bytes([datagram[offset], datagram[offset + 1]]);
                    let data_len =
                        u16::from_be_bytes([datagram[offset + 2], datagram[offset + 3]]) as usize;
                    offset += 4;
                    if offset + data_len > datagram.len() {
                        return Err(ProtocolError::MalformedPacket(
                            "ENet SEND_UNSEQUENCED payload truncated".into(),
                        ));
                    }
                    let payload = datagram[offset..offset + data_len].to_vec();
                    offset += data_len;
                    if let Some(peer) = &mut self.peer {
                        if peer.addr == from {
                            peer.last_received = Instant::now();
                            // Unsequenced packets carry a constant reliable_seq (typically 0 or last
                            // reliable seq) and must NEVER be filtered by reliable seq tracking.
                            events.push(EnetEvent::Packet {
                                channel_id,
                                payload,
                            });
                        }
                    }
                }
                CMD_BANDWIDTH_LIMIT => {
                    if offset + 8 > datagram.len() {
                        break;
                    }
                    offset += 8;
                }
                CMD_THROTTLE_CONFIGURE => {
                    if offset + 12 > datagram.len() {
                        break;
                    }
                    offset += 12;
                }
                _ => {
                    // Stop parsing unknown/unsupported trailing commands cleanly
                    let _ = (peer_id, session_id);
                    break;
                }
            }
        }

        // Send coalesced ACK datagram if any reliable commands were received
        if !acks_to_send.is_empty() {
            if let Some(peer) = &self.peer {
                if peer.addr == from {
                    let mut ack_pkt = BytesMut::with_capacity(4 + acks_to_send.len() * 8);
                    let hdr = ((peer.outgoing_session_id as u16)
                        << ENET_PROTOCOL_HEADER_SESSION_SHIFT)
                        | (peer.remote_peer_id & ENET_PROTOCOL_MAXIMUM_PEER_ID);
                    ack_pkt.put_u16(hdr);
                    for (ch, seq, st) in acks_to_send {
                        ack_pkt.put_u8(CMD_ACKNOWLEDGE);
                        ack_pkt.put_u8(ch);
                        ack_pkt.put_u16(seq);
                        ack_pkt.put_u16(seq);
                        ack_pkt.put_u16(st);
                    }
                    replies.push((from, ack_pkt.to_vec()));
                }
            }
        }

        Ok((replies, events))
    }

    /// Encode a reliable ENet packet from host to the connected peer.
    pub fn build_reliable_packet(
        &mut self,
        channel_id: u8,
        payload: &[u8],
    ) -> Option<(SocketAddr, Vec<u8>)> {
        let now_t = self.current_enet_time();
        let peer = self.peer.as_mut()?;
        let ch_idx = (channel_id as usize).min(peer.channel_count.saturating_sub(1));
        let seq = peer.outgoing_reliable_seq[ch_idx];
        peer.outgoing_reliable_seq[ch_idx] = seq.wrapping_add(1);

        let mut pkt = BytesMut::with_capacity(12 + payload.len());
        let hdr = ENET_PROTOCOL_HEADER_FLAG_SENT_TIME
            | ((peer.outgoing_session_id as u16) << ENET_PROTOCOL_HEADER_SESSION_SHIFT)
            | (peer.remote_peer_id & ENET_PROTOCOL_MAXIMUM_PEER_ID);
        pkt.put_u16(hdr);
        pkt.put_u16(now_t);
        pkt.put_u8(CMD_SEND_RELIABLE | ENET_CMD_FLAG_ACKNOWLEDGE);
        pkt.put_u8(channel_id);
        pkt.put_u16(seq);
        pkt.put_u16(payload.len() as u16);
        pkt.put_slice(payload);

        Some((peer.addr, pkt.to_vec()))
    }

    /// Build a client `CONNECT` datagram (helper for tests).
    pub fn build_client_connect_datagram(connect_data: u32, channel_count: u32) -> Vec<u8> {
        let mut pkt = BytesMut::with_capacity(52);
        pkt.put_u16(ENET_PROTOCOL_HEADER_FLAG_SENT_TIME | ENET_PROTOCOL_MAXIMUM_PEER_ID);
        pkt.put_u16(0); // sent_time
        pkt.put_u8(CMD_CONNECT | ENET_CMD_FLAG_ACKNOWLEDGE);
        pkt.put_u8(0xFF);
        pkt.put_u16(1);
        pkt.put_u16(0); // outgoingPeerID
        pkt.put_u8(0); // incomingSessionID
        pkt.put_u8(0); // outgoingSessionID
        pkt.put_u32(1400); // mtu
        pkt.put_u32(32768); // windowSize
        pkt.put_u32(channel_count);
        pkt.put_u32(0); // incomingBandwidth
        pkt.put_u32(0); // outgoingBandwidth
        pkt.put_u32(5000); // throttleInterval
        pkt.put_u32(2); // throttleAccel
        pkt.put_u32(2); // throttleDecel
        pkt.put_u32(0xDEAD_BEEF); // connectID
        pkt.put_u32(connect_data);
        pkt.to_vec()
    }

    /// Build a client `SEND_RELIABLE` datagram (helper for tests).
    pub fn build_client_reliable_datagram(channel_id: u8, seq: u16, payload: &[u8]) -> Vec<u8> {
        let mut pkt = BytesMut::with_capacity(12 + payload.len());
        pkt.put_u16(ENET_PROTOCOL_HEADER_FLAG_SENT_TIME); // peer_id=0
        pkt.put_u16(10); // sent_time
        pkt.put_u8(CMD_SEND_RELIABLE | ENET_CMD_FLAG_ACKNOWLEDGE);
        pkt.put_u8(channel_id);
        pkt.put_u16(seq);
        pkt.put_u16(payload.len() as u16);
        pkt.put_slice(payload);
        pkt.to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enet_connect_reliable_and_disconnect_flow() {
        let mut srv = EnetServer::new(Duration::from_secs(10));
        let client: SocketAddr = "127.0.0.1:54321".parse().unwrap();

        let conn_pkt = EnetServer::build_client_connect_datagram(0x1234_5678, 4);
        let (replies, events) = srv.handle_datagram(client, &conn_pkt).unwrap();
        assert_eq!(replies.len(), 1);
        assert!(srv.is_connected());
        assert_eq!(
            events,
            vec![EnetEvent::Connected {
                addr: client,
                connect_data: 0x1234_5678,
                channel_count: 4,
            }]
        );

        let rel_pkt = EnetServer::build_client_reliable_datagram(0, 2, b"hello-ctrl");
        let (replies2, events2) = srv.handle_datagram(client, &rel_pkt).unwrap();
        assert_eq!(replies2.len(), 1); // ACK
        assert_eq!(
            events2,
            vec![EnetEvent::Packet {
                channel_id: 0,
                payload: b"hello-ctrl".to_vec(),
            }]
        );

        let host_pkt = srv.build_reliable_packet(0, b"rumble").unwrap();
        assert_eq!(host_pkt.0, client);
        assert!(host_pkt.1.len() > 10);
    }

    #[test]
    fn enet_reassembles_fragmented_reliable_packet() {
        let mut srv = EnetServer::new(Duration::from_secs(10));
        let client: SocketAddr = "127.0.0.1:54322".parse().unwrap();

        let conn_pkt = EnetServer::build_client_connect_datagram(0, 1);
        srv.handle_datagram(client, &conn_pkt).unwrap();

        let full = b"ANNOUNCE streamid=control/13/0 RTSP/1.0\r\nCSeq: 5\r\n\r\n";
        let mid = full.len() / 2;

        let build_frag = |seq: u16, frag_num: u32, offset: u32, slice: &[u8]| {
            let mut pkt = BytesMut::with_capacity(32 + slice.len());
            pkt.put_u16(ENET_PROTOCOL_HEADER_FLAG_SENT_TIME);
            pkt.put_u16(20);
            pkt.put_u8(CMD_SEND_FRAGMENT | ENET_CMD_FLAG_ACKNOWLEDGE);
            pkt.put_u8(0);
            pkt.put_u16(seq);
            pkt.put_u16(1); // start_seq
            pkt.put_u16(slice.len() as u16);
            pkt.put_u32(2); // frag_count
            pkt.put_u32(frag_num);
            pkt.put_u32(full.len() as u32);
            pkt.put_u32(offset);
            pkt.put_slice(slice);
            pkt.to_vec()
        };

        let (r1, e1) = srv
            .handle_datagram(client, &build_frag(1, 0, 0, &full[..mid]))
            .unwrap();
        assert_eq!(r1.len(), 1); // ACK
        assert!(e1.is_empty());

        let (r2, e2) = srv
            .handle_datagram(client, &build_frag(2, 1, mid as u32, &full[mid..]))
            .unwrap();
        assert_eq!(r2.len(), 1); // ACK
        assert_eq!(
            e2,
            vec![EnetEvent::Packet {
                channel_id: 0,
                payload: full.to_vec(),
            }]
        );
    }

    #[test]
    fn enet_delivers_burst_unreliable_and_unsequenced_without_reliable_seq_drops() {
        let mut srv = EnetServer::new(Duration::from_secs(10));
        let client: SocketAddr = "127.0.0.1:54323".parse().unwrap();

        let conn_pkt = EnetServer::build_client_connect_datagram(0, 1);
        srv.handle_datagram(client, &conn_pkt).unwrap();

        // Simulate Moonlight gamepad burst: multiple SEND_UNSEQUENCED and SEND_UNRELIABLE
        // packets carrying the SAME reliable_seq (0 or 1). None may be dropped as duplicates,
        // and a subsequent SEND_RELIABLE with reliable_seq=1 must still be accepted.
        let build_unseq = |unseq_group: u16, reliable_seq: u16, data: &[u8]| {
            let mut pkt = BytesMut::with_capacity(12 + data.len());
            pkt.put_u16(ENET_PROTOCOL_HEADER_FLAG_SENT_TIME);
            pkt.put_u16(30);
            pkt.put_u8(CMD_SEND_UNSEQUENCED | ENET_CMD_FLAG_UNSEQUENCED);
            pkt.put_u8(1); // channel 1
            pkt.put_u16(reliable_seq);
            pkt.put_u16(unseq_group);
            pkt.put_u16(data.len() as u16);
            pkt.put_slice(data);
            pkt.to_vec()
        };
        let build_unrel = |unrel_seq: u16, reliable_seq: u16, data: &[u8]| {
            let mut pkt = BytesMut::with_capacity(12 + data.len());
            pkt.put_u16(ENET_PROTOCOL_HEADER_FLAG_SENT_TIME);
            pkt.put_u16(31);
            pkt.put_u8(CMD_SEND_UNRELIABLE);
            pkt.put_u8(1); // channel 1
            pkt.put_u16(reliable_seq);
            pkt.put_u16(unrel_seq);
            pkt.put_u16(data.len() as u16);
            pkt.put_slice(data);
            pkt.to_vec()
        };

        let (_, ev1) = srv
            .handle_datagram(client, &build_unseq(1, 0, b"stick-left"))
            .unwrap();
        let (_, ev2) = srv
            .handle_datagram(client, &build_unseq(2, 0, b"stick-center"))
            .unwrap();
        let (_, ev3) = srv
            .handle_datagram(client, &build_unrel(1, 1, b"btn-a-down"))
            .unwrap();
        let (_, ev4) = srv
            .handle_datagram(client, &build_unrel(2, 1, b"btn-a-up"))
            .unwrap();

        assert_eq!(ev1.len(), 1);
        assert_eq!(ev2.len(), 1);
        assert_eq!(ev3.len(), 1);
        assert_eq!(ev4.len(), 1);

        // Reliable packet with seq=1 on channel 1 must NOT have been polluted by unreliable seq=1
        let mut rel = BytesMut::with_capacity(16);
        rel.put_u16(ENET_PROTOCOL_HEADER_FLAG_SENT_TIME);
        rel.put_u16(32);
        rel.put_u8(CMD_SEND_RELIABLE | ENET_CMD_FLAG_ACKNOWLEDGE);
        rel.put_u8(1);
        rel.put_u16(1);
        rel.put_u16(4);
        rel.put_slice(b"ping");
        let (acks, ev5) = srv.handle_datagram(client, &rel).unwrap();
        assert_eq!(acks.len(), 1);
        assert_eq!(ev5.len(), 1);
    }
}
