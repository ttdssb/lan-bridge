use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_DISCOVERY_PORT: u16 = 45800;
pub const DEFAULT_AUDIO_PORT: u16 = 45801;
pub const DEFAULT_FILE_PORT: u16 = 45802;
pub const DEFAULT_BUFFER_MS: u32 = 30;
pub const DEFAULT_MIC_NOISE_GATE_DB: f32 = -45.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelConfig {
    pub enabled: bool,
    pub volume: f32,
    pub muted: bool,
    pub device_id: String,
}

impl Default for ChannelConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            volume: 1.0,
            muted: false,
            device_id: String::new(),
        }
    }
}

impl ChannelConfig {
    pub fn disabled_default() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    pub fn sanitize(&mut self) {
        if !self.volume.is_finite() {
            self.volume = 1.0;
        }
        self.volume = self.volume.clamp(0.0, 2.0);
    }
}

fn default_discovery_port() -> u16 {
    DEFAULT_DISCOVERY_PORT
}

fn default_audio_port() -> u16 {
    DEFAULT_AUDIO_PORT
}

fn default_file_port() -> u16 {
    DEFAULT_FILE_PORT
}

fn default_buffer_ms() -> u32 {
    DEFAULT_BUFFER_MS
}

fn default_mic_noise_gate_db() -> f32 {
    DEFAULT_MIC_NOISE_GATE_DB
}

fn default_send_mic() -> ChannelConfig {
    ChannelConfig::disabled_default()
}

pub fn default_save_dir() -> String {
    let base = dirs::download_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("LanBridge").to_string_lossy().into_owned()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub peer_ip: String,
    #[serde(default = "default_discovery_port")]
    pub discovery_port: u16,
    #[serde(default = "default_audio_port")]
    pub audio_port: u16,
    #[serde(default = "default_file_port")]
    pub file_port: u16,
    #[serde(default = "default_buffer_ms")]
    pub buffer_ms: u32,
    pub send_sys: ChannelConfig,
    pub recv_sys: ChannelConfig,
    #[serde(default = "default_send_mic")]
    pub send_mic: ChannelConfig,
    pub recv_mic: ChannelConfig,
    #[serde(default = "default_mic_noise_gate_db")]
    pub mic_noise_gate_db: f32,
    #[serde(default)]
    pub recv_mic_monitor_speaker: bool,
    #[serde(default = "default_save_dir")]
    pub save_dir: String,
    pub auto_accept_files: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            peer_ip: String::new(),
            discovery_port: DEFAULT_DISCOVERY_PORT,
            audio_port: DEFAULT_AUDIO_PORT,
            file_port: DEFAULT_FILE_PORT,
            buffer_ms: DEFAULT_BUFFER_MS,
            send_sys: ChannelConfig::default(),
            recv_sys: ChannelConfig::default(),
            send_mic: ChannelConfig::disabled_default(),
            recv_mic: ChannelConfig::default(),
            mic_noise_gate_db: DEFAULT_MIC_NOISE_GATE_DB,
            recv_mic_monitor_speaker: false,
            save_dir: default_save_dir(),
            auto_accept_files: false,
        }
    }
}

impl AppConfig {
    /// Normalize any out-of-range persisted values into safe bounds.
    pub fn sanitize(&mut self) {
        self.peer_ip = self.peer_ip.trim().to_string();
        if self.discovery_port == 0 {
            self.discovery_port = DEFAULT_DISCOVERY_PORT;
        }
        if self.audio_port == 0 {
            self.audio_port = DEFAULT_AUDIO_PORT;
        }
        if self.file_port == 0 {
            self.file_port = DEFAULT_FILE_PORT;
        }
        self.buffer_ms = match self.buffer_ms {
            0..=22 => 15,
            23..=45 => 30,
            _ => 60,
        };
        self.send_sys.sanitize();
        self.recv_sys.sanitize();
        self.send_mic.sanitize();
        self.recv_mic.sanitize();
        if !self.mic_noise_gate_db.is_finite() {
            self.mic_noise_gate_db = DEFAULT_MIC_NOISE_GATE_DB;
        }
        self.mic_noise_gate_db = self.mic_noise_gate_db.clamp(-60.0, -10.0);
        if self.save_dir.trim().is_empty() {
            self.save_dir = default_save_dir();
        }
    }

    /// Preferred portable path: `config.json` right next to the running executable.
    pub fn exe_config_path() -> Option<PathBuf> {
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|p| p.join("config.json")))
    }

    /// Fallback path: `%APPDATA%\LanBridge\config.json`.
    pub fn appdata_config_path() -> PathBuf {
        dirs::config_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("LanBridge")
            .join("config.json")
    }

    /// Load configuration from `config.json` beside the exe, falling back to `%APPDATA%\LanBridge\config.json`.
    pub fn load() -> (Self, PathBuf) {
        if let Some(exe_path) = Self::exe_config_path() {
            if exe_path.is_file() {
                if let Ok(cfg) = Self::load_from_path(&exe_path) {
                    return (cfg, exe_path);
                }
            }
        }

        let appdata_path = Self::appdata_config_path();
        if appdata_path.is_file() {
            if let Ok(cfg) = Self::load_from_path(&appdata_path) {
                return (cfg, appdata_path);
            }
        }

        let mut cfg = Self::default();
        cfg.sanitize();
        let target = Self::resolve_writable_path();
        (cfg, target)
    }

    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        let content = fs::read_to_string(path).map_err(|e| format!("读取配置失败: {e}"))?;
        let mut cfg: Self =
            serde_json::from_str(&content).map_err(|e| format!("解析配置失败: {e}"))?;
        cfg.sanitize();
        Ok(cfg)
    }

    /// Choose exe directory if writable, otherwise `%APPDATA%\LanBridge\config.json`.
    pub fn resolve_writable_path() -> PathBuf {
        if let Some(exe_path) = Self::exe_config_path() {
            if let Some(dir) = exe_path.parent() {
                if is_dir_writable(dir) {
                    return exe_path;
                }
            }
        }
        Self::appdata_config_path()
    }

    /// Save configuration to `config.json` beside the exe if writable, else `%APPDATA%\LanBridge\config.json`.
    pub fn save(&self) -> Result<PathBuf, String> {
        let mut clean = self.clone();
        clean.sanitize();

        if let Some(exe_path) = Self::exe_config_path() {
            if clean.save_to_path(&exe_path).is_ok() {
                return Ok(exe_path);
            }
        }

        let fallback = Self::appdata_config_path();
        clean.save_to_path(&fallback)?;
        Ok(fallback)
    }

    pub fn save_to_path(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("序列化配置失败: {e}"))?;
        let tmp_name = format!(
            "{}.{}.tmp",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("config.json"),
            std::process::id()
        );
        let tmp_path = path.with_file_name(tmp_name);
        fs::write(&tmp_path, json.as_bytes()).map_err(|e| format!("写入临时配置失败: {e}"))?;
        if let Err(rename_err) = fs::rename(&tmp_path, path) {
            // Fallback for Windows filesystems where rename over existing file can fail.
            let write_res = fs::write(path, json.as_bytes());
            let _ = fs::remove_file(&tmp_path);
            write_res.map_err(|e| format!("保存配置失败 ({rename_err}; {e})"))?;
        }
        Ok(())
    }
}

fn is_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".lanbridge_write_test_{}.tmp", std::process::id()));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_roundtrip_and_sanitize() {
        let mut cfg = AppConfig {
            peer_ip: " 192.168.1.50 ".into(),
            buffer_ms: 12,
            mic_noise_gate_db: -5.0,
            recv_mic_monitor_speaker: true,
            auto_accept_files: true,
            ..AppConfig::default()
        };
        cfg.send_sys.volume = 3.5;
        cfg.recv_mic.volume = -1.0;

        let tmp = std::env::temp_dir().join(format!(
            "lanbridge_cfg_test_{}.json",
            std::process::id()
        ));
        cfg.sanitize();
        cfg.save_to_path(&tmp).expect("save config");
        let loaded = AppConfig::load_from_path(&tmp).expect("load config");
        let _ = fs::remove_file(&tmp);

        assert_eq!(loaded.peer_ip, "192.168.1.50");
        assert_eq!(loaded.buffer_ms, 15);
        assert!((loaded.send_sys.volume - 2.0).abs() < f32::EPSILON);
        assert!((loaded.recv_mic.volume - 0.0).abs() < f32::EPSILON);
        assert!((loaded.mic_noise_gate_db - (-10.0)).abs() < f32::EPSILON);
        assert!(loaded.recv_mic_monitor_speaker);
        assert!(loaded.auto_accept_files);
        assert_eq!(loaded.discovery_port, 45800);
        assert_eq!(loaded.audio_port, 45801);
        assert_eq!(loaded.file_port, 45802);
    }

    #[test]
    fn test_partial_json_uses_defaults() {
        let raw = r#"{"peer_ip": "10.0.0.8", "buffer_ms": 60}"#;
        let mut cfg: AppConfig = serde_json::from_str(raw).expect("parse partial json");
        cfg.sanitize();
        assert_eq!(cfg.peer_ip, "10.0.0.8");
        assert_eq!(cfg.buffer_ms, 60);
        assert!(cfg.send_sys.enabled);
        assert!(cfg.recv_sys.enabled);
        assert!(!cfg.send_mic.enabled);
        assert!(cfg.recv_mic.enabled);
        assert!(!cfg.recv_mic_monitor_speaker);
        assert_eq!(cfg.audio_port, 45801);
        assert!(!cfg.save_dir.is_empty());
    }
}
