pub mod audio_transport;
pub mod discovery;
pub mod file_transfer;
pub mod protocol;

#[allow(unused_imports)]
pub use audio_transport::{AudioTransport, AudioTransportStats, IncomingAudioFrame};
#[allow(unused_imports)]
pub use discovery::{detect_local_lan_ips, DiscoveryService, PeerInfo};
#[allow(unused_imports)]
pub use file_transfer::{FileTransferService, TextClipRecord, TransferRecord, TransferStatus};
#[allow(unused_imports)]
pub use protocol::{
    is_allowed_lan_ip, sanitize_rel_path, unique_destination_path, AudioPacketHeader,
    ProtocolError, AUDIO_PORT, AUDIO_SAMPLE_RATE, DISCOVERY_PORT, FILE_PORT, STREAM_MIC_AUDIO,
    STREAM_PING, STREAM_PONG, STREAM_SYS_AUDIO,
};

use crossbeam_channel::Receiver;
use protocol::generate_unique_id;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Mutex;

/// Configuration used to initialize [`NetEngine`].
#[derive(Debug, Clone)]
pub struct NetConfig {
    pub hostname: String,
    pub discovery_port: u16,
    pub audio_port: u16,
    pub file_port: u16,
    pub save_dir: PathBuf,
    pub auto_accept_files: bool,
}

impl Default for NetConfig {
    fn default() -> Self {
        Self {
            hostname: "LanBridge-PC".to_string(),
            discovery_port: DISCOVERY_PORT,
            audio_port: AUDIO_PORT,
            file_port: FILE_PORT,
            save_dir: PathBuf::from("."),
            auto_accept_files: false,
        }
    }
}

#[derive(Debug, Clone)]
struct PeerTarget {
    ip: IpAddr,
    audio_port: u16,
    file_port: u16,
}

/// Complete, UI-friendly state snapshot produced by [`NetEngine::snapshot`].
#[derive(Debug, Clone)]
pub struct NetSnapshot {
    pub device_id: String,
    pub hostname: String,
    pub local_ips: Vec<String>,
    pub bound_discovery_port: u16,
    pub bound_audio_port: u16,
    pub bound_file_port: u16,
    pub peer_ip: Option<String>,
    pub peer_audio_port: u16,
    pub peer_file_port: u16,
    pub peer_alive: bool,
    pub rtt_ms: Option<u32>,
    pub tx_kbps: f32,
    pub rx_kbps: f32,
    pub peers: Vec<PeerInfo>,
    pub save_dir: PathBuf,
    pub auto_accept_files: bool,
    pub transfers: Vec<TransferRecord>,
    pub clips: Vec<TextClipRecord>,
    pub bind_warnings: Vec<String>,
}

/// Thread-safe networking facade combining LAN discovery, UDP audio/RTT transport,
/// and TCP file/folder + text clip transfer.
pub struct NetEngine {
    device_id: String,
    hostname: String,
    default_audio_port: u16,
    default_file_port: u16,
    discovery: DiscoveryService,
    audio: AudioTransport,
    file_transfer: FileTransferService,
    peer_target: Mutex<Option<PeerTarget>>,
}

impl NetEngine {
    pub fn start(config: NetConfig) -> Result<Self, String> {
        let device_id = generate_unique_id("dev");
        let audio = AudioTransport::start(config.audio_port)?;
        let file_transfer = FileTransferService::start(
            config.file_port,
            config.hostname.clone(),
            config.save_dir,
            config.auto_accept_files,
        )?;
        let discovery = DiscoveryService::start(
            device_id.clone(),
            config.hostname.clone(),
            config.discovery_port,
            audio.bound_port(),
            file_transfer.bound_port(),
        );

        Ok(Self {
            device_id,
            hostname: config.hostname,
            default_audio_port: config.audio_port,
            default_file_port: config.file_port,
            discovery,
            audio,
            file_transfer,
            peer_target: Mutex::new(None),
        })
    }

    /// Connects to a peer IP (or disconnects when `None` / empty string).
    ///
    /// Restricts targets to RFC1918 private LAN, link-local, or loopback IP addresses.
    /// Automatically uses the discovered peer's advertised `audio_port` / `file_port` if present,
    /// otherwise falls back to the configured default ports (45801 / 45802).
    /// Also supports `127.0.0.1` for local self-loopback testing (using our own bound ports).
    pub fn set_peer_ip(&self, ip: Option<String>) -> Result<(), String> {
        let trimmed = ip
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let Some(ip_str) = trimmed else {
            if let Ok(mut guard) = self.peer_target.lock() {
                *guard = None;
            }
            self.audio.set_peer(None);
            self.file_transfer.set_allowed_peer_ip(None);
            return Ok(());
        };

        let parsed_ip: IpAddr = ip_str
            .parse()
            .map_err(|_| format!("无效的 IP 地址: {ip_str}"))?;

        if !is_allowed_lan_ip(parsed_ip) {
            return Err(format!(
                "仅允许连接局域网（私网/链路本地）或本机回环地址，已拒绝: {ip_str}"
            ));
        }

        let (audio_port, file_port) = if parsed_ip.is_loopback() {
            (self.audio.bound_port(), self.file_transfer.bound_port())
        } else if let Some(peer) = self.discovery.find_peer_by_ip(&ip_str) {
            (peer.audio_port, peer.file_port)
        } else {
            (self.default_audio_port, self.default_file_port)
        };

        self.set_peer_with_ports(parsed_ip, audio_port, file_port)
    }

    /// Connects to a peer with explicit audio and file TCP/UDP ports.
    pub fn set_peer_with_ports(
        &self,
        ip: IpAddr,
        audio_port: u16,
        file_port: u16,
    ) -> Result<(), String> {
        if !is_allowed_lan_ip(ip) {
            return Err(format!(
                "仅允许连接局域网（私网/链路本地）或本机回环地址，已拒绝: {ip}"
            ));
        }
        if let Ok(mut guard) = self.peer_target.lock() {
            *guard = Some(PeerTarget {
                ip,
                audio_port,
                file_port,
            });
        }
        self.audio.set_peer(Some(SocketAddr::new(ip, audio_port)));
        self.file_transfer.set_allowed_peer_ip(Some(ip));
        Ok(())
    }

    /// Updates the local save directory for incoming file transfers.
    pub fn set_save_dir(&self, dir: PathBuf) {
        self.file_transfer.set_save_dir(dir);
    }

    /// Toggles whether incoming file transfers are accepted automatically without manual prompt.
    pub fn set_auto_accept(&self, auto_accept: bool) {
        self.file_transfer.set_auto_accept(auto_accept);
    }

    /// Updates the local sending status flags advertised in LAN discovery beacons.
    pub fn set_local_sending_flags(&self, sending_sys: bool, sending_mic: bool) {
        self.discovery
            .set_local_sending_flags(sending_sys, sending_mic);
    }

    /// Sends one outgoing audio PCM frame (`STREAM_SYS_AUDIO` or `STREAM_MIC_AUDIO`) to the peer.
    pub fn send_audio_frame(&self, stream_id: u8, samples: &[i16]) -> Result<(), String> {
        self.audio.send_audio(stream_id, samples)
    }

    /// Returns a cloneable receiver for incoming decoded audio frames from the connected peer.
    pub fn incoming_audio_rx(&self) -> Receiver<IncomingAudioFrame> {
        self.audio.incoming_rx()
    }

    /// Sends one or more files/folders to the currently connected peer.
    pub fn send_paths(&self, paths: Vec<PathBuf>) -> Result<String, String> {
        let target = self
            .peer_target
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .ok_or_else(|| "请先连接对方设备后再发送文件".to_string())?;
        let addr = SocketAddr::new(target.ip, target.file_port);
        self.file_transfer.send_paths(addr, paths)
    }

    /// Pushes a quick text/clipboard snippet to the currently connected peer.
    pub fn send_text_clip(&self, text: String) -> Result<String, String> {
        let target = self
            .peer_target
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .ok_or_else(|| "请先连接对方设备后再发送文本".to_string())?;
        let addr = SocketAddr::new(target.ip, target.file_port);
        self.file_transfer.send_text_clip(addr, text)
    }

    /// Approves a pending incoming transfer.
    pub fn accept_transfer(&self, id: &str) -> bool {
        self.file_transfer.accept_transfer(id)
    }

    /// Rejects a pending incoming transfer.
    pub fn reject_transfer(&self, id: &str) -> bool {
        self.file_transfer.reject_transfer(id)
    }

    /// Cancels an active or pending transfer.
    pub fn cancel_transfer(&self, id: &str) -> bool {
        self.file_transfer.cancel_transfer(id)
    }

    /// Removes completed/rejected/cancelled/failed entries from the transfer history list.
    pub fn clear_finished_transfers(&self) {
        self.file_transfer.clear_finished_transfers();
    }

    /// Consumes and returns the latest asynchronous notification/error from network services.
    pub fn take_notice(&self) -> Option<String> {
        self.file_transfer.take_notice()
    }

    /// Captures a consistent snapshot of all network state for the UI layer.
    pub fn snapshot(&self) -> NetSnapshot {
        let audio_stats = self.audio.stats();
        let target = self.peer_target.lock().ok().and_then(|g| g.clone());
        let mut bind_warnings = Vec::new();
        if let Some(w) = self.discovery.bind_error() {
            bind_warnings.push(w);
        }
        if let Some(w) = audio_stats.bind_error {
            bind_warnings.push(w);
        }
        if let Some(w) = self.file_transfer.bind_error() {
            bind_warnings.push(w);
        }

        NetSnapshot {
            device_id: self.device_id.clone(),
            hostname: self.hostname.clone(),
            local_ips: self.discovery.local_ips(),
            bound_discovery_port: self.discovery.bound_port(),
            bound_audio_port: self.audio.bound_port(),
            bound_file_port: self.file_transfer.bound_port(),
            peer_ip: target.as_ref().map(|t| t.ip.to_string()),
            peer_audio_port: target
                .as_ref()
                .map(|t| t.audio_port)
                .unwrap_or(self.default_audio_port),
            peer_file_port: target
                .as_ref()
                .map(|t| t.file_port)
                .unwrap_or(self.default_file_port),
            peer_alive: audio_stats.peer_alive,
            rtt_ms: audio_stats.rtt_ms,
            tx_kbps: audio_stats.tx_kbps,
            rx_kbps: audio_stats.rx_kbps,
            peers: self.discovery.peers(),
            save_dir: self.file_transfer.save_dir(),
            auto_accept_files: self.file_transfer.auto_accept(),
            transfers: self.file_transfer.transfers(),
            clips: self.file_transfer.clips(),
            bind_warnings,
        }
    }

    /// Gracefully stops all networking worker threads.
    pub fn shutdown(&self) {
        self.discovery.shutdown();
        self.audio.shutdown();
        self.file_transfer.shutdown();
    }
}

impl Drop for NetEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn test_net_engine_loopback_end_to_end() {
        let root = std::env::temp_dir().join(generate_unique_id("lb-engine-e2e"));
        let src_dir = root.join("src");
        let save_dir = root.join("saved");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&save_dir).unwrap();

        let src_file = src_dir.join("e2e_note.txt");
        let payload = "LanBridge NetEngine 端到端自环测试".as_bytes();
        fs::write(&src_file, payload).unwrap();

        let engine = NetEngine::start(NetConfig {
            hostname: "TestNode".to_string(),
            discovery_port: 0,
            audio_port: 0,
            file_port: 0,
            save_dir: save_dir.clone(),
            auto_accept_files: true,
        })
        .expect("start NetEngine");

        engine.set_local_sending_flags(true, true);
        engine
            .set_peer_ip(Some("127.0.0.1".to_string()))
            .expect("connect loopback");

        // Audio loopback through NetEngine
        let samples: Vec<i16> = (0..480).map(|i| (i * 19) as i16).collect();
        engine
            .send_audio_frame(STREAM_SYS_AUDIO, &samples)
            .expect("send audio frame");
        let frame = engine
            .incoming_audio_rx()
            .recv_timeout(Duration::from_secs(2))
            .expect("recv audio frame");
        assert_eq!(frame.stream_id, STREAM_SYS_AUDIO);
        assert_eq!(frame.samples, samples);

        // File transfer + text clip through NetEngine
        let tx_id = engine
            .send_paths(vec![src_file])
            .expect("send file via NetEngine");
        engine
            .send_text_clip("快捷剪贴板自环测试".to_string())
            .expect("send clip via NetEngine");

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snap = engine.snapshot();
            let tx_done = snap
                .transfers
                .iter()
                .any(|t| t.id == tx_id && t.status == TransferStatus::Completed);
            let rx_done = snap
                .transfers
                .iter()
                .any(|t| !t.is_outgoing && t.status == TransferStatus::Completed);
            let rx_clip = snap
                .clips
                .iter()
                .any(|c| !c.is_outgoing && c.text == "快捷剪贴板自环测试");
            if tx_done && rx_done && rx_clip {
                assert_eq!(snap.peer_ip.as_deref(), Some("127.0.0.1"));
                assert!(snap.peer_alive);
                assert!(snap.bind_warnings.is_empty());
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for e2e loopback; snap={snap:?}");
            thread::sleep(Duration::from_millis(25));
        }

        assert_eq!(fs::read(save_dir.join("e2e_note.txt")).unwrap(), payload);

        // Disconnect clears peer_ip
        engine.set_peer_ip(None).expect("disconnect");
        assert!(engine.snapshot().peer_ip.is_none());

        // Non-LAN IPs must be rejected with clear Chinese error.
        for rejected in ["8.8.8.8", "255.255.255.255", "224.0.0.1", "0.0.0.0"] {
            assert!(
                engine.set_peer_ip(Some(rejected.to_string())).is_err(),
                "expected set_peer_ip to reject {rejected}"
            );
        }
        assert!(engine.snapshot().peer_ip.is_none());

        engine.shutdown();
        let _ = fs::remove_dir_all(&root);
    }
}
