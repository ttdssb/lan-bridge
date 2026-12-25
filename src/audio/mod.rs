pub mod devices;
pub mod jitter;
pub mod loopback;
pub mod mic_capture;
pub mod render;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crossbeam_channel::{Receiver, Sender};
use windows::Win32::Media::Audio::{WAVEFORMATEX, WAVE_FORMAT_PCM};

pub use devices::{enumerate_capture_devices, enumerate_render_devices, AudioDeviceInfo};
pub use jitter::JitterBuffer;

/// Canonical wire audio format: 48 kHz signed 16-bit PCM, 5 ms = 240 frames/packet.
pub const SAMPLE_RATE: u32 = 48_000;
pub const FRAME_DURATION_MS: u32 = 5;
pub const FRAMES_PER_PACKET: usize = 240;
pub const STREAM_ID_SYSTEM: u8 = 1;
pub const STREAM_ID_MIC: u8 = 2;
pub const SYSTEM_CHANNELS: u16 = 2;
pub const MIC_CHANNELS: u16 = 1;

/// Identifies one of the 4 independent bidirectional audio channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioChannel {
    SendSys,
    RecvSys,
    SendMic,
    RecvMic,
}

/// Outgoing 5ms PCM audio packet produced by capture threads for network transmission.
#[derive(Debug, Clone)]
pub struct OutgoingAudioFrame {
    /// `1` = System Stereo 48kHz i16 (480 samples), `2` = Mic Mono 48kHz i16 (240 samples).
    pub stream_id: u8,
    /// Number of channels (`2` for system audio, `1` for microphone).
    pub channels: u8,
    /// Interleaved little-endian signed 16-bit PCM samples.
    pub samples: Vec<i16>,
}

/// Initial configuration for a single audio channel.
#[derive(Debug, Clone)]
pub struct AudioChannelConfig {
    pub enabled: bool,
    pub volume: f32,
    pub muted: bool,
    pub device_id: String,
}

impl Default for AudioChannelConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            volume: 1.0,
            muted: false,
            device_id: String::new(),
        }
    }
}

/// Initial configuration passed to `AudioEngine::new`.
#[derive(Debug, Clone)]
pub struct AudioEngineConfig {
    pub buffer_ms: u32,
    pub send_sys: AudioChannelConfig,
    pub recv_sys: AudioChannelConfig,
    pub send_mic: AudioChannelConfig,
    pub recv_mic: AudioChannelConfig,
    pub mic_noise_gate_db: f32,
    /// When `recv_mic.device_id` is empty and no virtual audio cable is installed,
    /// allow monitoring remote microphone audio on PC B's default speakers (default: `false`).
    pub recv_mic_monitor_speaker: bool,
}

impl Default for AudioEngineConfig {
    fn default() -> Self {
        Self {
            buffer_ms: 30,
            send_sys: AudioChannelConfig::default(),
            recv_sys: AudioChannelConfig::default(),
            send_mic: AudioChannelConfig {
                enabled: false,
                ..AudioChannelConfig::default()
            },
            recv_mic: AudioChannelConfig::default(),
            mic_noise_gate_db: -45.0,
            recv_mic_monitor_speaker: false,
        }
    }
}

/// Live telemetry snapshot returned by `AudioEngine::metrics()`.
#[derive(Debug, Clone, Default)]
pub struct AudioMetrics {
    pub send_sys_level: f32,
    pub recv_sys_level: f32,
    pub send_mic_level: f32,
    pub recv_mic_level: f32,
    pub echo_excluded: bool,
    pub send_sys_error: Option<String>,
    pub recv_sys_error: Option<String>,
    pub send_mic_error: Option<String>,
    pub recv_mic_error: Option<String>,
    pub send_sys_status: Option<String>,
    pub recv_sys_status: Option<String>,
    pub send_mic_status: Option<String>,
    pub recv_mic_status: Option<String>,
    /// True when `RecvMic` is actively playing into a detected virtual audio cable (`CABLE Input`, etc.).
    pub recv_mic_routed_to_virtual_cable: bool,
    /// True when `RecvMic` is enabled in Auto Virtual Mic mode without a virtual cable and speaker monitor is OFF.
    pub recv_mic_needs_virtual_cable: bool,
    /// Current speaker-monitoring preference for `RecvMic` when no virtual cable is present.
    pub recv_mic_monitor_speaker: bool,
    /// Friendly name of the active render device for `RecvMic` (None when disabled or waiting for virtual cable).
    pub recv_mic_device_name: Option<String>,
    /// Friendly name of the active render device for `RecvSys`.
    pub recv_sys_device_name: Option<String>,
    /// Friendly name of the active capture device for `SendMic`.
    pub send_mic_device_name: Option<String>,
    pub sys_packet_loss_pct: f32,
    pub mic_packet_loss_pct: f32,
    pub packet_loss_pct: f32,
    pub sys_buffer_ms: f32,
    pub mic_buffer_ms: f32,
    pub active_buffer_ms: f32,
    pub target_buffer_ms: u32,
}

/// Lock-free real-time state shared between `AudioEngine` and a single WASAPI worker thread.
pub(crate) struct ChannelAtomics {
    enabled: AtomicBool,
    volume_bits: AtomicU32,
    muted: AtomicBool,
    level_bits: AtomicU32,
    error: Mutex<Option<String>>,
    status: Mutex<Option<String>>,
    device_name: Mutex<Option<String>>,
}

impl ChannelAtomics {
    fn new(cfg: &AudioChannelConfig) -> Self {
        let vol = if cfg.volume.is_finite() {
            cfg.volume.clamp(0.0, 2.0)
        } else {
            1.0
        };
        Self {
            enabled: AtomicBool::new(cfg.enabled),
            volume_bits: AtomicU32::new(vol.to_bits()),
            muted: AtomicBool::new(cfg.muted),
            level_bits: AtomicU32::new(0.0f32.to_bits()),
            error: Mutex::new(None),
            status: Mutex::new(None),
            device_name: Mutex::new(None),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub(crate) fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 2.0)
    }

    pub(crate) fn set_volume(&self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 2.0)
        } else {
            1.0
        };
        self.volume_bits.store(clamped.to_bits(), Ordering::Relaxed);
    }

    pub(crate) fn muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub(crate) fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub(crate) fn level(&self) -> f32 {
        f32::from_bits(self.level_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    pub(crate) fn set_level(&self, level: f32) {
        let clamped = if level.is_finite() {
            level.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.level_bits.store(clamped.to_bits(), Ordering::Relaxed);
    }

    pub(crate) fn error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|g| g.clone())
    }

    pub(crate) fn set_error(&self, err: Option<String>) {
        if let Ok(mut g) = self.error.lock() {
            *g = err;
        }
    }

    pub(crate) fn status(&self) -> Option<String> {
        self.status.lock().ok().and_then(|g| g.clone())
    }

    pub(crate) fn set_status(&self, status: Option<String>) {
        if let Ok(mut g) = self.status.lock() {
            *g = status;
        }
    }

    pub(crate) fn device_name(&self) -> Option<String> {
        self.device_name.lock().ok().and_then(|g| g.clone())
    }

    pub(crate) fn set_device_name(&self, name: Option<String>) {
        if let Ok(mut g) = self.device_name.lock() {
            *g = name;
        }
    }
}

struct WorkerHandle {
    stop_flag: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
    }

    fn stop_and_join(&mut self) {
        self.signal_stop();
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

/// Build a canonical 16-bit PCM `WAVEFORMATEX`.
pub(crate) fn pcm_i16_waveformat(sample_rate: u32, channels: u16) -> WAVEFORMATEX {
    let bits_per_sample: u16 = 16;
    let block_align = channels * (bits_per_sample / 8);
    let avg_bytes_per_sec = sample_rate * (block_align as u32);
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: channels,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: avg_bytes_per_sec,
        nBlockAlign: block_align,
        wBitsPerSample: bits_per_sample,
        cbSize: 0,
    }
}

/// Compute a smooth perceptual studio VU meter level in `0.0..=1.0` from PCM samples.
pub(crate) fn compute_vu_level(samples: &[i16], prev_level: f32) -> f32 {
    compute_vu_level_scaled(samples, 1.0, prev_level)
}

/// Compute a smooth perceptual studio VU meter level in `0.0..=1.0` applying `gain` without allocation.
pub(crate) fn compute_vu_level_scaled(samples: &[i16], gain: f32, prev_level: f32) -> f32 {
    if samples.is_empty() {
        return decay_vu_level(prev_level);
    }

    let clamped_gain = if gain.is_finite() {
        gain.clamp(0.0, 2.0)
    } else {
        1.0
    };

    let mut sum_sq = 0.0f64;
    let mut peak = 0.0f32;
    for &s in samples {
        let norm = (((s as f32) * clamped_gain).abs() / 32768.0).min(1.0);
        sum_sq += (norm as f64) * (norm as f64);
        if norm > peak {
            peak = norm;
        }
    }
    let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
    let energy = 0.65 * rms + 0.35 * peak;

    let target = if energy <= 1e-5 {
        0.0
    } else {
        let db = 20.0 * energy.log10();
        ((db + 55.0) / 55.0).clamp(0.0, 1.0)
    };

    if target >= prev_level {
        prev_level + (target - prev_level) * 0.65
    } else {
        prev_level + (target - prev_level) * 0.22
    }
}

/// Smoothly decay VU level toward `0.0` during silence/mute intervals.
pub(crate) fn decay_vu_level(prev_level: f32) -> f32 {
    let next = prev_level * 0.72;
    if next < 0.005 {
        0.0
    } else {
        next
    }
}

/// High-level Windows WASAPI bidirectional audio engine for LanBridge.
///
/// Manages 4 independent real-time threads:
/// 1. `SendSys` — Windows 10/11 Process Loopback (excluding self) with automatic standard loopback fallback
/// 2. `RecvSys` — Stereo remote system audio render player
/// 3. `SendMic` — Shared-mode local microphone capture (PC A apps keep using the mic simultaneously!) with smooth noise gate
/// 4. `RecvMic` — Remote microphone render player ("一麦双用": auto-routes to VB-Cable; never blasts PC B speakers by default when no virtual cable is installed)
pub struct AudioEngine {
    outgoing_tx: Sender<OutgoingAudioFrame>,
    outgoing_rx: Receiver<OutgoingAudioFrame>,

    sys_jitter: Arc<JitterBuffer>,
    mic_jitter: Arc<JitterBuffer>,
    target_buffer_ms: AtomicU32,

    send_sys_atomics: Arc<ChannelAtomics>,
    recv_sys_atomics: Arc<ChannelAtomics>,
    send_mic_atomics: Arc<ChannelAtomics>,
    recv_mic_atomics: Arc<ChannelAtomics>,

    echo_excluded: Arc<AtomicBool>,
    mic_noise_gate_db: Arc<AtomicU32>,

    recv_mic_monitor_speaker: Arc<AtomicBool>,
    recv_mic_routed_to_virtual_cable: Arc<AtomicBool>,
    recv_mic_needs_virtual_cable: Arc<AtomicBool>,
    recv_mic_standby_vu_hold_ticks: Arc<AtomicU32>,

    send_mic_device_id: Mutex<String>,
    recv_sys_device_id: Mutex<String>,
    recv_mic_device_id: Mutex<String>,

    send_sys_worker: Mutex<Option<WorkerHandle>>,
    recv_sys_worker: Mutex<Option<WorkerHandle>>,
    send_mic_worker: Mutex<Option<WorkerHandle>>,
    recv_mic_worker: Mutex<Option<WorkerHandle>>,
}

impl AudioEngine {
    /// Create and start the `AudioEngine` according to `config`.
    pub fn new(config: AudioEngineConfig) -> Self {
        let buffer_ms = config.buffer_ms.clamp(5, 200);
        let gate_db = if config.mic_noise_gate_db.is_finite() {
            config.mic_noise_gate_db.clamp(-60.0, -10.0)
        } else {
            -45.0
        };

        let (outgoing_tx, outgoing_rx) = crossbeam_channel::bounded(128);

        let engine = Self {
            outgoing_tx,
            outgoing_rx,
            sys_jitter: Arc::new(JitterBuffer::new(SYSTEM_CHANNELS as usize, buffer_ms)),
            mic_jitter: Arc::new(JitterBuffer::new(MIC_CHANNELS as usize, buffer_ms)),
            target_buffer_ms: AtomicU32::new(buffer_ms),
            send_sys_atomics: Arc::new(ChannelAtomics::new(&config.send_sys)),
            recv_sys_atomics: Arc::new(ChannelAtomics::new(&config.recv_sys)),
            send_mic_atomics: Arc::new(ChannelAtomics::new(&config.send_mic)),
            recv_mic_atomics: Arc::new(ChannelAtomics::new(&config.recv_mic)),
            echo_excluded: Arc::new(AtomicBool::new(false)),
            mic_noise_gate_db: Arc::new(AtomicU32::new(gate_db.to_bits())),
            recv_mic_monitor_speaker: Arc::new(AtomicBool::new(config.recv_mic_monitor_speaker)),
            recv_mic_routed_to_virtual_cable: Arc::new(AtomicBool::new(false)),
            recv_mic_needs_virtual_cable: Arc::new(AtomicBool::new(false)),
            recv_mic_standby_vu_hold_ticks: Arc::new(AtomicU32::new(0)),
            send_mic_device_id: Mutex::new(config.send_mic.device_id),
            recv_sys_device_id: Mutex::new(config.recv_sys.device_id),
            recv_mic_device_id: Mutex::new(config.recv_mic.device_id),
            send_sys_worker: Mutex::new(None),
            recv_sys_worker: Mutex::new(None),
            send_mic_worker: Mutex::new(None),
            recv_mic_worker: Mutex::new(None),
        };

        if config.send_sys.enabled {
            engine.start_channel(AudioChannel::SendSys);
        }
        if config.recv_sys.enabled {
            engine.start_channel(AudioChannel::RecvSys);
        }
        if config.send_mic.enabled {
            engine.start_channel(AudioChannel::SendMic);
        }
        if config.recv_mic.enabled {
            engine.start_channel(AudioChannel::RecvMic);
        }

        engine
    }

    /// Obtain a clone of the outgoing captured PCM frame receiver (`stream_id = 1` or `2`).
    pub fn outgoing_receiver(&self) -> Receiver<OutgoingAudioFrame> {
        self.outgoing_rx.clone()
    }

    /// Feed an incoming network PCM packet into the corresponding receive jitter buffer.
    ///
    /// When `RecvMic` is waiting for a virtual audio cable (`recv_mic_needs_virtual_cable == true`),
    /// speaker playback is suppressed while the live `recv_mic_level` VU meter still animates
    /// from incoming packets so the user can see remote voice arriving.
    pub fn push_remote_frame(&self, stream_id: u8, seq: u32, samples: Vec<i16>) {
        match stream_id {
            STREAM_ID_SYSTEM => {
                if self.recv_sys_atomics.enabled() {
                    self.sys_jitter.push(seq, samples);
                }
            }
            STREAM_ID_MIC => {
                if !self.recv_mic_atomics.enabled() {
                    return;
                }
                if self.recv_mic_needs_virtual_cable.load(Ordering::Relaxed) {
                    let muted = self.recv_mic_atomics.muted();
                    let vol = self.recv_mic_atomics.volume();
                    let prev = self.recv_mic_atomics.level();
                    let next = if muted || vol <= 0.0001 {
                        decay_vu_level(prev)
                    } else {
                        compute_vu_level_scaled(&samples, vol, prev)
                    };
                    self.recv_mic_atomics.set_level(next);
                    // Hold VU bar for ~80ms (4 x 20ms standby ticks) before smoothly decaying on silence.
                    self.recv_mic_standby_vu_hold_ticks
                        .store(4, Ordering::Relaxed);
                    // Drop playback cleanly — never route to speakers while waiting for VB-Cable.
                } else {
                    self.mic_jitter.push(seq, samples);
                }
            }
            _ => {}
        }
    }

    /// Update independent gain/volume (`0.0..=2.0`) lock-free in real time.
    pub fn set_volume(&self, channel: AudioChannel, volume: f32) {
        self.atomics_for(channel).set_volume(volume);
    }

    /// Update independent mute state lock-free in real time.
    pub fn set_muted(&self, channel: AudioChannel, muted: bool) {
        self.atomics_for(channel).set_muted(muted);
    }

    /// Update local microphone noise gate threshold (`-60.0..=-10.0` dBFS) lock-free.
    pub fn set_mic_noise_gate_db(&self, db: f32) {
        let clamped = if db.is_finite() {
            db.clamp(-60.0, -10.0)
        } else {
            -45.0
        };
        self.mic_noise_gate_db
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    /// Update jitter buffer target latency (`15` / `30` / `60` ms) dynamically.
    pub fn set_buffer_ms(&self, buffer_ms: u32) {
        let clamped = buffer_ms.clamp(5, 200);
        self.target_buffer_ms.store(clamped, Ordering::Relaxed);
        self.sys_jitter.set_target_ms(clamped);
        self.mic_jitter.set_target_ms(clamped);
    }

    /// Toggle whether `RecvMic` may monitor on default speakers when no virtual cable is installed
    /// and `recv_mic.device_id` is empty (`""`).
    pub fn set_recv_mic_monitor_speaker(&self, allow: bool) {
        let prev = self.recv_mic_monitor_speaker.swap(allow, Ordering::Relaxed);
        if prev != allow && self.recv_mic_atomics.enabled() {
            let is_auto = self
                .recv_mic_device_id
                .lock()
                .map(|g| g.trim().is_empty())
                .unwrap_or(true);
            if is_auto && !self.recv_mic_routed_to_virtual_cable.load(Ordering::Relaxed) {
                self.restart_channel(AudioChannel::RecvMic);
            }
        }
    }

    /// Enable or disable a single channel, hot-starting or cleanly stopping only that worker.
    pub fn set_enabled(&self, channel: AudioChannel, enabled: bool) {
        let atomics = self.atomics_for(channel);
        let was_enabled = atomics.enabled();
        atomics.set_enabled(enabled);

        if enabled {
            if !was_enabled || !self.is_worker_running(channel) {
                self.restart_channel(channel);
            }
        } else {
            self.stop_channel(channel);
            atomics.set_level(0.0);
            atomics.set_error(None);
            atomics.set_status(None);
            atomics.set_device_name(None);
            match channel {
                AudioChannel::RecvSys => self.sys_jitter.clear(),
                AudioChannel::RecvMic => {
                    self.mic_jitter.clear();
                    self.recv_mic_routed_to_virtual_cable
                        .store(false, Ordering::Relaxed);
                    self.recv_mic_needs_virtual_cable
                        .store(false, Ordering::Relaxed);
                    self.recv_mic_standby_vu_hold_ticks
                        .store(0, Ordering::Relaxed);
                }
                AudioChannel::SendSys => self.echo_excluded.store(false, Ordering::Relaxed),
                AudioChannel::SendMic => {}
            }
        }
    }

    /// Switch the audio device for a channel, hot-restarting ONLY that channel if currently enabled.
    pub fn set_device_id(&self, channel: AudioChannel, device_id: String) {
        let changed = match channel {
            AudioChannel::SendSys => false, // Process loopback captures system-wide output automatically
            AudioChannel::SendMic => update_device_slot(&self.send_mic_device_id, device_id),
            AudioChannel::RecvSys => update_device_slot(&self.recv_sys_device_id, device_id),
            AudioChannel::RecvMic => update_device_slot(&self.recv_mic_device_id, device_id),
        };

        if changed && self.atomics_for(channel).enabled() {
            self.restart_channel(channel);
        }
    }

    /// Re-enumerate active render & capture devices and immediately re-evaluate `RecvMic`
    /// auto virtual-cable routing (e.g. right after the user installs VB-Cable and clicks Refresh).
    pub fn refresh_devices(&self) -> (Vec<AudioDeviceInfo>, Vec<AudioDeviceInfo>) {
        let render = enumerate_render_devices();
        let capture = enumerate_capture_devices();

        if self.recv_mic_atomics.enabled() {
            let is_auto = self
                .recv_mic_device_id
                .lock()
                .map(|g| g.trim().is_empty())
                .unwrap_or(true);
            if is_auto {
                let has_vc = devices::find_preferred_virtual_cable(&render).is_some();
                let currently_vc = self.recv_mic_routed_to_virtual_cable.load(Ordering::Relaxed);
                let currently_waiting = self.recv_mic_needs_virtual_cable.load(Ordering::Relaxed);
                if (has_vc && !currently_vc) || (!has_vc && currently_vc) || (has_vc && currently_waiting) {
                    self.restart_channel(AudioChannel::RecvMic);
                }
            }
        }

        (render, capture)
    }

    /// Enumerate active Windows playback / virtual cable devices.
    pub fn list_render_devices(&self) -> Vec<AudioDeviceInfo> {
        enumerate_render_devices()
    }

    /// Enumerate active Windows microphone / capture devices.
    pub fn list_capture_devices(&self) -> Vec<AudioDeviceInfo> {
        enumerate_capture_devices()
    }

    /// Convenience check whether any virtual audio cable (e.g. VB-Cable) is installed.
    pub fn has_virtual_cable(&self) -> bool {
        enumerate_render_devices()
            .iter()
            .any(|d| d.is_virtual_cable)
    }

    /// Snapshot current VU meters, echo-exclusion status, virtual-mic routing state,
    /// device names, errors, jitter buffer latency, and packet loss.
    pub fn metrics(&self) -> AudioMetrics {
        let sys_stats = self.sys_jitter.stats();
        let mic_stats = self.mic_jitter.stats();

        let active_buffer_ms = match (
            self.recv_sys_atomics.enabled() && sys_stats.active,
            self.recv_mic_atomics.enabled() && mic_stats.active,
        ) {
            (true, true) => sys_stats.buffered_ms.max(mic_stats.buffered_ms),
            (true, false) => sys_stats.buffered_ms,
            (false, true) => mic_stats.buffered_ms,
            (false, false) => 0.0,
        };

        let packet_loss_pct = match (
            self.recv_sys_atomics.enabled() && sys_stats.active,
            self.recv_mic_atomics.enabled() && mic_stats.active,
        ) {
            (true, true) => (sys_stats.packet_loss_pct + mic_stats.packet_loss_pct) * 0.5,
            (true, false) => sys_stats.packet_loss_pct,
            (false, true) => mic_stats.packet_loss_pct,
            (false, false) => 0.0,
        };

        AudioMetrics {
            send_sys_level: self.send_sys_atomics.level(),
            recv_sys_level: self.recv_sys_atomics.level(),
            send_mic_level: self.send_mic_atomics.level(),
            recv_mic_level: self.recv_mic_atomics.level(),
            echo_excluded: self.echo_excluded.load(Ordering::Relaxed),
            send_sys_error: self.send_sys_atomics.error(),
            recv_sys_error: self.recv_sys_atomics.error(),
            send_mic_error: self.send_mic_atomics.error(),
            recv_mic_error: self.recv_mic_atomics.error(),
            send_sys_status: self.send_sys_atomics.status(),
            recv_sys_status: self.recv_sys_atomics.status(),
            send_mic_status: self.send_mic_atomics.status(),
            recv_mic_status: self.recv_mic_atomics.status(),
            recv_mic_routed_to_virtual_cable: self
                .recv_mic_routed_to_virtual_cable
                .load(Ordering::Relaxed),
            recv_mic_needs_virtual_cable: self
                .recv_mic_needs_virtual_cable
                .load(Ordering::Relaxed),
            recv_mic_monitor_speaker: self.recv_mic_monitor_speaker.load(Ordering::Relaxed),
            recv_mic_device_name: self.recv_mic_atomics.device_name(),
            recv_sys_device_name: self.recv_sys_atomics.device_name(),
            send_mic_device_name: self.send_mic_atomics.device_name(),
            sys_packet_loss_pct: sys_stats.packet_loss_pct,
            mic_packet_loss_pct: mic_stats.packet_loss_pct,
            packet_loss_pct,
            sys_buffer_ms: sys_stats.buffered_ms,
            mic_buffer_ms: mic_stats.buffered_ms,
            active_buffer_ms,
            target_buffer_ms: self.target_buffer_ms.load(Ordering::Relaxed),
        }
    }

    /// Cleanly stop and join all active WASAPI threads in parallel (completes in <= ~25ms).
    pub fn shutdown(&self) {
        // First signal all workers simultaneously so they exit concurrently.
        for slot in [
            &self.send_sys_worker,
            &self.recv_sys_worker,
            &self.send_mic_worker,
            &self.recv_mic_worker,
        ] {
            if let Ok(guard) = slot.lock() {
                if let Some(ref w) = *guard {
                    w.signal_stop();
                }
            }
        }
        // Then join each worker cleanly.
        for slot in [
            &self.send_sys_worker,
            &self.recv_sys_worker,
            &self.send_mic_worker,
            &self.recv_mic_worker,
        ] {
            if let Ok(mut guard) = slot.lock() {
                if let Some(mut w) = guard.take() {
                    w.stop_and_join();
                }
            }
        }
    }

    fn atomics_for(&self, channel: AudioChannel) -> &Arc<ChannelAtomics> {
        match channel {
            AudioChannel::SendSys => &self.send_sys_atomics,
            AudioChannel::RecvSys => &self.recv_sys_atomics,
            AudioChannel::SendMic => &self.send_mic_atomics,
            AudioChannel::RecvMic => &self.recv_mic_atomics,
        }
    }

    fn worker_slot(&self, channel: AudioChannel) -> &Mutex<Option<WorkerHandle>> {
        match channel {
            AudioChannel::SendSys => &self.send_sys_worker,
            AudioChannel::RecvSys => &self.recv_sys_worker,
            AudioChannel::SendMic => &self.send_mic_worker,
            AudioChannel::RecvMic => &self.recv_mic_worker,
        }
    }

    fn is_worker_running(&self, channel: AudioChannel) -> bool {
        self.worker_slot(channel)
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false)
    }

    fn stop_channel(&self, channel: AudioChannel) {
        if let Ok(mut guard) = self.worker_slot(channel).lock() {
            if let Some(mut w) = guard.take() {
                w.stop_and_join();
            }
        }
    }

    fn restart_channel(&self, channel: AudioChannel) {
        self.stop_channel(channel);
        self.start_channel(channel);
    }

    fn start_channel(&self, channel: AudioChannel) {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let handle = match channel {
            AudioChannel::SendSys => loopback::spawn_loopback_thread(
                Arc::clone(&stop_flag),
                Arc::clone(&self.send_sys_atomics),
                Arc::clone(&self.echo_excluded),
                self.outgoing_tx.clone(),
            ),
            AudioChannel::RecvSys => {
                let device_id = self
                    .recv_sys_device_id
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                render::spawn_render_thread(
                    render::RenderStreamKind::RemoteSystem,
                    Arc::clone(&stop_flag),
                    Arc::clone(&self.recv_sys_atomics),
                    Arc::clone(&self.sys_jitter),
                    device_id,
                    None,
                )
            }
            AudioChannel::SendMic => {
                let device_id = self
                    .send_mic_device_id
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                mic_capture::spawn_mic_capture_thread(
                    Arc::clone(&stop_flag),
                    Arc::clone(&self.send_mic_atomics),
                    Arc::clone(&self.mic_noise_gate_db),
                    device_id,
                    self.outgoing_tx.clone(),
                )
            }
            AudioChannel::RecvMic => {
                let device_id = self
                    .recv_mic_device_id
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                // Pre-compute initial virtual-cable routing flags synchronously so `metrics()`
                // and `push_remote_frame()` observe accurate state immediately without startup race.
                let monitor = self.recv_mic_monitor_speaker.load(Ordering::Relaxed);
                let initial_route = if device_id.trim().is_empty() {
                    let devs = enumerate_render_devices();
                    render::decide_recv_mic_route(&device_id, &devs, monitor)
                } else {
                    render::RecvMicRoute::ExplicitDevice(device_id.trim().to_string())
                };
                match initial_route {
                    render::RecvMicRoute::WaitingForVirtualCable => {
                        self.recv_mic_routed_to_virtual_cable
                            .store(false, Ordering::Relaxed);
                        self.recv_mic_needs_virtual_cable
                            .store(true, Ordering::Relaxed);
                        self.recv_mic_atomics.set_device_name(None);
                    }
                    render::RecvMicRoute::AutoVirtualCable { .. } => {
                        self.recv_mic_routed_to_virtual_cable
                            .store(true, Ordering::Relaxed);
                        self.recv_mic_needs_virtual_cable
                            .store(false, Ordering::Relaxed);
                    }
                    render::RecvMicRoute::MonitorDefaultSpeaker
                    | render::RecvMicRoute::ExplicitDevice(_) => {
                        self.recv_mic_routed_to_virtual_cable
                            .store(false, Ordering::Relaxed);
                        self.recv_mic_needs_virtual_cable
                            .store(false, Ordering::Relaxed);
                    }
                }

                render::spawn_render_thread(
                    render::RenderStreamKind::RemoteMic,
                    Arc::clone(&stop_flag),
                    Arc::clone(&self.recv_mic_atomics),
                    Arc::clone(&self.mic_jitter),
                    device_id,
                    Some(render::RecvMicRoutingState {
                        monitor_speaker: Arc::clone(&self.recv_mic_monitor_speaker),
                        routed_to_virtual_cable: Arc::clone(&self.recv_mic_routed_to_virtual_cable),
                        needs_virtual_cable: Arc::clone(&self.recv_mic_needs_virtual_cable),
                        standby_vu_hold_ticks: Arc::clone(&self.recv_mic_standby_vu_hold_ticks),
                    }),
                )
            }
        };

        if let Ok(mut guard) = self.worker_slot(channel).lock() {
            if let Some(mut prev) = guard.replace(WorkerHandle {
                stop_flag,
                join: Some(handle),
            }) {
                prev.stop_and_join();
            }
        }
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn update_device_slot(slot: &Mutex<String>, new_id: String) -> bool {
    if let Ok(mut g) = slot.lock() {
        if *g != new_id {
            *g = new_id;
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn wait_for_metrics<F>(engine: &AudioEngine, timeout: Duration, mut pred: F) -> AudioMetrics
    where
        F: FnMut(&AudioMetrics) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            let m = engine.metrics();
            if pred(&m) || Instant::now() >= deadline {
                return m;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    fn test_audio_engine_process_loopback_and_clean_lifecycle() {
        let mut cfg = AudioEngineConfig::default();
        cfg.send_sys.enabled = true;
        cfg.recv_sys.enabled = false;
        cfg.send_mic.enabled = false;
        cfg.recv_mic.enabled = false;

        let engine = AudioEngine::new(cfg);
        // Poll up to 2s for WASAPI Process Loopback async activation under parallel test load.
        let m = wait_for_metrics(&engine, Duration::from_secs(2), |m| {
            m.echo_excluded || m.send_sys_error.is_some()
        });
        assert!(
            m.send_sys_error.is_none(),
            "unexpected send_sys error: {:?}",
            m.send_sys_error
        );
        // On Windows 11 Build 26300, Process Loopback should activate with echo_excluded = true.
        assert!(
            m.echo_excluded,
            "expected Process Loopback echo_excluded=true, status={:?}",
            m.send_sys_status
        );

        // Hot-toggle real-time parameters & shutdown cleanly.
        engine.set_volume(AudioChannel::SendSys, 1.5);
        engine.set_muted(AudioChannel::SendSys, true);
        engine.set_buffer_ms(15);
        engine.set_mic_noise_gate_db(-40.0);
        engine.set_enabled(AudioChannel::SendSys, false);

        let after_stop = engine.metrics();
        assert!(!after_stop.echo_excluded);
        assert_eq!(after_stop.target_buffer_ms, 15);
        engine.shutdown();
    }

    #[test]
    fn test_dual_render_players_and_hot_restart() {
        let mut cfg = AudioEngineConfig::default();
        cfg.buffer_ms = 30;
        cfg.send_sys.enabled = false;
        cfg.send_mic.enabled = false;
        cfg.recv_sys.enabled = true;
        cfg.recv_sys.muted = true; // silent during automated test
        cfg.recv_mic.enabled = true;
        cfg.recv_mic.muted = true; // silent during automated test
        cfg.recv_mic_monitor_speaker = true; // exercise WASAPI render player even without VB-Cable

        let engine = AudioEngine::new(cfg);
        let has_render = !engine.list_render_devices().is_empty();

        // Feed stereo system packets and mono mic packets into both independent players.
        for seq in 1..=10u32 {
            engine.push_remote_frame(STREAM_ID_SYSTEM, seq, vec![0i16; FRAMES_PER_PACKET * 2]);
            engine.push_remote_frame(STREAM_ID_MIC, seq, vec![0i16; FRAMES_PER_PACKET]);
        }

        if has_render {
            let m = wait_for_metrics(&engine, Duration::from_secs(2), |m| {
                (m.recv_sys_device_name.is_some() && m.recv_mic_device_name.is_some())
                    || m.recv_sys_error.is_some()
                    || m.recv_mic_error.is_some()
            });
            assert!(
                m.recv_sys_error.is_none(),
                "unexpected recv_sys error: {:?}",
                m.recv_sys_error
            );
            assert!(
                m.recv_mic_error.is_none(),
                "unexpected recv_mic error: {:?}",
                m.recv_mic_error
            );
            assert!(
                m.recv_sys_device_name.is_some(),
                "recv_sys_device_name not populated within 2s (status={:?})",
                m.recv_sys_status
            );
            assert!(
                m.recv_mic_device_name.is_some(),
                "recv_mic_device_name not populated within 2s (status={:?})",
                m.recv_mic_status
            );
        }

        // Verify independent hot-restart on a single channel does not panic or leak.
        engine.set_enabled(AudioChannel::RecvMic, false);
        engine.set_enabled(AudioChannel::RecvMic, true);
        engine.set_volume(AudioChannel::RecvSys, 1.25);
        engine.set_volume(AudioChannel::RecvMic, 0.75);
        if has_render {
            let restarted = wait_for_metrics(&engine, Duration::from_secs(2), |m| {
                m.recv_mic_device_name.is_some() || m.recv_mic_error.is_some()
            });
            assert!(
                restarted.recv_mic_error.is_none(),
                "unexpected recv_mic error after hot-restart: {:?}",
                restarted.recv_mic_error
            );
            assert!(restarted.recv_mic_device_name.is_some());
        }
        engine.shutdown();
    }

    #[test]
    fn test_recv_mic_standby_without_virtual_cable_computes_live_vu_and_toggles_monitor() {
        let mut cfg = AudioEngineConfig::default();
        cfg.send_sys.enabled = false;
        cfg.recv_sys.enabled = false;
        cfg.send_mic.enabled = false;
        cfg.recv_mic.enabled = true;
        cfg.recv_mic.muted = false;
        cfg.recv_mic.device_id = String::new();
        cfg.recv_mic_monitor_speaker = false;

        let engine = AudioEngine::new(cfg);
        let has_vc = engine.has_virtual_cable();
        let initial = engine.metrics();

        if !has_vc {
            assert!(initial.recv_mic_needs_virtual_cable);
            assert!(!initial.recv_mic_routed_to_virtual_cable);
            assert!(!initial.recv_mic_monitor_speaker);
            assert!(initial.recv_mic_device_name.is_none());

            // Push loud remote mic packets: VU meter MUST animate even though speaker playback is withheld!
            for seq in 1..=4u32 {
                engine.push_remote_frame(STREAM_ID_MIC, seq, vec![12000i16; FRAMES_PER_PACKET]);
            }
            let live = engine.metrics();
            assert!(
                live.recv_mic_level > 0.3,
                "expected live VU meter while waiting for VB-Cable, got {}",
                live.recv_mic_level
            );

            // After silence, standby loop decays VU smoothly back toward 0.
            let decayed = wait_for_metrics(&engine, Duration::from_millis(1500), |m| {
                m.recv_mic_level < live.recv_mic_level
            });
            assert!(
                decayed.recv_mic_level < live.recv_mic_level,
                "expected VU decay during silence ({} -> {})",
                live.recv_mic_level,
                decayed.recv_mic_level
            );

            // Toggling monitor ON switches out of standby cleanly (mute first to keep test silent).
            engine.set_muted(AudioChannel::RecvMic, true);
            engine.set_recv_mic_monitor_speaker(true);
            let mon = wait_for_metrics(&engine, Duration::from_secs(2), |m| {
                m.recv_mic_monitor_speaker && !m.recv_mic_needs_virtual_cable
            });
            assert!(mon.recv_mic_monitor_speaker);
            assert!(!mon.recv_mic_needs_virtual_cable);

            // Toggling monitor OFF returns to silent standby cleanly.
            engine.set_recv_mic_monitor_speaker(false);
            let back = wait_for_metrics(&engine, Duration::from_secs(2), |m| {
                !m.recv_mic_monitor_speaker
                    && m.recv_mic_needs_virtual_cable
                    && m.recv_mic_device_name.is_none()
            });
            assert!(!back.recv_mic_monitor_speaker);
            assert!(back.recv_mic_needs_virtual_cable);
            assert!(back.recv_mic_device_name.is_none());
        } else {
            assert!(initial.recv_mic_routed_to_virtual_cable);
            assert!(!initial.recv_mic_needs_virtual_cable);
        }

        engine.shutdown();
    }
}
