//! Async mDNS broadcaster and query responder for `_nvstream._tcp.local.`.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use gamestream_protocol::mdns::{
    build_announcement_packet, is_matching_query, MdnsServiceInfo, MDNS_MULTICAST_ADDR, MDNS_PORT,
};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tracing::{debug, info, warn};

/// Spawn the mDNS advertiser/responder loop. Fails gracefully if port 5353 multicast is unavailable.
pub async fn run_mdns_service(info: MdnsServiceInfo, mut shutdown: watch::Receiver<bool>) {
    let sock = match bind_mdns_socket(info.ipv4) {
        Ok(s) => s,
        Err(e) => {
            warn!(error = %e, "mDNS socket unavailable (manual IP connection still works)");
            return;
        }
    };

    let mcast_target = SocketAddr::V4(SocketAddrV4::new(MDNS_MULTICAST_ADDR, MDNS_PORT));
    let announce_pkt = build_announcement_packet(&info, None);
    let _ = sock.send_to(&announce_pkt, mcast_target).await;
    info!(
        service = "_nvstream._tcp.local.",
        instance = %info.instance_name,
        ip = %info.ipv4,
        port = info.http_port,
        "mDNS discovery active"
    );

    let mut interval = tokio::time::interval(Duration::from_secs(30));
    let mut recv_buf = [0u8; 1500];

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                // Send RFC 6762 goodbye packet (TTL = 0)
                let goodbye = build_announcement_packet(&info, Some(0));
                let _ = sock.send_to(&goodbye, mcast_target).await;
                break;
            }
            _ = interval.tick() => {
                let _ = sock.send_to(&announce_pkt, mcast_target).await;
            }
            recv = sock.recv_from(&mut recv_buf) => {
                if let Ok((len, peer)) = recv {
                    if is_matching_query(&recv_buf[..len], &info) {
                        debug!(%peer, "answering mDNS _nvstream._tcp query");
                        let _ = sock.send_to(&announce_pkt, mcast_target).await;
                    }
                }
            }
        }
    }
}

fn bind_mdns_socket(iface_ip: Ipv4Addr) -> Result<UdpSocket, std::io::Error> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    {
        let _ = socket.set_reuse_port(true);
    }
    let bind_addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MDNS_PORT);
    socket.bind(&bind_addr.into())?;
    let _ = socket.join_multicast_v4(&MDNS_MULTICAST_ADDR, &iface_ip);
    let _ = socket.join_multicast_v4(&MDNS_MULTICAST_ADDR, &Ipv4Addr::UNSPECIFIED);
    let _ = socket.set_multicast_ttl_v4(255);
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket.into())
}
