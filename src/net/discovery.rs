use crate::net::protocol::{
    is_allowed_lan_ip, now_unix_ms, sanitize_display_text, DiscoveryBeacon,
};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const BEACON_INTERVAL: Duration = Duration::from_millis(1500);
const PEER_EXPIRE_DURATION: Duration = Duration::from_secs(6);
const LOCAL_IP_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const MAX_TRACKED_PEERS: usize = 64;
const MAX_PEER_HOSTNAME_CHARS: usize = 64;
const MAX_DEVICE_ID_LEN: usize = 128;

/// Information about a discovered LanBridge peer on the local network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerInfo {
    pub device_id: String,
    pub hostname: String,
    pub ip: String,
    pub audio_port: u16,
    pub file_port: u16,
    pub sending_sys: bool,
    pub sending_mic: bool,
    pub last_seen_ms: u64,
}

#[derive(Debug, Clone)]
struct TrackedPeer {
    info: PeerInfo,
    last_seen_instant: Instant,
}

/// Detects primary local LAN IPv4 addresses (RFC1918 private + link-local only) using
/// non-transmitting UDP routing probes against private/link-local targets.
///
/// Works 100% offline on local networks (including direct PC-to-PC Ethernet or offline Wi-Fi)
/// without external crates, public IP literals, or internet traffic.
pub fn detect_local_lan_ips() -> Vec<String> {
    // UDP connect() only inspects the OS routing table and does not send packets.
    const PROBE_TARGETS: &[&str] = &[
        "192.168.1.1:80",
        "192.168.0.1:80",
        "10.0.0.1:80",
        "172.16.0.1:80",
        "169.254.1.1:80",
    ];

    let mut private_ips: Vec<Ipv4Addr> = Vec::new();
    let mut link_local_ips: Vec<Ipv4Addr> = Vec::new();

    for target in PROBE_TARGETS {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(target).is_ok() {
                if let Ok(SocketAddr::V4(local)) = sock.local_addr() {
                    let ip = *local.ip();
                    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() {
                        continue;
                    }
                    if ip.is_private() {
                        if !private_ips.contains(&ip) {
                            private_ips.push(ip);
                        }
                    } else if ip.is_link_local() && !link_local_ips.contains(&ip) {
                        link_local_ips.push(ip);
                    }
                }
            }
        }
    }

    private_ips
        .into_iter()
        .chain(link_local_ips)
        .map(|ip| ip.to_string())
        .collect()
}

/// UDP broadcast LAN peer discovery service (default port 45800).
pub struct DiscoveryService {
    bound_port: u16,
    bind_error: Option<String>,
    sending_sys: Arc<AtomicBool>,
    sending_mic: Arc<AtomicBool>,
    advertised_audio_port: Arc<AtomicU16>,
    advertised_file_port: Arc<AtomicU16>,
    peers: Arc<Mutex<HashMap<String, TrackedPeer>>>,
    local_ips: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<AtomicBool>,
    handles: Mutex<Vec<JoinHandle<()>>>,
}

impl DiscoveryService {
    pub fn start(
        device_id: String,
        hostname: String,
        discovery_port: u16,
        audio_port: u16,
        file_port: u16,
    ) -> Self {
        let mut bind_error = None;
        let rx_socket = match UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, discovery_port)) {
            Ok(sock) => Some(sock),
            Err(e) => {
                bind_error = Some(format!(
                    "UDP 发现端口 {discovery_port} 绑定失败 ({e})，已回退随机端口"
                ));
                UdpSocket::bind("0.0.0.0:0").ok()
            }
        };

        let bound_port = rx_socket
            .as_ref()
            .and_then(|s| s.local_addr().ok())
            .map(|a| a.port())
            .unwrap_or(0);

        if let Some(ref sock) = rx_socket {
            let _ = sock.set_broadcast(true);
            let _ = sock.set_read_timeout(Some(Duration::from_millis(250)));
        }

        let sending_sys = Arc::new(AtomicBool::new(false));
        let sending_mic = Arc::new(AtomicBool::new(false));
        let advertised_audio_port = Arc::new(AtomicU16::new(audio_port));
        let advertised_file_port = Arc::new(AtomicU16::new(file_port));
        let peers: Arc<Mutex<HashMap<String, TrackedPeer>>> = Arc::new(Mutex::new(HashMap::new()));
        let local_ips = Arc::new(Mutex::new(detect_local_lan_ips()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::new();

        // Listener thread: receives peer beacons and prunes stale peers (>6s silent).
        if let Some(sock) = rx_socket {
            let own_id = device_id.clone();
            let peers_rx = Arc::clone(&peers);
            let shutdown_rx = Arc::clone(&shutdown);
            if let Ok(h) = thread::Builder::new()
                .name("lb-discovery-rx".to_string())
                .spawn(move || {
                    let mut buf = [0u8; 2048];
                    let mut last_prune = Instant::now();
                    while !shutdown_rx.load(Ordering::Relaxed) {
                        match sock.recv_from(&mut buf) {
                            Ok((len, src_addr)) => {
                                if !is_allowed_lan_ip(src_addr.ip()) {
                                    continue;
                                }
                                if let Ok(beacon) =
                                    serde_json::from_slice::<DiscoveryBeacon>(&buf[..len])
                                {
                                    if beacon.device_id == own_id
                                        || beacon.device_id.is_empty()
                                        || beacon.device_id.len() > MAX_DEVICE_ID_LEN
                                        || beacon.audio_port == 0
                                        || beacon.file_port == 0
                                    {
                                        continue;
                                    }
                                    let peer_ip = src_addr.ip().to_string();
                                    let clean_host = sanitize_display_text(
                                        &beacon.hostname,
                                        MAX_PEER_HOSTNAME_CHARS,
                                    );
                                    let hostname = if clean_host.is_empty() {
                                        "LanBridge".to_string()
                                    } else {
                                        clean_host
                                    };
                                    let now_ms = now_unix_ms();
                                    let info = PeerInfo {
                                        device_id: beacon.device_id,
                                        hostname,
                                        ip: peer_ip.clone(),
                                        audio_port: beacon.audio_port,
                                        file_port: beacon.file_port,
                                        sending_sys: beacon.sending_sys,
                                        sending_mic: beacon.sending_mic,
                                        last_seen_ms: now_ms,
                                    };
                                    if let Ok(mut map) = peers_rx.lock() {
                                        if !map.contains_key(&peer_ip)
                                            && map.len() >= MAX_TRACKED_PEERS
                                        {
                                            map.retain(|_, t| {
                                                t.last_seen_instant.elapsed()
                                                    <= PEER_EXPIRE_DURATION
                                            });
                                        }
                                        if map.contains_key(&peer_ip)
                                            || map.len() < MAX_TRACKED_PEERS
                                        {
                                            // Keyed by peer_ip so one IP cannot flood or
                                            // spoof multiple peer entries.
                                            map.insert(
                                                peer_ip,
                                                TrackedPeer {
                                                    info,
                                                    last_seen_instant: Instant::now(),
                                                },
                                            );
                                        }
                                    }
                                }
                            }
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    ErrorKind::WouldBlock
                                        | ErrorKind::TimedOut
                                        | ErrorKind::Interrupted
                                        | ErrorKind::ConnectionReset
                                ) => {}
                            Err(_) => {
                                thread::sleep(Duration::from_millis(50));
                            }
                        }

                        if last_prune.elapsed() >= Duration::from_secs(1) {
                            prune_expired_peers(&peers_rx, PEER_EXPIRE_DURATION);
                            last_prune = Instant::now();
                        }
                    }
                })
            {
                handles.push(h);
            }
        }

        // Broadcaster thread: sends JSON beacon every 1.5s to 255.255.255.255:<discovery_port>
        // plus per-interface subnet broadcasts so multi-NIC Windows 11 hosts stay discoverable.
        {
            let device_id_tx = device_id;
            let hostname_tx = hostname;
            let sending_sys_tx = Arc::clone(&sending_sys);
            let sending_mic_tx = Arc::clone(&sending_mic);
            let audio_port_tx = Arc::clone(&advertised_audio_port);
            let file_port_tx = Arc::clone(&advertised_file_port);
            let local_ips_tx = Arc::clone(&local_ips);
            let shutdown_tx = Arc::clone(&shutdown);

            if let Ok(h) = thread::Builder::new()
                .name("lb-discovery-tx".to_string())
                .spawn(move || {
                    let broadcast_target =
                        SocketAddrV4::new(Ipv4Addr::BROADCAST, discovery_port);
                    let mut last_ip_refresh = Instant::now();

                    // Broadcast immediately on start, then every BEACON_INTERVAL, restricted
                    // strictly to RFC1918 private and link-local LAN interfaces.
                    while !shutdown_tx.load(Ordering::Relaxed) {
                        if last_ip_refresh.elapsed() >= LOCAL_IP_REFRESH_INTERVAL {
                            let fresh = detect_local_lan_ips();
                            if let Ok(mut guard) = local_ips_tx.lock() {
                                *guard = fresh;
                            }
                            last_ip_refresh = Instant::now();
                        }

                        if discovery_port != 0 {
                            let beacon = DiscoveryBeacon {
                                device_id: device_id_tx.clone(),
                                hostname: hostname_tx.clone(),
                                audio_port: audio_port_tx.load(Ordering::Relaxed),
                                file_port: file_port_tx.load(Ordering::Relaxed),
                                sending_sys: sending_sys_tx.load(Ordering::Relaxed),
                                sending_mic: sending_mic_tx.load(Ordering::Relaxed),
                            };

                            if let Ok(payload) = serde_json::to_vec(&beacon) {
                                let ips_snapshot = local_ips_tx
                                    .lock()
                                    .map(|g| g.clone())
                                    .unwrap_or_default();
                                for ip_str in ips_snapshot {
                                    if let Ok(ipv4) = ip_str.parse::<Ipv4Addr>() {
                                        if !(ipv4.is_private() || ipv4.is_link_local()) {
                                            continue;
                                        }
                                        if let Ok(iface_sock) =
                                            UdpSocket::bind(SocketAddrV4::new(ipv4, 0))
                                        {
                                            let _ = iface_sock.set_broadcast(true);
                                            let _ = iface_sock.send_to(&payload, broadcast_target);
                                            let octets = ipv4.octets();
                                            let directed = SocketAddrV4::new(
                                                Ipv4Addr::new(octets[0], octets[1], octets[2], 255),
                                                discovery_port,
                                            );
                                            let _ = iface_sock.send_to(&payload, directed);
                                        }
                                    }
                                }
                            }
                        }

                        // Sleep in short slices so shutdown exits promptly.
                        let sleep_start = Instant::now();
                        while sleep_start.elapsed() < BEACON_INTERVAL
                            && !shutdown_tx.load(Ordering::Relaxed)
                        {
                            thread::sleep(Duration::from_millis(100));
                        }
                    }
                })
            {
                handles.push(h);
            }
        }

        Self {
            bound_port,
            bind_error,
            sending_sys,
            sending_mic,
            advertised_audio_port,
            advertised_file_port,
            peers,
            local_ips,
            shutdown,
            handles: Mutex::new(handles),
        }
    }

    pub fn set_local_sending_flags(&self, sending_sys: bool, sending_mic: bool) {
        self.sending_sys.store(sending_sys, Ordering::Relaxed);
        self.sending_mic.store(sending_mic, Ordering::Relaxed);
    }

    pub fn set_advertised_ports(&self, audio_port: u16, file_port: u16) {
        self.advertised_audio_port
            .store(audio_port, Ordering::Relaxed);
        self.advertised_file_port.store(file_port, Ordering::Relaxed);
    }

    pub fn peers(&self) -> Vec<PeerInfo> {
        prune_expired_peers(&self.peers, PEER_EXPIRE_DURATION);
        let mut list: Vec<PeerInfo> = self
            .peers
            .lock()
            .map(|map| map.values().map(|t| t.info.clone()).collect())
            .unwrap_or_default();
        list.sort_by(|a, b| a.hostname.cmp(&b.hostname).then_with(|| a.ip.cmp(&b.ip)));
        list
    }

    pub fn find_peer_by_ip(&self, ip: &str) -> Option<PeerInfo> {
        prune_expired_peers(&self.peers, PEER_EXPIRE_DURATION);
        self.peers
            .lock()
            .ok()
            .and_then(|map| map.get(ip).map(|t| t.info.clone()))
    }

    pub fn local_ips(&self) -> Vec<String> {
        self.local_ips
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn bound_port(&self) -> u16 {
        self.bound_port
    }

    pub fn bind_error(&self) -> Option<String> {
        self.bind_error.clone()
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = self.handles.lock() {
            for handle in guard.drain(..) {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for DiscoveryService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn prune_expired_peers(peers: &Mutex<HashMap<String, TrackedPeer>>, max_age: Duration) {
    if let Ok(mut map) = peers.lock() {
        map.retain(|_, tracked| tracked.last_seen_instant.elapsed() <= max_age);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_local_lan_ips_returns_private_or_link_local_only() {
        let ips = detect_local_lan_ips();
        for ip in &ips {
            let parsed: Ipv4Addr = ip.parse().expect("valid IPv4 string");
            assert!(!parsed.is_loopback());
            assert!(!parsed.is_unspecified());
            assert!(
                parsed.is_private() || parsed.is_link_local(),
                "unexpected non-LAN IP returned: {parsed}"
            );
        }
    }

    #[test]
    fn test_discovery_rejects_port_zero_and_truncates_hostname() {
        let svc = DiscoveryService::start(
            "self-device-harden".to_string(),
            "LocalHost".to_string(),
            0,
            45801,
            45802,
        );
        let port = svc.bound_port();
        let sender = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
        let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);

        // Beacon with audio_port == 0 must be ignored.
        let bad_port = DiscoveryBeacon {
            device_id: "bad-port-dev".to_string(),
            hostname: "BadPort".to_string(),
            audio_port: 0,
            file_port: 45802,
            sending_sys: false,
            sending_mic: false,
        };
        sender
            .send_to(&serde_json::to_vec(&bad_port).unwrap(), target)
            .unwrap();

        // Beacon with oversized hostname + Bidi char gets sanitized & capped to <= 64 chars.
        let long_name = format!("Host\u{202E}{}", "A".repeat(120));
        let valid = DiscoveryBeacon {
            device_id: "valid-dev".to_string(),
            hostname: long_name,
            audio_port: 45801,
            file_port: 45802,
            sending_sys: false,
            sending_mic: false,
        };
        sender
            .send_to(&serde_json::to_vec(&valid).unwrap(), target)
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut found = Vec::new();
        while Instant::now() < deadline {
            found = svc.peers();
            if !found.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].device_id, "valid-dev");
        assert!(found[0].hostname.chars().count() <= MAX_PEER_HOSTNAME_CHARS);
        assert!(!found[0].hostname.contains('\u{202E}'));

        svc.shutdown();
    }

    #[test]
    fn test_discovery_filters_self_and_accepts_remote_beacon() {
        let svc = DiscoveryService::start(
            "self-device-1".to_string(),
            "LocalHost".to_string(),
            0, // ephemeral port for isolated test
            45801,
            45802,
        );
        let port = svc.bound_port();
        assert_ne!(port, 0);

        let sender = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
        let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);

        // Self beacon must be ignored.
        let self_beacon = DiscoveryBeacon {
            device_id: "self-device-1".to_string(),
            hostname: "LocalHost".to_string(),
            audio_port: 45801,
            file_port: 45802,
            sending_sys: true,
            sending_mic: false,
        };
        sender
            .send_to(&serde_json::to_vec(&self_beacon).unwrap(), target)
            .unwrap();

        // Remote beacon must be recorded.
        let remote_beacon = DiscoveryBeacon {
            device_id: "remote-device-2".to_string(),
            hostname: "StudioPC".to_string(),
            audio_port: 45811,
            file_port: 45812,
            sending_sys: true,
            sending_mic: true,
        };
        sender
            .send_to(&serde_json::to_vec(&remote_beacon).unwrap(), target)
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut found = Vec::new();
        while Instant::now() < deadline {
            found = svc.peers();
            if !found.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].device_id, "remote-device-2");
        assert_eq!(found[0].hostname, "StudioPC");
        assert_eq!(found[0].ip, "127.0.0.1");
        assert_eq!(found[0].audio_port, 45811);
        assert_eq!(found[0].file_port, 45812);
        assert!(found[0].sending_sys);
        assert!(found[0].sending_mic);

        svc.shutdown();
    }
}
