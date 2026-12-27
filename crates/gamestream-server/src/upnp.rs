//! Zero-new-dependency async UPnP IGD (Internet Gateway Device v1/v2) client for automatic
//! GameStream WAN port mapping.
//!
//! Built directly on the workspace's existing `tokio`, `socket2`, and `httparse` stack
//! (no OpenSSL, no `hyper`, minimal binary/RAM footprint for ARMv7 Cortex-A7 / 256MB DDR3L).
//!
//! Safety guarantees:
//! - Only activates when `upnp = true`.
//! - Never maps SSH, Management API, mDNS, or vendor KVM ports — only bound GameStream ports.
//! - Inspects existing mappings via `GetSpecificPortMappingEntry` BEFORE adding AND BEFORE
//!   deleting, so mappings owned by other hosts (e.g. Windows Sunshine) are never overwritten,
//!   preempted, or removed.
//! - Rolls back newly created mappings if a batch fails partway through (no half-mapped leftovers).
//! - Falls back cleanly from finite leases to permanent leases (`0`) when a router returns
//!   UPnP error `725` (`OnlyPermanentLeasesSupported`).
//! - Detects router reboots / cleared NAT tables and automatically re-discovers and re-maps.
//! - Detects non-public WAN IPs (RFC1918, CGNAT `100.64.0.0/10`, etc.) and emits explicit warnings.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use gamestream_protocol::xml::escape_xml;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::BoundPorts;

/// Standard UPnP SSDP multicast group and port (`239.255.255.250:1900`).
pub const SSDP_MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
pub const SSDP_PORT: u16 = 1900;

const SSDP_SEARCH_TARGETS: &[&str] = &[
    "urn:schemas-upnp-org:device:InternetGatewayDevice:1",
    "urn:schemas-upnp-org:device:InternetGatewayDevice:2",
    "urn:schemas-upnp-org:service:WANIPConnection:1",
    "urn:schemas-upnp-org:service:WANIPConnection:2",
    "urn:schemas-upnp-org:service:WANPPPConnection:1",
];

const SUPPORTED_SERVICE_TYPES: &[&str] = &[
    "urn:schemas-upnp-org:service:WANIPConnection:2",
    "urn:schemas-upnp-org:service:WANIPConnection:1",
    "urn:schemas-upnp-org:service:WANPPPConnection:1",
];

const MAX_HTTP_RESPONSE_BYTES: usize = 256 * 1024;

/// Transport protocol for a UPnP port mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum UpnpProtocol {
    Tcp,
    Udp,
}

impl UpnpProtocol {
    pub const fn as_soap_str(self) -> &'static str {
        match self {
            Self::Tcp => "TCP",
            Self::Udp => "UDP",
        }
    }
}

/// A single GameStream port mapping owned by this server instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PortMappingSpec {
    pub protocol: UpnpProtocol,
    pub port: u16,
    pub purpose: &'static str,
    pub description: String,
}

/// Classification of the WAN IPv4 address reported by the UPnP IGD gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WanIpKind {
    Public,
    PrivateRfc1918,
    Cgnat,
    NonRoutable,
}

/// Classify an IPv4 address reported by `GetExternalIPAddress`.
pub fn classify_wan_ipv4(ip: Ipv4Addr) -> WanIpKind {
    let [a, b, c, _] = ip.octets();
    if ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || (a == 192 && b == 0 && c == 2)
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || (a == 198 && (b == 18 || b == 19))
        || a >= 240
    {
        WanIpKind::NonRoutable
    } else if a == 100 && (64..=127).contains(&b) {
        WanIpKind::Cgnat
    } else if ip.is_private() {
        WanIpKind::PrivateRfc1918
    } else {
        WanIpKind::Public
    }
}

/// Build the exact list of GameStream ports to map via UPnP IGD.
///
/// Only includes bound non-zero GameStream ports; NEVER includes SSH, Management API,
/// mDNS (`5353`), or vendor KVM Web ports.
pub fn build_gamestream_mappings(ports: &BoundPorts, hostname: &str) -> Vec<PortMappingSpec> {
    let clean_host: String = hostname
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ' '))
        .take(28)
        .collect();
    let host_label = if clean_host.trim().is_empty() {
        "PicoKVM"
    } else {
        clean_host.trim()
    };

    let make = |protocol: UpnpProtocol, port: u16, purpose: &'static str| PortMappingSpec {
        protocol,
        port,
        purpose,
        description: format!("GameStream ({host_label}) {purpose}"),
    };

    let mut specs = Vec::with_capacity(7);
    if ports.https != 0 {
        specs.push(make(UpnpProtocol::Tcp, ports.https, "HTTPS"));
    }
    if ports.http != 0 {
        specs.push(make(UpnpProtocol::Tcp, ports.http, "HTTP"));
    }
    if ports.rtsp != 0 {
        specs.push(make(UpnpProtocol::Tcp, ports.rtsp, "RTSP-TCP"));
    }
    if ports.video != 0 {
        specs.push(make(UpnpProtocol::Udp, ports.video, "Video"));
    }
    if ports.control != 0 {
        specs.push(make(UpnpProtocol::Udp, ports.control, "Control"));
    }
    if ports.audio != 0 {
        specs.push(make(UpnpProtocol::Udp, ports.audio, "Audio"));
    }
    if let Some(rtsp_udp) = ports.rtsp_udp.filter(|&p| p != 0) {
        specs.push(make(UpnpProtocol::Udp, rtsp_udp, "RTSP-UDP"));
    }
    specs
}

/// Runtime options for UPnP IGD discovery, lease renewal, and backoff (overridable in tests).
#[derive(Debug, Clone)]
pub struct UpnpOptions {
    /// SSDP destination address (production: `239.255.255.250:1900`; tests: mock UDP port).
    pub ssdp_target: SocketAddrV4,
    /// Local UDP bind address for SSDP discovery sockets.
    pub ssdp_bind_ip: Ipv4Addr,
    /// Timeout waiting for SSDP M-SEARCH replies.
    pub discovery_timeout: Duration,
    /// Extra window after the first SSDP reply to collect additional IGD gateways on multi-router LANs.
    pub multi_gateway_collect_window: Duration,
    /// Optional explicit preferred gateway IPv4 (defaults to OS default route gateway on Linux).
    pub preferred_gateway_ip: Option<Ipv4Addr>,
    /// Timeout for each HTTP XML fetch or SOAP RPC.
    pub http_timeout: Duration,
    /// Requested mapping lease duration in seconds (`3600` = 1h; falls back to `0` if router returns 725).
    pub lease_duration_secs: u32,
    /// Periodic mapping verification / renewal interval.
    pub verify_interval: Duration,
    /// Initial backoff after discovery/mapping failure.
    pub initial_retry_backoff: Duration,
    /// Maximum exponential backoff on repeated failure.
    pub max_retry_backoff: Duration,
    /// Maximum total time budget for shutdown mapping cleanup.
    pub cleanup_timeout: Duration,
}

impl Default for UpnpOptions {
    fn default() -> Self {
        Self {
            ssdp_target: SocketAddrV4::new(SSDP_MULTICAST_ADDR, SSDP_PORT),
            ssdp_bind_ip: Ipv4Addr::UNSPECIFIED,
            discovery_timeout: Duration::from_secs(3),
            multi_gateway_collect_window: Duration::from_millis(500),
            preferred_gateway_ip: None,
            http_timeout: Duration::from_secs(3),
            lease_duration_secs: 3600,
            verify_interval: Duration::from_secs(300),
            initial_retry_backoff: Duration::from_secs(5),
            max_retry_backoff: Duration::from_secs(120),
            cleanup_timeout: Duration::from_secs(3),
        }
    }
}

/// Live observability snapshot exposed via Management API (`/api/status`) and tests.
#[derive(Debug, Clone, Default, Serialize)]
pub struct UpnpStatusSnapshot {
    pub enabled: bool,
    pub state: String,
    pub gateway_control_url: Option<String>,
    pub service_type: Option<String>,
    pub lan_ip: Option<String>,
    pub wan_ip: Option<String>,
    pub wan_ip_kind: Option<WanIpKind>,
    pub permanent_lease_fallback: bool,
    pub lease_duration_secs: Option<u32>,
    pub active_mappings: Vec<PortMappingSpec>,
    pub last_error: Option<String>,
}

/// Shared UPnP status container updated asynchronously by the UPnP lifecycle task.
#[derive(Clone)]
pub struct UpnpStatusHandle {
    inner: Arc<StdMutex<UpnpStatusSnapshot>>,
    public_wan_ip: Arc<StdMutex<Option<Ipv4Addr>>>,
}

impl UpnpStatusHandle {
    pub fn new(enabled: bool) -> Self {
        Self {
            inner: Arc::new(StdMutex::new(UpnpStatusSnapshot {
                enabled,
                state: if enabled {
                    "starting".into()
                } else {
                    "disabled".into()
                },
                ..Default::default()
            })),
            public_wan_ip: Arc::new(StdMutex::new(None)),
        }
    }

    pub fn snapshot(&self) -> UpnpStatusSnapshot {
        self.inner
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| UpnpStatusSnapshot::default())
    }

    /// Returns the discovered WAN IPv4 ONLY when it is publicly routable (never RFC1918/CGNAT).
    pub fn public_wan_ipv4(&self) -> Option<Ipv4Addr> {
        self.public_wan_ip.lock().ok().and_then(|g| *g)
    }

    fn update(&self, f: impl FnOnce(&mut UpnpStatusSnapshot)) {
        if let Ok(mut guard) = self.inner.lock() {
            f(&mut guard);
        }
    }

    fn set_public_wan_ip(&self, ip: Option<Ipv4Addr>) {
        if let Ok(mut guard) = self.public_wan_ip.lock() {
            *guard = ip;
        }
    }
}

/// Parsed HTTP URL (`http://host[:port]/path`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedHttpUrl {
    host: String,
    port: u16,
    path: String,
}

impl ParsedHttpUrl {
    fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let rest = trimmed
            .strip_prefix("http://")
            .or_else(|| trimmed.strip_prefix("HTTP://"))
            .ok_or_else(|| format!("unsupported UPnP URL scheme (expected http://): {trimmed}"))?;
        let (authority, path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], rest[idx..].to_string()),
            None => (rest, "/".to_string()),
        };
        if authority.is_empty() {
            return Err(format!("missing host in UPnP URL: {trimmed}"));
        }
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) if !h.contains(']') => {
                let parsed_port = p
                    .parse::<u16>()
                    .map_err(|_| format!("invalid port in UPnP URL: {trimmed}"))?;
                (h.to_string(), parsed_port)
            }
            _ => (authority.to_string(), 80),
        };
        Ok(Self { host, port, path })
    }

    fn resolve_relative(&self, href: &str) -> Result<Self, String> {
        let h = href.trim();
        if h.starts_with("http://") || h.starts_with("HTTP://") {
            return Self::parse(h);
        }
        let path = if h.starts_with('/') {
            h.to_string()
        } else {
            let base_dir = match self.path.rfind('/') {
                Some(idx) => &self.path[..=idx],
                None => "/",
            };
            format!("{base_dir}{h}")
        };
        Ok(Self {
            host: self.host.clone(),
            port: self.port,
            path,
        })
    }

    fn as_url_string(&self) -> String {
        format!("http://{}:{}{}", self.host, self.port, self.path)
    }
}

/// Discovered UPnP IGD control endpoint and matching local LAN IPv4.
#[derive(Debug, Clone)]
pub struct DiscoveredGateway {
    pub control_url: String,
    pub service_type: String,
    pub lan_ip: Ipv4Addr,
    pub gateway_ip: Option<Ipv4Addr>,
    pub friendly_name: Option<String>,
    pub wan_ip: Option<Ipv4Addr>,
    parsed_control: ParsedHttpUrl,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingPortMapping {
    pub internal_client: String,
    pub internal_port: u16,
    pub enabled: bool,
    pub description: String,
    pub lease_duration: u32,
}

#[derive(Debug, Clone)]
enum SoapError {
    Fault { code: u16, description: String },
    Transport(String),
}

impl std::fmt::Display for SoapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fault { code, description } => {
                write!(f, "UPnP SOAP fault {code}: {description}")
            }
            Self::Transport(msg) => write!(f, "UPnP transport error: {msg}"),
        }
    }
}

/// Run the background UPnP IGD lifecycle task (discover -> map -> verify/renew -> cleanup on shutdown).
///
/// Never panics or aborts the server on UPnP failure: LAN streaming continues unaffected.
pub async fn run_upnp_service(
    ports: BoundPorts,
    hostname: String,
    options: UpnpOptions,
    status: UpnpStatusHandle,
    mut shutdown: watch::Receiver<bool>,
) {
    let specs = build_gamestream_mappings(&ports, &hostname);
    if specs.is_empty() {
        warn!("UPnP enabled, but no non-zero GameStream ports to map");
        status.update(|s| {
            s.state = "idle".into();
        });
        let _ = shutdown.changed().await;
        return;
    }

    info!(
        ports = ?specs.iter().map(|s| format!("{}:{}", s.protocol.as_soap_str(), s.port)).collect::<Vec<_>>(),
        lease_secs = options.lease_duration_secs,
        "UPnP IGD auto port mapping enabled; starting asynchronous gateway discovery"
    );

    let mut active_gateway: Option<DiscoveredGateway> = None;
    let mut active_mappings: Vec<PortMappingSpec> = Vec::new();
    let mut active_lease_secs: u32 = options.lease_duration_secs;
    let mut permanent_fallback = false;
    let mut last_mapped_at: Option<Instant> = None;
    let mut backoff = options.initial_retry_backoff;

    loop {
        if *shutdown.borrow() {
            break;
        }

        if active_gateway.is_none() || active_mappings.is_empty() {
            status.update(|s| {
                s.state = "discovering".into();
            });

            match discover_and_map(&specs, &options, &status).await {
                Ok((gw, mapped, lease_secs, perm_fallback)) => {
                    active_gateway = Some(gw);
                    active_mappings = mapped;
                    active_lease_secs = lease_secs;
                    permanent_fallback = perm_fallback;
                    last_mapped_at = Some(Instant::now());
                    backoff = options.initial_retry_backoff;
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        retry_in_secs = backoff.as_secs_f32(),
                        "UPnP IGD discovery/mapping failed; LAN streaming remains unaffected"
                    );
                    status.set_public_wan_ip(None);
                    status.update(|s| {
                        s.state = "retry_backoff".into();
                        s.active_mappings.clear();
                        s.last_error = Some(err);
                    });

                    tokio::select! {
                        _ = shutdown.changed() => break,
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(options.max_retry_backoff);
                    continue;
                }
            }
        }

        // Wait for next periodic health-check/renewal tick or shutdown.
        let wait_dur = if !permanent_fallback && active_lease_secs > 0 {
            let half_lease = Duration::from_secs((active_lease_secs / 2).max(1) as u64);
            options.verify_interval.min(half_lease)
        } else {
            options.verify_interval
        };

        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tokio::time::sleep(wait_dur) => {}
        }

        if *shutdown.borrow() {
            break;
        }

        // Verify gateway liveness, WAN IP, and ownership of all active mappings (detects router reboots).
        let Some(gw) = active_gateway.clone() else {
            continue;
        };
        let needs_renewal = !permanent_fallback
            && active_lease_secs > 0
            && last_mapped_at
                .map(|t| t.elapsed() >= Duration::from_secs((active_lease_secs / 2) as u64))
                .unwrap_or(true);

        match verify_or_renew_mappings(
            &gw,
            &active_mappings,
            active_lease_secs,
            needs_renewal,
            &options,
            &status,
        )
        .await
        {
            Ok(true) => {
                if needs_renewal {
                    last_mapped_at = Some(Instant::now());
                }
            }
            Ok(false) => {
                warn!(
                    gateway = %gw.control_url,
                    "UPnP mappings disappeared (possible router reboot or lease expiry); re-discovering and re-mapping"
                );
                active_gateway = None;
                active_mappings.clear();
                status.set_public_wan_ip(None);
                status.update(|s| {
                    s.state = "recovering".into();
                    s.active_mappings.clear();
                });
            }
            Err(err) => {
                warn!(
                    gateway = %gw.control_url,
                    error = %err,
                    "UPnP gateway health check failed; will re-discover after backoff"
                );
                active_gateway = None;
                active_mappings.clear();
                status.set_public_wan_ip(None);
                status.update(|s| {
                    s.state = "retry_backoff".into();
                    s.active_mappings.clear();
                    s.last_error = Some(err);
                });
                tokio::select! {
                    _ = shutdown.changed() => break,
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(options.max_retry_backoff);
            }
        }
    }

    // Graceful shutdown cleanup: verify ownership before deleting every mapping we created.
    if let Some(gw) = active_gateway {
        if !active_mappings.is_empty() {
            info!(
                count = active_mappings.len(),
                gateway = %gw.control_url,
                "UPnP shutting down; cleaning up owned GameStream port mappings"
            );
            let _ = tokio::time::timeout(
                options.cleanup_timeout,
                cleanup_owned_mappings(&gw, &active_mappings, options.http_timeout),
            )
            .await;
        }
    }
    status.set_public_wan_ip(None);
    status.update(|s| {
        s.state = "stopped".into();
        s.active_mappings.clear();
    });
}

async fn discover_and_map(
    specs: &[PortMappingSpec],
    options: &UpnpOptions,
    status: &UpnpStatusHandle,
) -> Result<(DiscoveredGateway, Vec<PortMappingSpec>, u32, bool), String> {
    let gw = discover_gateway(options).await?;
    info!(
        control_url = %gw.control_url,
        service_type = %gw.service_type,
        friendly_name = gw.friendly_name.as_deref().unwrap_or("unknown"),
        gateway_ip = ?gw.gateway_ip,
        lan_ip = %gw.lan_ip,
        "UPnP IGD gateway discovered"
    );

    let wan_ip_res = match gw.wan_ip {
        Some(ip) => Ok(ip),
        None => get_external_ip_address(&gw, options.http_timeout).await,
    };
    let wan_ip = match wan_ip_res {
        Ok(ip) => {
            let kind = classify_wan_ipv4(ip);
            info!(wan_ip = %ip, wan_ip_kind = ?kind, "UPnP gateway reported external IPv4");
            if kind != WanIpKind::Public {
                warn!(
                    wan_ip = %ip,
                    wan_ip_kind = ?kind,
                    "当前网络可能存在双重 NAT 或运营商 CGNAT，UPnP 映射成功不代表公网一定可达"
                );
                status.set_public_wan_ip(None);
            } else {
                status.set_public_wan_ip(Some(ip));
            }
            Some((ip, kind))
        }
        Err(e) => {
            warn!(error = %e, "UPnP GetExternalIPAddress failed; continuing port mapping attempt");
            status.set_public_wan_ip(None);
            None
        }
    };

    let mut requested_lease = options.lease_duration_secs;
    let mut permanent_fallback = requested_lease == 0;
    let mut newly_created: Vec<PortMappingSpec> = Vec::new();
    let mut owned_active: Vec<PortMappingSpec> = Vec::new();

    for spec in specs {
        // 1. Check existing mapping ownership BEFORE touching anything.
        let mut already_owned_by_us = false;
        match get_specific_port_mapping_entry(&gw, spec.port, spec.protocol, options.http_timeout)
            .await
        {
            Ok(Some(existing)) => {
                if is_owned_by_this_instance(&existing, gw.lan_ip, spec) {
                    already_owned_by_us = true;
                    debug!(
                        proto = spec.protocol.as_soap_str(),
                        port = spec.port,
                        "UPnP mapping already owned by this instance; refreshing idempotently"
                    );
                } else {
                    let msg = format!(
                        "UPnP port conflict on {} {}: already mapped to {}:{} ({:?}); refusing to overwrite another device's mapping (adjust `port_offset` in streamd.toml to avoid colliding with Sunshine or another host)",
                        spec.protocol.as_soap_str(),
                        spec.port,
                        existing.internal_client,
                        existing.internal_port,
                        existing.description,
                    );
                    warn!("{msg}");
                    rollback_newly_created(&gw, &newly_created, options.http_timeout).await;
                    return Err(msg);
                }
            }
            Ok(None) => {}
            Err(SoapError::Fault { code: 714, .. }) => {}
            Err(e) => {
                warn!(
                    proto = spec.protocol.as_soap_str(),
                    port = spec.port,
                    error = %e,
                    "UPnP GetSpecificPortMappingEntry failed; refusing blind overwrite"
                );
                rollback_newly_created(&gw, &newly_created, options.http_timeout).await;
                return Err(format!(
                    "failed to inspect existing mapping for {} {}: {e}",
                    spec.protocol.as_soap_str(),
                    spec.port
                ));
            }
        }

        // 2. Add (or idempotently refresh) port mapping, handling 725 OnlyPermanentLeasesSupported.
        let add_res = add_port_mapping(&gw, spec, requested_lease, options.http_timeout).await;
        let final_res = match add_res {
            Ok(()) => Ok(()),
            Err(SoapError::Fault { code: 725, .. }) if requested_lease != 0 => {
                warn!(
                    proto = spec.protocol.as_soap_str(),
                    port = spec.port,
                    "router returned UPnP 725 (OnlyPermanentLeasesSupported); falling back to permanent lease (0)"
                );
                requested_lease = 0;
                permanent_fallback = true;
                add_port_mapping(&gw, spec, 0, options.http_timeout).await
            }
            Err(e) => Err(e),
        };

        match final_res {
            Ok(()) => {
                info!(
                    proto = spec.protocol.as_soap_str(),
                    external_port = spec.port,
                    internal = %format!("{}:{}", gw.lan_ip, spec.port),
                    lease_secs = requested_lease,
                    description = %spec.description,
                    idempotent_refresh = already_owned_by_us,
                    "UPnP port mapping active"
                );
                if !already_owned_by_us {
                    newly_created.push(spec.clone());
                }
                owned_active.push(spec.clone());
            }
            Err(e) => {
                warn!(
                    proto = spec.protocol.as_soap_str(),
                    port = spec.port,
                    error = %e,
                    "UPnP AddPortMapping failed; rolling back newly created mappings in this batch"
                );
                rollback_newly_created(&gw, &newly_created, options.http_timeout).await;
                return Err(format!(
                    "AddPortMapping failed for {} {}: {e}",
                    spec.protocol.as_soap_str(),
                    spec.port
                ));
            }
        }
    }

    status.update(|s| {
        s.state = "mapped".into();
        s.gateway_control_url = Some(gw.control_url.clone());
        s.service_type = Some(gw.service_type.clone());
        s.lan_ip = Some(gw.lan_ip.to_string());
        s.wan_ip = wan_ip.map(|(ip, _)| ip.to_string());
        s.wan_ip_kind = wan_ip.map(|(_, k)| k);
        s.permanent_lease_fallback = permanent_fallback;
        s.lease_duration_secs = Some(requested_lease);
        s.active_mappings = owned_active.clone();
        s.last_error = None;
    });

    Ok((gw, owned_active, requested_lease, permanent_fallback))
}

async fn verify_or_renew_mappings(
    gw: &DiscoveredGateway,
    specs: &[PortMappingSpec],
    lease_secs: u32,
    renew: bool,
    options: &UpnpOptions,
    status: &UpnpStatusHandle,
) -> Result<bool, String> {
    // Refresh WAN IP to notice ISP reconnects or double-NAT changes.
    if let Ok(ip) = get_external_ip_address(gw, options.http_timeout).await {
        let kind = classify_wan_ipv4(ip);
        if kind == WanIpKind::Public {
            status.set_public_wan_ip(Some(ip));
        } else {
            status.set_public_wan_ip(None);
        }
        status.update(|s| {
            s.wan_ip = Some(ip.to_string());
            s.wan_ip_kind = Some(kind);
        });
    }

    for spec in specs {
        match get_specific_port_mapping_entry(gw, spec.port, spec.protocol, options.http_timeout)
            .await
        {
            Ok(Some(existing)) => {
                if !is_owned_by_this_instance(&existing, gw.lan_ip, spec) {
                    warn!(
                        proto = spec.protocol.as_soap_str(),
                        port = spec.port,
                        owner = %existing.internal_client,
                        "UPnP mapping is no longer owned by this instance; triggering recovery"
                    );
                    return Ok(false);
                }
            }
            Ok(None) | Err(SoapError::Fault { code: 714, .. }) => {
                return Ok(false);
            }
            Err(e) => return Err(e.to_string()),
        }

        if renew && lease_secs > 0 {
            add_port_mapping(gw, spec, lease_secs, options.http_timeout)
                .await
                .map_err(|e| format!("lease renewal failed for {}: {e}", spec.port))?;
        }
    }

    if renew && lease_secs > 0 {
        info!(
            count = specs.len(),
            lease_secs, "UPnP port mappings renewed successfully"
        );
    }
    Ok(true)
}

async fn rollback_newly_created(
    gw: &DiscoveredGateway,
    created: &[PortMappingSpec],
    timeout: Duration,
) {
    if created.is_empty() {
        return;
    }
    warn!(
        count = created.len(),
        "rolling back newly created UPnP mappings after partial batch failure"
    );
    cleanup_owned_mappings(gw, created, timeout).await;
}

async fn cleanup_owned_mappings(
    gw: &DiscoveredGateway,
    specs: &[PortMappingSpec],
    timeout: Duration,
) {
    for spec in specs {
        match get_specific_port_mapping_entry(gw, spec.port, spec.protocol, timeout).await {
            Ok(Some(existing)) => {
                if !is_owned_by_this_instance(&existing, gw.lan_ip, spec) {
                    warn!(
                        proto = spec.protocol.as_soap_str(),
                        port = spec.port,
                        owner = %existing.internal_client,
                        description = %existing.description,
                        "skipping UPnP DeletePortMapping: mapping belongs to another device"
                    );
                    continue;
                }
                match delete_port_mapping(gw, spec.port, spec.protocol, timeout).await {
                    Ok(()) => {
                        info!(
                            proto = spec.protocol.as_soap_str(),
                            port = spec.port,
                            "UPnP port mapping removed cleanly"
                        );
                    }
                    Err(e) => {
                        warn!(
                            proto = spec.protocol.as_soap_str(),
                            port = spec.port,
                            error = %e,
                            "UPnP DeletePortMapping failed during cleanup"
                        );
                    }
                }
            }
            Ok(None) | Err(SoapError::Fault { code: 714, .. }) => {
                debug!(
                    proto = spec.protocol.as_soap_str(),
                    port = spec.port,
                    "UPnP mapping already absent during cleanup"
                );
            }
            Err(e) => {
                warn!(
                    proto = spec.protocol.as_soap_str(),
                    port = spec.port,
                    error = %e,
                    "skipping UPnP DeletePortMapping: could not re-verify ownership"
                );
            }
        }
    }
}

fn is_owned_by_this_instance(
    existing: &ExistingPortMapping,
    lan_ip: Ipv4Addr,
    spec: &PortMappingSpec,
) -> bool {
    existing.internal_client.trim() == lan_ip.to_string()
        && existing.internal_port == spec.port
        && existing.description.trim() == spec.description
}

/// Discover an IGD gateway via SSDP M-SEARCH and fetch its WANIPConnection/WANPPPConnection control URL.
pub async fn discover_gateway(options: &UpnpOptions) -> Result<DiscoveredGateway, String> {
    let sock = UdpSocket::bind(SocketAddrV4::new(options.ssdp_bind_ip, 0))
        .await
        .map_err(|e| format!("failed to bind SSDP discovery socket: {e}"))?;

    let target = SocketAddr::V4(options.ssdp_target);
    for st in SSDP_SEARCH_TARGETS {
        let msearch = format!(
            "M-SEARCH * HTTP/1.1\r\n\
             HOST: {}:{}\r\n\
             MAN: \"ssdp:discover\"\r\n\
             MX: 2\r\n\
             ST: {st}\r\n\r\n",
            options.ssdp_target.ip(),
            options.ssdp_target.port()
        );
        let _ = sock.send_to(msearch.as_bytes(), target).await;
    }

    let deadline = tokio::time::Instant::now() + options.discovery_timeout;
    let mut collect_deadline: Option<tokio::time::Instant> = None;
    let mut locations: Vec<(Option<Ipv4Addr>, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut buf = [0u8; 2048];

    loop {
        let now = tokio::time::Instant::now();
        let active_deadline = match collect_deadline {
            Some(cd) => deadline.min(cd),
            None => deadline,
        };
        if now >= active_deadline {
            break;
        }
        let recv_wait = active_deadline.saturating_duration_since(now);
        match tokio::time::timeout(recv_wait, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, peer))) => {
                if let Some(loc) = extract_http_header(&buf[..n], "location") {
                    if seen.insert(loc.clone()) {
                        let peer_v4 = match peer {
                            SocketAddr::V4(v4) => Some(*v4.ip()),
                            SocketAddr::V6(_) => None,
                        };
                        locations.push((peer_v4, loc));
                        if collect_deadline.is_none() {
                            collect_deadline = Some(
                                tokio::time::Instant::now() + options.multi_gateway_collect_window,
                            );
                        }
                    }
                }
            }
            Ok(Err(e)) => {
                debug!(error = %e, "SSDP recv error");
                break;
            }
            Err(_) => break,
        }
    }

    if locations.is_empty() {
        return Err("no UPnP IGD gateway responded to SSDP M-SEARCH".into());
    }

    let mut candidates: Vec<DiscoveredGateway> = Vec::new();
    let mut last_err = String::new();
    for (peer_v4, loc) in locations {
        match inspect_igd_description(&loc, peer_v4, options.http_timeout).await {
            Ok(mut gw) => {
                if let Ok(ip) = get_external_ip_address(&gw, options.http_timeout).await {
                    gw.wan_ip = Some(ip);
                }
                candidates.push(gw);
            }
            Err(e) => {
                debug!(location = %loc, error = %e, "ignoring non-IGD or invalid UPnP device");
                last_err = e;
            }
        }
    }

    if candidates.is_empty() {
        return Err(format!(
            "discovered UPnP device(s) but none exposed WANIPConnection/WANPPPConnection ({last_err})"
        ));
    }

    let default_gw = options
        .preferred_gateway_ip
        .or_else(detect_default_gateway_ipv4);

    if candidates.len() > 1 {
        info!(
            candidate_count = candidates.len(),
            default_gateway = ?default_gw,
            "multiple UPnP IGD gateways detected on LAN; ranking by default route and public WAN IP"
        );
        for (idx, c) in candidates.iter().enumerate() {
            let matches_default = default_gw.is_some() && c.gateway_ip == default_gw;
            let wan_kind = c.wan_ip.map(classify_wan_ipv4);
            info!(
                index = idx,
                friendly_name = c.friendly_name.as_deref().unwrap_or("unknown"),
                gateway_ip = ?c.gateway_ip,
                control_url = %c.control_url,
                wan_ip = ?c.wan_ip,
                wan_ip_kind = ?wan_kind,
                matches_default_gateway = matches_default,
                "UPnP IGD candidate"
            );
        }
    }

    let best = select_best_gateway(candidates, default_gw)
        .ok_or_else(|| "no valid UPnP IGD gateway candidate".to_string())?;
    Ok(best)
}

/// Choose the highest-priority UPnP IGD gateway when multiple routers/APs respond on the LAN.
///
/// Ranking priority:
/// 1. Matches the host's default route gateway IPv4 (traffic actually exits through it)
/// 2. Reports a publicly routable WAN IPv4 (avoids secondary APs / double-NAT sub-routers)
/// 3. Reports any valid WAN IPv4
///
/// Ties preserve discovery order.
fn select_best_gateway(
    mut candidates: Vec<DiscoveredGateway>,
    default_gateway: Option<Ipv4Addr>,
) -> Option<DiscoveredGateway> {
    if candidates.is_empty() {
        return None;
    }
    let score = |gw: &DiscoveredGateway| -> (bool, bool, bool) {
        let matches_default = default_gateway.is_some() && gw.gateway_ip == default_gateway;
        let is_public_wan = gw.wan_ip.map(classify_wan_ipv4) == Some(WanIpKind::Public);
        let has_wan_ip = gw.wan_ip.is_some();
        (matches_default, is_public_wan, has_wan_ip)
    };

    let mut best_idx = 0usize;
    let mut best_score = score(&candidates[0]);
    for (idx, cand) in candidates.iter().enumerate().skip(1) {
        let s = score(cand);
        if s > best_score {
            best_score = s;
            best_idx = idx;
        }
    }
    Some(candidates.swap_remove(best_idx))
}

/// Detect the host's active IPv4 default gateway from `/proc/net/route` on Linux.
fn detect_default_gateway_ipv4() -> Option<Ipv4Addr> {
    #[cfg(target_os = "linux")]
    {
        let content = std::fs::read_to_string("/proc/net/route").ok()?;
        parse_linux_proc_net_route_default_gateway(&content)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Parse `/proc/net/route` and return the IPv4 default gateway with the lowest metric.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_linux_proc_net_route_default_gateway(contents: &str) -> Option<Ipv4Addr> {
    const RTF_UP: u32 = 0x0001;
    const RTF_GATEWAY: u32 = 0x0002;

    let mut best: Option<(u32, Ipv4Addr)> = None;
    for line in contents.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 8 {
            continue;
        }
        let dest = cols[1];
        let gw_hex = cols[2];
        let flags_hex = cols[3];
        let metric_str = cols[6];
        let mask = cols[7];

        if dest != "00000000" || mask != "00000000" {
            continue;
        }
        let Ok(flags) = u32::from_str_radix(flags_hex, 16) else {
            continue;
        };
        if (flags & (RTF_UP | RTF_GATEWAY)) != (RTF_UP | RTF_GATEWAY) {
            continue;
        }
        let Ok(gw_raw) = u32::from_str_radix(gw_hex, 16) else {
            continue;
        };
        // Linux /proc/net/route prints __be32 in host byte order (%08X), so to_ne_bytes()
        // recovers network-order octets on both little-endian (ARMv7/x86_64) and big-endian Linux.
        let gw_ip = Ipv4Addr::from(gw_raw.to_ne_bytes());
        if gw_ip.is_unspecified() {
            continue;
        }
        let metric = metric_str.parse::<u32>().unwrap_or(u32::MAX);
        if best.map(|(m, _)| metric < m).unwrap_or(true) {
            best = Some((metric, gw_ip));
        }
    }
    best.map(|(_, ip)| ip)
}

async fn inspect_igd_description(
    location: &str,
    peer_v4: Option<Ipv4Addr>,
    timeout: Duration,
) -> Result<DiscoveredGateway, String> {
    let loc_url = ParsedHttpUrl::parse(location)?;
    let (status, body) =
        http_request(&loc_url, "GET", &[("Connection", "close")], None, timeout).await?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "gateway description GET {location} returned HTTP {status}"
        ));
    }
    let xml = String::from_utf8_lossy(&body);
    let friendly_name = extract_xml_tag_ci(&xml, "friendlyName")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let base_url = extract_xml_tag_ci(&xml, "URLBase")
        .and_then(|u| ParsedHttpUrl::parse(u.trim()).ok())
        .unwrap_or_else(|| loc_url.clone());

    let (service_type, raw_control_url) = extract_wan_service(&xml)
        .ok_or_else(|| format!("no WANIPConnection/WANPPPConnection service in {location}"))?;

    let parsed_control = base_url.resolve_relative(&raw_control_url)?;
    let gateway_ip = parsed_control.host.parse::<Ipv4Addr>().ok().or(peer_v4);
    let lan_ip = detect_lan_ip_for_gateway(&parsed_control.host, parsed_control.port)?;

    Ok(DiscoveredGateway {
        control_url: parsed_control.as_url_string(),
        service_type,
        lan_ip,
        gateway_ip,
        friendly_name,
        wan_ip: None,
        parsed_control,
    })
}

fn detect_lan_ip_for_gateway(gateway_host: &str, gateway_port: u16) -> Result<Ipv4Addr, String> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0")
        .map_err(|e| format!("failed to bind route-probe UDP socket: {e}"))?;
    sock.connect((gateway_host, gateway_port)).map_err(|e| {
        format!("failed to determine local route to gateway {gateway_host}:{gateway_port}: {e}")
    })?;
    match sock
        .local_addr()
        .map_err(|e| format!("route-probe local_addr failed: {e}"))?
        .ip()
    {
        IpAddr::V4(v4) => Ok(v4),
        IpAddr::V6(_) => Err("gateway resolved to IPv6; UPnP IGD requires IPv4".into()),
    }
}

async fn get_external_ip_address(
    gw: &DiscoveredGateway,
    timeout: Duration,
) -> Result<Ipv4Addr, SoapError> {
    let body = format!(
        "<?xml version=\"1.0\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body>\
         <u:GetExternalIPAddress xmlns:u=\"{}\"/>\
         </s:Body>\
         </s:Envelope>",
        gw.service_type
    );
    let resp = soap_action(gw, "GetExternalIPAddress", &body, timeout).await?;
    let raw = extract_xml_tag_ci(&resp, "NewExternalIPAddress")
        .ok_or_else(|| SoapError::Transport("missing NewExternalIPAddress in SOAP reply".into()))?;
    raw.trim()
        .parse::<Ipv4Addr>()
        .map_err(|e| SoapError::Transport(format!("invalid external IP `{raw}`: {e}")))
}

async fn get_specific_port_mapping_entry(
    gw: &DiscoveredGateway,
    external_port: u16,
    protocol: UpnpProtocol,
    timeout: Duration,
) -> Result<Option<ExistingPortMapping>, SoapError> {
    let body = format!(
        "<?xml version=\"1.0\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body>\
         <u:GetSpecificPortMappingEntry xmlns:u=\"{}\">\
         <NewRemoteHost></NewRemoteHost>\
         <NewExternalPort>{external_port}</NewExternalPort>\
         <NewProtocol>{}</NewProtocol>\
         </u:GetSpecificPortMappingEntry>\
         </s:Body>\
         </s:Envelope>",
        gw.service_type,
        protocol.as_soap_str()
    );
    match soap_action(gw, "GetSpecificPortMappingEntry", &body, timeout).await {
        Ok(resp) => {
            let internal_client = extract_xml_tag_ci(&resp, "NewInternalClient")
                .unwrap_or_default()
                .trim()
                .to_string();
            let internal_port = extract_xml_tag_ci(&resp, "NewInternalPort")
                .and_then(|v| v.trim().parse::<u16>().ok())
                .unwrap_or(0);
            let enabled = extract_xml_tag_ci(&resp, "NewEnabled")
                .map(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
                .unwrap_or(true);
            let description = extract_xml_tag_ci(&resp, "NewPortMappingDescription")
                .unwrap_or_default()
                .trim()
                .to_string();
            let lease_duration = extract_xml_tag_ci(&resp, "NewLeaseDuration")
                .and_then(|v| v.trim().parse::<u32>().ok())
                .unwrap_or(0);
            Ok(Some(ExistingPortMapping {
                internal_client,
                internal_port,
                enabled,
                description,
                lease_duration,
            }))
        }
        Err(SoapError::Fault { code: 714, .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

async fn add_port_mapping(
    gw: &DiscoveredGateway,
    spec: &PortMappingSpec,
    lease_secs: u32,
    timeout: Duration,
) -> Result<(), SoapError> {
    let body = format!(
        "<?xml version=\"1.0\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body>\
         <u:AddPortMapping xmlns:u=\"{}\">\
         <NewRemoteHost></NewRemoteHost>\
         <NewExternalPort>{}</NewExternalPort>\
         <NewProtocol>{}</NewProtocol>\
         <NewInternalPort>{}</NewInternalPort>\
         <NewInternalClient>{}</NewInternalClient>\
         <NewEnabled>1</NewEnabled>\
         <NewPortMappingDescription>{}</NewPortMappingDescription>\
         <NewLeaseDuration>{lease_secs}</NewLeaseDuration>\
         </u:AddPortMapping>\
         </s:Body>\
         </s:Envelope>",
        gw.service_type,
        spec.port,
        spec.protocol.as_soap_str(),
        spec.port,
        gw.lan_ip,
        escape_xml(&spec.description),
    );
    let _ = soap_action(gw, "AddPortMapping", &body, timeout).await?;
    Ok(())
}

async fn delete_port_mapping(
    gw: &DiscoveredGateway,
    external_port: u16,
    protocol: UpnpProtocol,
    timeout: Duration,
) -> Result<(), SoapError> {
    let body = format!(
        "<?xml version=\"1.0\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body>\
         <u:DeletePortMapping xmlns:u=\"{}\">\
         <NewRemoteHost></NewRemoteHost>\
         <NewExternalPort>{external_port}</NewExternalPort>\
         <NewProtocol>{}</NewProtocol>\
         </u:DeletePortMapping>\
         </s:Body>\
         </s:Envelope>",
        gw.service_type,
        protocol.as_soap_str()
    );
    let _ = soap_action(gw, "DeletePortMapping", &body, timeout).await?;
    Ok(())
}

async fn soap_action(
    gw: &DiscoveredGateway,
    action: &str,
    xml_body: &str,
    timeout: Duration,
) -> Result<String, SoapError> {
    let soap_action_hdr = format!("\"{}#{action}\"", gw.service_type);
    let (status, resp_bytes) = http_request(
        &gw.parsed_control,
        "POST",
        &[
            ("Content-Type", "text/xml; charset=\"utf-8\""),
            ("SOAPAction", &soap_action_hdr),
            ("Connection", "close"),
        ],
        Some(xml_body.as_bytes()),
        timeout,
    )
    .await
    .map_err(SoapError::Transport)?;

    let resp_text = String::from_utf8_lossy(&resp_bytes).into_owned();
    if (200..300).contains(&status) {
        return Ok(resp_text);
    }

    if let Some(code) =
        extract_xml_tag_ci(&resp_text, "errorCode").and_then(|s| s.trim().parse::<u16>().ok())
    {
        let description = extract_xml_tag_ci(&resp_text, "errorDescription")
            .unwrap_or_else(|| format!("HTTP {status}"))
            .trim()
            .to_string();
        return Err(SoapError::Fault { code, description });
    }

    Err(SoapError::Transport(format!(
        "SOAP {action} returned HTTP {status}"
    )))
}

async fn http_request(
    url: &ParsedHttpUrl,
    method: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    let mut stream =
        tokio::time::timeout(timeout, TcpStream::connect((url.host.as_str(), url.port)))
            .await
            .map_err(|_| format!("TCP connect timeout to {}:{}", url.host, url.port))?
            .map_err(|e| format!("TCP connect to {}:{} failed: {e}", url.host, url.port))?;

    let mut req = format!(
        "{method} {} HTTP/1.1\r\nHost: {}:{}\r\n",
        url.path, url.host, url.port
    );
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = body {
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");

    tokio::time::timeout(timeout, async {
        stream.write_all(req.as_bytes()).await?;
        if let Some(b) = body {
            stream.write_all(b).await?;
        }
        stream.flush().await
    })
    .await
    .map_err(|_| "HTTP write timeout".to_string())?
    .map_err(|e| format!("HTTP write error: {e}"))?;

    let mut raw = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let deadline = tokio::time::Instant::now() + timeout;

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err("HTTP read timeout".into());
        }
        let n = match tokio::time::timeout(remaining, stream.read(&mut tmp)).await {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(format!("HTTP read error: {e}")),
            Err(_) => return Err("HTTP read timeout".into()),
        };
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&tmp[..n]);
        if raw.len() > MAX_HTTP_RESPONSE_BYTES {
            return Err("HTTP response exceeded 256 KiB safety limit".into());
        }
        if let Some(hdr_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let hdr_slice = &raw[..hdr_end + 4];
            let body_slice = &raw[hdr_end + 4..];
            if let Some(cl) = extract_http_header(hdr_slice, "content-length")
                .and_then(|v| v.parse::<usize>().ok())
            {
                if body_slice.len() >= cl {
                    break;
                }
            }
        }
    }

    let hdr_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response (missing header terminator)".to_string())?;
    let mut headers = [httparse::EMPTY_HEADER; 48];
    let mut parsed = httparse::Response::new(&mut headers);
    let _ = parsed
        .parse(&raw[..hdr_end + 4])
        .map_err(|e| format!("HTTP response parse error: {e}"))?;
    let status = parsed.code.unwrap_or(0);

    let is_chunked = parsed.headers.iter().any(|h| {
        h.name.eq_ignore_ascii_case("transfer-encoding")
            && std::str::from_utf8(h.value)
                .map(|v| v.to_ascii_lowercase().contains("chunked"))
                .unwrap_or(false)
    });
    let body_raw = &raw[hdr_end + 4..];
    let body_out = if is_chunked {
        decode_chunked_body(body_raw)
    } else if let Some(cl) = parsed
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("content-length"))
        .and_then(|h| std::str::from_utf8(h.value).ok())
        .and_then(|v| v.trim().parse::<usize>().ok())
    {
        body_raw[..cl.min(body_raw.len())].to_vec()
    } else {
        body_raw.to_vec()
    };

    Ok((status, body_out))
}

fn decode_chunked_body(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut pos = 0usize;
    while pos < raw.len() {
        let Some(rel_crlf) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_str = std::str::from_utf8(&raw[pos..pos + rel_crlf])
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let Ok(chunk_len) = usize::from_str_radix(size_str, 16) else {
            break;
        };
        pos += rel_crlf + 2;
        if chunk_len == 0 || pos + chunk_len > raw.len() {
            break;
        }
        out.extend_from_slice(&raw[pos..pos + chunk_len]);
        pos += chunk_len;
        if raw[pos..].starts_with(b"\r\n") {
            pos += 2;
        }
    }
    out
}

fn extract_http_header(raw: &[u8], name: &str) -> Option<String> {
    let text = std::str::from_utf8(raw).ok()?;
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case(name) {
                let val = v.trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn extract_wan_service(xml: &str) -> Option<(String, String)> {
    let lower = xml.to_ascii_lowercase();
    let mut search_from = 0usize;
    let mut best: Option<(usize, String, String)> = None;

    while let Some(rel_start) = lower[search_from..].find("<service>") {
        let start = search_from + rel_start;
        let Some(rel_end) = lower[start..].find("</service>") else {
            break;
        };
        let end = start + rel_end + "</service>".len();
        let block = &xml[start..end];
        search_from = end;

        let Some(st) = extract_xml_tag_ci(block, "serviceType") else {
            continue;
        };
        let st_trim = st.trim();
        let Some(prio) = SUPPORTED_SERVICE_TYPES
            .iter()
            .position(|&supported| supported.eq_ignore_ascii_case(st_trim))
        else {
            continue;
        };
        let Some(ctrl) = extract_xml_tag_ci(block, "controlURL") else {
            continue;
        };
        let ctrl_trim = ctrl.trim();
        if ctrl_trim.is_empty() {
            continue;
        }
        let replace = best.as_ref().map(|(bp, _, _)| prio < *bp).unwrap_or(true);
        if replace {
            best = Some((prio, st_trim.to_string(), ctrl_trim.to_string()));
        }
    }

    best.map(|(_, st, ctrl)| (st, ctrl))
}

/// Case-insensitive XML tag text extractor that handles optional namespace prefixes (`u:`, `s:`).
fn extract_xml_tag_ci(xml: &str, tag: &str) -> Option<String> {
    let lower = xml.to_ascii_lowercase();
    let target = tag.to_ascii_lowercase();
    let mut pos = 0usize;

    while let Some(rel_lt) = lower[pos..].find('<') {
        let lt = pos + rel_lt;
        let Some(rel_gt) = lower[lt..].find('>') else {
            break;
        };
        let gt = lt + rel_gt;
        let tag_inner = lower[lt + 1..gt].trim();
        pos = gt + 1;

        if tag_inner.starts_with('/') || tag_inner.ends_with('/') {
            continue;
        }
        let tag_name_full = tag_inner.split_whitespace().next().unwrap_or("");
        let local_name = tag_name_full.rsplit(':').next().unwrap_or(tag_name_full);
        if local_name != target {
            continue;
        }

        // Find matching closing tag `</...tag>`
        let mut close_pos = pos;
        while let Some(rel_clt) = lower[close_pos..].find("</") {
            let clt = close_pos + rel_clt;
            let Some(rel_cgt) = lower[clt..].find('>') else {
                break;
            };
            let cgt = clt + rel_cgt;
            let close_name_full = lower[clt + 2..cgt].trim();
            let close_local = close_name_full
                .rsplit(':')
                .next()
                .unwrap_or(close_name_full);
            if close_local == target {
                return Some(xml[pos..clt].to_string());
            }
            close_pos = cgt + 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wan_ip_classification_detects_public_private_cgnat_and_non_routable() {
        assert_eq!(
            classify_wan_ipv4(Ipv4Addr::new(8, 8, 8, 8)),
            WanIpKind::Public
        );
        assert_eq!(
            classify_wan_ipv4(Ipv4Addr::new(192, 168, 1, 1)),
            WanIpKind::PrivateRfc1918
        );
        assert_eq!(
            classify_wan_ipv4(Ipv4Addr::new(10, 0, 0, 1)),
            WanIpKind::PrivateRfc1918
        );
        assert_eq!(
            classify_wan_ipv4(Ipv4Addr::new(172, 16, 5, 4)),
            WanIpKind::PrivateRfc1918
        );
        assert_eq!(
            classify_wan_ipv4(Ipv4Addr::new(100, 64, 0, 1)),
            WanIpKind::Cgnat
        );
        assert_eq!(
            classify_wan_ipv4(Ipv4Addr::new(100, 127, 255, 254)),
            WanIpKind::Cgnat
        );
        assert_eq!(
            classify_wan_ipv4(Ipv4Addr::new(100, 128, 0, 1)),
            WanIpKind::Public
        );
        assert_eq!(
            classify_wan_ipv4(Ipv4Addr::new(0, 0, 0, 0)),
            WanIpKind::NonRoutable
        );
        assert_eq!(
            classify_wan_ipv4(Ipv4Addr::new(169, 254, 1, 1)),
            WanIpKind::NonRoutable
        );
    }

    #[test]
    fn build_gamestream_mappings_excludes_management_and_optional_rtsp_udp() {
        let ports = BoundPorts {
            http: 48989,
            https: 48984,
            rtsp: 49010,
            rtsp_udp: Some(49010),
            video: 48998,
            control: 48999,
            audio: 49000,
            management: Some(47991),
        };
        let list = build_gamestream_mappings(&ports, "PicoKVM-GameStream");
        assert_eq!(list.len(), 7);
        assert!(list
            .iter()
            .all(|m| m.port != 47991 && m.port != 5353 && m.port != 22));
        assert!(list
            .iter()
            .any(|m| m.protocol == UpnpProtocol::Udp && m.port == 49010));

        // When rtsp_udp is None, UDP RTSP must not be mapped
        let ports_no_udp_rtsp = BoundPorts {
            rtsp_udp: None,
            ..ports
        };
        let list2 = build_gamestream_mappings(&ports_no_udp_rtsp, "PicoKVM");
        assert_eq!(list2.len(), 6);
        assert!(!list2
            .iter()
            .any(|m| m.protocol == UpnpProtocol::Udp && m.port == 49010));
    }

    #[test]
    fn xml_wan_service_extraction_supports_wanip_and_wanppp() {
        let igd_xml = r#"<?xml version="1.0"?>
        <root><device><serviceList>
          <service>
            <serviceType>urn:schemas-upnp-org:service:WANPPPConnection:1</serviceType>
            <controlURL>/ctl/PPP</controlURL>
          </service>
        </serviceList></device></root>"#;
        let (st, ctrl) = extract_wan_service(igd_xml).unwrap();
        assert_eq!(st, "urn:schemas-upnp-org:service:WANPPPConnection:1");
        assert_eq!(ctrl, "/ctl/PPP");
    }

    #[test]
    fn parse_linux_proc_net_route_default_gateway_picks_lowest_metric() {
        // E901A8C0 on little-endian = 192.168.1.233; 9901A8C0 = 192.168.1.153
        let expected_primary = Ipv4Addr::from(0xE901_A8C0u32.to_ne_bytes());
        let proc_route = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00000000\t9901A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
eth0\t00000000\tE901A8C0\t0003\t0\t0\t0\t00000000\t0\t0\t0
eth0\t0001A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0
";
        assert_eq!(
            parse_linux_proc_net_route_default_gateway(proc_route),
            Some(expected_primary)
        );
        assert_eq!(
            parse_linux_proc_net_route_default_gateway("Iface\tDestination\tGateway\n"),
            None
        );
    }

    #[test]
    fn select_best_gateway_prefers_default_route_and_public_wan() {
        let make_gw = |name: &str, gw_ip: Ipv4Addr, wan_ip: Option<Ipv4Addr>| DiscoveredGateway {
            control_url: format!("http://{gw_ip}:1900/ctl"),
            service_type: "urn:schemas-upnp-org:service:WANIPConnection:1".into(),
            lan_ip: Ipv4Addr::new(192, 168, 1, 23),
            gateway_ip: Some(gw_ip),
            friendly_name: Some(name.into()),
            wan_ip,
            parsed_control: ParsedHttpUrl {
                host: gw_ip.to_string(),
                port: 1900,
                path: "/ctl".into(),
            },
        };

        let secondary_ap = make_gw(
            "TL-WDR7660",
            Ipv4Addr::new(192, 168, 1, 153),
            Some(Ipv4Addr::new(192, 168, 1, 153)),
        );
        let main_router = make_gw(
            "R6400",
            Ipv4Addr::new(192, 168, 1, 233),
            Some(Ipv4Addr::new(183, 34, 160, 163)),
        );

        // Even when secondary AP replies first, default gateway + public WAN wins
        let chosen = select_best_gateway(
            vec![secondary_ap.clone(), main_router.clone()],
            Some(Ipv4Addr::new(192, 168, 1, 233)),
        )
        .unwrap();
        assert_eq!(chosen.gateway_ip, Some(Ipv4Addr::new(192, 168, 1, 233)));

        // Even without OS default route info (e.g. non-Linux), public WAN beats private RFC1918 AP
        let chosen_no_route =
            select_best_gateway(vec![secondary_ap.clone(), main_router], None).unwrap();
        assert_eq!(
            chosen_no_route.gateway_ip,
            Some(Ipv4Addr::new(192, 168, 1, 233))
        );

        // When default gateway is behind CGNAT, still prefer actual default gateway over unrelated AP
        let cgnat_main = make_gw(
            "MainCGNAT",
            Ipv4Addr::new(192, 168, 1, 1),
            Some(Ipv4Addr::new(100, 64, 1, 2)),
        );
        let chosen_cgnat = select_best_gateway(
            vec![secondary_ap, cgnat_main],
            Some(Ipv4Addr::new(192, 168, 1, 1)),
        )
        .unwrap();
        assert_eq!(chosen_cgnat.gateway_ip, Some(Ipv4Addr::new(192, 168, 1, 1)));
    }
}
