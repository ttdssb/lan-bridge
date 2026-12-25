use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::Sender;
use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    eCapture, IAudioCaptureClient, IAudioClient, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::Win32::System::Threading::WaitForSingleObject;

use super::devices::{open_device_or_default, ComGuard};
use super::loopback::EventGuard;
use super::{
    compute_vu_level, decay_vu_level, pcm_i16_waveformat, ChannelAtomics, OutgoingAudioFrame,
    FRAMES_PER_PACKET, MIC_CHANNELS, SAMPLE_RATE, STREAM_ID_MIC,
};

const PACKET_SAMPLES_MONO: usize = FRAMES_PER_PACKET * (MIC_CHANNELS as usize); // 240 i16 samples
const GATE_HOLD_SAMPLES: usize = (SAMPLE_RATE as usize * 150) / 1000; // 150ms hold
const GATE_ATTACK_SAMPLES: f32 = (SAMPLE_RATE as f32 * 5.0) / 1000.0; // 5ms smooth attack
const GATE_RELEASE_SAMPLES: f32 = (SAMPLE_RATE as f32 * 80.0) / 1000.0; // 80ms smooth release
const GATE_HYSTERESIS_DB: f32 = 4.0;

/// Smooth broadcast-grade noise gate with hysteresis, hold timer, and clickless attack/release.
pub struct NoiseGate {
    envelope: f32,
    hold_remaining: usize,
    is_open: bool,
    attack_step: f32,
    release_step: f32,
}

impl Default for NoiseGate {
    fn default() -> Self {
        Self::new()
    }
}

impl NoiseGate {
    pub fn new() -> Self {
        Self {
            envelope: 0.0,
            hold_remaining: 0,
            is_open: false,
            attack_step: 1.0 / GATE_ATTACK_SAMPLES.max(1.0),
            release_step: 1.0 / GATE_RELEASE_SAMPLES.max(1.0),
        }
    }

    /// Process a mono PCM block in place using `threshold_db` (typically -60.0..=-10.0 dBFS).
    /// When `threshold_db <= -59.5`, the gate smoothly stays open (effectively bypassed).
    pub fn process_block(&mut self, samples: &mut [i16], threshold_db: f32) {
        if samples.is_empty() {
            return;
        }

        if threshold_db <= -59.5 {
            self.is_open = true;
            self.hold_remaining = GATE_HOLD_SAMPLES;
        } else {
            let mut sum_sq = 0.0f64;
            let mut peak = 0.0f32;
            for &s in samples.iter() {
                let norm = (s as f32).abs() / 32768.0;
                sum_sq += (norm as f64) * (norm as f64);
                if norm > peak {
                    peak = norm;
                }
            }
            let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
            // Blend RMS and peak so fast speech plosives open the gate without syllable clipping.
            let detector = (0.5 * rms + 0.5 * peak).max(1e-6);
            let level_db = 20.0 * detector.log10();

            let open_db = threshold_db;
            let close_db = threshold_db - GATE_HYSTERESIS_DB;

            if level_db >= open_db {
                self.is_open = true;
                self.hold_remaining = GATE_HOLD_SAMPLES;
            } else if self.is_open {
                if level_db >= close_db {
                    self.hold_remaining = GATE_HOLD_SAMPLES;
                } else if self.hold_remaining > samples.len() {
                    self.hold_remaining -= samples.len();
                } else {
                    self.hold_remaining = 0;
                    self.is_open = false;
                }
            }
        }

        for s in samples.iter_mut() {
            if self.is_open {
                self.envelope = (self.envelope + self.attack_step).min(1.0);
            } else {
                self.envelope = (self.envelope - self.release_step).max(0.0);
            }
            if self.envelope <= 0.0001 {
                *s = 0;
            } else if self.envelope < 0.9999 {
                let out = (*s as f32 * self.envelope).round().clamp(-32768.0, 32767.0);
                *s = out as i16;
            }
        }
    }

    pub fn envelope(&self) -> f32 {
        self.envelope
    }
}

/// Spawn the local microphone capture thread.
pub(crate) fn spawn_mic_capture_thread(
    stop_flag: Arc<AtomicBool>,
    atomics: Arc<ChannelAtomics>,
    noise_gate_db: Arc<std::sync::atomic::AtomicU32>,
    device_id: String,
    tx: Sender<OutgoingAudioFrame>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("lanbridge-mic-capture".into())
        .spawn(move || {
            run_mic_worker(stop_flag, atomics, noise_gate_db, &device_id, tx);
        })
        .expect("failed to spawn mic capture thread")
}

enum MicExit {
    DeviceInvalidated,
    Fatal(String),
}

fn run_mic_worker(
    stop_flag: Arc<AtomicBool>,
    atomics: Arc<ChannelAtomics>,
    noise_gate_db: Arc<std::sync::atomic::AtomicU32>,
    device_id: &str,
    tx: Sender<OutgoingAudioFrame>,
) {
    let _com = match ComGuard::init_mta() {
        Ok(guard) => guard,
        Err(e) => {
            atomics.set_error(Some(e));
            return;
        }
    };

    while !stop_flag.load(Ordering::Relaxed) {
        match run_mic_session(&stop_flag, &atomics, &noise_gate_db, device_id, &tx) {
            Ok(()) => break,
            Err(MicExit::DeviceInvalidated) => {
                atomics.set_level(0.0);
                atomics.set_status(Some(String::from("麦克风设备变化，正在重连...")));
                sleep_interruptible(&stop_flag, Duration::from_millis(250));
            }
            Err(MicExit::Fatal(msg)) => {
                atomics.set_level(0.0);
                atomics.set_device_name(None);
                atomics.set_error(Some(msg));
                sleep_interruptible(&stop_flag, Duration::from_millis(800));
            }
        }
    }

    atomics.set_level(0.0);
}

fn run_mic_session(
    stop_flag: &AtomicBool,
    atomics: &ChannelAtomics,
    noise_gate_db: &std::sync::atomic::AtomicU32,
    device_id: &str,
    tx: &Sender<OutgoingAudioFrame>,
) -> Result<(), MicExit> {
    // Declare event before audio_client so audio_client drops BEFORE CloseHandle(event.0).
    let event = EventGuard::create_auto_reset().map_err(MicExit::Fatal)?;

    let (device, device_name, fallback_note) =
        open_device_or_default(eCapture, device_id).map_err(MicExit::Fatal)?;

    let audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| MicExit::Fatal(format!("激活麦克风 IAudioClient 失败: {e}")))?;

    let wfx = pcm_i16_waveformat(SAMPLE_RATE, MIC_CHANNELS);
    let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;

    let init_res = unsafe {
        audio_client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &wfx, None)
    };
    if let Err(first_err) = init_res {
        unsafe {
            audio_client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &wfx, None)
                .map_err(|e| MicExit::Fatal(format!("麦克风 Initialize 失败 ({first_err}; {e})")))?;
        }
    }

    unsafe {
        audio_client
            .SetEventHandle(event.0)
            .map_err(|e| MicExit::Fatal(format!("麦克风 SetEventHandle 失败: {e}")))?;
    }

    let capture_client: IAudioCaptureClient = unsafe {
        audio_client
            .GetService()
            .map_err(|e| MicExit::Fatal(format!("获取麦克风 IAudioCaptureClient 失败: {e}")))?
    };

    unsafe {
        audio_client
            .Start()
            .map_err(|e| MicExit::Fatal(format!("启动麦克风采集失败: {e}")))?;
    }

    atomics.set_error(None);
    atomics.set_device_name(Some(device_name.clone()));
    atomics.set_status(Some(
        fallback_note.unwrap_or_else(|| format!("共享采集中: {device_name}")),
    ));

    let mut accumulator: Vec<i16> = Vec::with_capacity(PACKET_SAMPLES_MONO * 4);
    let mut gate = NoiseGate::new();
    let mut vu_level = 0.0f32;
    let mut exit_reason: Result<(), MicExit> = Ok(());

    while !stop_flag.load(Ordering::Relaxed) {
        let wait = unsafe { WaitForSingleObject(event.0, 20) };
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }
        if wait == WAIT_TIMEOUT {
            vu_level = decay_vu_level(vu_level);
            atomics.set_level(vu_level);
            continue;
        }
        if wait != WAIT_OBJECT_0 {
            continue;
        }

        loop {
            let next_frames = match unsafe { capture_client.GetNextPacketSize() } {
                Ok(n) => n,
                Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                    exit_reason = Err(MicExit::DeviceInvalidated);
                    break;
                }
                Err(e) => {
                    exit_reason = Err(MicExit::Fatal(format!("麦克风 GetNextPacketSize 失败: {e}")));
                    break;
                }
            };
            if next_frames == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut frames_available: u32 = 0;
            let mut flags: u32 = 0;

            match unsafe {
                capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut frames_available,
                    &mut flags,
                    None,
                    None,
                )
            } {
                Ok(()) => {}
                Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                    exit_reason = Err(MicExit::DeviceInvalidated);
                    break;
                }
                Err(e) => {
                    exit_reason = Err(MicExit::Fatal(format!("麦克风 GetBuffer 失败: {e}")));
                    break;
                }
            }

            let sample_count = frames_available as usize;
            let is_silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;

            if sample_count > 0 {
                if is_silent || data_ptr.is_null() {
                    accumulator.resize(accumulator.len() + sample_count, 0);
                } else {
                    let byte_count = sample_count
                        .checked_mul(std::mem::size_of::<i16>())
                        .unwrap_or(0);
                    let bytes = unsafe { std::slice::from_raw_parts(data_ptr, byte_count) };
                    accumulator.extend(
                        bytes
                            .chunks_exact(2)
                            .map(|c| i16::from_le_bytes([c[0], c[1]])),
                    );
                }
            }

            if let Err(e) = unsafe { capture_client.ReleaseBuffer(frames_available) } {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    exit_reason = Err(MicExit::DeviceInvalidated);
                } else {
                    exit_reason = Err(MicExit::Fatal(format!("麦克风 ReleaseBuffer 失败: {e}")));
                }
                break;
            }

            let gain = atomics.volume();
            let muted = atomics.muted();
            let gate_db = f32::from_bits(noise_gate_db.load(Ordering::Relaxed)).clamp(-60.0, -10.0);

            while accumulator.len() >= PACKET_SAMPLES_MONO {
                let mut packet: Vec<i16> = accumulator.drain(..PACKET_SAMPLES_MONO).collect();

                if muted || gain <= 0.0001 {
                    vu_level = decay_vu_level(vu_level);
                    atomics.set_level(vu_level);
                    continue;
                }

                // Apply independent microphone gain before noise gate detection so quiet mics can open it.
                if (gain - 1.0).abs() > 0.001 {
                    for s in &mut packet {
                        let scaled = (*s as f32 * gain).round().clamp(-32768.0, 32767.0);
                        *s = scaled as i16;
                    }
                }

                // Apply smooth noise gate envelope.
                gate.process_block(&mut packet, gate_db);

                vu_level = compute_vu_level(&packet, vu_level);
                atomics.set_level(vu_level);

                let _ = tx.try_send(OutgoingAudioFrame {
                    stream_id: STREAM_ID_MIC,
                    channels: MIC_CHANNELS as u8,
                    samples: packet,
                });
            }
        }

        if exit_reason.is_err() {
            break;
        }
    }

    unsafe {
        let _ = audio_client.Stop();
    }
    exit_reason
}

fn sleep_interruptible(stop_flag: &AtomicBool, total: Duration) {
    let step = Duration::from_millis(20);
    let mut elapsed = Duration::ZERO;
    while elapsed < total && !stop_flag.load(Ordering::Relaxed) {
        let s = step.min(total - elapsed);
        thread::sleep(s);
        elapsed += s;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_noise_gate_blocks_quiet_floor_and_opens_on_speech() {
        let mut gate = NoiseGate::new();

        // Low room hum around -55 dBFS (amplitude ~58) below -35 dB threshold stays closed.
        let mut noise = vec![50i16; PACKET_SAMPLES_MONO];
        gate.process_block(&mut noise, -35.0);
        assert!(gate.envelope() < 0.01);
        assert!(noise.iter().all(|&s| s == 0));

        // Speech signal around -12 dBFS (amplitude ~8000) smoothly opens over 5ms (240 samples).
        let mut speech = vec![8000i16; PACKET_SAMPLES_MONO];
        gate.process_block(&mut speech, -35.0);
        assert!(gate.envelope() > 0.95);
        assert!(speech[0] < speech[PACKET_SAMPLES_MONO - 1], "attack should ramp smoothly");
        assert!(speech[PACKET_SAMPLES_MONO - 1] > 7500);

        // Brief silence (< 150ms hold) keeps gate open so pauses between syllables aren't clipped.
        let mut brief_pause = vec![20i16; PACKET_SAMPLES_MONO];
        gate.process_block(&mut brief_pause, -35.0);
        assert!(gate.envelope() > 0.99);

        // After > 300ms of silence, gate smoothly releases back to 0.
        for _ in 0..80 {
            let mut silent = vec![10i16; PACKET_SAMPLES_MONO];
            gate.process_block(&mut silent, -35.0);
        }
        assert!(gate.envelope() < 0.01);
    }
}
