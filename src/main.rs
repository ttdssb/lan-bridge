#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[allow(dead_code)]
mod audio;
mod config;
#[allow(dead_code)]
mod net;
#[allow(dead_code)]
mod ui;
mod win_dialog;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::RecvTimeoutError;
use windows::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};

use audio::{AudioChannel, AudioChannelConfig, AudioDeviceInfo, AudioEngine, AudioEngineConfig};
use config::{AppConfig, ChannelConfig};
use net::{NetConfig, NetEngine, TransferStatus};
use ui::{
    ChannelKind, LanBridgeApp, UiAction, UiBackend, UiChannelState, UiClipItem, UiDeviceOption,
    UiNotice, UiPeer, UiSnapshot, UiTransfer, UiTransferStatus, DEFAULT_WINDOW_SIZE,
    MIN_WINDOW_SIZE,
};

const NOTICE_TTL: Duration = Duration::from_secs(4);
const CONFIG_FLUSH_DEBOUNCE: Duration = Duration::from_millis(400);

fn to_audio_channel_cfg(c: &ChannelConfig) -> AudioChannelConfig {
    AudioChannelConfig {
        enabled: c.enabled,
        volume: c.volume,
        muted: c.muted,
        device_id: c.device_id.clone(),
    }
}

fn to_audio_channel(kind: ChannelKind) -> AudioChannel {
    match kind {
        ChannelKind::SendSys => AudioChannel::SendSys,
        ChannelKind::RecvSys => AudioChannel::RecvSys,
        ChannelKind::SendMic => AudioChannel::SendMic,
        ChannelKind::RecvMic => AudioChannel::RecvMic,
    }
}

fn to_ui_devices(list: &[AudioDeviceInfo]) -> Vec<UiDeviceOption> {
    list.iter()
        .map(|d| UiDeviceOption {
            id: d.id.clone(),
            name: d.name.clone(),
            is_default: d.is_default,
            is_virtual_cable: d.is_virtual_cable,
        })
        .collect()
}

fn to_ui_transfer_status(status: &TransferStatus) -> UiTransferStatus {
    match status {
        TransferStatus::PendingApproval => UiTransferStatus::PendingApproval,
        TransferStatus::Transferring => UiTransferStatus::Transferring,
        TransferStatus::Completed => UiTransferStatus::Completed,
        TransferStatus::Rejected => UiTransferStatus::Rejected,
        TransferStatus::Cancelled => UiTransferStatus::Cancelled,
        TransferStatus::Failed(err) => UiTransferStatus::Failed(err.clone()),
    }
}

fn compute_local_utc_offset_secs() -> i64 {
    unsafe {
        let local = GetLocalTime();
        let utc = GetSystemTime();
        let local_mins = (local.wHour as i64) * 60 + (local.wMinute as i64);
        let utc_mins = (utc.wHour as i64) * 60 + (utc.wMinute as i64);
        let mut diff_mins = local_mins - utc_mins;
        if diff_mins <= -720 {
            diff_mins += 1440;
        } else if diff_mins > 840 {
            diff_mins -= 1440;
        }
        diff_mins * 60
    }
}

fn format_local_hms(timestamp_ms: u64, utc_offset_secs: i64) -> String {
    let local_secs = (timestamp_ms / 1000) as i64 + utc_offset_secs;
    let day_secs = local_secs.rem_euclid(86_400);
    let hours = day_secs / 3600;
    let mins = (day_secs % 3600) / 60;
    let secs = day_secs % 60;
    format!("{hours:02}:{mins:02}:{secs:02}")
}

fn combine_channel_status(err: Option<String>, status: Option<String>) -> Option<String> {
    err.or(status)
}

/// Generate a crisp 32x32 RGBA window/taskbar icon (dark studio badge with sky/emerald bridge waves).
fn build_app_icon() -> egui::IconData {
    let size = 32usize;
    let mut rgba = vec![0u8; size * size * 4];
    let cx = 15.5f32;
    let cy = 15.5f32;

    for y in 0..size {
        for x in 0..size {
            let idx = (y * size + x) * 4;
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            // Rounded square badge
            let corner_dx = (dx.abs() - 10.5).max(0.0);
            let corner_dy = (dy.abs() - 10.5).max(0.0);
            let sdf = (corner_dx * corner_dx + corner_dy * corner_dy).sqrt() - 4.5;
            if sdf > 0.5 {
                continue;
            }

            let mut r = 13u8;
            let mut g = 15u8;
            let mut b = 21u8;
            let a = if sdf > -0.5 {
                ((0.5 - sdf).clamp(0.0, 1.0) * 255.0) as u8
            } else {
                255u8
            };

            // Subtle border matching matte obsidian + studio blue accent
            if sdf > -1.8 {
                r = 79;
                g = 140;
                b = 255;
            } else {
                // Upper right-pointing studio blue bar (send)
                let in_top_bar = (7..=22).contains(&x) && (10..=12).contains(&y);
                let in_top_tip =
                    x >= 20 && x <= 25 && (y as i32 - 11).abs() <= (25 - x as i32).min(3);
                // Lower left-pointing emerald bar (recv)
                let in_bot_bar = (9..=24).contains(&x) && (19..=21).contains(&y);
                let in_bot_tip =
                    x >= 6 && x <= 11 && (y as i32 - 20).abs() <= (x as i32 - 6).min(3);

                if in_top_bar || in_top_tip {
                    r = 79;
                    g = 140;
                    b = 255;
                } else if in_bot_bar || in_bot_tip {
                    r = 52;
                    g = 211;
                    b = 153;
                }
            }

            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = a;
        }
    }

    egui::IconData {
        rgba,
        width: size as u32,
        height: size as u32,
    }
}

struct TimedNotice {
    notice: UiNotice,
    created_at: Instant,
}

struct CachedDevices {
    render: Vec<UiDeviceOption>,
    capture: Vec<UiDeviceOption>,
    has_virtual_cable: bool,
}

struct ConfigState {
    config: AppConfig,
    dirty_since: Option<Instant>,
}

struct AppCore {
    hostname: String,
    utc_offset_secs: i64,
    audio: Arc<AudioEngine>,
    net: Arc<NetEngine>,
    config_state: Mutex<ConfigState>,
    devices: Mutex<CachedDevices>,
    notice: Mutex<Option<TimedNotice>>,
    dialog_open: AtomicBool,
    shutdown: Arc<AtomicBool>,
}

impl AppCore {
    fn set_notice(&self, text: impl Into<String>, is_error: bool) {
        if let Ok(mut guard) = self.notice.lock() {
            *guard = Some(TimedNotice {
                notice: UiNotice {
                    text: text.into(),
                    is_error,
                },
                created_at: Instant::now(),
            });
        }
    }

    fn current_notice(&self) -> Option<UiNotice> {
        if let Some(net_msg) = self.net.take_notice() {
            let is_err = net_msg.contains("失败")
                || net_msg.contains("错误")
                || net_msg.contains("异常")
                || net_msg.contains("拒绝");
            self.set_notice(net_msg, is_err);
        }

        let mut guard = self.notice.lock().ok()?;
        if let Some(ref timed) = *guard {
            if timed.created_at.elapsed() > NOTICE_TTL {
                *guard = None;
                return None;
            }
            return Some(timed.notice.clone());
        }
        None
    }

    fn refresh_devices(&self) {
        let (render_raw, capture_raw) = self.audio.refresh_devices();
        let render = to_ui_devices(&render_raw);
        let capture = to_ui_devices(&capture_raw);
        let has_virtual_cable = render.iter().any(|d| d.is_virtual_cable);
        if let Ok(mut guard) = self.devices.lock() {
            guard.render = render;
            guard.capture = capture;
            guard.has_virtual_cable = has_virtual_cable;
        }
    }

    fn mutate_config(&self, immediate_save: bool, f: impl FnOnce(&mut AppConfig)) {
        let snapshot_to_save = {
            let Ok(mut state) = self.config_state.lock() else {
                return;
            };
            f(&mut state.config);
            state.config.sanitize();
            if immediate_save {
                state.dirty_since = None;
                Some(state.config.clone())
            } else {
                state.dirty_since = Some(Instant::now());
                None
            }
        };

        if let Some(cfg) = snapshot_to_save {
            let _ = cfg.save();
        }
    }

    fn maybe_flush_config(&self, force: bool) {
        let to_save = {
            let Ok(mut state) = self.config_state.lock() else {
                return;
            };
            let should_flush = match state.dirty_since {
                Some(since) => force || since.elapsed() >= CONFIG_FLUSH_DEBOUNCE,
                None => false,
            };
            if should_flush {
                state.dirty_since = None;
                Some(state.config.clone())
            } else {
                None
            }
        };

        if let Some(cfg) = to_save {
            let _ = cfg.save();
        }
    }

    fn update_channel_config(
        &self,
        kind: ChannelKind,
        immediate_save: bool,
        f: impl FnOnce(&mut ChannelConfig),
    ) {
        self.mutate_config(immediate_save, |cfg| match kind {
            ChannelKind::SendSys => f(&mut cfg.send_sys),
            ChannelKind::RecvSys => f(&mut cfg.recv_sys),
            ChannelKind::SendMic => f(&mut cfg.send_mic),
            ChannelKind::RecvMic => f(&mut cfg.recv_mic),
        });
    }

    fn sync_discovery_flags(&self) {
        if let Ok(state) = self.config_state.lock() {
            self.net
                .set_local_sending_flags(state.config.send_sys.enabled, state.config.send_mic.enabled);
        }
    }
}

struct LanBridgeBackend {
    core: Arc<AppCore>,
    bridge_threads: Mutex<Vec<JoinHandle<()>>>,
}

impl LanBridgeBackend {
    fn start() -> Result<Self, String> {
        let (mut cfg, _cfg_path) = AppConfig::load();
        cfg.sanitize();
        // Security/Privacy (#3): Never auto-arm the microphone hardware on startup,
        // and never blindly reconnect to a stale IP (UI pre-fills `saved_peer_ip` instead).
        cfg.send_mic.enabled = false;
        let hostname = win_dialog::local_hostname();
        let utc_offset_secs = compute_local_utc_offset_secs();

        let net_cfg = NetConfig {
            hostname: hostname.clone(),
            discovery_port: cfg.discovery_port,
            audio_port: cfg.audio_port,
            file_port: cfg.file_port,
            save_dir: PathBuf::from(&cfg.save_dir),
            auto_accept_files: cfg.auto_accept_files,
        };
        let net = Arc::new(NetEngine::start(net_cfg)?);
        net.set_local_sending_flags(cfg.send_sys.enabled, cfg.send_mic.enabled);

        let audio_cfg = AudioEngineConfig {
            buffer_ms: cfg.buffer_ms,
            send_sys: to_audio_channel_cfg(&cfg.send_sys),
            recv_sys: to_audio_channel_cfg(&cfg.recv_sys),
            send_mic: to_audio_channel_cfg(&cfg.send_mic),
            recv_mic: to_audio_channel_cfg(&cfg.recv_mic),
            mic_noise_gate_db: cfg.mic_noise_gate_db,
            recv_mic_monitor_speaker: cfg.recv_mic_monitor_speaker,
        };
        let audio = Arc::new(AudioEngine::new(audio_cfg));

        let render_devs = to_ui_devices(&audio.list_render_devices());
        let capture_devs = to_ui_devices(&audio.list_capture_devices());
        let has_virtual_cable = render_devs.iter().any(|d| d.is_virtual_cable);

        let shutdown = Arc::new(AtomicBool::new(false));
        let mut bridge_threads = Vec::with_capacity(2);

        // Bridge 1: AudioEngine outgoing capture -> NetEngine UDP transport
        {
            let rx = audio.outgoing_receiver();
            let net_tx = Arc::clone(&net);
            let stop = Arc::clone(&shutdown);
            if let Ok(handle) = thread::Builder::new()
                .name("lb-bridge-audio-tx".to_string())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        match rx.recv_timeout(Duration::from_millis(100)) {
                            Ok(frame) => {
                                let _ = net_tx.send_audio_frame(frame.stream_id, &frame.samples);
                            }
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    }
                })
            {
                bridge_threads.push(handle);
            }
        }

        // Bridge 2: NetEngine incoming UDP audio -> AudioEngine jitter buffers / players
        {
            let rx = net.incoming_audio_rx();
            let audio_rx = Arc::clone(&audio);
            let stop = Arc::clone(&shutdown);
            if let Ok(handle) = thread::Builder::new()
                .name("lb-bridge-audio-rx".to_string())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        match rx.recv_timeout(Duration::from_millis(100)) {
                            Ok(frame) => {
                                audio_rx.push_remote_frame(frame.stream_id, frame.seq, frame.samples);
                            }
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    }
                })
            {
                bridge_threads.push(handle);
            }
        }

        let core = Arc::new(AppCore {
            hostname,
            utc_offset_secs,
            audio,
            net,
            config_state: Mutex::new(ConfigState {
                config: cfg,
                dirty_since: None,
            }),
            devices: Mutex::new(CachedDevices {
                render: render_devs,
                capture: capture_devs,
                has_virtual_cable,
            }),
            notice: Mutex::new(None),
            dialog_open: AtomicBool::new(false),
            shutdown,
        });

        // Surface any initial port-bind warnings if another instance occupied a port.
        let initial_net = core.net.snapshot();
        if let Some(first_warn) = initial_net.bind_warnings.first() {
            core.set_notice(first_warn.clone(), true);
        }

        Ok(Self {
            core,
            bridge_threads: Mutex::new(bridge_threads),
        })
    }

    fn spawn_dialog_task(&self, task: impl FnOnce(Arc<AppCore>) + Send + 'static) {
        if self
            .core
            .dialog_open
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let core = Arc::clone(&self.core);
        let _ = thread::Builder::new()
            .name("lb-win-dialog".to_string())
            .spawn(move || {
                task(Arc::clone(&core));
                core.dialog_open.store(false, Ordering::Release);
            });
    }
}

impl Drop for LanBridgeBackend {
    fn drop(&mut self) {
        self.core.maybe_flush_config(true);
        self.core.shutdown.store(true, Ordering::Relaxed);
        self.core.audio.shutdown();
        self.core.net.shutdown();
        if let Ok(mut threads) = self.bridge_threads.lock() {
            for handle in threads.drain(..) {
                let _ = handle.join();
            }
        }
    }
}

impl UiBackend for LanBridgeBackend {
    fn snapshot(&self) -> UiSnapshot {
        self.core.maybe_flush_config(false);

        let cfg = self
            .core
            .config_state
            .lock()
            .map(|g| g.config.clone())
            .unwrap_or_default();
        let net_snap = self.core.net.snapshot();
        let metrics = self.core.audio.metrics();
        let (render_devices, capture_devices, has_virtual_cable) = self
            .core
            .devices
            .lock()
            .map(|d| (d.render.clone(), d.capture.clone(), d.has_virtual_cable))
            .unwrap_or_else(|_| (Vec::new(), Vec::new(), false));

        let discovered_peers = net_snap
            .peers
            .into_iter()
            .map(|p| UiPeer {
                hostname: p.hostname,
                ip: p.ip,
                audio_port: p.audio_port,
                file_port: p.file_port,
                sending_sys: p.sending_sys,
                sending_mic: p.sending_mic,
            })
            .collect();

        let transfers = net_snap
            .transfers
            .into_iter()
            .map(|t| UiTransfer {
                id: t.id,
                is_outgoing: t.is_outgoing,
                peer_ip: t.peer_ip,
                title: t.batch_name,
                file_count: t.file_count,
                total_bytes: t.total_bytes,
                transferred_bytes: t.transferred_bytes,
                speed_bps: t.speed_bytes_per_sec,
                status: to_ui_transfer_status(&t.status),
                save_path: t.save_path.map(|p| p.to_string_lossy().into_owned()),
            })
            .collect();

        let utc_offset = self.core.utc_offset_secs;
        let clips = net_snap
            .clips
            .into_iter()
            .map(|c| UiClipItem {
                from_host: c.from_host,
                peer_ip: c.peer_ip,
                text: c.text,
                time_str: format_local_hms(c.timestamp_ms, utc_offset),
                is_outgoing: c.is_outgoing,
            })
            .collect();

        let notice = self.core.current_notice();

        UiSnapshot {
            local_hostname: self.core.hostname.clone(),
            local_ips: net_snap.local_ips,
            connected_peer_ip: net_snap.peer_ip,
            saved_peer_ip: cfg.peer_ip,
            peer_online: net_snap.peer_alive,
            rtt_ms: net_snap.rtt_ms,
            packet_loss_pct: metrics.packet_loss_pct,
            tx_kbps: net_snap.tx_kbps,
            rx_kbps: net_snap.rx_kbps,
            buffer_ms: cfg.buffer_ms,
            echo_excluded: metrics.echo_excluded,
            discovered_peers,
            render_devices,
            capture_devices,
            send_sys: UiChannelState {
                enabled: cfg.send_sys.enabled,
                volume: cfg.send_sys.volume,
                muted: cfg.send_sys.muted,
                level: metrics.send_sys_level,
                selected_device_id: cfg.send_sys.device_id,
                status_text: combine_channel_status(
                    metrics.send_sys_error,
                    metrics.send_sys_status,
                ),
            },
            recv_sys: UiChannelState {
                enabled: cfg.recv_sys.enabled,
                volume: cfg.recv_sys.volume,
                muted: cfg.recv_sys.muted,
                level: metrics.recv_sys_level,
                selected_device_id: cfg.recv_sys.device_id,
                status_text: combine_channel_status(
                    metrics.recv_sys_error,
                    metrics.recv_sys_status,
                ),
            },
            send_mic: UiChannelState {
                enabled: cfg.send_mic.enabled,
                volume: cfg.send_mic.volume,
                muted: cfg.send_mic.muted,
                level: metrics.send_mic_level,
                selected_device_id: cfg.send_mic.device_id,
                status_text: combine_channel_status(
                    metrics.send_mic_error,
                    metrics.send_mic_status,
                ),
            },
            recv_mic: UiChannelState {
                enabled: cfg.recv_mic.enabled,
                volume: cfg.recv_mic.volume,
                muted: cfg.recv_mic.muted,
                level: metrics.recv_mic_level,
                selected_device_id: cfg.recv_mic.device_id,
                status_text: combine_channel_status(
                    metrics.recv_mic_error,
                    metrics.recv_mic_status,
                ),
            },
            mic_noise_gate_db: cfg.mic_noise_gate_db,
            recv_mic_routed_to_virtual_cable: metrics.recv_mic_routed_to_virtual_cable,
            recv_mic_needs_virtual_cable: metrics.recv_mic_needs_virtual_cable,
            recv_mic_monitor_speaker: cfg.recv_mic_monitor_speaker,
            recv_mic_device_name: metrics.recv_mic_device_name,
            save_dir: cfg.save_dir,
            auto_accept_files: cfg.auto_accept_files,
            transfers,
            clips,
            has_virtual_cable,
            notice,
        }
    }

    fn dispatch(&self, action: UiAction) {
        match action {
            UiAction::ConnectPeer(ip) => {
                let trimmed = ip.trim().to_string();
                if trimmed.is_empty() {
                    self.core.set_notice("请输入对方的局域网 IP 地址", true);
                    return;
                }
                match self.core.net.set_peer_ip(Some(trimmed.clone())) {
                    Ok(()) => {
                        self.core.mutate_config(true, |cfg| {
                            cfg.peer_ip = trimmed.clone();
                        });
                        self.core
                            .set_notice(format!("已连接目标设备: {trimmed}"), false);
                    }
                    Err(err) => {
                        self.core.set_notice(err, true);
                    }
                }
            }
            UiAction::DisconnectPeer => {
                let _ = self.core.net.set_peer_ip(None);
                self.core.mutate_config(true, |cfg| {
                    cfg.peer_ip.clear();
                });
                self.core.set_notice("已断开当前设备连接", false);
            }
            UiAction::RefreshDevices => {
                self.core.refresh_devices();
            }
            UiAction::SetBufferMs(ms) => {
                let snapped = match ms {
                    0..=22 => 15,
                    23..=45 => 30,
                    _ => 60,
                };
                self.core.audio.set_buffer_ms(snapped);
                self.core.mutate_config(true, |cfg| {
                    cfg.buffer_ms = snapped;
                });
            }
            UiAction::SetChannelEnabled(kind, enabled) => {
                self.core
                    .audio
                    .set_enabled(to_audio_channel(kind), enabled);
                self.core.update_channel_config(kind, true, |ch| {
                    ch.enabled = enabled;
                });
                if matches!(kind, ChannelKind::SendSys | ChannelKind::SendMic) {
                    self.core.sync_discovery_flags();
                }
            }
            UiAction::SetChannelVolume(kind, volume) => {
                let clamped = if volume.is_finite() {
                    volume.clamp(0.0, 2.0)
                } else {
                    1.0
                };
                self.core.audio.set_volume(to_audio_channel(kind), clamped);
                self.core.update_channel_config(kind, false, |ch| {
                    ch.volume = clamped;
                });
            }
            UiAction::SetChannelMuted(kind, muted) => {
                self.core.audio.set_muted(to_audio_channel(kind), muted);
                self.core.update_channel_config(kind, true, |ch| {
                    ch.muted = muted;
                });
            }
            UiAction::SetChannelDevice(kind, device_id) => {
                self.core
                    .audio
                    .set_device_id(to_audio_channel(kind), device_id.clone());
                self.core.update_channel_config(kind, true, |ch| {
                    ch.device_id = device_id;
                });
            }
            UiAction::SetMicNoiseGateDb(db) => {
                let clamped = if db.is_finite() {
                    db.clamp(-60.0, -10.0)
                } else {
                    -45.0
                };
                self.core.audio.set_mic_noise_gate_db(clamped);
                self.core.mutate_config(false, |cfg| {
                    cfg.mic_noise_gate_db = clamped;
                });
            }
            UiAction::SetRecvMicMonitorSpeaker(allow) => {
                self.core.audio.set_recv_mic_monitor_speaker(allow);
                self.core.mutate_config(true, |cfg| {
                    cfg.recv_mic_monitor_speaker = allow;
                });
                if allow {
                    self.core
                        .set_notice("已开启扬声器试听（仅建议用于临时测试）", false);
                } else {
                    self.core
                        .set_notice("已关闭扬声器试听（仅路由至虚拟麦克风）", false);
                }
            }
            UiAction::OpenSoundRecordingSettings => {
                if let Err(err) = win_dialog::open_sound_recording_settings() {
                    self.core.set_notice(err, true);
                }
            }
            UiAction::OpenVbCableDownloadUrl => {
                if let Err(err) = win_dialog::open_vbcable_download_page() {
                    self.core.set_notice(err, true);
                }
            }
            UiAction::PickAndSendFiles => {
                self.spawn_dialog_task(|core| {
                    let files = win_dialog::pick_files("选择要发送的文件（支持多选）");
                    if files.is_empty() {
                        return;
                    }
                    let count = files.len();
                    match core.net.send_paths(files) {
                        Ok(_) => core.set_notice(format!("已发起 {count} 个文件传输"), false),
                        Err(err) => core.set_notice(err, true),
                    }
                });
            }
            UiAction::PickAndSendFolder => {
                self.spawn_dialog_task(|core| {
                    let Some(folder) = win_dialog::pick_folder("选择要发送的文件夹", None) else {
                        return;
                    };
                    let name = folder
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| folder.to_string_lossy().into_owned());
                    match core.net.send_paths(vec![folder]) {
                        Ok(_) => core.set_notice(format!("已发起文件夹传输: {name}"), false),
                        Err(err) => core.set_notice(err, true),
                    }
                });
            }
            UiAction::SendDroppedPaths(paths) => {
                if paths.is_empty() {
                    return;
                }
                let count = paths.len();
                match self.core.net.send_paths(paths) {
                    Ok(_) => self
                        .core
                        .set_notice(format!("已发起 {count} 项拖拽文件/文件夹传输"), false),
                    Err(err) => self.core.set_notice(err, true),
                }
            }
            UiAction::SendClipboardText => match arboard::Clipboard::new() {
                Ok(mut cb) => match cb.get_text() {
                    Ok(text) if !text.trim().is_empty() => match self.core.net.send_text_clip(text)
                    {
                        Ok(_) => self.core.set_notice("已发送本机剪贴板文本", false),
                        Err(err) => self.core.set_notice(err, true),
                    },
                    Ok(_) => self.core.set_notice("本机剪贴板中没有文本内容", true),
                    Err(_) => self
                        .core
                        .set_notice("读取剪贴板失败（当前剪贴板可能非纯文本）", true),
                },
                Err(err) => self
                    .core
                    .set_notice(format!("无法访问系统剪贴板: {err}"), true),
            },
            UiAction::SendCustomText(text) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return;
                }
                match self.core.net.send_text_clip(trimmed.to_string()) {
                    Ok(_) => self.core.set_notice("已发送快捷文本", false),
                    Err(err) => self.core.set_notice(err, true),
                }
            }
            UiAction::AcceptTransfer(id) => {
                if self.core.net.accept_transfer(&id) {
                    self.core.set_notice("已确认接收文件", false);
                }
            }
            UiAction::RejectTransfer(id) => {
                if self.core.net.reject_transfer(&id) {
                    self.core.set_notice("已拒绝该传输请求", false);
                }
            }
            UiAction::CancelTransfer(id) => {
                if self.core.net.cancel_transfer(&id) {
                    self.core.set_notice("已取消传输", false);
                }
            }
            UiAction::OpenPath(path_str) => {
                let path = Path::new(&path_str);
                let is_configured_save_dir = self
                    .core
                    .config_state
                    .lock()
                    .ok()
                    .map(|g| g.config.save_dir == path_str)
                    .unwrap_or(false);
                if is_configured_save_dir && !path.exists() {
                    if let Err(err) = std::fs::create_dir_all(path) {
                        self.core
                            .set_notice(format!("创建保存目录失败: {err}"), true);
                        return;
                    }
                }
                if let Err(err) = win_dialog::open_in_explorer(path) {
                    self.core
                        .set_notice(format!("打开目录失败: {err}"), true);
                }
            }
            UiAction::PickSaveDir => {
                let current_dir = self
                    .core
                    .config_state
                    .lock()
                    .ok()
                    .map(|g| PathBuf::from(&g.config.save_dir));
                self.spawn_dialog_task(move |core| {
                    let Some(chosen) =
                        win_dialog::pick_folder("选择接收文件的默认保存目录", current_dir.as_deref())
                    else {
                        return;
                    };
                    let display = chosen.to_string_lossy().into_owned();
                    core.net.set_save_dir(chosen);
                    core.mutate_config(true, |cfg| {
                        cfg.save_dir = display.clone();
                    });
                    core.set_notice(format!("已更新保存目录: {display}"), false);
                });
            }
            UiAction::SetAutoAcceptFiles(auto_accept) => {
                self.core.net.set_auto_accept(auto_accept);
                self.core.mutate_config(true, |cfg| {
                    cfg.auto_accept_files = auto_accept;
                });
            }
            UiAction::CopyText(text) => match arboard::Clipboard::new() {
                Ok(mut cb) => {
                    if let Err(err) = cb.set_text(text) {
                        self.core
                            .set_notice(format!("写入剪贴板失败: {err}"), true);
                    }
                }
                Err(err) => {
                    self.core
                        .set_notice(format!("无法访问系统剪贴板: {err}"), true);
                }
            },
        }
    }
}

fn main() -> eframe::Result<()> {
    let backend = match LanBridgeBackend::start() {
        Ok(b) => b,
        Err(err) => {
            eprintln!("LanBridge 启动失败: {err}");
            return Ok(());
        }
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("LanBridge · 双机音麦与文件桥")
            .with_inner_size(DEFAULT_WINDOW_SIZE)
            .with_min_inner_size(MIN_WINDOW_SIZE)
            .with_drag_and_drop(true)
            .with_icon(Arc::new(build_app_icon())),
        centered: true,
        ..Default::default()
    };

    eframe::run_native(
        "LanBridge · 双机音麦与文件桥",
        options,
        Box::new(move |cc| Ok(Box::new(LanBridgeApp::new(cc, backend)))),
    )
}
