//! GameStream / Sunshine HTTP XML response builders and minimal query helpers.

use crate::{
    DisplayMode, APP_VERSION, GFE_VERSION, HDMI_APP_ID, HDMI_APP_TITLE, SUPPORTED_DISPLAY_MODES,
};

/// Minimal valid 1x1 PNG (67 bytes) returned by `/appasset` for the fixed `HDMI Input` entry.
pub const HDMI_BOX_ART_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0x60, 0x60, 0x60, 0x00,
    0x00, 0x00, 0x04, 0x00, 0x01, 0x27, 0x34, 0x27, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

/// Parameters serialized into `/serverinfo`.
#[derive(Debug, Clone)]
pub struct ServerInfo {
    pub hostname: String,
    pub unique_id: String,
    pub mac: String,
    pub local_ip: String,
    /// Optional publicly routable WAN IPv4 reported by UPnP IGD (omitted when unknown or non-public).
    pub external_ip: Option<String>,
    pub http_port: u16,
    pub https_port: u16,
    pub codec_mode_support: u32,
    pub hevc_enabled: bool,
    pub paired: bool,
    pub current_game: u32,
    pub display_modes: Vec<DisplayMode>,
}

impl ServerInfo {
    pub fn to_xml(&self) -> String {
        let state = if self.current_game != 0 {
            "SUNSHINE_SERVER_BUSY"
        } else {
            "SUNSHINE_SERVER_FREE"
        };
        let max_luma_hevc: u64 = if self.hevc_enabled { 1_869_449_984 } else { 0 };
        let modes = if self.display_modes.is_empty() {
            &SUPPORTED_DISPLAY_MODES[..]
        } else {
            &self.display_modes[..]
        };

        let mut modes_xml = String::new();
        for m in modes {
            modes_xml.push_str(&format!(
                "<DisplayMode><Height>{}</Height><RefreshRate>{}</RefreshRate><Width>{}</Width></DisplayMode>",
                m.height, m.refresh_rate, m.width
            ));
        }

        let external_ip_xml = match &self.external_ip {
            Some(ip) if !ip.is_empty() => format!("<ExternalIP>{}</ExternalIP>", escape_xml(ip)),
            _ => String::new(),
        };

        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
            <root status_code=\"200\">\
            <hostname>{hostname}</hostname>\
            <appversion>{appversion}</appversion>\
            <GfeVersion>{gfe}</GfeVersion>\
            <uniqueid>{uid}</uniqueid>\
            <HttpsPort>{https_port}</HttpsPort>\
            <ExternalPort>{http_port}</ExternalPort>\
            <MaxLumaPixelsHEVC>{max_luma_hevc}</MaxLumaPixelsHEVC>\
            <mac>{mac}</mac>\
            <LocalIP>{local_ip}</LocalIP>\
            {external_ip_xml}\
            <ServerCodecModeSupport>{codec_support}</ServerCodecModeSupport>\
            <SupportedDisplayMode>{modes_xml}</SupportedDisplayMode>\
            <PairStatus>{pair_status}</PairStatus>\
            <currentgame>{current_game}</currentgame>\
            <state>{state}</state>\
            </root>",
            hostname = escape_xml(&self.hostname),
            appversion = APP_VERSION,
            gfe = GFE_VERSION,
            uid = escape_xml(&self.unique_id),
            https_port = self.https_port,
            http_port = self.http_port,
            max_luma_hevc = max_luma_hevc,
            mac = escape_xml(&self.mac),
            local_ip = escape_xml(&self.local_ip),
            external_ip_xml = external_ip_xml,
            codec_support = self.codec_mode_support,
            modes_xml = modes_xml,
            pair_status = u8::from(self.paired),
            current_game = self.current_game,
            state = state,
        )
    }
}

/// Fixed `/applist` XML containing only `HDMI Input` (ID = 1, SDR only).
pub fn applist_xml() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
        <root status_code=\"200\">\
        <App>\
        <IsHdrSupported>0</IsHdrSupported>\
        <AppTitle>{}</AppTitle>\
        <ID>{}</ID>\
        </App>\
        </root>",
        HDMI_APP_TITLE, HDMI_APP_ID
    )
}

pub fn pair_xml(paired: bool, extra_tag: Option<(&str, &str)>) -> String {
    let extra = match extra_tag {
        Some((k, v)) => format!("<{k}>{}</{k}>", escape_xml(v)),
        None => String::new(),
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
        <root status_code=\"200\"><paired>{}</paired>{extra}</root>",
        u8::from(paired)
    )
}

pub fn launch_xml(session_url: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
        <root status_code=\"200\"><gamesession>1</gamesession><sessionUrl0>{}</sessionUrl0></root>",
        escape_xml(session_url)
    )
}

pub fn resume_xml(session_url: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
        <root status_code=\"200\"><resume>1</resume><sessionUrl0>{}</sessionUrl0></root>",
        escape_xml(session_url)
    )
}

pub fn cancel_xml(cancelled: bool) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
        <root status_code=\"200\"><cancel>{}</cancel></root>",
        u8::from(cancelled)
    )
}

pub fn unpair_xml() -> String {
    "<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"200\"></root>".to_string()
}

pub fn error_xml(status_code: u16, message: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
        <root status_code=\"{status_code}\" status_message=\"{}\"></root>",
        escape_xml(message)
    )
}

/// Extract text inside `<tag>...</tag>` from a GameStream XML response (for tests/clients).
pub fn extract_xml_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let rest = &xml[start..];
    let end = rest.find(&close)?;
    Some(&rest[..end])
}

pub fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec_support;

    #[test]
    fn serverinfo_and_applist_xml_structure() {
        let info = ServerInfo {
            hostname: "PicoKVM".into(),
            unique_id: "12345678-1234-1234-1234-1234567890AB".into(),
            mac: "AA:BB:CC:DD:EE:FF".into(),
            local_ip: "192.168.1.50".into(),
            external_ip: None,
            http_port: 47989,
            https_port: 47984,
            codec_mode_support: codec_support::H264,
            hevc_enabled: false,
            paired: true,
            current_game: 0,
            display_modes: SUPPORTED_DISPLAY_MODES.to_vec(),
        };
        let xml = info.to_xml();
        assert_eq!(extract_xml_tag(&xml, "hostname"), Some("PicoKVM"));
        assert_eq!(extract_xml_tag(&xml, "PairStatus"), Some("1"));
        assert_eq!(extract_xml_tag(&xml, "MaxLumaPixelsHEVC"), Some("0"));
        assert_eq!(extract_xml_tag(&xml, "ServerCodecModeSupport"), Some("1"));
        assert_eq!(extract_xml_tag(&xml, "state"), Some("SUNSHINE_SERVER_FREE"));

        let apps = applist_xml();
        assert_eq!(extract_xml_tag(&apps, "AppTitle"), Some("HDMI Input"));
        assert_eq!(extract_xml_tag(&apps, "ID"), Some("1"));
        assert_eq!(extract_xml_tag(&apps, "IsHdrSupported"), Some("0"));
    }
}
