use std::mem::{size_of, ManuallyDrop};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::Sender;
use windows::core::{implement, Interface, IUnknown, PCWSTR, PROPVARIANT};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    eConsole, eRender, ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
};
use windows::Win32::System::Com::{CoCreateInstance, IAgileObject, IAgileObject_Impl, CLSCTX_ALL};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcessId, WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_BLOB;

use super::devices::ComGuard;
use super::{
    compute_vu_level, decay_vu_level, pcm_i16_waveformat, ChannelAtomics, OutgoingAudioFrame,
    FRAMES_PER_PACKET, SAMPLE_RATE, STREAM_ID_SYSTEM, SYSTEM_CHANNELS,
};

const PACKET_SAMPLES_STEREO: usize = FRAMES_PER_PACKET * (SYSTEM_CHANNELS as usize); // 480 i16 samples

/// RAII wrapper for Win32 event `HANDLE`.
pub(crate) struct EventGuard(pub HANDLE);

impl EventGuard {
    pub(crate) fn create_auto_reset() -> Result<Self, String> {
        let handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(|e| format!("CreateEventW 失败: {e}"))?;
        Ok(Self(handle))
    }
}

impl Drop for EventGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// COM completion handler for `ActivateAudioInterfaceAsync`.
///
/// MUST implement both `IActivateAudioInterfaceCompletionHandler` and `IAgileObject`
/// so Windows does not fail activation with `E_NOINTERFACE` across COM apartments.
#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ActivationCompletionHandler {
    state: Arc<(Mutex<bool>, Condvar)>,
}

impl IAgileObject_Impl for ActivationCompletionHandler {}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationCompletionHandler {
    fn ActivateCompleted(
        &self,
        _activateoperation: Option<&IActivateAudioInterfaceAsyncOperation>,
    ) -> windows_core::Result<()> {
        let (lock, cvar) = &*self.state;
        if let Ok(mut done) = lock.lock() {
            *done = true;
            cvar.notify_all();
        }
        Ok(())
    }
}

/// Activate Windows 10/11 Process Loopback excluding our own process tree to eliminate echo.
fn activate_process_loopback_client() -> Result<IAudioClient, String> {
    let mut activation_params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: unsafe { GetCurrentProcessId() },
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };

    // Build VT_BLOB PROPVARIANT pointing to stack `activation_params`.
    // Wrapped in ManuallyDrop so Drop NEVER invokes PropVariantClear on stack memory!
    let raw_prop = windows_core::imp::PROPVARIANT {
        Anonymous: windows_core::imp::PROPVARIANT_0 {
            Anonymous: windows_core::imp::PROPVARIANT_0_0 {
                vt: VT_BLOB.0,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: windows_core::imp::PROPVARIANT_0_0_0 {
                    blob: windows_core::imp::BLOB {
                        cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: &mut activation_params as *mut AUDIOCLIENT_ACTIVATION_PARAMS
                            as *mut u8,
                    },
                },
            },
        },
    };
    let prop_variant = ManuallyDrop::new(unsafe { PROPVARIANT::from_raw(raw_prop) });

    let state = Arc::new((Mutex::new(false), Condvar::new()));
    let handler: IActivateAudioInterfaceCompletionHandler = ActivationCompletionHandler {
        state: Arc::clone(&state),
    }
    .into();

    let async_op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*prop_variant as *const PROPVARIANT),
            &handler,
        )
    }
    .map_err(|e| format!("ActivateAudioInterfaceAsync 失败: {e}"))?;

    // Keep `prop_variant` and `activation_params` alive on the stack until activation finishes.
    let (lock, cvar) = &*state;
    let mut guard = lock
        .lock()
        .map_err(|_| String::from("进程回环等待锁中毒"))?;
    let wait_deadline = Duration::from_secs(5);
    while !*guard {
        let (g, timeout) = cvar
            .wait_timeout(guard, wait_deadline)
            .map_err(|_| String::from("进程回环等待异常"))?;
        guard = g;
        if timeout.timed_out() && !*guard {
            return Err(String::from("ActivateAudioInterfaceAsync 超时"));
        }
    }
    drop(guard);

    let mut activate_hr = windows_core::HRESULT(0);
    let mut activated_unknown: Option<IUnknown> = None;
    unsafe {
        async_op
            .GetActivateResult(&mut activate_hr, &mut activated_unknown)
            .map_err(|e| format!("GetActivateResult 失败: {e}"))?;
    }
    activate_hr
        .ok()
        .map_err(|e| format!("进程回环激活返回错误: {e}"))?;

    let unknown = activated_unknown.ok_or_else(|| String::from("激活接口为空"))?;
    let audio_client: IAudioClient = unknown
        .cast()
        .map_err(|e| format!("转换为 IAudioClient 失败: {e}"))?;

    let wfx = pcm_i16_waveformat(SAMPLE_RATE, SYSTEM_CHANNELS);
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;

    // Try 20ms buffer first; fall back to default (0) duration if driver prefers its own period.
    let init_res = unsafe {
        audio_client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &wfx, None)
    };
    if let Err(first_err) = init_res {
        unsafe {
            audio_client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &wfx, None)
                .map_err(|e| format!("进程回环 Initialize 失败 ({first_err}; {e})"))?;
        }
    }

    // Explicitly keep stack activation structs alive past activation.
    let _ = &prop_variant;
    let _ = &activation_params;

    Ok(audio_client)
}

/// Fallback standard WASAPI loopback on the default render endpoint (`echo_excluded = false`).
fn activate_standard_loopback_client() -> Result<IAudioClient, String> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("创建 IMMDeviceEnumerator 失败: {e}"))?;
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
        .map_err(|e| format!("未找到默认播放设备: {e}"))?;
    let audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("激活默认设备 IAudioClient 失败: {e}"))?;

    let wfx = pcm_i16_waveformat(SAMPLE_RATE, SYSTEM_CHANNELS);
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;

    unsafe {
        audio_client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &wfx, None)
            .map_err(|e| format!("标准回环 Initialize 失败: {e}"))?;
    }

    Ok(audio_client)
}

/// Spawn the system audio loopback capture thread.
pub(crate) fn spawn_loopback_thread(
    stop_flag: Arc<AtomicBool>,
    atomics: Arc<ChannelAtomics>,
    echo_excluded: Arc<AtomicBool>,
    tx: Sender<OutgoingAudioFrame>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("lanbridge-loopback".into())
        .spawn(move || {
            run_loopback_worker(stop_flag, atomics, echo_excluded, tx);
        })
        .expect("failed to spawn loopback audio thread")
}

fn run_loopback_worker(
    stop_flag: Arc<AtomicBool>,
    atomics: Arc<ChannelAtomics>,
    echo_excluded: Arc<AtomicBool>,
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
        let session_res = run_loopback_session(&stop_flag, &atomics, &echo_excluded, &tx);
        match session_res {
            Ok(()) => break,
            Err(SessionExit::DeviceInvalidated) => {
                atomics.set_level(0.0);
                atomics.set_status(Some(String::from("音频设备变化，正在重连...")));
                sleep_interruptible(&stop_flag, Duration::from_millis(250));
            }
            Err(SessionExit::Fatal(msg)) => {
                atomics.set_level(0.0);
                atomics.set_error(Some(msg));
                sleep_interruptible(&stop_flag, Duration::from_millis(800));
            }
        }
    }

    atomics.set_level(0.0);
}

enum SessionExit {
    DeviceInvalidated,
    Fatal(String),
}

fn run_loopback_session(
    stop_flag: &AtomicBool,
    atomics: &ChannelAtomics,
    echo_excluded: &AtomicBool,
    tx: &Sender<OutgoingAudioFrame>,
) -> Result<(), SessionExit> {
    // Declare event before audio_client so audio_client drops BEFORE CloseHandle(event.0).
    let event = EventGuard::create_auto_reset().map_err(SessionExit::Fatal)?;

    let (audio_client, used_process_loopback) = match activate_process_loopback_client() {
        Ok(client) => (client, true),
        Err(proc_err) => match activate_standard_loopback_client() {
            Ok(client) => (client, false),
            Err(std_err) => {
                echo_excluded.store(false, Ordering::Relaxed);
                return Err(SessionExit::Fatal(format!(
                    "系统音捕获失败: {proc_err} | 降级失败: {std_err}"
                )));
            }
        },
    };

    echo_excluded.store(used_process_loopback, Ordering::Relaxed);
    atomics.set_error(None);
    if used_process_loopback {
        atomics.set_status(Some(String::from("已自动防回声 (进程回环)")));
    } else {
        atomics.set_status(Some(String::from("标准回环模式 (未排除自身)")));
    }

    unsafe {
        audio_client
            .SetEventHandle(event.0)
            .map_err(|e| SessionExit::Fatal(format!("SetEventHandle 失败: {e}")))?;
    }

    let capture_client: IAudioCaptureClient = unsafe {
        audio_client
            .GetService()
            .map_err(|e| SessionExit::Fatal(format!("获取 IAudioCaptureClient 失败: {e}")))?
    };

    unsafe {
        audio_client
            .Start()
            .map_err(|e| SessionExit::Fatal(format!("启动系统音回环失败: {e}")))?;
    }

    let mut accumulator: Vec<i16> = Vec::with_capacity(PACKET_SAMPLES_STEREO * 4);
    let mut vu_level = 0.0f32;
    let mut exit_reason: Result<(), SessionExit> = Ok(());

    while !stop_flag.load(Ordering::Relaxed) {
        let wait = unsafe { WaitForSingleObject(event.0, 20) };
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }
        if wait == WAIT_TIMEOUT {
            // Desktop audio silent; smoothly decay VU level toward 0.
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
                    exit_reason = Err(SessionExit::DeviceInvalidated);
                    break;
                }
                Err(e) => {
                    exit_reason = Err(SessionExit::Fatal(format!("GetNextPacketSize 失败: {e}")));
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
                    exit_reason = Err(SessionExit::DeviceInvalidated);
                    break;
                }
                Err(e) => {
                    exit_reason = Err(SessionExit::Fatal(format!("Capture GetBuffer 失败: {e}")));
                    break;
                }
            }

            let sample_count = (frames_available as usize) * (SYSTEM_CHANNELS as usize);
            let is_silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;

            if sample_count > 0 {
                if is_silent || data_ptr.is_null() {
                    accumulator.resize(accumulator.len() + sample_count, 0);
                } else {
                    let byte_count = sample_count
                        .checked_mul(size_of::<i16>())
                        .unwrap_or(0);
                    let bytes = unsafe { std::slice::from_raw_parts(data_ptr, byte_count) };
                    accumulator.extend(
                        bytes
                            .chunks_exact(2)
                            .map(|c| i16::from_le_bytes([c[0], c[1]])),
                    );
                }
            }

            let release_res = unsafe { capture_client.ReleaseBuffer(frames_available) };
            if let Err(e) = release_res {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    exit_reason = Err(SessionExit::DeviceInvalidated);
                } else {
                    exit_reason = Err(SessionExit::Fatal(format!("ReleaseBuffer 失败: {e}")));
                }
                break;
            }

            // Emit canonical 5ms packets (240 stereo frames = 480 i16 samples).
            let gain = atomics.volume();
            let muted = atomics.muted();

            while accumulator.len() >= PACKET_SAMPLES_STEREO {
                let mut packet: Vec<i16> = accumulator.drain(..PACKET_SAMPLES_STEREO).collect();
                if muted || gain <= 0.0001 {
                    vu_level = decay_vu_level(vu_level);
                    atomics.set_level(vu_level);
                    continue;
                }

                if (gain - 1.0).abs() > 0.001 {
                    for s in &mut packet {
                        let scaled = (*s as f32 * gain).round().clamp(-32768.0, 32767.0);
                        *s = scaled as i16;
                    }
                }

                vu_level = compute_vu_level(&packet, vu_level);
                atomics.set_level(vu_level);

                let _ = tx.try_send(OutgoingAudioFrame {
                    stream_id: STREAM_ID_SYSTEM,
                    channels: SYSTEM_CHANNELS as u8,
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
