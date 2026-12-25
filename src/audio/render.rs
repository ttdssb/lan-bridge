use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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
    enumerate_render_devices, find_preferred_virtual_cable, is_virtual_cable_name,
    open_device_or_default, AudioDeviceInfo, ComGuard,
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

/// Shared state specifically for `RecvMic` ("一麦双用") virtual-cable routing & standby VU decay.
pub(crate) struct RecvMicRoutingState {
    pub monitor_speaker: Arc<AtomicBool>,
    pub routed_to_virtual_cable: Arc<AtomicBool>,
    pub needs_virtual_cable: Arc<AtomicBool>,
    pub standby_vu_hold_ticks: Arc<AtomicU32>,
}

/// Resolved routing decision for `RecvMic` playback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecvMicRoute {
    /// User explicitly picked a specific render device ID.
    ExplicitDevice(String),
    /// Auto mode found a virtual audio cable (prefers `CABLE Input`).
    AutoVirtualCable { id: String, name: String },
    /// Auto mode with no virtual cable and `monitor_speaker == false`: do NOT play to speakers.
    WaitingForVirtualCable,
    /// Auto mode with no virtual cable and `monitor_speaker == true`: play to default speaker for testing.
    MonitorDefaultSpeaker,
}

/// Pure routing decision function for `RecvMic` ("一麦双用").
pub(crate) fn decide_recv_mic_route(
    configured_device_id: &str,
    render_devices: &[AudioDeviceInfo],
    monitor_speaker: bool,
) -> RecvMicRoute {
    let trimmed = configured_device_id.trim();
    if !trimmed.is_empty() {
        return RecvMicRoute::ExplicitDevice(trimmed.to_string());
    }
    if let Some(vc) = find_preferred_virtual_cable(render_devices) {
        return RecvMicRoute::AutoVirtualCable {
            id: vc.id,
            name: vc.name,
        };
    }
    if monitor_speaker {
        RecvMicRoute::MonitorDefaultSpeaker
    } else {
        RecvMicRoute::WaitingForVirtualCable
    }
}

/// Spawn an independent WASAPI audio playback thread for either Remote System Audio or Remote Mic Audio.
pub(crate) fn spawn_render_thread(
    kind: RenderStreamKind,
    stop_flag: Arc<AtomicBool>,
    atomics: Arc<ChannelAtomics>,
    jitter: Arc<JitterBuffer>,
    device_id: String,
    mic_routing: Option<RecvMicRoutingState>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name(kind.thread_name().into())
        .spawn(move || {
            run_render_worker(kind, stop_flag, atomics, jitter, &device_id, mic_routing);
        })
        .expect("failed to spawn audio render thread")
}

enum RenderExit {
    DeviceInvalidated,
    RouteChanged,
    Fatal(String),
}

fn run_render_worker(
    kind: RenderStreamKind,
    stop_flag: Arc<AtomicBool>,
    atomics: Arc<ChannelAtomics>,
    jitter: Arc<JitterBuffer>,
    device_id: &str,
    mic_routing: Option<RecvMicRoutingState>,
) {
    let _com = match ComGuard::init_mta() {
        Ok(guard) => guard,
        Err(e) => {
            atomics.set_error(Some(e));
            return;
        }
    };

    while !stop_flag.load(Ordering::Relaxed) {
        match run_render_session(
            kind,
            &stop_flag,
            &atomics,
            &jitter,
            device_id,
            mic_routing.as_ref(),
        ) {
            Ok(()) => break,
            Err(RenderExit::RouteChanged) => {
                // Virtual cable appeared or speaker monitoring toggled; re-evaluate route immediately.
                continue;
            }
            Err(RenderExit::DeviceInvalidated) => {
                atomics.set_level(0.0);
                atomics.set_status(Some(String::from("输出设备变化，正在重连...")));
                sleep_interruptible(&stop_flag, Duration::from_millis(250));
            }
            Err(RenderExit::Fatal(msg)) => {
                atomics.set_level(0.0);
                atomics.set_device_name(None);
                if let Some(ref routing) = mic_routing {
                    routing
                        .routed_to_virtual_cable
                        .store(false, Ordering::Relaxed);
                }
                atomics.set_error(Some(msg));
                sleep_interruptible(&stop_flag, Duration::from_millis(800));
            }
        }
    }

    atomics.set_level(0.0);
}

fn run_virtual_cable_standby(
    stop_flag: &AtomicBool,
    atomics: &ChannelAtomics,
    jitter: &JitterBuffer,
    routing: &RecvMicRoutingState,
) -> Result<(), RenderExit> {
    // Never open speakers; clear any stale queued playback frames and advertise standby state.
    jitter.clear();
    routing
        .routed_to_virtual_cable
        .store(false, Ordering::Relaxed);
    routing.needs_virtual_cable.store(true, Ordering::Relaxed);
    atomics.set_error(None);
    atomics.set_device_name(None);
    atomics.set_status(Some(String::from(
        "需安装 VB-Cable 驱动才能作为本机麦克风（未外放到扬声器）",
    )));

    let mut probe_ticks: u32 = 0;

    while !stop_flag.load(Ordering::Relaxed) {
        // If user toggled speaker monitoring ON, exit standby immediately to open default speaker.
        if routing.monitor_speaker.load(Ordering::Relaxed) {
            return Err(RenderExit::RouteChanged);
        }

        // Smoothly decay standby VU level once incoming remote mic packets pause (>80ms).
        let hold = routing.standby_vu_hold_ticks.load(Ordering::Relaxed);
        if hold > 0 {
            let _ = routing.standby_vu_hold_ticks.compare_exchange(
                hold,
                hold - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        } else {
            let cur = atomics.level();
            if cur > 0.0 {
                atomics.set_level(decay_vu_level(cur));
            }
        }

        // Periodically (~2.5s) check if user just installed VB-Cable so it auto-activates seamlessly.
        probe_ticks = probe_ticks.wrapping_add(1);
        if probe_ticks >= 125 {
            probe_ticks = 0;
            let devs = enumerate_render_devices();
            if find_preferred_virtual_cable(&devs).is_some() {
                return Err(RenderExit::RouteChanged);
            }
        }

        thread::sleep(Duration::from_millis(20));
    }

    Ok(())
}

fn run_render_session(
    kind: RenderStreamKind,
    stop_flag: &AtomicBool,
    atomics: &ChannelAtomics,
    jitter: &JitterBuffer,
    configured_device_id: &str,
    mic_routing: Option<&RecvMicRoutingState>,
) -> Result<(), RenderExit> {
    // Resolve routing first so WaitingForVirtualCable never even creates a WASAPI client or touches speakers.
    let (resolved_id, auto_selected_virtual, is_speaker_monitor) = match kind {
        RenderStreamKind::RemoteSystem => (configured_device_id.trim().to_string(), false, false),
        RenderStreamKind::RemoteMic => {
            let monitor_speaker = mic_routing
                .map(|r| r.monitor_speaker.load(Ordering::Relaxed))
                .unwrap_or(false);
            let route = if configured_device_id.trim().is_empty() {
                let devs = enumerate_render_devices();
                decide_recv_mic_route(configured_device_id, &devs, monitor_speaker)
            } else {
                RecvMicRoute::ExplicitDevice(configured_device_id.trim().to_string())
            };

            match route {
                RecvMicRoute::WaitingForVirtualCable => {
                    if let Some(routing) = mic_routing {
                        return run_virtual_cable_standby(stop_flag, atomics, jitter, routing);
                    }
                    return Ok(());
                }
                RecvMicRoute::AutoVirtualCable { id, .. } => (id, true, false),
                RecvMicRoute::MonitorDefaultSpeaker => (String::new(), false, true),
                RecvMicRoute::ExplicitDevice(id) => (id, false, false),
            }
        }
    };

    // Declare event before audio_client so audio_client drops BEFORE CloseHandle(event.0).
    let event = EventGuard::create_auto_reset().map_err(RenderExit::Fatal)?;

    let (device, device_name, fallback_note) =
        open_device_or_default(eRender, &resolved_id).map_err(RenderExit::Fatal)?;

    let routed_virtual = is_virtual_cable_name(&device_name);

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
    atomics.set_device_name(Some(device_name.clone()));
    if let Some(routing) = mic_routing {
        routing
            .routed_to_virtual_cable
            .store(routed_virtual, Ordering::Relaxed);
        routing.needs_virtual_cable.store(false, Ordering::Relaxed);
    }

    let status = if let Some(note) = fallback_note {
        note
    } else if auto_selected_virtual || (kind == RenderStreamKind::RemoteMic && routed_virtual) {
        format!("虚拟麦已路由: {device_name}")
    } else if is_speaker_monitor {
        format!("扬声器试听中: {device_name}")
    } else {
        format!("输出中: {device_name}")
    };
    atomics.set_status(Some(status));

    let in_ch = kind.input_channels();
    let mut scratch: Vec<i16> = Vec::with_capacity((buffer_frame_count as usize) * in_ch);
    let mut vu_level = 0.0f32;
    let mut exit_reason: Result<(), RenderExit> = Ok(());

    while !stop_flag.load(Ordering::Relaxed) {
        // If monitoring on speaker in auto mode and user turns monitor OFF, stop immediately.
        if is_speaker_monitor {
            if let Some(routing) = mic_routing {
                if !routing.monitor_speaker.load(Ordering::Relaxed) {
                    exit_reason = Err(RenderExit::RouteChanged);
                    break;
                }
            }
        }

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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_devices(with_vb_cable: bool) -> Vec<AudioDeviceInfo> {
        let mut list = vec![AudioDeviceInfo {
            id: "spk-1".into(),
            name: "Speakers (Realtek(R) Audio)".into(),
            is_default: true,
            is_virtual_cable: false,
        }];
        if with_vb_cable {
            list.push(AudioDeviceInfo {
                id: "vbc-1".into(),
                name: "CABLE Input (VB-Audio Virtual Cable)".into(),
                is_default: false,
                is_virtual_cable: true,
            });
        }
        list
    }

    #[test]
    fn test_recv_mic_route_explicit_device_always_respected() {
        let devs = sample_devices(true);
        assert_eq!(
            decide_recv_mic_route("spk-1", &devs, false),
            RecvMicRoute::ExplicitDevice("spk-1".into())
        );
    }

    #[test]
    fn test_recv_mic_route_auto_picks_virtual_cable_when_present() {
        let devs = sample_devices(true);
        assert_eq!(
            decide_recv_mic_route("", &devs, false),
            RecvMicRoute::AutoVirtualCable {
                id: "vbc-1".into(),
                name: "CABLE Input (VB-Audio Virtual Cable)".into(),
            }
        );
    }

    #[test]
    fn test_recv_mic_route_never_blasts_speakers_by_default_without_virtual_cable() {
        let devs = sample_devices(false);
        assert_eq!(
            decide_recv_mic_route("", &devs, false),
            RecvMicRoute::WaitingForVirtualCable
        );
    }

    #[test]
    fn test_recv_mic_route_allows_speaker_monitor_only_when_explicitly_enabled() {
        let devs = sample_devices(false);
        assert_eq!(
            decide_recv_mic_route("", &devs, true),
            RecvMicRoute::MonitorDefaultSpeaker
        );
    }
}
