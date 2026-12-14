//! Persistent settings (last folder, window position/size)
//!
//! Saved to `%APPDATA%\ApertureNeo\settings.json` as JSON.
//! Cheap to load on startup; saved on close.
//!
//! That path used to belong to the C# Aperture Neo (this project merged with
//! it). Its JSON has different keys, so a naive parse would "succeed" with every
//! field defaulted and the next save would overwrite the legacy file with an
//! empty config. `schema` is the discriminator: anything without our marker is
//! treated as foreign, moved aside, and never written over.

use std::path::{Path, PathBuf};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use anyhow::Result;

/// Marker written into every file this app owns. A file at the settings path
/// without it belongs to the legacy C# app (or is corrupt) and is preserved
/// under a backup name instead of being read or overwritten.
pub const SETTINGS_SCHEMA: &str = "aperture-neo-rust/1";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SettingsData {
    /// Ownership marker — see [`SETTINGS_SCHEMA`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Last opened folder
    pub last_folder: Option<PathBuf>,
    /// Window position (x, y)
    pub window_position: Option<(i32, i32)>,
    /// Window size (w, h)
    pub window_size: Option<(u32, u32)>,
    /// Max decode dimension cap
    pub max_decode_dimension: Option<u32>,
    /// Fullscreen mode
    pub fullscreen: Option<bool>,
    /// Recently opened folders (most recent first, max 10)
    #[serde(default)]
    pub recent_folders: Vec<PathBuf>,
    /// Favorite folders (for quick access in tree)
    #[serde(default)]
    pub favorite_folders: Vec<PathBuf>,
    /// UI theme: "dark" | "light" | "system" | None (defaults to dark).
    #[serde(default)]
    pub theme: Option<String>,
    /// Show the tree/folder sidebar on launch (default true). Used to give
    /// the user a choice of a minimal single-image view on startup.
    #[serde(default)]
    pub show_tree_on_launch: Option<bool>,
    /// Subfolder order in the tree: "name" | "created" | "modified".
    /// Unknown / missing values fall back to "name".
    #[serde(default)]
    pub folder_sort: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeSetting {
    Dark,
    Light,
    /// Follow the OS light/dark preference.
    System,
}

impl ThemeSetting {
    pub fn toggle(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::Dark,
            Self::System => Self::Dark, // cycle System -> Dark for the toggle
        }
    }
}

pub struct SettingsStore {
    path: PathBuf,
    data: Mutex<SettingsData>,
}

impl SettingsStore {
    pub fn new() -> Result<Self> {
        let path = settings_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let data = load_or_migrate(&path);
        Ok(Self { path, data: Mutex::new(data) })
    }

    pub fn snapshot(&self) -> SettingsData {
        self.data.lock().clone()
    }

    pub fn last_folder(&self) -> Option<PathBuf> {
        self.data.lock().last_folder.clone()
    }

    pub fn set_last_folder(&self, folder: PathBuf) {
        self.data.lock().last_folder = Some(folder);
        let _ = self.save();
    }

    pub fn recent_folders(&self) -> Vec<PathBuf> {
        self.data.lock().recent_folders.clone()
    }

    /// Add a folder to the recents list. New folders go to the front;
    /// already-listed folders KEEP their position — reordering on every
    /// visit broke stable Ctrl+Arrow cycling.
    pub fn push_recent_folder(&self, folder: PathBuf) {
        let mut d = self.data.lock();
        if !d.recent_folders.contains(&folder) {
            d.recent_folders.insert(0, folder);
            d.recent_folders.truncate(10);
            drop(d);
            let _ = self.save();
        }
    }

    /// Remove a folder from the recents list.
    pub fn remove_recent_folder(&self, folder: &Path) {
        let mut d = self.data.lock();
        d.recent_folders.retain(|f| f != folder);
        drop(d);
        let _ = self.save();
    }

    /// Get favorite folders.
    pub fn favorite_folders(&self) -> Vec<PathBuf> {
        self.data.lock().favorite_folders.clone()
    }

    /// UI theme — defaults to dark. "system" follows the OS preference.
    pub fn theme(&self) -> crate::settings::ThemeSetting {
        match self.data.lock().theme.as_deref() {
            Some("light") => ThemeSetting::Light,
            Some("system") => ThemeSetting::System,
            _ => ThemeSetting::Dark,
        }
    }

    pub fn set_theme(&self, theme: ThemeSetting) {
        self.data.lock().theme = Some(match theme {
            ThemeSetting::Dark => "dark".into(),
            ThemeSetting::Light => "light".into(),
            ThemeSetting::System => "system".into(),
        });
        let _ = self.save();
    }

    /// Wildcard "the OS should decide" theme — the resolved dark/light is
    /// applied separately based on the system preference.
    pub fn is_theme_system(&self) -> bool {
        self.theme() == ThemeSetting::System
    }

    /// Clear all recent-folder history.
    pub fn clear_recent(&self) {
        let mut d = self.data.lock();
        d.recent_folders.clear();
        drop(d);
        let _ = self.save();
    }

    /// Clear all favorite folders.
    pub fn clear_favorites(&self) {
        let mut d = self.data.lock();
        d.favorite_folders.clear();
        drop(d);
        let _ = self.save();
    }

    /// Whether to show the tree sidebar on launch (defaults to true).
    pub fn show_tree_on_launch(&self) -> bool {
        self.data.lock().show_tree_on_launch.unwrap_or(true)
    }

    pub fn set_show_tree_on_launch(&self, show: bool) {
        self.data.lock().show_tree_on_launch = Some(show);
        let _ = self.save();
    }

    /// Subfolder sort order key as persisted ("name" | "created" | "modified").
    pub fn folder_sort(&self) -> Option<String> {
        self.data.lock().folder_sort.clone()
    }

    pub fn set_folder_sort(&self, sort: &str) {
        self.data.lock().folder_sort = Some(sort.to_string());
        let _ = self.save();
    }

    /// Add a folder to favorites (dedup, cap 20).
    pub fn add_favorite_folder(&self, folder: PathBuf) {
        let mut d = self.data.lock();
        d.favorite_folders.retain(|f| f != &folder);
        d.favorite_folders.insert(0, folder);
        d.favorite_folders.truncate(20);
        drop(d);
        let _ = self.save();
    }

    /// Remove a folder from favorites.
    pub fn remove_favorite_folder(&self, folder: &Path) {
        let mut d = self.data.lock();
        d.favorite_folders.retain(|f| f != folder);
        drop(d);
        let _ = self.save();
    }

    /// Toggle a folder in favorites.
    pub fn toggle_favorite_folder(&self, folder: PathBuf) {
        let mut d = self.data.lock();
        let was_in = d.favorite_folders.iter().any(|f| f == &folder);
        if was_in {
            d.favorite_folders.retain(|f| f != &folder);
        } else {
            d.favorite_folders.insert(0, folder);
            d.favorite_folders.truncate(20);
        }
        drop(d);
        let _ = self.save();
    }

    pub fn set_window_size(&self, w: u32, h: u32) {
        self.data.lock().window_size = Some((w, h));
        let _ = self.save();
    }

    pub fn window_size(&self) -> Option<(u32, u32)> {
        self.data.lock().window_size
    }

    pub fn set_fullscreen(&self, fullscreen: bool) {
        self.data.lock().fullscreen = Some(fullscreen);
        let _ = self.save();
    }

    pub fn save(&self) -> Result<()> {
        let mut data = self.data.lock().clone();
        data.schema = Some(SETTINGS_SCHEMA.to_string());
        let json = serde_json::to_string_pretty(&data)?;
        // Write-then-rename: `std::fs::write` truncates in place, so a crash
        // or a kill mid-write left a half-written settings.json, and the next
        // launch silently fell back to defaults — losing recents, favorites
        // and the window geometry. A rename on the same volume is atomic.
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        if let Err(e) = std::fs::rename(&tmp, &self.path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }
}

/// Load the settings for `path`, migrating from the pre-rename location when
/// this is the first run under the new name.
///
/// A file at `path` without our [`SETTINGS_SCHEMA`] marker is not ours (the
/// C# Aperture Neo used the same location with different keys). It is ignored
/// rather than parsed — parsing would "succeed" with every field defaulted and
/// hide the mismatch — and the next save replaces it.
fn load_or_migrate(path: &Path) -> SettingsData {
    if let Ok(text) = std::fs::read_to_string(path) {
        if let Ok(d) = serde_json::from_str::<SettingsData>(&text) {
            if d.schema.as_deref() == Some(SETTINGS_SCHEMA) {
                return d;
            }
            tracing::info!(
                "settings at {} are not ours (no schema marker); starting fresh",
                path.display()
            );
        }
    }

    // First run under the new name: adopt the pre-rename settings if present.
    // Read-only: the old file is left alone so a rollback still works.
    let legacy = legacy_turbo_settings_path();
    if let Ok(text) = std::fs::read_to_string(&legacy) {
        if let Ok(mut d) = serde_json::from_str::<SettingsData>(&text) {
            tracing::info!("migrating settings from {}", legacy.display());
            d.schema = Some(SETTINGS_SCHEMA.to_string());
            return d;
        }
    }
    SettingsData {
        schema: Some(SETTINGS_SCHEMA.to_string()),
        ..Default::default()
    }
}

/// Where the pre-rename build ("Aperture Neo Turbo") kept its settings.
fn legacy_turbo_settings_path() -> PathBuf {
    appdata_base().join("ApertureNeoTurbo").join("settings.json")
}

fn appdata_base() -> PathBuf {
    std::env::var("APPDATA")
        .ok()
        .map(PathBuf::from)
        .or_else(dirs::data_dir)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn settings_path() -> PathBuf {
    appdata_base().join("ApertureNeo").join("settings.json")
}

impl Drop for SettingsStore {
    fn drop(&mut self) {
        let _ = self.save();
    }
}