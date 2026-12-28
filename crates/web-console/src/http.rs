//! Lightweight HTTP/1.1, SSE, RFC 6455 WebSocket, and CIDR access control primitives.
//!
//! Built directly on `tokio`, `httparse`, and `ring` with zero extra third-party crates to keep
//! binary size and RAM usage minimal on single-core RV1106 / 256MB targets.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use ring::digest;
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const MAX_HEADER_BYTES: usize = 32 * 1024;
const MAX_BODY_BYTES: usize = 256 * 1024;
const MAX_WS_INCOMING_FRAME: usize = 64 * 1024;

/// Parsed HTTP/1.1 request.
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    pub peer_addr: SocketAddr,
    pub local_addr: SocketAddr,
    pub is_tls: bool,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    pub fn cookie(&self, name: &str) -> Option<String> {
        let cookie_hdr = self.header("cookie")?;
        for part in cookie_hdr.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == name {
                    return Some(v.trim().to_string());
                }
            }
        }
        None
    }

    pub fn is_websocket_upgrade(&self) -> bool {
        let upgrade = self
            .header("upgrade")
            .map(|v| v.eq_ignore_ascii_case("websocket"))
            .unwrap_or(false);
        let conn = self
            .header("connection")
            .map(|v| v.to_ascii_lowercase().contains("upgrade"))
            .unwrap_or(false);
        upgrade && conn && self.header("sec-websocket-key").is_some()
    }

    pub fn is_from_tailscale_cgnat(&self) -> bool {
        match normalize_ip(self.peer_addr.ip()) {
            IpAddr::V4(v4) => {
                let [a, b, _, _] = v4.octets();
                a == 100 && (64..=127).contains(&b)
            }
            IpAddr::V6(v6) => {
                // Tailscale IPv6 ULA prefix fd7a:115c:a1e0::/48
                let seg = v6.segments();
                seg[0] == 0xfd7a && seg[1] == 0x115c && seg[2] == 0xa1e0
            }
        }
    }
}

/// HTTP/1.1 response with hardened default security headers.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub reason: &'static str,
    pub content_type: &'static str,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn new(
        status: u16,
        reason: &'static str,
        content_type: &'static str,
        body: Vec<u8>,
    ) -> Self {
        Self {
            status,
            reason,
            content_type,
            headers: Vec::new(),
            body,
        }
    }

    pub fn set_header(&mut self, name: &str, value: &str) {
        if let Some((_, existing)) = self
            .headers
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
        {
            *existing = value.to_string();
        } else {
            self.headers.push((name.to_string(), value.to_string()));
        }
    }

    pub fn add_header(&mut self, name: &str, value: &str) {
        self.headers.push((name.to_string(), value.to_string()));
    }

    pub fn json_ok<T: Serialize>(value: &T) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        let mut resp = Self::new(200, "OK", "application/json; charset=utf-8", body);
        resp.set_header("Cache-Control", "no-store");
        resp
    }

    pub fn json_status<T: Serialize>(status: u16, reason: &'static str, value: &T) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        let mut resp = Self::new(status, reason, "application/json; charset=utf-8", body);
        resp.set_header("Cache-Control", "no-store");
        resp
    }

    pub fn error_json(status: u16, code: &str, message: impl Into<String>) -> Self {
        let reason = status_reason(status);
        let payload = serde_json::json!({
            "error": {
                "code": code,
                "message": message.into(),
            }
        });
        Self::json_status(status, reason, &payload)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut hdr = format!(
            "HTTP/1.1 {} {}\r\n\
             Content-Type: {}\r\n\
             X-Content-Type-Options: nosniff\r\n\
             X-Frame-Options: DENY\r\n\
             Referrer-Policy: same-origin\r\n\
             Content-Security-Policy: default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; media-src 'self' blob:; connect-src 'self' ws: wss:; frame-ancestors 'none'\r\n",
            self.status, self.reason, self.content_type
        );
        let mut has_content_len = false;
        for (k, v) in &self.headers {
            if k.eq_ignore_ascii_case("content-length") {
                has_content_len = true;
            }
            // Prevent CRLF header injection
            let clean_k = k.replace(['\r', '\n'], "");
            let clean_v = v.replace(['\r', '\n'], "");
            hdr.push_str(&format!("{clean_k}: {clean_v}\r\n"));
        }
        if !has_content_len {
            hdr.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        }
        hdr.push_str("Connection: close\r\n\r\n");

        let mut out = hdr.into_bytes();
        out.extend_from_slice(&self.body);
        out
    }
}

pub fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Unknown",
    }
}

/// Read and parse an HTTP/1.1 request from an async stream with strict size and timeout bounds.
pub async fn read_http_request<S: AsyncRead + Unpin>(
    stream: &mut S,
    peer_addr: SocketAddr,
    local_addr: SocketAddr,
    is_tls: bool,
) -> Result<HttpRequest, String> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let header_end;

    loop {
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut tmp))
            .await
            .map_err(|_| "HTTP read timeout".to_string())?
            .map_err(|e| format!("HTTP read error: {e}"))?;
        if n == 0 {
            return Err("EOF before complete HTTP headers".into());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err("HTTP headers exceed 32 KiB limit".into());
        }
    }

    let mut raw_headers = [httparse::EMPTY_HEADER; 64];
    let mut parsed = httparse::Request::new(&mut raw_headers);
    let status = parsed
        .parse(&buf[..header_end])
        .map_err(|e| format!("HTTP parse error: {e}"))?;
    if !status.is_complete() {
        return Err("incomplete HTTP request header".into());
    }

    let method = parsed.method.unwrap_or("GET").to_ascii_uppercase();
    let raw_path = parsed.path.unwrap_or("/");
    let (path, query) = match raw_path.split_once('?') {
        Some((p, q)) => (p.to_string(), parse_query(q)),
        None => (raw_path.to_string(), HashMap::new()),
    };

    let mut headers = HashMap::new();
    for h in parsed.headers.iter() {
        if let Ok(val) = std::str::from_utf8(h.value) {
            let key = h.name.to_ascii_lowercase();
            let val_trimmed = val.trim();
            headers
                .entry(key)
                .and_modify(|existing: &mut String| {
                    existing.push_str(", ");
                    existing.push_str(val_trimmed);
                })
                .or_insert_with(|| val_trimmed.to_string());
        }
    }

    let content_len = headers
        .get("content-length")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    if content_len > MAX_BODY_BYTES {
        return Err("HTTP body exceeds 256 KiB limit".into());
    }

    while buf.len() < header_end + content_len {
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut tmp))
            .await
            .map_err(|_| "HTTP body read timeout".to_string())?
            .map_err(|e| format!("HTTP body read error: {e}"))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }

    let body = buf[header_end..(header_end + content_len).min(buf.len())].to_vec();

    Ok(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
        peer_addr,
        local_addr,
        is_tls,
    })
}

pub fn parse_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(val) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
            {
                out.push(val);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Write Server-Sent Events (SSE) response headers and stream events.
pub async fn send_sse_headers<S: AsyncWrite + Unpin>(stream: &mut S) -> Result<(), String> {
    let hdr = "HTTP/1.1 200 OK\r\n\
               Content-Type: text/event-stream; charset=utf-8\r\n\
               Cache-Control: no-cache, no-store\r\n\
               Connection: keep-alive\r\n\
               X-Accel-Buffering: no\r\n\
               X-Content-Type-Options: nosniff\r\n\r\n";
    tokio::time::timeout(Duration::from_secs(5), stream.write_all(hdr.as_bytes()))
        .await
        .map_err(|_| "SSE header write timeout".to_string())?
        .map_err(|e| format!("SSE header write error: {e}"))?;
    let _ = stream.flush().await;
    Ok(())
}

pub async fn send_sse_event<S: AsyncWrite + Unpin>(
    stream: &mut S,
    event: &str,
    json_data: &str,
) -> Result<(), String> {
    let mut msg = String::with_capacity(event.len() + json_data.len() + 24);
    msg.push_str("event: ");
    msg.push_str(event);
    msg.push('\n');
    for line in json_data.lines() {
        msg.push_str("data: ");
        msg.push_str(line);
        msg.push('\n');
    }
    msg.push('\n');
    tokio::time::timeout(Duration::from_secs(5), stream.write_all(msg.as_bytes()))
        .await
        .map_err(|_| "SSE write timeout".to_string())?
        .map_err(|e| format!("SSE write error: {e}"))?;
    let _ = stream.flush().await;
    Ok(())
}

pub async fn send_sse_keepalive<S: AsyncWrite + Unpin>(stream: &mut S) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(5), stream.write_all(b": keepalive\n\n"))
        .await
        .map_err(|_| "SSE keepalive timeout".to_string())?
        .map_err(|e| format!("SSE keepalive error: {e}"))?;
    let _ = stream.flush().await;
    Ok(())
}

// ============================================================================
// RFC 6455 WebSocket support (zero external dependencies)
// ============================================================================

const WS_MAGIC_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

pub fn compute_ws_accept_key(client_key: &str) -> String {
    let mut ctx = digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY);
    ctx.update(client_key.trim().as_bytes());
    ctx.update(WS_MAGIC_GUID.as_bytes());
    let hash = ctx.finish();
    base64_encode(hash.as_ref())
}

pub async fn upgrade_websocket<S: AsyncWrite + Unpin>(
    stream: &mut S,
    req: &HttpRequest,
) -> Result<(), String> {
    let key = req
        .header("sec-websocket-key")
        .ok_or_else(|| "missing Sec-WebSocket-Key".to_string())?;
    let accept = compute_ws_accept_key(key);
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    tokio::time::timeout(Duration::from_secs(5), stream.write_all(resp.as_bytes()))
        .await
        .map_err(|_| "WS upgrade timeout".to_string())?
        .map_err(|e| format!("WS upgrade write error: {e}"))?;
    let _ = stream.flush().await;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsMessage {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close,
}

pub async fn ws_write_frame<S: AsyncWrite + Unpin>(
    stream: &mut S,
    opcode: u8,
    payload: &[u8],
) -> Result<(), String> {
    let mut hdr = Vec::with_capacity(10);
    hdr.push(0x80 | (opcode & 0x0F)); // FIN=1
    let len = payload.len();
    if len < 126 {
        hdr.push(len as u8);
    } else if len <= u16::MAX as usize {
        hdr.push(126);
        hdr.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        hdr.push(127);
        hdr.extend_from_slice(&(len as u64).to_be_bytes());
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        stream.write_all(&hdr).await?;
        stream.write_all(payload).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| "WS write timeout".to_string())?
    .map_err(|e| format!("WS write error: {e}"))
}

pub async fn ws_read_message<S: AsyncRead + Unpin>(stream: &mut S) -> Result<WsMessage, String> {
    let mut h2 = [0u8; 2];
    stream
        .read_exact(&mut h2)
        .await
        .map_err(|e| format!("WS read header: {e}"))?;
    let opcode = h2[0] & 0x0F;
    let masked = (h2[1] & 0x80) != 0;
    let mut len = (h2[1] & 0x7F) as u64;

    if len == 126 {
        let mut ext = [0u8; 2];
        stream
            .read_exact(&mut ext)
            .await
            .map_err(|e| format!("WS read len16: {e}"))?;
        len = u16::from_be_bytes(ext) as u64;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        stream
            .read_exact(&mut ext)
            .await
            .map_err(|e| format!("WS read len64: {e}"))?;
        len = u64::from_be_bytes(ext);
    }

    if len as usize > MAX_WS_INCOMING_FRAME {
        return Err("WS incoming frame too large".into());
    }

    let mask = if masked {
        let mut m = [0u8; 4];
        stream
            .read_exact(&mut m)
            .await
            .map_err(|e| format!("WS read mask: {e}"))?;
        Some(m)
    } else {
        None
    };

    let mut payload = vec![0u8; len as usize];
    if !payload.is_empty() {
        stream
            .read_exact(&mut payload)
            .await
            .map_err(|e| format!("WS read payload: {e}"))?;
    }
    if let Some(m) = mask {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i % 4];
        }
    }

    match opcode {
        0x01 => Ok(WsMessage::Text(
            String::from_utf8_lossy(&payload).into_owned(),
        )),
        0x02 => Ok(WsMessage::Binary(payload)),
        0x08 => Ok(WsMessage::Close),
        0x09 => Ok(WsMessage::Ping(payload)),
        0x0A => Ok(WsMessage::Pong(payload)),
        _ => Ok(WsMessage::Binary(payload)),
    }
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

// ============================================================================
// CIDR & trusted network access control
// ============================================================================

#[derive(Debug, Clone)]
pub enum CidrRule {
    V4 { net: u32, mask: u32 },
    V6 { net: u128, mask: u128 },
}

impl CidrRule {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let (ip_str, prefix_opt) = match trimmed.split_once('/') {
            Some((a, b)) => (a.trim(), Some(b.trim())),
            None => (trimmed, None),
        };
        let ip: IpAddr = ip_str
            .parse()
            .map_err(|_| format!("invalid CIDR IP `{raw}`"))?;
        match ip {
            IpAddr::V4(v4) => {
                let prefix: u32 = match prefix_opt {
                    Some(p) => p
                        .parse()
                        .map_err(|_| format!("invalid IPv4 prefix in `{raw}`"))?,
                    None => 32,
                };
                if prefix > 32 {
                    return Err(format!("IPv4 prefix > 32 in `{raw}`"));
                }
                let mask = if prefix == 0 {
                    0
                } else {
                    !0u32 << (32 - prefix)
                };
                Ok(Self::V4 {
                    net: u32::from(v4) & mask,
                    mask,
                })
            }
            IpAddr::V6(v6) => {
                let prefix: u32 = match prefix_opt {
                    Some(p) => p
                        .parse()
                        .map_err(|_| format!("invalid IPv6 prefix in `{raw}`"))?,
                    None => 128,
                };
                if prefix > 128 {
                    return Err(format!("IPv6 prefix > 128 in `{raw}`"));
                }
                let mask = if prefix == 0 {
                    0
                } else {
                    !0u128 << (128 - prefix)
                };
                Ok(Self::V6 {
                    net: u128::from(v6) & mask,
                    mask,
                })
            }
        }
    }

    pub fn matches(&self, ip: IpAddr) -> bool {
        match (self, normalize_ip(ip)) {
            (Self::V4 { net, mask }, IpAddr::V4(v4)) => (u32::from(v4) & *mask) == *net,
            (Self::V6 { net, mask }, IpAddr::V6(v6)) => (u128::from(v6) & *mask) == *net,
            _ => false,
        }
    }
}

pub fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        other => other,
    }
}

/// Trusted client IP CIDR filter for the Web Management Console.
#[derive(Debug, Clone)]
pub struct CidrAllowlist {
    rules: Vec<CidrRule>,
}

impl CidrAllowlist {
    pub fn from_strings(entries: &[String]) -> Result<Self, String> {
        let mut rules = Vec::with_capacity(entries.len());
        for s in entries {
            if !s.trim().is_empty() {
                rules.push(CidrRule::parse(s)?);
            }
        }
        Ok(Self { rules })
    }

    pub fn is_allowed(&self, ip: IpAddr) -> bool {
        let ip = normalize_ip(ip);
        if ip.is_loopback() {
            return true;
        }
        if self.rules.is_empty() {
            return false;
        }
        self.rules.iter().any(|r| r.matches(ip))
    }

    pub fn default_private_and_tailscale() -> Self {
        Self::from_strings(&[
            "127.0.0.0/8".into(),
            "10.0.0.0/8".into(),
            "172.16.0.0/12".into(),
            "192.168.0.0/16".into(),
            "100.64.0.0/10".into(),
            "::1/128".into(),
            "fc00::/7".into(),
            "fe80::/10".into(),
        ])
        .unwrap()
    }
}

/// Helper to check whether `ip` is a public routable IPv4/IPv6 address.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match normalize_ip(ip) {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || (a == 100 && (64..=127).contains(&b)))
        }
        IpAddr::V6(v6) => {
            !(v6.is_loopback()
                || v6.is_unspecified()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80)
        }
    }
}

#[allow(dead_code)]
fn _ipv4_dummy() -> (Ipv4Addr, Ipv6Addr) {
    (Ipv4Addr::LOCALHOST, Ipv6Addr::LOCALHOST)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_accept_key_matches_rfc6455_vector() {
        assert_eq!(
            compute_ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn cidr_allowlist_permits_lan_and_tailscale_rejects_public() {
        let list = CidrAllowlist::default_private_and_tailscale();
        assert!(list.is_allowed("127.0.0.1".parse().unwrap()));
        assert!(list.is_allowed("192.168.1.42".parse().unwrap()));
        assert!(list.is_allowed("10.0.0.5".parse().unwrap()));
        assert!(list.is_allowed("100.92.14.3".parse().unwrap()));
        assert!(list.is_allowed("::ffff:192.168.1.5".parse().unwrap()));
        assert!(!list.is_allowed("8.8.8.8".parse().unwrap()));
        assert!(!list.is_allowed("1.1.1.1".parse().unwrap()));
    }
}
