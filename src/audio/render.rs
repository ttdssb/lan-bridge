use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    eRender, IAudioClient, IAudioRenderClient, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::Win32::System::Threading::WaitForSingleObject;

use super::devices::{
    enumerate_render_devices, find_preferred_virtual_cable, open_device_or_default, ComGuard,
};
use super::jitter::JitterBuffer;
use super::loopback::EventGuard;
use super::{
    compute_vu_level, decay_vu_level, pcm_i16_waveformat, ChannelAtomics, SAMPLE_RATE,
    SYSTEM_CHANNELS,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RenderStreamKind {
    /// Player 1: Remote System Audio (48kHz Stereo).
    RemoteSystem,
    /// Player 2: Remote Mic Audio (48kHz Mono upmixed cleanly to Stereo for full driver/VB-Cable compatibility).
    RemoteMic,
}

impl RenderStreamKind {
    fn thread_name(self) -> &'static str {
        match self {
            Self::RemoteSystem => "lanbridge-render-sys",
            Self::RemoteMic => "lanbridge-render-mic",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::RemoteSystem => "对方系统音",
            Self::RemoteMic => "对方麦克风",
        }
    }

    fn input_channels(self) -> usize {
        match self {
            Self::RemoteSystem => 2,
            Self::RemoteMic => 1,
        }
    }
}

/// Spawn an independent WASAPI audio playback thread for either Remote System Audio or Remote Mic Audio.
pub(crate) fn spawn_render_thread(
    kind: RenderStreamKind,
    stop_flag: Arc<AtomicBool>,
    atomics: Arc<ChannelAtomics>,
    jitter: Arc<JitterBuffer>,
    device_id: String,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name(kind.thread_name().into())
        .spawn(move || {
            run_render_worker(kind, stop_flag, atomics, jitter, &device_id);
        })
        .expect("failed to spawn audio render thread")
}

enum RenderExit {
    DeviceInvalidated,
    Fatal(String),
}

fn run_render_worker(
    kind: RenderStreamKind,
    stop_flag: Arc<AtomicBool>,
    atomics: Arc<ChannelAtomics>,
    jitter: Arc<JitterBuffer>,
    device_id: &str,
) {
    let _com = match ComGuard::init_mta() {
        Ok(guard) => guard,
        Err(e) => {
            atomics.set_error(Some(e));
            return;
        }
    };

    while !stop_flag.load(Ordering::Relaxed) {
        match run_render_session(kind, &stop_flag, &atomics, &jitter, device_id) {
            Ok(()) => break,
            Err(RenderExit::DeviceInvalidated) => {
                atomics.set_level(0.0);
                atomics.set_status(Some(String::from("输出设备变化，正在重连...")));
                sleep_interruptible(&stop_flag, Duration::from_millis(250));
            }
            Err(RenderExit::Fatal(msg)) => {
                atomics.set_level(0.0);
                atomics.set_error(Some(msg));
                sleep_interruptible(&stop_flag, Duration::from_millis(800));
            }
        }
    }

    atomics.set_level(0.0);
}

fn resolve_target_device_id(kind: RenderStreamKind, configured_id: &str) -> (String, bool) {
    let trimmed = configured_id.trim();
    if !trimmed.is_empty() {
        return (trimmed.to_string(), false);
    }

    // Player 2 (Remote Mic): auto-select VB-Cable ("CABLE Input") if available when device_id is empty.
    if kind == RenderStreamKind::RemoteMic {
        let render_devices = enumerate_render_devices();
        if let Some(vc) = find_preferred_virtual_cable(&render_devices) {
            return (vc.id, true);
        }
    }

    (String::new(), false)
}

fn run_render_session(
    kind: RenderStreamKind,
    stop_flag: &AtomicBool,
    atomics: &ChannelAtomics,
    jitter: &JitterBuffer,
    configured_device_id: &str,
) -> Result<(), RenderExit> {
    // Declare event before audio_client so audio_client drops BEFORE CloseHandle(event.0).
    let event = EventGuard::create_auto_reset().map_err(RenderExit::Fatal)?;

    let (resolved_id, auto_selected_virtual) =
        resolve_target_device_id(kind, configured_device_id);

    let (device, device_name, fallback_note) =
        open_device_or_default(eRender, &resolved_id).map_err(RenderExit::Fatal)?;

    let audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| RenderExit::Fatal(format!("激活{}输出设备失败: {e}", kind.label())))?;

    // Output canonical 48kHz Stereo 16-bit PCM (mono RemoteMic is cleanly dual-mono upmixed).
    let wfx = pcm_i16_waveformat(SAMPLE_RATE, SYSTEM_CHANNELS);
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
                .map_err(|e| {
                    RenderExit::Fatal(format!(
                        "{}输出 Initialize 失败 ({first_err}; {e})",
                        kind.label()
                    ))
                })?;
        }
    }

    unsafe {
        audio_client
            .SetEventHandle(event.0)
            .map_err(|e| RenderExit::Fatal(format!("输出 SetEventHandle 失败: {e}")))?;
    }

    let buffer_frame_count = unsafe {
        audio_client
            .GetBufferSize()
            .map_err(|e| RenderExit::Fatal(format!("获取输出缓冲区大小失败: {e}")))?
    };

    let render_client: IAudioRenderClient = unsafe {
        audio_client
            .GetService()
            .map_err(|e| RenderExit::Fatal(format!("获取 IAudioRenderClient 失败: {e}")))?
    };

    // Pre-fill WASAPI buffer with silence before Start() to avoid initial underrun glitches.
    unsafe {
        let _ptr = render_client
            .GetBuffer(buffer_frame_count)
            .map_err(|e| RenderExit::Fatal(format!("预填充输出缓冲区失败: {e}")))?;
        render_client
            .ReleaseBuffer(buffer_frame_count, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
            .map_err(|e| RenderExit::Fatal(format!("释放预填充缓冲区失败: {e}")))?;
        audio_client
            .Start()
            .map_err(|e| RenderExit::Fatal(format!("启动{}播放失败: {e}", kind.label())))?;
    }

    atomics.set_error(None);
    let status = if let Some(note) = fallback_note {
        note
    } else if auto_selected_virtual {
        format!("已自动路由虚拟线: {device_name}")
    } else {
        format!("输出中: {device_name}")
    };
    atomics.set_status(Some(status));

    let in_ch = kind.input_channels();
    let mut scratch: Vec<i16> = Vec::with_capacity((buffer_frame_count as usize) * in_ch);
    let mut vu_level = 0.0f32;
    let mut exit_reason: Result<(), RenderExit> = Ok(());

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

        let padding = match unsafe { audio_client.GetCurrentPadding() } {
            Ok(p) => p,
            Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                exit_reason = Err(RenderExit::DeviceInvalidated);
                break;
            }
            Err(e) => {
                exit_reason = Err(RenderExit::Fatal(format!("GetCurrentPadding 失败: {e}")));
                break;
            }
        };

        let available_frames = buffer_frame_count.saturating_sub(padding);
        if available_frames == 0 {
            continue;
        }

        let out_ptr = match unsafe { render_client.GetBuffer(available_frames) } {
            Ok(ptr) => ptr,
            Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                exit_reason = Err(RenderExit::DeviceInvalidated);
                break;
            }
            Err(e) => {
                exit_reason = Err(RenderExit::Fatal(format!("Render GetBuffer 失败: {e}")));
                break;
            }
        };

        let frames = available_frames as usize;
        scratch.resize(frames * in_ch, 0);

        // Always drain jitter buffer even when muted so unmuting resumes live audio without backlog.
        let has_audio = jitter.pop_frames(&mut scratch);
        let muted = atomics.muted();
        let volume = atomics.volume();

        let release_flags = if !has_audio || muted || volume <= 0.0001 || out_ptr.is_null() {
            vu_level = decay_vu_level(vu_level);
            atomics.set_level(vu_level);
            AUDCLNT_BUFFERFLAGS_SILENT.0 as u32
        } else {
            if (volume - 1.0).abs() > 0.001 {
                for s in &mut scratch {
                    *s = (*s as f32 * volume).round().clamp(-32768.0, 32767.0) as i16;
                }
            }

            let out_byte_len = frames
                .checked_mul(SYSTEM_CHANNELS as usize)
                .and_then(|n| n.checked_mul(std::mem::size_of::<i16>()))
                .unwrap_or(0);
            let out_bytes = unsafe { std::slice::from_raw_parts_mut(out_ptr, out_byte_len) };

            match kind {
                RenderStreamKind::RemoteSystem => {
                    for (dst, &src) in out_bytes.chunks_exact_mut(2).zip(scratch.iter()) {
                        dst.copy_from_slice(&src.to_le_bytes());
                    }
                }
                RenderStreamKind::RemoteMic => {
                    // Upmix mono microphone stream to balanced dual-mono stereo for render/VB-Cable endpoints.
                    for (dst, &src) in out_bytes.chunks_exact_mut(4).zip(scratch.iter()) {
                        let le = src.to_le_bytes();
                        dst[0] = le[0];
                        dst[1] = le[1];
                        dst[2] = le[0];
                        dst[3] = le[1];
                    }
                }
            }

            vu_level = compute_vu_level(&scratch, vu_level);
            atomics.set_level(vu_level);
            0u32
        };

        if let Err(e) = unsafe { render_client.ReleaseBuffer(available_frames, release_flags) } {
            if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                exit_reason = Err(RenderExit::DeviceInvalidated);
            } else {
                exit_reason = Err(RenderExit::Fatal(format!("Render ReleaseBuffer 失败: {e}")));
            }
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
