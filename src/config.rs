//! Configuration management for `trcc-warframe-rs`.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::OnceLock;

static CUSTOM_DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Override the data/config directory (used by pre-login Boot Task running as SYSTEM).
pub fn set_data_dir(dir: PathBuf) {
    let _ = std::fs::create_dir_all(&dir);
    let _ = CUSTOM_DATA_DIR.set(dir);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverlayStyle {
    Dashboard,
    Minimal,
    Cyber,
    Off,
}

impl OverlayStyle {
    pub fn from_str_loose(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "dashboard" | "dash" => Self::Dashboard,
            "minimal" | "min" | "bar" => Self::Minimal,
            "cyber" | "neon" => Self::Cyber,
            "off" | "none" => Self::Off,
            _ => Self::Dashboard,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FitMode {
    Cover,
    Contain,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Path to image (png/jpg/bmp/webp), GIF, animated WebP, video (mp4/webm/mkv/mov/avi),
    /// or a TRCC theme directory (containing `00.png` and optional `01.png`).
    pub media_path: String,
    /// Optional transparent PNG mask overlay (e.g. TRCC `01.png`).
    pub mask_path: String,
    pub fit_mode: FitMode,
    /// Target FPS for video playback (1..=30).
    pub fps: u32,
    /// LCD brightness (5..=100).
    pub brightness: u8,
    /// Rotation in degrees (0, 90, 180, 270).
    pub rotation: u16,
    /// Overlay preset style.
    pub overlay: OverlayStyle,
    /// Sensor polling interval in milliseconds.
    pub sensor_interval_ms: u64,
    /// Keepalive resend interval in milliseconds for static frames (150..=1500 ms).
    pub keepalive_ms: u64,
    /// Local Web Control Panel port (0 = disabled).
    pub web_port: u16,
    /// Custom path to ffmpeg.exe (empty = auto-detect).
    pub ffmpeg_path: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        let default_theme = detect_existing_trcc_theme().unwrap_or_default();
        Self {
            media_path: default_theme,
            mask_path: String::new(),
            fit_mode: FitMode::Cover,
            fps: 20,
            brightness: 100,
            rotation: 0,
            overlay: OverlayStyle::Dashboard,
            sensor_interval_ms: 1000,
            keepalive_ms: 500,
            web_port: 18420,
            ffmpeg_path: String::new(),
        }
    }
}

/// Strip surrounding quotes & whitespace (handles Windows Explorer "Copy as path").
pub fn clean_path_str(raw: &str) -> String {
    raw.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_string()
}

impl AppConfig {
    pub fn app_dir() -> PathBuf {
        if let Some(custom) = CUSTOM_DATA_DIR.get() {
            let _ = std::fs::create_dir_all(custom);
            return custom.clone();
        }
        if let Ok(appdata) = std::env::var("APPDATA") {
            let dir = PathBuf::from(appdata).join("trcc-warframe-rs");
            let _ = std::fs::create_dir_all(&dir);
            return dir;
        }
        PathBuf::from(".")
    }

    pub fn media_dir() -> PathBuf {
        let dir = Self::app_dir().join("media");
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    pub fn config_path() -> PathBuf {
        Self::app_dir().join("config.toml")
    }

    pub fn log_path() -> PathBuf {
        Self::app_dir().join("trcc.log")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(mut cfg) = toml::from_str::<AppConfig>(&text) {
                cfg.media_path = clean_path_str(&cfg.media_path);
                cfg.mask_path = clean_path_str(&cfg.mask_path);
                return cfg;
            }
        }
        let cfg = Self::default();
        let _ = cfg.save();
        cfg
    }

    pub fn save(&self) -> Result<(), String> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let text = toml::to_string_pretty(self).map_err(|e| format!("TOML encode error: {e}"))?;
        std::fs::write(&path, text).map_err(|e| format!("Failed to write {}: {e}", path.display()))
    }
}

fn detect_existing_trcc_theme() -> Option<String> {
    let appdata = std::env::var("APPDATA").ok()?;
    let theme1 = PathBuf::from(appdata)
        .join("trcc")
        .join("data")
        .join("theme320240")
        .join("Theme1");
    if theme1.join("00.png").exists() {
        return Some(theme1.to_string_lossy().into_owned());
    }
    None
}
