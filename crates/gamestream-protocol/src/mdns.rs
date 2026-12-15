//! Minimal zero-dependency RFC 6762 / DNS-SD mDNS wire encoder & query matcher
//! for `_nvstream._tcp.local.` discovery by Moonlight clients.

use std::net::Ipv4Addr;

pub const MDNS_MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
pub const MDNS_PORT: u16 = 5353;
pub const NVSTREAM_SERVICE: &str = "_nvstream._tcp.local";

const TYPE_A: u16 = 1;
const TYPE_PTR: u16 = 12;
const TYPE_TXT: u16 = 16;
const TYPE_SRV: u16 = 33;
const TYPE_ANY: u16 = 255;
const CLASS_IN: u16 = 1;
const CLASS_IN_CACHE_FLUSH: u16 = 0x8001;

/// Configuration for advertising this GameStream host via mDNS.
#[derive(Debug, Clone)]
pub struct MdnsServiceInfo {
    pub instance_name: String,
    pub host_label: String,
    pub ipv4: Ipv4Addr,
    pub http_port: u16,
    pub ttl_secs: u32,
}

impl MdnsServiceInfo {
    pub fn instance_fqdn(&self) -> String {
        format!(
            "{}.{}",
            sanitize_label(&self.instance_name),
            NVSTREAM_SERVICE
        )
    }

    pub fn host_fqdn(&self) -> String {
        format!("{}.local", sanitize_label(&self.host_label))
    }
}

fn sanitize_label(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(63)
        .collect();
    if cleaned.is_empty() {
        "gamestream".to_string()
    } else {
        cleaned
    }
}

/// Build an unsolicited or response mDNS packet advertising `_nvstream._tcp.local.`
/// (PTR + SRV + TXT + A records). Pass `ttl_override = Some(0)` for goodbye packets on shutdown.
pub fn build_announcement_packet(info: &MdnsServiceInfo, ttl_override: Option<u32>) -> Vec<u8> {
    let ttl = ttl_override.unwrap_or(info.ttl_secs);
    let mut pkt = Vec::with_capacity(256);

    // DNS Header: ID=0, Flags=0x8400 (Response, Authoritative), QD=0, AN=4, NS=0, AR=0
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&0x8400u16.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&4u16.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());

    let instance_fqdn = info.instance_fqdn();
    let host_fqdn = info.host_fqdn();

    // 1. PTR: _nvstream._tcp.local -> <instance>._nvstream._tcp.local
    let mut ptr_rdata = Vec::new();
    encode_name(&mut ptr_rdata, &instance_fqdn);
    write_rr(
        &mut pkt,
        NVSTREAM_SERVICE,
        TYPE_PTR,
        CLASS_IN,
        ttl,
        &ptr_rdata,
    );

    // 2. SRV: <instance>._nvstream._tcp.local -> priority=0, weight=0, port, target=<host>.local
    let mut srv_rdata = Vec::new();
    srv_rdata.extend_from_slice(&0u16.to_be_bytes());
    srv_rdata.extend_from_slice(&0u16.to_be_bytes());
    srv_rdata.extend_from_slice(&info.http_port.to_be_bytes());
    encode_name(&mut srv_rdata, &host_fqdn);
    write_rr(
        &mut pkt,
        &instance_fqdn,
        TYPE_SRV,
        CLASS_IN_CACHE_FLUSH,
        ttl,
        &srv_rdata,
    );

    // 3. TXT: empty TXT record (standard Sunshine/GameStream behavior: single 0-length string)
    write_rr(
        &mut pkt,
        &instance_fqdn,
        TYPE_TXT,
        CLASS_IN_CACHE_FLUSH,
        ttl,
        &[0x00],
    );

    // 4. A: <host>.local -> IPv4
    write_rr(
        &mut pkt,
        &host_fqdn,
        TYPE_A,
        CLASS_IN_CACHE_FLUSH,
        ttl,
        &info.ipv4.octets(),
    );

    pkt
}

/// Inspect an incoming mDNS UDP payload and return `true` if it queries for
/// `_nvstream._tcp.local.`, our instance name, or our host A record.
pub fn is_matching_query(packet: &[u8], info: &MdnsServiceInfo) -> bool {
    if packet.len() < 12 {
        return false;
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    // QR bit (0x8000) == 0 means Query
    if (flags & 0x8000) != 0 {
        return false;
    }
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]);
    if qdcount == 0 {
        return false;
    }

    let instance_fqdn = info.instance_fqdn().to_ascii_lowercase();
    let host_fqdn = info.host_fqdn().to_ascii_lowercase();

    let mut offset = 12usize;
    for _ in 0..qdcount {
        let Some((name, next_off)) = decode_name(packet, offset) else {
            return false;
        };
        if next_off + 4 > packet.len() {
            return false;
        }
        let qtype = u16::from_be_bytes([packet[next_off], packet[next_off + 1]]);
        offset = next_off + 4;

        let lower = name.to_ascii_lowercase();
        if (lower == NVSTREAM_SERVICE && matches!(qtype, TYPE_PTR | TYPE_ANY))
            || (lower == instance_fqdn && matches!(qtype, TYPE_SRV | TYPE_TXT | TYPE_ANY))
            || (lower == host_fqdn && matches!(qtype, TYPE_A | TYPE_ANY))
        {
            return true;
        }
    }
    false
}

/// Build an mDNS query packet for `_nvstream._tcp.local.` (used in tests).
pub fn build_service_query_packet() -> Vec<u8> {
    let mut pkt = Vec::with_capacity(64);
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes()); // standard query
    pkt.extend_from_slice(&1u16.to_be_bytes()); // 1 question
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    encode_name(&mut pkt, NVSTREAM_SERVICE);
    pkt.extend_from_slice(&TYPE_PTR.to_be_bytes());
    pkt.extend_from_slice(&CLASS_IN.to_be_bytes());
    pkt
}

fn write_rr(out: &mut Vec<u8>, name: &str, rr_type: u16, rr_class: u16, ttl: u32, rdata: &[u8]) {
    encode_name(out, name);
    out.extend_from_slice(&rr_type.to_be_bytes());
    out.extend_from_slice(&rr_class.to_be_bytes());
    out.extend_from_slice(&ttl.to_be_bytes());
    out.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
    out.extend_from_slice(rdata);
}

fn encode_name(out: &mut Vec<u8>, name: &str) {
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() {
            continue;
        }
        let bytes = label.as_bytes();
        let len = bytes.len().min(63);
        out.push(len as u8);
        out.extend_from_slice(&bytes[..len]);
    }
    out.push(0);
}

fn decode_name(packet: &[u8], mut offset: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut jumped = false;
    let mut return_offset = offset;
    let mut steps = 0usize;

    loop {
        if offset >= packet.len() || steps > 64 {
            return None;
        }
        steps += 1;
        let len = packet[offset];
        if len == 0 {
            if !jumped {
                return_offset = offset + 1;
            }
            break;
        }
        if (len & 0xC0) == 0xC0 {
            if offset + 1 >= packet.len() {
                return None;
            }
            let ptr = (((len & 0x3F) as usize) << 8) | (packet[offset + 1] as usize);
            if !jumped {
                return_offset = offset + 2;
                jumped = true;
            }
            offset = ptr;
            continue;
        }
        let l = len as usize;
        if offset + 1 + l > packet.len() {
            return None;
        }
        let label = std::str::from_utf8(&packet[offset + 1..offset + 1 + l]).ok()?;
        labels.push(label.to_string());
        offset += 1 + l;
    }

    Some((labels.join("."), return_offset))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mdns_query_matching_and_announcement() {
        let info = MdnsServiceInfo {
            instance_name: "PicoKVM".into(),
            host_label: "picokvm".into(),
            ipv4: Ipv4Addr::new(192, 168, 1, 88),
            http_port: 47989,
            ttl_secs: 120,
        };
        let query = build_service_query_packet();
        assert!(is_matching_query(&query, &info));

        let resp = build_announcement_packet(&info, None);
        // Response has QR=1, so must not match as query
        assert!(!is_matching_query(&resp, &info));
        assert_eq!(u16::from_be_bytes([resp[6], resp[7]]), 4); // 4 answers
        assert!(resp.windows(4).any(|w| w == [192, 168, 1, 88]));
    }
}
