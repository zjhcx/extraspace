//! Zero-configuration UDP LAN discovery for experimental TCP fallback.
//!
//! When USB is unavailable and the user has enabled TCP transport in Settings,
//! the host broadcasts [`DISCOVERY_MAGIC`] to [`ports::DISCOVERY`] (`27187`) and
//! listens briefly for a [`DiscoveryReply`] from an open Extraspace companion app
//! on the same local network.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use tokio::net::UdpSocket;
use tracing::debug;
use xs_proto::{ports, DiscoveryReply, DISCOVERY_MAGIC};

/// Broadcasts a discovery probe on the local network and returns the first
/// responding tablet's IP address and metadata.
pub async fn discover_lan_tablet(timeout: Duration) -> Option<(IpAddr, DiscoveryReply)> {
    let targets = broadcast_targets(ports::DISCOVERY);
    discover_from_targets(&targets, timeout).await
}

async fn discover_from_targets(
    targets: &[SocketAddr],
    timeout: Duration,
) -> Option<(IpAddr, DiscoveryReply)> {
    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok()?;
    let _ = sock.set_broadcast(true);

    for addr in targets {
        let _ = sock.send_to(DISCOVERY_MAGIC, addr).await;
    }

    let deadline = tokio::time::Instant::now() + timeout;
    let resend_at = tokio::time::Instant::now() + Duration::from_millis(150);
    let mut resent = false;
    let mut buf = [0u8; 1024];

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return None;
        }
        let wait = if !resent && resend_at < deadline {
            resend_at.saturating_duration_since(now)
        } else {
            deadline.saturating_duration_since(now)
        };

        match tokio::time::timeout(wait, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, peer))) => {
                if let Ok(reply) = serde_json::from_slice::<DiscoveryReply>(&buf[..n]) {
                    if reply.magic == "XSPA" {
                        debug!(
                            ip = %peer.ip(),
                            device = %reply.device_name,
                            "discovered tablet over LAN UDP"
                        );
                        return Some((peer.ip(), reply));
                    }
                }
            }
            Ok(Err(_)) => return None,
            Err(_) => {
                if !resent && tokio::time::Instant::now() >= resend_at {
                    resent = true;
                    for addr in targets {
                        let _ = sock.send_to(DISCOVERY_MAGIC, addr).await;
                    }
                }
            }
        }
    }
}

fn broadcast_targets(port: u16) -> Vec<SocketAddr> {
    let mut out = vec![SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::BROADCAST, port))];
    // Also add the directed /24 subnet broadcast for the outbound interface so
    // discovery still works when no default route exists for 255.255.255.255.
    if let Ok(probe) = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) {
        if probe.connect(("192.0.2.1", 80)).is_ok() {
            if let Ok(SocketAddr::V4(local)) = probe.local_addr() {
                let octets = local.ip().octets();
                if !local.ip().is_loopback() && octets[0] != 0 {
                    let directed = Ipv4Addr::new(octets[0], octets[1], octets[2], 255);
                    let addr = SocketAddr::V4(SocketAddrV4::new(directed, port));
                    if !out.contains(&addr) {
                        out.push(addr);
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn discovers_simulated_tablet_over_udp_loopback() {
        let server = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let server_addr = server.local_addr().unwrap();

        tokio::spawn(async move {
            let mut buf = [0u8; 256];
            let (n, peer) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], DISCOVERY_MAGIC);
            let reply = DiscoveryReply {
                magic: "XSPA".into(),
                protocol_version: xs_proto::PROTOCOL_VERSION,
                control_port: ports::CONTROL,
                device_name: "Test_Tablet".into(),
            };
            let bytes = serde_json::to_vec(&reply).unwrap();
            server.send_to(&bytes, peer).await.unwrap();
        });

        let found = discover_from_targets(&[server_addr], Duration::from_millis(300)).await;
        let (ip, reply) = found.expect("loopback discovery should succeed");
        assert_eq!(ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(reply.device_name, "Test_Tablet");
    }
}
