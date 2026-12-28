//! Bounded in-memory structured log ring buffer, `tracing_subscriber::Layer` integration,
//! safe system log tailing, and sensitive-data redaction for logs and diagnostic exports.

use std::collections::VecDeque;
use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;

/// Structured log entry stored in memory and streamed over SSE.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub id: u64,
    pub ts_ms: u64,
    pub level: String,
    pub source: String,
    pub target: String,
    pub message: String,
}

#[derive(Debug, Clone, Default)]
pub struct LogFilter {
    pub source: Option<String>,
    pub level: Option<String>,
    pub query: Option<String>,
    pub since_ms: Option<u64>,
    pub limit: usize,
}

/// Bounded in-memory log buffer with on-demand real-time broadcast channel.
pub struct LogBuffer {
    capacity: usize,
    next_id: AtomicU64,
    entries: Mutex<VecDeque<LogEntry>>,
    tx: broadcast::Sender<LogEntry>,
}

impl LogBuffer {
    pub fn new(capacity: usize) -> Arc<Self> {
        let cap = capacity.clamp(100, 10_000);
        let (tx, _) = broadcast::channel(256);
        Arc::new(Self {
            capacity: cap,
            next_id: AtomicU64::new(1),
            entries: Mutex::new(VecDeque::with_capacity(cap.min(512))),
            tx,
        })
    }

    pub fn push(&self, level: &str, source: &str, target: &str, raw_message: &str) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let entry = LogEntry {
            id,
            ts_ms,
            level: level.to_ascii_lowercase(),
            source: source.to_string(),
            target: target.to_string(),
            message: redact_sensitive(raw_message),
        };
        if let Ok(mut guard) = self.entries.lock() {
            if guard.len() >= self.capacity {
                guard.pop_front();
            }
            guard.push_back(entry.clone());
        }
        // Only broadcast when at least one SSE subscriber is listening
        if self.tx.receiver_count() > 0 {
            let _ = self.tx.send(entry);
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<LogEntry> {
        self.tx.subscribe()
    }

    pub fn subscriber_count(&self) -> usize {
        self.tx.receiver_count()
    }

    pub fn query(&self, filter: &LogFilter) -> Vec<LogEntry> {
        let limit = if filter.limit == 0 {
            500
        } else {
            filter.limit.min(2000)
        };
        let guard = match self.entries.lock() {
            Ok(g) => g,
            Err(_) => return Vec::new(),
        };
        let mut matched: Vec<LogEntry> = guard
            .iter()
            .filter(|e| matches_filter(e, filter))
            .cloned()
            .collect();
        if matched.len() > limit {
            matched.drain(0..matched.len() - limit);
        }
        matched
    }

    /// Return recent warnings and errors for the Overview dashboard alert card.
    pub fn recent_alerts(&self, max_items: usize) -> Vec<LogEntry> {
        let guard = match self.entries.lock() {
            Ok(g) => g,
            Err(_) => return Vec::new(),
        };
        guard
            .iter()
            .rev()
            .filter(|e| e.level == "error" || e.level == "warn")
            .take(max_items)
            .cloned()
            .collect()
    }
}

pub fn matches_filter(entry: &LogEntry, filter: &LogFilter) -> bool {
    if let Some(src) = &filter.source {
        if !src.is_empty() && src != "all" && !entry.source.eq_ignore_ascii_case(src) {
            return false;
        }
    }
    if let Some(lvl) = &filter.level {
        if !lvl.is_empty() && lvl != "all" && level_rank(&entry.level) < level_rank(lvl) {
            return false;
        }
    }
    if let Some(since) = filter.since_ms {
        if entry.ts_ms < since {
            return false;
        }
    }
    if let Some(q) = &filter.query {
        if !q.is_empty() {
            let q_low = q.to_ascii_lowercase();
            let in_msg = entry.message.to_ascii_lowercase().contains(&q_low);
            let in_src = entry.source.to_ascii_lowercase().contains(&q_low);
            let in_tgt = entry.target.to_ascii_lowercase().contains(&q_low);
            if !in_msg && !in_src && !in_tgt {
                return false;
            }
        }
    }
    true
}

fn level_rank(level: &str) -> u8 {
    match level.to_ascii_lowercase().as_str() {
        "trace" => 0,
        "debug" => 1,
        "info" => 2,
        "warn" | "warning" => 3,
        "error" => 4,
        _ => 2,
    }
}

/// `tracing_subscriber::Layer` capturing `streamd` and `web-console` events into [`LogBuffer`].
pub struct LogCollectorLayer {
    buffer: Arc<LogBuffer>,
}

impl LogCollectorLayer {
    pub fn new(buffer: Arc<LogBuffer>) -> Self {
        Self { buffer }
    }
}

struct MessageVisitor {
    message: String,
    fields: Vec<(String, String)>,
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields
                .push((field.name().to_string(), format!("{value:?}")));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields
                .push((field.name().to_string(), value.to_string()));
        }
    }
}

impl<S: Subscriber> Layer<S> for LogCollectorLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let target = meta.target();
        let level = meta.level().as_str();
        let mut visitor = MessageVisitor {
            message: String::new(),
            fields: Vec::new(),
        };
        event.record(&mut visitor);

        let mut text = visitor.message;
        if !visitor.fields.is_empty() {
            if !text.is_empty() {
                text.push(' ');
            }
            for (i, (k, v)) in visitor.fields.iter().enumerate() {
                if i > 0 {
                    text.push(' ');
                }
                // Never log raw pin or secret fields
                let k_low = k.to_ascii_lowercase();
                if k_low.contains("pin")
                    || k_low.contains("password")
                    || k_low.contains("secret")
                    || k_low.contains("token")
                    || k_low.contains("rikey")
                    || k_low.contains("cookie")
                {
                    text.push_str(&format!("{k}=[REDACTED]"));
                } else {
                    text.push_str(&format!("{k}={v}"));
                }
            }
        }

        let source = classify_target(target, &text);
        self.buffer.push(level, source, target, &text);
    }
}

fn classify_target(target: &str, msg: &str) -> &'static str {
    let t = target.to_ascii_lowercase();
    let m = msg.to_ascii_lowercase();
    if t.contains("backend_rv1106") || m.contains("stream-capture") || m.contains("hdmi") {
        "stream-capture"
    } else if t.contains("usb_gadget") || m.contains("hid") || m.contains("usb gadget") {
        "usb-gadget"
    } else if t.contains("pairing")
        || t.contains("nvhttp")
        || t.contains("session")
        || t.contains("rtsp")
    {
        "pairing-session"
    } else if t.contains("esp32") || m.contains("waker") || m.contains("esp32") {
        "esp32"
    } else if t.contains("network") || m.contains("tailscale") || t.contains("upnp") {
        "tailscale"
    } else if t.contains("web_console") {
        "web-console"
    } else {
        "streamd"
    }
}

/// Read the last `max_bytes` of an allowlisted log file and parse into redacted [`LogEntry`] items.
pub fn tail_external_log_file(path: &Path, source: &str, max_lines: usize) -> Vec<LogEntry> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let max_bytes: u64 = 64 * 1024;
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if file_len > max_bytes {
        let _ = file.seek(SeekFrom::End(-(max_bytes as i64)));
    }
    let mut raw = String::new();
    if file.read_to_string(&mut raw).is_err() {
        return Vec::new();
    }
    let lines: Vec<&str> = raw.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    lines[start..]
        .iter()
        .enumerate()
        .map(|(i, line)| {
            let low = line.to_ascii_lowercase();
            let level = if low.contains("error") || low.contains("fatal") || low.contains("fail") {
                "error"
            } else if low.contains("warn") {
                "warn"
            } else if low.contains("debug") {
                "debug"
            } else {
                "info"
            };
            LogEntry {
                id: 1_000_000 + i as u64,
                ts_ms: now_ms,
                level: level.to_string(),
                source: source.to_string(),
                target: path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(source)
                    .to_string(),
                message: redact_sensitive(line),
            }
        })
        .collect()
}

/// Redact sensitive secrets (PEM private keys, tokens, Tailscale keys, PINs, passwords, cookies,
/// `rikey`) from any log line or exported diagnostic text.
pub fn redact_sensitive(input: &str) -> String {
    let mut out = input.to_string();

    // Strip any PEM private key block entirely
    if out.contains("BEGIN") && out.contains("PRIVATE KEY") {
        return "[REDACTED PEM PRIVATE KEY]".to_string();
    }

    // Mask well-known key=value or key: value patterns
    const SENSITIVE_KEYS: &[&str] = &[
        "waker_token",
        "x-wake-token",
        "x-csrf-token",
        "authorization",
        "cookie",
        "set-cookie",
        "gs_web_session",
        "password",
        "authkey",
        "auth_key",
        "rikey",
        "pin",
        "clientsecret",
        "server_secret",
        "private_key",
        "hash_hex",
    ];

    for key in SENSITIVE_KEYS {
        out = redact_key_value_ci(&out, key);
    }

    // Mask Tailscale auth keys (`tskey-...`)
    out = redact_prefix_token(&out, "tskey-");
    out
}

fn redact_key_value_ci(input: &str, key: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut rest = input;
    let key_len = key.len();

    while let Some(pos) = find_ascii_ci(rest, key) {
        result.push_str(&rest[..pos]);
        let after_key = &rest[pos + key_len..];
        // Check word boundary before key (avoid redacting words like "spinning" for "pin")
        let prev_ok = pos == 0
            || !rest[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric());
        let sep = after_key.chars().next();
        if prev_ok && matches!(sep, Some('=' | ':')) {
            result.push_str(&rest[pos..pos + key_len]);
            result.push(sep.unwrap());
            let mut val_rest = &after_key[1..];
            // Preserve leading whitespace / opening quote
            while let Some(c) = val_rest.chars().next() {
                if c == ' ' || c == '"' || c == '\'' {
                    result.push(c);
                    val_rest = &val_rest[c.len_utf8()..];
                } else {
                    break;
                }
            }
            let end_idx = val_rest
                .find([' ', '&', ';', ',', '"', '\'', '\r', '\n', '}'])
                .unwrap_or(val_rest.len());
            result.push_str("[REDACTED]");
            rest = &val_rest[end_idx..];
        } else {
            result.push_str(&rest[pos..pos + key_len]);
            rest = after_key;
        }
    }
    result.push_str(rest);
    result
}

fn redact_prefix_token(input: &str, prefix: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(prefix) {
        result.push_str(&rest[..pos]);
        result.push_str("[REDACTED_TSKEY]");
        let after = &rest[pos + prefix.len()..];
        let end_idx = after
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
            .unwrap_or(after.len());
        rest = &after[end_idx..];
    }
    result.push_str(rest);
    result
}

fn find_ascii_ci(haystack: &str, needle_lower: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    for i in 0..=(h.len() - n.len()) {
        if h[i..i + n.len()]
            .iter()
            .zip(n.iter())
            .all(|(&a, &b)| a.to_ascii_lowercase() == b)
        {
            return Some(i);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_secrets_without_corrupting_normal_words() {
        let s = "spinning up rikey=00112233445566778899aabbccddeeff&pin=4829 token tskey-auth-k123456-abcdef WAKER_TOKEN=supersecret";
        let red = redact_sensitive(s);
        assert!(red.starts_with("spinning up "));
        assert!(!red.contains("00112233445566778899aabbccddeeff"));
        assert!(!red.contains("4829"));
        assert!(!red.contains("k123456"));
        assert!(!red.contains("supersecret"));
        assert!(red.contains("[REDACTED]"));
        assert!(red.contains("[REDACTED_TSKEY]"));
    }

    #[test]
    fn redacts_private_key_pem() {
        let pem = "-----BEGIN PRIVATE KEY-----\nMIIEvAIBADANBgkq\n-----END PRIVATE KEY-----";
        assert_eq!(redact_sensitive(pem), "[REDACTED PEM PRIVATE KEY]");
    }

    #[test]
    fn bounded_log_buffer_evicts_oldest_and_filters() {
        let buf = LogBuffer::new(100);
        for i in 0..150 {
            buf.push("info", "streamd", "streamd::main", &format!("event {i}"));
        }
        buf.push("error", "esp32", "web_console::esp32", "esp32 timeout");
        let all = buf.query(&LogFilter {
            limit: 500,
            ..Default::default()
        });
        assert_eq!(all.len(), 100);
        let esp = buf.query(&LogFilter {
            source: Some("esp32".into()),
            level: Some("warn".into()),
            ..Default::default()
        });
        assert_eq!(esp.len(), 1);
        assert!(esp[0].message.contains("esp32 timeout"));
    }
}
