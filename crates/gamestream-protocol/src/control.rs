//! GameStream Gen 7 Control Stream & Control V2 (`SS_ENC_CONTROL_V2`) encryption,
//! control command decoding, and gamepad/keyboard/mouse input packet parsing.

use bytes::{BufMut, BytesMut};
use input_core::{
    GamepadButtons, GamepadState, InputEvent, KeyboardEvent, MouseEvent, RumbleCommand,
};

use crate::crypto::{aes_128_gcm_decrypt, aes_128_gcm_encrypt, gcm_stream_iv};
use crate::ProtocolError;

/// Control V2 encrypted packet envelope magic (`encryptedHeaderType`).
pub const CTRL_ENCRYPTED_HEADER_TYPE: u16 = 0x0001;
pub const CTRL_ENCRYPTED_HEADER_LEN: usize = 24; // type(2) + length(2) + seq(4) + tag(16)
pub const CTRL_PLAIN_HEADER_LEN: usize = 4; // type(2) + length(2)

/// Gen 7 / Sunshine Control Packet Types (`PTYPE_*` in `moonlight-common-c/src/ControlStream.c`).
pub mod ptype {
    pub const TERMINATION: u16 = 0x0100;
    pub const RUMBLE_DATA: u16 = 0x010B;
    pub const PERIODIC_PING: u16 = 0x0200;
    pub const LOSS_STATS: u16 = 0x0201;
    pub const INPUT_DATA: u16 = 0x0206;
    pub const INVALIDATE_REF_FRAMES: u16 = 0x0301;
    pub const IDR_FRAME: u16 = 0x0302;
    pub const START_A: u16 = 0x0305;
    pub const START_B: u16 = 0x0307;
}

/// Magic values inside `PTYPE_INPUT_DATA` payloads (`moonlight-common-c/src/Input.h`).
pub mod input_magic {
    pub const KEY_DOWN: u32 = 0x0000_0003;
    pub const KEY_UP: u32 = 0x0000_0004;
    pub const ABS_MOUSE_MOVE: u32 = 0x0000_0005;
    pub const REL_MOUSE_MOVE: u32 = 0x0000_0007;
    pub const MOUSE_BUTTON_DOWN: u32 = 0x0000_0008;
    pub const MOUSE_BUTTON_UP: u32 = 0x0000_0009;
    pub const SCROLL: u32 = 0x0000_000A;
    pub const MULTI_CONTROLLER: u32 = 0x0000_000C;
    pub const HSCROLL: u32 = 0x5500_0001;
}

/// Decoded control channel message from a Moonlight client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMessage {
    StartA,
    StartB,
    PeriodicPing,
    IdrFrameRequest,
    InvalidateRefFrames {
        first_frame: u64,
        last_frame: u64,
    },
    LossStats {
        packets_lost: u32,
        last_good_frame: u32,
    },
    Input(InputEvent),
    Unknown {
        packet_type: u16,
        payload_len: usize,
    },
}

/// Stateful Control Stream codec handling `SS_ENC_CONTROL_V2` encryption, anti-replay,
/// and controller connect/disconnect edge tracking (Phase 1: single controller index 0).
pub struct ControlCodec {
    encryption_key: Option<[u8; 16]>,
    max_incoming_seq: Option<u32>,
    replay_window: u64,
    last_gamepad_seq: Option<u32>,
    outgoing_seq: u32,
    active_gamepad_mask: u16,
}

impl ControlCodec {
    pub fn new(encryption_key: Option<[u8; 16]>) -> Self {
        Self {
            encryption_key,
            max_incoming_seq: None,
            replay_window: 0,
            last_gamepad_seq: None,
            outgoing_seq: 0,
            active_gamepad_mask: 0,
        }
    }

    fn check_replay_window(&self, seq: u32) -> bool {
        let Some(max_seq) = self.max_incoming_seq else {
            return true;
        };
        if seq > max_seq {
            return true;
        }
        let diff = max_seq - seq;
        if diff >= 64 {
            return false;
        }
        (self.replay_window & (1u64 << diff)) == 0
    }

    fn record_replay_window(&mut self, seq: u32) {
        match self.max_incoming_seq {
            None => {
                self.max_incoming_seq = Some(seq);
                self.replay_window = 1u64;
            }
            Some(max_seq) if seq > max_seq => {
                let shift = seq - max_seq;
                self.replay_window = if shift >= 64 {
                    1u64
                } else {
                    (self.replay_window << shift) | 1u64
                };
                self.max_incoming_seq = Some(seq);
            }
            Some(max_seq) => {
                let diff = max_seq - seq;
                if diff < 64 {
                    self.replay_window |= 1u64 << diff;
                }
            }
        }
    }

    pub fn active_gamepad_mask(&self) -> u16 {
        self.active_gamepad_mask
    }

    pub fn reset_gamepads(&mut self) {
        self.active_gamepad_mask = 0;
        self.last_gamepad_seq = None;
    }

    /// Decode an incoming ENet control payload (decrypting AES-128-GCM if encrypted)
    /// into one or more [`ControlMessage`] items (e.g., connect event + gamepad state).
    pub fn decode_client_packet(
        &mut self,
        data: &[u8],
    ) -> Result<Vec<ControlMessage>, ProtocolError> {
        if data.len() < CTRL_PLAIN_HEADER_LEN {
            return Err(ProtocolError::MalformedPacket(
                "control packet shorter than 4-byte header".into(),
            ));
        }

        let first_u16 = u16::from_le_bytes([data[0], data[1]]);
        let (plaintext, packet_seq): (Vec<u8>, Option<u32>) =
            if first_u16 == CTRL_ENCRYPTED_HEADER_TYPE {
                let key = self.encryption_key.as_ref().ok_or_else(|| {
                    ProtocolError::Crypto("received encrypted control packet without key".into())
                })?;
                if data.len() < CTRL_ENCRYPTED_HEADER_LEN {
                    return Err(ProtocolError::MalformedPacket(
                        "encrypted control packet truncated".into(),
                    ));
                }
                let declared_len = u16::from_le_bytes([data[2], data[3]]) as usize;
                if 4 + declared_len > data.len() || declared_len < 20 {
                    return Err(ProtocolError::MalformedPacket(
                        "encrypted control packet invalid length".into(),
                    ));
                }
                let seq = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                if !self.check_replay_window(seq) {
                    return Err(ProtocolError::ReplayDetected(seq));
                }
                let mut tag = [0u8; 16];
                tag.copy_from_slice(&data[8..24]);
                let ct = &data[24..4 + declared_len];
                let iv = gcm_stream_iv(seq, b'C', b'C');
                let pt = aes_128_gcm_decrypt(key, &iv, ct, &tag)?;
                self.record_replay_window(seq);
                (pt, Some(seq))
            } else if self.encryption_key.is_some() {
                return Err(ProtocolError::Crypto(
                    "plaintext control packet rejected when SS_ENC_CONTROL_V2 is active".into(),
                ));
            } else {
                (data.to_vec(), None)
            };

        self.parse_plaintext_control(&plaintext, packet_seq)
    }

    fn parse_plaintext_control(
        &mut self,
        pt: &[u8],
        packet_seq: Option<u32>,
    ) -> Result<Vec<ControlMessage>, ProtocolError> {
        if pt.len() < CTRL_PLAIN_HEADER_LEN {
            return Err(ProtocolError::MalformedPacket(
                "plaintext control packet too short".into(),
            ));
        }
        let packet_type = u16::from_le_bytes([pt[0], pt[1]]);
        let payload_len = u16::from_le_bytes([pt[2], pt[3]]) as usize;
        let payload_end = (4 + payload_len).min(pt.len());
        let payload = &pt[4..payload_end];

        let msgs = match packet_type {
            ptype::START_A => vec![ControlMessage::StartA],
            ptype::START_B => vec![ControlMessage::StartB],
            ptype::PERIODIC_PING => vec![ControlMessage::PeriodicPing],
            ptype::IDR_FRAME => vec![ControlMessage::IdrFrameRequest],
            ptype::INVALIDATE_REF_FRAMES => {
                if payload.len() >= 16 {
                    let first_frame = u64::from_le_bytes(payload[0..8].try_into().unwrap());
                    let last_frame = u64::from_le_bytes(payload[8..16].try_into().unwrap());
                    vec![ControlMessage::InvalidateRefFrames {
                        first_frame,
                        last_frame,
                    }]
                } else {
                    vec![ControlMessage::IdrFrameRequest]
                }
            }
            ptype::LOSS_STATS => {
                let packets_lost = if payload.len() >= 4 {
                    u32::from_le_bytes(payload[0..4].try_into().unwrap())
                } else {
                    0
                };
                let last_good_frame = if payload.len() >= 20 {
                    u32::from_le_bytes(payload[16..20].try_into().unwrap())
                } else {
                    0
                };
                vec![ControlMessage::LossStats {
                    packets_lost,
                    last_good_frame,
                }]
            }
            ptype::INPUT_DATA => self.parse_input_payload(payload, packet_seq)?,
            other => vec![ControlMessage::Unknown {
                packet_type: other,
                payload_len: payload.len(),
            }],
        };
        Ok(msgs)
    }

    fn parse_input_payload(
        &mut self,
        payload: &[u8],
        packet_seq: Option<u32>,
    ) -> Result<Vec<ControlMessage>, ProtocolError> {
        if payload.len() < 8 {
            return Err(ProtocolError::MalformedPacket(
                "input packet shorter than 8 bytes".into(),
            ));
        }
        // First 4 bytes = big-endian packet size, next 4 bytes = little-endian input magic
        let _declared_size = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
        let magic = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
        let body = &payload[8..];

        match magic {
            input_magic::MULTI_CONTROLLER => {
                // Layout after magic (offset 8):
                // [0..2] headerB (0x001A)
                // [2..4] controllerNumber (u16 LE)
                // [4..6] activeGamepadMask (u16 LE)
                // [6..8] midB (0x0014)
                // [8..10] buttonFlags (u16 LE)
                // [10] leftTrigger (u8)
                // [11] rightTrigger (u8)
                // [12..14] leftStickX (i16 LE)
                // [14..16] leftStickY (i16 LE)
                // [16..18] rightStickX (i16 LE)
                // [18..20] rightStickY (i16 LE)
                // [20..22] tailA
                // [22..24] buttonFlags2 (u16 LE, optional extended Sunshine flags)
                if body.len() < 20 {
                    return Err(ProtocolError::MalformedPacket(
                        "MULTI_CONTROLLER packet truncated".into(),
                    ));
                }
                let controller_num = u16::from_le_bytes([body[2], body[3]]);
                let active_mask = u16::from_le_bytes([body[4], body[5]]);
                let btns_lo = u16::from_le_bytes([body[8], body[9]]) as u32;
                let left_trigger = body[10];
                let right_trigger = body[11];
                let left_stick_x = i16::from_le_bytes([body[12], body[13]]);
                let left_stick_y = i16::from_le_bytes([body[14], body[15]]);
                let right_stick_x = i16::from_le_bytes([body[16], body[17]]);
                let right_stick_y = i16::from_le_bytes([body[18], body[19]]);
                let btns_hi = if body.len() >= 24 {
                    (u16::from_le_bytes([body[22], body[23]]) as u32) << 16
                } else {
                    0
                };

                // Drop out-of-order stale gamepad packets arriving over unreliable UDP so an
                // older stick-deflected packet can never overwrite a newer stick-centered release.
                if let Some(seq) = packet_seq {
                    if let Some(prev_seq) = self.last_gamepad_seq {
                        if (seq.wrapping_sub(prev_seq) as i32) <= 0 {
                            return Ok(Vec::new());
                        }
                    }
                    self.last_gamepad_seq = Some(seq);
                }

                let mut events = Vec::new();
                let prev_mask = self.active_gamepad_mask;
                self.active_gamepad_mask = active_mask;

                // Track connect/disconnect edge for controller 0 (Phase 1 single gamepad)
                let was_conn0 = (prev_mask & 1) != 0;
                let is_conn0 = (active_mask & 1) != 0;
                if !was_conn0 && is_conn0 {
                    events.push(ControlMessage::Input(InputEvent::GamepadConnected {
                        controller_index: 0,
                    }));
                } else if was_conn0 && !is_conn0 {
                    events.push(ControlMessage::Input(InputEvent::GamepadDisconnected {
                        controller_index: 0,
                    }));
                }

                // Phase 1 actively dispatches controller index 0
                if controller_num == 0 {
                    let state = if is_conn0 {
                        GamepadState {
                            controller_index: 0,
                            connected: true,
                            buttons: GamepadButtons(btns_lo | btns_hi),
                            left_trigger,
                            right_trigger,
                            left_stick_x,
                            left_stick_y,
                            right_stick_x,
                            right_stick_y,
                        }
                    } else {
                        GamepadState::neutral(0, false)
                    };
                    events.push(ControlMessage::Input(InputEvent::GamepadState(state)));
                }
                Ok(events)
            }
            input_magic::KEY_DOWN | input_magic::KEY_UP => {
                if body.len() < 5 {
                    return Err(ProtocolError::MalformedPacket(
                        "KEYBOARD packet truncated".into(),
                    ));
                }
                let key_code = u16::from_le_bytes([body[1], body[2]]);
                let modifiers = body[3];
                Ok(vec![ControlMessage::Input(InputEvent::Keyboard(
                    KeyboardEvent {
                        key_code,
                        modifiers,
                        pressed: magic == input_magic::KEY_DOWN,
                    },
                ))])
            }
            input_magic::REL_MOUSE_MOVE => {
                if body.len() < 4 {
                    return Err(ProtocolError::MalformedPacket("REL_MOUSE truncated".into()));
                }
                let dx = i16::from_be_bytes([body[0], body[1]]);
                let dy = i16::from_be_bytes([body[2], body[3]]);
                Ok(vec![ControlMessage::Input(InputEvent::Mouse(
                    MouseEvent::RelativeMove { dx, dy },
                ))])
            }
            input_magic::ABS_MOUSE_MOVE => {
                if body.len() < 10 {
                    return Err(ProtocolError::MalformedPacket("ABS_MOUSE truncated".into()));
                }
                let x = i16::from_be_bytes([body[0], body[1]]);
                let y = i16::from_be_bytes([body[2], body[3]]);
                let width = i16::from_be_bytes([body[6], body[7]]);
                let height = i16::from_be_bytes([body[8], body[9]]);
                Ok(vec![ControlMessage::Input(InputEvent::Mouse(
                    MouseEvent::AbsoluteMove {
                        x,
                        y,
                        width,
                        height,
                    },
                ))])
            }
            input_magic::MOUSE_BUTTON_DOWN | input_magic::MOUSE_BUTTON_UP => {
                if body.is_empty() {
                    return Err(ProtocolError::MalformedPacket(
                        "MOUSE_BUTTON truncated".into(),
                    ));
                }
                Ok(vec![ControlMessage::Input(InputEvent::Mouse(
                    MouseEvent::Button {
                        button: body[0],
                        pressed: magic == input_magic::MOUSE_BUTTON_DOWN,
                    },
                ))])
            }
            input_magic::SCROLL | input_magic::HSCROLL => {
                if body.len() < 2 {
                    return Err(ProtocolError::MalformedPacket("SCROLL truncated".into()));
                }
                let clicks = i16::from_be_bytes([body[0], body[1]]);
                let ev = if magic == input_magic::SCROLL {
                    MouseEvent::Scroll { clicks }
                } else {
                    MouseEvent::HorizontalScroll { clicks }
                };
                Ok(vec![ControlMessage::Input(InputEvent::Mouse(ev))])
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Encode a host-to-client control message (encrypting with `SS_ENC_CONTROL_V2` when enabled).
    pub fn encode_host_packet(
        &mut self,
        packet_type: u16,
        payload: &[u8],
    ) -> Result<Vec<u8>, ProtocolError> {
        let mut plain = BytesMut::with_capacity(CTRL_PLAIN_HEADER_LEN + payload.len());
        plain.put_u16_le(packet_type);
        plain.put_u16_le(payload.len() as u16);
        plain.put_slice(payload);

        if let Some(key) = &self.encryption_key {
            let seq = self.outgoing_seq;
            self.outgoing_seq = self.outgoing_seq.wrapping_add(1);
            let iv = gcm_stream_iv(seq, b'H', b'C');
            let (ct, tag) = aes_128_gcm_encrypt(key, &iv, &plain)?;
            let mut out = BytesMut::with_capacity(CTRL_ENCRYPTED_HEADER_LEN + ct.len());
            out.put_u16_le(CTRL_ENCRYPTED_HEADER_TYPE);
            out.put_u16_le((4 + 16 + ct.len()) as u16);
            out.put_u32_le(seq);
            out.put_slice(&tag);
            out.put_slice(&ct);
            Ok(out.to_vec())
        } else {
            Ok(plain.to_vec())
        }
    }

    /// Encode a reserved `PTYPE_RUMBLE_DATA` command from host to client.
    pub fn encode_rumble(&mut self, rumble: &RumbleCommand) -> Result<Vec<u8>, ProtocolError> {
        let mut payload = BytesMut::with_capacity(10);
        payload.put_u32_le(0); // reserved
        payload.put_u16_le(rumble.controller_index);
        payload.put_u16_le(rumble.low_frequency_motor);
        payload.put_u16_le(rumble.high_frequency_motor);
        self.encode_host_packet(ptype::RUMBLE_DATA, &payload)
    }

    /// Encode a host-initiated session termination packet (`PTYPE_TERMINATION`).
    pub fn encode_termination(&mut self, error_code: u32) -> Result<Vec<u8>, ProtocolError> {
        self.encode_host_packet(ptype::TERMINATION, &error_code.to_be_bytes())
    }

    /// Helper for building a client-side encrypted or plaintext control packet (used in tests).
    pub fn build_client_packet(
        encryption_key: Option<&[u8; 16]>,
        seq: u32,
        packet_type: u16,
        payload: &[u8],
    ) -> Result<Vec<u8>, ProtocolError> {
        let mut plain = BytesMut::with_capacity(CTRL_PLAIN_HEADER_LEN + payload.len());
        plain.put_u16_le(packet_type);
        plain.put_u16_le(payload.len() as u16);
        plain.put_slice(payload);

        if let Some(key) = encryption_key {
            let iv = gcm_stream_iv(seq, b'C', b'C');
            let (ct, tag) = aes_128_gcm_encrypt(key, &iv, &plain)?;
            let mut out = BytesMut::with_capacity(CTRL_ENCRYPTED_HEADER_LEN + ct.len());
            out.put_u16_le(CTRL_ENCRYPTED_HEADER_TYPE);
            out.put_u16_le((4 + 16 + ct.len()) as u16);
            out.put_u32_le(seq);
            out.put_slice(&tag);
            out.put_slice(&ct);
            Ok(out.to_vec())
        } else {
            Ok(plain.to_vec())
        }
    }

    /// Helper for building a wire-format `NV_MULTI_CONTROLLER_PACKET` body (for tests).
    pub fn build_multi_controller_input_payload(state: &GamepadState, active_mask: u16) -> Vec<u8> {
        let mut buf = BytesMut::with_capacity(34);
        buf.put_u32(30); // BE size
        buf.put_u32_le(input_magic::MULTI_CONTROLLER);
        buf.put_u16_le(0x001A);
        buf.put_u16_le(state.controller_index as u16);
        buf.put_u16_le(active_mask);
        buf.put_u16_le(0x0014);
        buf.put_u16_le((state.buttons.0 & 0xFFFF) as u16);
        buf.put_u8(state.left_trigger);
        buf.put_u8(state.right_trigger);
        buf.put_i16_le(state.left_stick_x);
        buf.put_i16_le(state.left_stick_y);
        buf.put_i16_le(state.right_stick_x);
        buf.put_i16_le(state.right_stick_y);
        buf.put_u16_le(0x009C);
        buf.put_u16_le(((state.buttons.0 >> 16) & 0xFFFF) as u16);
        buf.put_u16_le(0x0055);
        buf.to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_v2_encrypted_gamepad_and_replay_protection() {
        let key = [0x77u8; 16];
        let mut codec = ControlCodec::new(Some(key));

        let pad = GamepadState {
            controller_index: 0,
            connected: true,
            buttons: GamepadButtons(
                GamepadButtons::A | GamepadButtons::DPAD_RIGHT | GamepadButtons::MISC,
            ),
            left_trigger: 120,
            right_trigger: 255,
            left_stick_x: -12000,
            left_stick_y: 24000,
            right_stick_x: 32000,
            right_stick_y: -32000,
        };
        let input_payload = ControlCodec::build_multi_controller_input_payload(&pad, 0x0001);
        let pkt =
            ControlCodec::build_client_packet(Some(&key), 1, ptype::INPUT_DATA, &input_payload)
                .unwrap();

        let msgs = codec.decode_client_packet(&pkt).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(
            msgs[0],
            ControlMessage::Input(InputEvent::GamepadConnected {
                controller_index: 0
            })
        );
        assert_eq!(
            msgs[1],
            ControlMessage::Input(InputEvent::GamepadState(pad))
        );

        // Replaying seq=1 must be rejected
        assert!(matches!(
            codec.decode_client_packet(&pkt),
            Err(ProtocolError::ReplayDetected(1))
        ));

        // Disconnect controller 0 (active_mask = 0)
        let disc_payload = ControlCodec::build_multi_controller_input_payload(
            &GamepadState::neutral(0, false),
            0x0000,
        );
        let pkt2 =
            ControlCodec::build_client_packet(Some(&key), 2, ptype::INPUT_DATA, &disc_payload)
                .unwrap();
        let msgs2 = codec.decode_client_packet(&pkt2).unwrap();
        assert_eq!(
            msgs2[0],
            ControlMessage::Input(InputEvent::GamepadDisconnected {
                controller_index: 0
            })
        );
        assert_eq!(
            msgs2[1],
            ControlMessage::Input(InputEvent::GamepadState(GamepadState::neutral(0, false)))
        );

        // IDR frame request
        let idr_pkt =
            ControlCodec::build_client_packet(Some(&key), 3, ptype::IDR_FRAME, &[]).unwrap();
        assert_eq!(
            codec.decode_client_packet(&idr_pkt).unwrap(),
            vec![ControlMessage::IdrFrameRequest]
        );
    }

    #[test]
    fn rejects_plaintext_when_encryption_required() {
        let key = [0x99u8; 16];
        let mut codec = ControlCodec::new(Some(key));
        let plain = ControlCodec::build_client_packet(None, 0, ptype::PERIODIC_PING, &[]).unwrap();
        assert!(codec.decode_client_packet(&plain).is_err());
    }
}
