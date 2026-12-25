use crate::net::protocol::{
    decode_audio_packet, encode_audio_packet, encode_audio_packet_into_slice, now_unix_ms,
    AUDIO_HEADER_LEN, MAX_UDP_PACKET_BYTES, STREAM_MIC_AUDIO, STREAM_PING, STREAM_PONG,
    STREAM_SYS_AUDIO,
};
use crossbeam_channel::{bounded, Receiver, Sender};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const PING_INTERVAL: Duration = Duration::from_secs(1);
const PEER_ALIVE_TIMEOUT: Duration = Duration::from_secs(4);
const AUDIO_RX_CHANNEL_CAPACITY: usize = 256;
const STACK_TX_BUF_SIZE: usize = 2048;

/// Decoded audio frame received from the connected peer over UDP.
#[derive(Debug, Clone)]
pub struct IncomingAudioFrame {
    pub stream_id: u8,
    pub seq: u32,
    pub timestamp_ms: u32,
    pub channels: u8,
    pub samples: Vec<i16>,
    pub from_ip: String,
}

/// Live metrics snapshot for the UDP audio transport.
#[derive(Debug, Clone, Default)]
pub struct AudioTransportStats {
    pub bound_port: u16,
    pub peer_addr: Option<String>,
    pub rtt_ms: Option<u32>,
    pub tx_kbps: f32,
    pub rx_kbps: f32,
    pub tx_packets: u64,
    pub rx_packets: u64,
    pub last_heard_ms: Option<u64>,
    pub peer_alive: bool,
    pub bind_error: Option<String>,
}

struct SharedState {
    peer_addr: Mutex<Option<SocketAddr>>,
    pending_pings: Mutex<HashMap<u32, Instant>>,
    last_heard_instant: Mutex<Option<Instant>>,
    last_heard_unix_ms: AtomicU64,
    rtt_ms: AtomicU32, // u32::MAX means None
    tx_kbps_bits: AtomicU32,
    rx_kbps_bits: AtomicU32,
    tx_bytes_window: AtomicU64,
    rx_bytes_window: AtomicU64,
    tx_packets: AtomicU64,
    rx_packets: AtomicU64,
    seq_sys: AtomicU32,
    seq_mic: AtomicU32,
    seq_ping: AtomicU32,
    start_instant: Instant,
    shutdown: AtomicBool,
}

impl SharedState {
    fn new() -> Self {
        Self {
            peer_addr: Mutex::new(None),
            pending_pings: Mutex::new(HashMap::new()),
            last_heard_instant: Mutex::new(None),
            last_heard_unix_ms: AtomicU64::new(0),
            rtt_ms: AtomicU32::new(u32::MAX),
            tx_kbps_bits: AtomicU32::new(0.0f32.to_bits()),
            rx_kbps_bits: AtomicU32::new(0.0f32.to_bits()),
            tx_bytes_window: AtomicU64::new(0),
            rx_bytes_window: AtomicU64::new(0),
            tx_packets: AtomicU64::new(0),
            rx_packets: AtomicU64::new(0),
            seq_sys: AtomicU32::new(1),
            seq_mic: AtomicU32::new(1),
            seq_ping: AtomicU32::new(1),
            start_instant: Instant::now(),
            shutdown: AtomicBool::new(false),
        }
    }

    fn timestamp_ms(&self) -> u32 {
        self.start_instant.elapsed().as_millis() as u32
    }

    fn record_heard(&self) {
        self.last_heard_unix_ms
            .store(now_unix_ms(), Ordering::Relaxed);
        if let Ok(mut guard) = self.last_heard_instant.lock() {
            *guard = Some(Instant::now());
        }
    }

    fn reset_peer_metrics(&self) {
        self.rtt_ms.store(u32::MAX, Ordering::Relaxed);
        self.last_heard_unix_ms.store(0, Ordering::Relaxed);
        self.tx_kbps_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.rx_kbps_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.tx_bytes_window.store(0, Ordering::Relaxed);
        self.rx_bytes_window.store(0, Ordering::Relaxed);
        if let Ok(mut guard) = self.last_heard_instant.lock() {
            *guard = None;
        }
        if let Ok(mut pings) = self.pending_pings.lock() {
            pings.clear();
        }
    }
}

/// Real-time UDP transport for bidirectional audio streams and RTT ping/pong probes.
pub struct AudioTransport {
    socket: UdpSocket,
    bound_port: u16,
    bind_error: Option<String>,
    shared: Arc<SharedState>,
    incoming_rx: Receiver<IncomingAudioFrame>,
    handles: Mutex<Vec<JoinHandle<()>>>,
}

impl AudioTransport {
    /// Starts the UDP audio transport bound to `0.0.0.0:bind_port` (falling back to an
    /// ephemeral port if `bind_port` is already in use).
    pub fn start(bind_port: u16) -> Result<Self, String> {
        let mut bind_error = None;
        let socket = match UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, bind_port)) {
            Ok(sock) => sock,
            Err(e) if bind_port != 0 => {
                bind_error = Some(format!(
                    "UDP 音频端口 {bind_port} 被占用 ({e})，已自动切换至随机端口"
                ));
                UdpSocket::bind("0.0.0.0:0")
                    .map_err(|fallback_err| format!("无法绑定 UDP 音频套接字: {fallback_err}"))?
            }
            Err(e) => return Err(format!("无法绑定 UDP 音频套接字: {e}")),
        };

        let bound_port = socket
            .local_addr()
            .map(|a| a.port())
            .map_err(|e| format!("获取音频本地端口失败: {e}"))?;

        let shared = Arc::new(SharedState::new());
        let (incoming_tx, incoming_rx) = bounded::<IncomingAudioFrame>(AUDIO_RX_CHANNEL_CAPACITY);
        let mut handles = Vec::new();

        // RX thread: decodes incoming audio frames and answers/records ping/pong RTT.
        {
            let rx_sock = socket
                .try_clone()
                .map_err(|e| format!("克隆音频接收套接字失败: {e}"))?;
            let _ = rx_sock.set_read_timeout(Some(Duration::from_millis(100)));
            let shared_rx = Arc::clone(&shared);
            let tx_chan: Sender<IncomingAudioFrame> = incoming_tx;

            let handle = thread::Builder::new()
                .name("lb-audio-udp-rx".to_string())
                .spawn(move || {
                    let mut buf = [0u8; MAX_UDP_PACKET_BYTES];
                    while !shared_rx.shutdown.load(Ordering::Relaxed) {
                        match rx_sock.recv_from(&mut buf) {
                            Ok((len, src_addr)) => {
                                let (header, samples) = match decode_audio_packet(&buf[..len]) {
                                    Ok(parsed) => parsed,
                                    Err(_) => continue,
                                };

                                match header.stream_id {
                                    STREAM_PING => {
                                        // Only reply Pong to the currently connected peer IP to
                                        // prevent unauthenticated presence probing / reflection.
                                        if matches_connected_peer(&shared_rx, src_addr) {
                                            let mut pong_buf = [0u8; AUDIO_HEADER_LEN];
                                            if encode_audio_packet_into_slice(
                                                STREAM_PONG,
                                                0,
                                                header.seq,
                                                header.timestamp_ms,
                                                0,
                                                &[],
                                                &mut pong_buf,
                                            )
                                            .is_ok()
                                            {
                                                let _ = rx_sock.send_to(&pong_buf, src_addr);
                                            }
                                            shared_rx
                                                .rx_bytes_window
                                                .fetch_add(len as u64, Ordering::Relaxed);
                                            shared_rx.rx_packets.fetch_add(1, Ordering::Relaxed);
                                            shared_rx.record_heard();
                                        }
                                    }
                                    STREAM_PONG => {
                                        if matches_connected_peer(&shared_rx, src_addr) {
                                            shared_rx.rx_bytes_window.fetch_add(len as u64, Ordering::Relaxed);
                                            shared_rx.rx_packets.fetch_add(1, Ordering::Relaxed);
                                            shared_rx.record_heard();
                                            if let Ok(mut pings) = shared_rx.pending_pings.lock() {
                                                if let Some(sent_at) = pings.remove(&header.seq) {
                                                    let rtt = sent_at.elapsed().as_secs_f64() * 1000.0;
                                                    let rtt_u32 = rtt.round().min(60_000.0) as u32;
                                                    shared_rx.rtt_ms.store(rtt_u32, Ordering::Relaxed);
                                                }
                                                // Prune old unanswered pings (>10s)
                                                pings.retain(|_, t| t.elapsed() < Duration::from_secs(10));
                                            }
                                        }
                                    }
                                    STREAM_SYS_AUDIO | STREAM_MIC_AUDIO => {
                                        if !matches_connected_peer(&shared_rx, src_addr) {
                                            continue;
                                        }
                                        shared_rx
                                            .rx_bytes_window
                                            .fetch_add(len as u64, Ordering::Relaxed);
                                        shared_rx.rx_packets.fetch_add(1, Ordering::Relaxed);
                                        shared_rx.record_heard();

                                        let frame = IncomingAudioFrame {
                                            stream_id: header.stream_id,
                                            seq: header.seq,
                                            timestamp_ms: header.timestamp_ms,
                                            channels: header.channels,
                                            samples,
                                            from_ip: src_addr.ip().to_string(),
                                        };
                                        // Never stall real-time UDP receive loop if consumer is full.
                                        let _ = tx_chan.try_send(frame);
                                    }
                                    _ => {}
                                }
                            }
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    ErrorKind::WouldBlock
                                        | ErrorKind::TimedOut
                                        | ErrorKind::Interrupted
                                        | ErrorKind::ConnectionReset
                                ) =>
                            {
                                // Windows returns WSAECONNRESET (10054) on UDP recv_from after an
                                // ICMP Port Unreachable from a peer that hasn't started yet; ignore it.
                            }
                            Err(_) => {
                                thread::sleep(Duration::from_millis(20));
                            }
                        }
                    }
                })
                .map_err(|e| format!("启动音频接收线程失败: {e}"))?;
            handles.push(handle);
        }

        // Ping & bandwidth ticker thread (runs every 1s).
        {
            let ping_sock = socket
                .try_clone()
                .map_err(|e| format!("克隆音频心跳套接字失败: {e}"))?;
            let shared_ping = Arc::clone(&shared);

            let handle = thread::Builder::new()
                .name("lb-audio-ping".to_string())
                .spawn(move || {
                    let mut last_tick = Instant::now();
                    while !shared_ping.shutdown.load(Ordering::Relaxed) {
                        let sleep_start = Instant::now();
                        while sleep_start.elapsed() < PING_INTERVAL
                            && !shared_ping.shutdown.load(Ordering::Relaxed)
                        {
                            thread::sleep(Duration::from_millis(50));
                        }
                        if shared_ping.shutdown.load(Ordering::Relaxed) {
                            break;
                        }

                        // Compute TX/RX kbps over elapsed window.
                        let elapsed = last_tick.elapsed().as_secs_f32().max(0.1);
                        last_tick = Instant::now();
                        let tx_bytes = shared_ping.tx_bytes_window.swap(0, Ordering::Relaxed);
                        let rx_bytes = shared_ping.rx_bytes_window.swap(0, Ordering::Relaxed);
                        let tx_kbps = (tx_bytes as f32 * 8.0) / (elapsed * 1000.0);
                        let rx_kbps = (rx_bytes as f32 * 8.0) / (elapsed * 1000.0);
                        shared_ping
                            .tx_kbps_bits
                            .store(tx_kbps.to_bits(), Ordering::Relaxed);
                        shared_ping
                            .rx_kbps_bits
                            .store(rx_kbps.to_bits(), Ordering::Relaxed);

                        // Expire stale RTT if peer hasn't been heard recently.
                        let is_stale = shared_ping
                            .last_heard_instant
                            .lock()
                            .ok()
                            .and_then(|g| *g)
                            .map(|t| t.elapsed() > PEER_ALIVE_TIMEOUT)
                            .unwrap_or(true);
                        if is_stale {
                            shared_ping.rtt_ms.store(u32::MAX, Ordering::Relaxed);
                        }

                        // Send periodic Ping to active peer.
                        let target = shared_ping.peer_addr.lock().ok().and_then(|g| *g);
                        if let Some(addr) = target {
                            let _ = send_ping_packet(&ping_sock, &shared_ping, addr);
                        }
                    }
                })
                .map_err(|e| format!("启动音频心跳线程失败: {e}"))?;
            handles.push(handle);
        }

        Ok(Self {
            socket,
            bound_port,
            bind_error,
            shared,
            incoming_rx,
            handles: Mutex::new(handles),
        })
    }

    pub fn bound_port(&self) -> u16 {
        self.bound_port
    }

    pub fn bind_error(&self) -> Option<String> {
        self.bind_error.clone()
    }

    /// Sets or clears the target peer `SocketAddr` (supports `127.0.0.1` loopback testing).
    pub fn set_peer(&self, addr: Option<SocketAddr>) {
        let changed = if let Ok(mut guard) = self.shared.peer_addr.lock() {
            let diff = *guard != addr;
            *guard = addr;
            diff
        } else {
            false
        };
        if changed {
            self.shared.reset_peer_metrics();
            if let Some(target) = addr {
                let _ = send_ping_packet(&self.socket, &self.shared, target);
            }
        }
    }

    pub fn peer(&self) -> Option<SocketAddr> {
        self.shared.peer_addr.lock().ok().and_then(|g| *g)
    }

    /// Sends an outgoing PCM audio frame to the currently connected peer.
    /// Automatically chooses 2 channels for `STREAM_SYS_AUDIO` and 1 channel for `STREAM_MIC_AUDIO`.
    pub fn send_audio(&self, stream_id: u8, samples: &[i16]) -> Result<(), String> {
        let channels = match stream_id {
            STREAM_SYS_AUDIO => 2,
            STREAM_MIC_AUDIO => 1,
            _ => 0,
        };
        self.send_audio_with_channels(stream_id, channels, samples)
    }

    /// Sends an outgoing PCM audio frame with an explicit channel count.
    pub fn send_audio_with_channels(
        &self,
        stream_id: u8,
        channels: u8,
        samples: &[i16],
    ) -> Result<(), String> {
        let target = match self.peer() {
            Some(addr) => addr,
            None => return Ok(()),
        };

        let seq = match stream_id {
            STREAM_SYS_AUDIO => self.shared.seq_sys.fetch_add(1, Ordering::Relaxed),
            STREAM_MIC_AUDIO => self.shared.seq_mic.fetch_add(1, Ordering::Relaxed),
            _ => self.shared.seq_ping.fetch_add(1, Ordering::Relaxed),
        };
        let ts = self.shared.timestamp_ms();
        let needed = AUDIO_HEADER_LEN + samples.len() * 2;

        let sent_len = if needed <= STACK_TX_BUF_SIZE {
            let mut buf = [0u8; STACK_TX_BUF_SIZE];
            let len = encode_audio_packet_into_slice(
                stream_id, 0, seq, ts, channels, samples, &mut buf,
            )
            .map_err(|e| e.to_string())?;
            self.socket
                .send_to(&buf[..len], target)
                .map_err(|e| format!("UDP 音频发送失败: {e}"))?
        } else {
            let pkt = encode_audio_packet(stream_id, 0, seq, ts, channels, samples)
                .map_err(|e| e.to_string())?;
            self.socket
                .send_to(&pkt, target)
                .map_err(|e| format!("UDP 音频发送失败: {e}"))?
        };

        self.shared
            .tx_bytes_window
            .fetch_add(sent_len as u64, Ordering::Relaxed);
        self.shared.tx_packets.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Immediately sends an RTT Ping packet to the active peer.
    pub fn send_ping_now(&self) -> Result<(), String> {
        let target = self
            .peer()
            .ok_or_else(|| "未设置对端地址，无法发送 Ping".to_string())?;
        send_ping_packet(&self.socket, &self.shared, target)
    }

    /// Returns a receiver handle for incoming decoded audio frames.
    pub fn incoming_rx(&self) -> Receiver<IncomingAudioFrame> {
        self.incoming_rx.clone()
    }

    /// Returns a snapshot of live transport statistics (RTT, kbps, packets, peer liveness).
    pub fn stats(&self) -> AudioTransportStats {
        let peer_addr = self.peer().map(|a| a.to_string());
        let raw_rtt = self.shared.rtt_ms.load(Ordering::Relaxed);
        let rtt_ms = if raw_rtt == u32::MAX {
            None
        } else {
            Some(raw_rtt)
        };
        let last_heard_raw = self.shared.last_heard_unix_ms.load(Ordering::Relaxed);
        let last_heard_ms = if last_heard_raw == 0 {
            None
        } else {
            Some(last_heard_raw)
        };
        let peer_alive = self
            .shared
            .last_heard_instant
            .lock()
            .ok()
            .and_then(|g| *g)
            .map(|t| t.elapsed() <= PEER_ALIVE_TIMEOUT)
            .unwrap_or(false);

        AudioTransportStats {
            bound_port: self.bound_port,
            peer_addr,
            rtt_ms,
            tx_kbps: f32::from_bits(self.shared.tx_kbps_bits.load(Ordering::Relaxed)),
            rx_kbps: f32::from_bits(self.shared.rx_kbps_bits.load(Ordering::Relaxed)),
            tx_packets: self.shared.tx_packets.load(Ordering::Relaxed),
            rx_packets: self.shared.rx_packets.load(Ordering::Relaxed),
            last_heard_ms,
            peer_alive,
            bind_error: self.bind_error.clone(),
        }
    }

    pub fn shutdown(&self) {
        self.shared.shutdown.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = self.handles.lock() {
            for handle in guard.drain(..) {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for AudioTransport {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn matches_connected_peer(shared: &SharedState, src_addr: SocketAddr) -> bool {
    shared
        .peer_addr
        .lock()
        .ok()
        .and_then(|g| *g)
        .map(|target| target.ip() == src_addr.ip())
        .unwrap_or(false)
}

fn send_ping_packet(
    socket: &UdpSocket,
    shared: &SharedState,
    target: SocketAddr,
) -> Result<(), String> {
    let seq = shared.seq_ping.fetch_add(1, Ordering::Relaxed);
    let ts = shared.timestamp_ms();
    if let Ok(mut pings) = shared.pending_pings.lock() {
        pings.insert(seq, Instant::now());
    }
    let mut buf = [0u8; AUDIO_HEADER_LEN];
    encode_audio_packet_into_slice(STREAM_PING, 0, seq, ts, 0, &[], &mut buf)
        .map_err(|e| e.to_string())?;
    let sent = socket
        .send_to(&buf, target)
        .map_err(|e| format!("UDP Ping 发送失败: {e}"))?;
    shared
        .tx_bytes_window
        .fetch_add(sent as u64, Ordering::Relaxed);
    shared.tx_packets.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_localhost_udp_audio_and_ping_pong_roundtrip() {
        let transport = AudioTransport::start(0).expect("start audio transport");
        let port = transport.bound_port();
        assert_ne!(port, 0);

        let loopback_peer = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
        transport.set_peer(Some(loopback_peer));

        let sys_samples: Vec<i16> = (0..480).map(|i| (i * 31) as i16).collect();
        let mic_samples: Vec<i16> = (0..240).map(|i| (-i * 45) as i16).collect();

        transport
            .send_audio(STREAM_SYS_AUDIO, &sys_samples)
            .expect("send sys audio");
        transport
            .send_audio(STREAM_MIC_AUDIO, &mic_samples)
            .expect("send mic audio");
        transport.send_ping_now().expect("send ping");

        let rx = transport.incoming_rx();
        let f1 = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("receive frame 1");
        let f2 = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("receive frame 2");

        let frames = [f1, f2];
        let sys_frame = frames
            .iter()
            .find(|f| f.stream_id == STREAM_SYS_AUDIO)
            .expect("sys frame received");
        assert_eq!(sys_frame.channels, 2);
        assert_eq!(sys_frame.samples, sys_samples);
        assert_eq!(sys_frame.from_ip, "127.0.0.1");

        let mic_frame = frames
            .iter()
            .find(|f| f.stream_id == STREAM_MIC_AUDIO)
            .expect("mic frame received");
        assert_eq!(mic_frame.channels, 1);
        assert_eq!(mic_frame.samples, mic_samples);
        assert_eq!(mic_frame.from_ip, "127.0.0.1");

        // Wait briefly for Pong RTT update.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut stats = transport.stats();
        while stats.rtt_ms.is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
            stats = transport.stats();
        }

        assert!(stats.rtt_ms.is_some(), "expected RTT measurement from Pong");
        assert!(stats.peer_alive);
        assert!(stats.tx_packets >= 3);
        assert!(stats.rx_packets >= 3);

        transport.shutdown();
    }

    #[test]
    fn test_ping_from_unconnected_peer_is_ignored() {
        let transport = AudioTransport::start(0).expect("start audio transport");
        let port = transport.bound_port();
        // Deliberately leave peer unset (disconnected).
        let probe = UdpSocket::bind("127.0.0.1:0").expect("bind probe");
        probe
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut ping_buf = [0u8; AUDIO_HEADER_LEN];
        encode_audio_packet_into_slice(STREAM_PING, 0, 1, 100, 0, &[], &mut ping_buf).unwrap();
        probe
            .send_to(&ping_buf, SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
            .unwrap();

        let mut reply = [0u8; 64];
        assert!(
            probe.recv_from(&mut reply).is_err(),
            "unconnected peer must not receive STREAM_PONG"
        );
        transport.shutdown();
    }
}
