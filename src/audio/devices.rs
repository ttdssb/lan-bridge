use std::ffi::c_void;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, EDataFlow, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Variant::VT_LPWSTR;

/// Metadata describing an active Windows audio endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub is_virtual_cable: bool,
}

/// RAII guard for COM multithreaded apartment initialization.
///
/// Must be declared before any COM interface locals so Rust's reverse drop order
/// releases all COM interfaces before `CoUninitialize` executes.
pub(crate) struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    pub(crate) fn init_mta() -> Result<Self, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            // Thread already initialized COM (e.g. STA on the UI thread); do not uninitialize.
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(format!("COM 初始化失败 (0x{:08X})", hr.0 as u32))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// RAII wrapper for `CoTaskMemFree` on a `PWSTR` returned by Win32/COM APIs.
struct CoTaskMemPwstr(PWSTR);

impl CoTaskMemPwstr {
    fn to_string_lossy(&self) -> String {
        if self.0.is_null() {
            return String::new();
        }
        unsafe { self.0.to_string().unwrap_or_default() }
    }
}

impl Drop for CoTaskMemPwstr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CoTaskMemFree(Some(self.0 .0 as *const c_void));
            }
        }
    }
}

/// Returns `true` if a device friendly name looks like a virtual audio cable
/// (VB-Audio Virtual Cable, VoiceMeeter, Virtual Audio Cable, etc.).
pub fn is_virtual_cable_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "cable input",
        "vb-audio",
        "vb-cable",
        "voicemeeter",
        "virtual audio",
        "virtual cable",
    ];
    PATTERNS.iter().any(|pat| lower.contains(pat))
}

/// Enumerate all active Windows render (output / speaker / virtual cable) devices.
pub fn enumerate_render_devices() -> Vec<AudioDeviceInfo> {
    enumerate_devices(eRender).unwrap_or_default()
}

/// Enumerate all active Windows capture (microphone / input) devices.
pub fn enumerate_capture_devices() -> Vec<AudioDeviceInfo> {
    enumerate_devices(eCapture).unwrap_or_default()
}

/// Choose the best virtual cable render endpoint for routing remote microphone audio.
/// Prefers `CABLE Input` explicitly when present, otherwise any detected virtual cable.
pub fn find_preferred_virtual_cable(render_devices: &[AudioDeviceInfo]) -> Option<AudioDeviceInfo> {
    if let Some(dev) = render_devices
        .iter()
        .find(|d| d.name.to_ascii_lowercase().contains("cable input"))
    {
        return Some(dev.clone());
    }
    render_devices
        .iter()
        .find(|d| d.is_virtual_cable)
        .cloned()
}

pub(crate) fn read_device_id(device: &IMMDevice) -> Result<String, String> {
    let raw = unsafe { device.GetId() }.map_err(|e| format!("读取设备 ID 失败: {e}"))?;
    let guard = CoTaskMemPwstr(raw);
    Ok(guard.to_string_lossy())
}

pub(crate) fn read_device_friendly_name(device: &IMMDevice) -> String {
    let Ok(store) = (unsafe { device.OpenPropertyStore(STGM_READ) }) else {
        return String::from("未知音频设备");
    };
    let Ok(prop) = (unsafe { store.GetValue(&PKEY_Device_FriendlyName) }) else {
        return String::from("未知音频设备");
    };
    let raw = prop.as_raw();
    unsafe {
        if raw.Anonymous.Anonymous.vt == VT_LPWSTR.0 {
            let pwsz = raw.Anonymous.Anonymous.Anonymous.pwszVal;
            if !pwsz.is_null() {
                if let Ok(s) = PWSTR(pwsz).to_string() {
                    if !s.is_empty() {
                        return s;
                    }
                }
            }
        }
    }
    let fallback = prop.to_string();
    if fallback.is_empty() {
        String::from("未知音频设备")
    } else {
        fallback
    }
}

fn enumerate_devices(flow: EDataFlow) -> Result<Vec<AudioDeviceInfo>, String> {
    let _com = ComGuard::init_mta()?;
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("创建 IMMDeviceEnumerator 失败: {e}"))?;

    let default_id = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
        .ok()
        .and_then(|d| read_device_id(&d).ok())
        .unwrap_or_default();

    let collection = unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) }
        .map_err(|e| format!("枚举音频设备失败: {e}"))?;

    let count = unsafe { collection.GetCount() }.map_err(|e| format!("获取设备数量失败: {e}"))?;
    let mut devices = Vec::with_capacity(count as usize);

    for idx in 0..count {
        let Ok(dev) = (unsafe { collection.Item(idx) }) else {
            continue;
        };
        let Ok(id) = read_device_id(&dev) else {
            continue;
        };
        let name = read_device_friendly_name(&dev);
        let is_default = !default_id.is_empty() && id == default_id;
        let is_virtual_cable = is_virtual_cable_name(&name);
        devices.push(AudioDeviceInfo {
            id,
            name,
            is_default,
            is_virtual_cable,
        });
    }

    // Sort: default first, then virtual cables, then alphabetical by friendly name.
    devices.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| b.is_virtual_cable.cmp(&a.is_virtual_cable))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    Ok(devices)
}

/// Open an `IMMDevice` by explicit endpoint ID or fall back to the default `eConsole` endpoint.
///
/// Caller must already have initialized COM on the current thread.
/// Returns `(device, friendly_name, fallback_notice)`.
pub(crate) fn open_device_or_default(
    flow: EDataFlow,
    device_id: &str,
) -> Result<(IMMDevice, String, Option<String>), String> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("创建 IMMDeviceEnumerator 失败: {e}"))?;

    let trimmed = device_id.trim();
    if !trimmed.is_empty() {
        let wide: Vec<u16> = trimmed.encode_utf16().chain(std::iter::once(0)).collect();
        match unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) } {
            Ok(dev) => {
                let name = read_device_friendly_name(&dev);
                return Ok((dev, name, None));
            }
            Err(_) => {
                // Selected device was unplugged or unavailable; fall back to system default.
                let dev = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
                    .map_err(|e| format!("所选设备不可用且未找到默认音频设备: {e}"))?;
                let name = read_device_friendly_name(&dev);
                return Ok((
                    dev,
                    name.clone(),
                    Some(format!("原设备已断开，已切换至默认设备: {name}")),
                ));
            }
        }
    }

    let dev = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
        .map_err(|e| format!("未找到默认音频设备: {e}"))?;
    let name = read_device_friendly_name(&dev);
    Ok((dev, name, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_virtual_cable_detection() {
        assert!(is_virtual_cable_name("CABLE Input (VB-Audio Virtual Cable)"));
        assert!(is_virtual_cable_name("VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)"));
        assert!(is_virtual_cable_name("Line 1 (Virtual Audio Cable)"));
        assert!(is_virtual_cable_name("virtual cable output"));
        assert!(!is_virtual_cable_name("Speakers (Realtek(R) Audio)"));
        assert!(!is_virtual_cable_name("Microphone Array (Intel Smart Sound)"));
    }

    #[test]
    fn test_preferred_virtual_cable_selection() {
        let devs = vec![
            AudioDeviceInfo {
                id: "1".into(),
                name: "Speakers (Realtek Audio)".into(),
                is_default: true,
                is_virtual_cable: false,
            },
            AudioDeviceInfo {
                id: "2".into(),
                name: "VoiceMeeter Input (VB-Audio VoiceMeeter)".into(),
                is_default: false,
                is_virtual_cable: true,
            },
            AudioDeviceInfo {
                id: "3".into(),
                name: "CABLE Input (VB-Audio Virtual Cable)".into(),
                is_default: false,
                is_virtual_cable: true,
            },
        ];
        let picked = find_preferred_virtual_cable(&devs).expect("should find virtual cable");
        assert_eq!(picked.id, "3");
    }

    #[test]
    fn test_enumerate_devices_no_panic() {
        let render = enumerate_render_devices();
        let capture = enumerate_capture_devices();
        // Should cleanly succeed without crashing regardless of attached hardware.
        for d in &render {
            assert!(!d.id.is_empty());
        }
        for d in &capture {
            assert!(!d.id.is_empty());
        }
    }
}
