use crate::i18n::Language;
use crate::theme::Mode;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Where the window was when it was last closed (logical pixels).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowGeometry {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// System material behind a translucent window (Windows 11 only; ignored elsewhere).
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug, Default)]
pub enum Backdrop {
    #[default]
    None,
    Mica,
    Acrylic,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: Mode,
    /// Alpha of the window surfaces, 0.3..=1.0
    pub opacity: f32,
    pub backdrop: Backdrop,
    /// Name of the chosen theme from `themes`; none means the stock look
    pub skin: Option<String>,
    pub language: Language,
    pub close_to_tray: bool,
    pub autostart: bool,
    pub notify_complete: bool,
    pub download_dir: String,
    pub start_now: bool,
    pub port: u16,
    pub dht: bool,
    /// 0 means unlimited
    pub max_downloads: u32,
    pub max_seeds: u32,
    pub down_limit: u32,
    pub up_limit: u32,
    pub window: Option<WindowGeometry>,
}

impl Default for Settings {
    fn default() -> Self {
        let dir = dirs::download_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Torrents");
        Self {
            theme: Mode::Dark,
            opacity: 1.0,
            backdrop: Backdrop::None,
            skin: None,
            language: Language::Auto,
            close_to_tray: true,
            autostart: false,
            notify_complete: true,
            download_dir: dir.to_string_lossy().into_owned(),
            start_now: true,
            port: 51413,
            dht: true,
            max_downloads: 3,
            max_seeds: 5,
            down_limit: 0,
            up_limit: 0,
            window: None,
        }
    }
}

fn config_root() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// `PITORRENT_PROFILE` selects a separate data folder, so a second copy can run side by side.
pub fn profile() -> Option<String> {
    std::env::var("PITORRENT_PROFILE").ok().filter(|p| !p.is_empty())
}

pub fn app_dir() -> PathBuf {
    match profile() {
        Some(p) => config_root().join(format!("piTorrent-{p}")),
        None => config_root().join("piTorrent"),
    }
}

/// Keeps settings and torrents from before the app was renamed from Tidepool.
fn migrate_legacy_dir() {
    if profile().is_some() {
        return;
    }
    let (old, new) = (config_root().join("Tidepool"), app_dir());
    if old.exists() && !new.exists() {
        let _ = std::fs::rename(old, new);
    }
}

fn file() -> PathBuf {
    app_dir().join("settings.json")
}

impl Settings {
    pub fn load() -> Self {
        migrate_legacy_dir();
        std::fs::read_to_string(file())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let _ = std::fs::create_dir_all(app_dir());
        if let Ok(s) = serde_json::to_string_pretty(self) {
            write_atomic(&file(), &s);
        }
    }
}

/// Writes next to the target and renames over it, so a crash mid-write cannot leave a truncated file.
/// The temporary name is unique per call: two saves of the same file must not share one.
pub fn write_atomic(path: &std::path::Path, data: &str) {
    use std::io::Write;
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);

    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}-{}.tmp", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let tmp = std::path::PathBuf::from(tmp);
    // `sync_all` first, or a power cut after the rename can leave an empty file behind.
    let written = std::fs::File::create(&tmp).and_then(|mut f| f.write_all(data.as_bytes()).and_then(|_| f.sync_all()));
    if written.is_err() || std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::write_atomic;

    #[test]
    fn write_atomic_replaces_the_file_and_leaves_no_temporary_one() {
        let dir = std::env::temp_dir().join(format!("piTorrent-atomic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("data.json");
        write_atomic(&file, "one");
        write_atomic(&file, "two");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "two");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
