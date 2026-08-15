use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, State};
use tauri_plugin_global_shortcut::GlobalShortcutExt;

pub const HOTKEY: &str = "Ctrl+Shift+F9";

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    H264,
    Hevc,
    Lossless,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    Low,
    Standard,
    High,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Settings {
    #[serde(default = "default_codec")]
    pub codec: Codec,
    #[serde(default = "default_preset")]
    pub preset: Preset,
    #[serde(default = "default_fps")]
    pub fps: u32,
    #[serde(default = "default_save_dir")]
    pub save_dir: String,
    #[serde(default = "default_true")]
    pub with_audio: bool,
    #[serde(default = "default_true")]
    pub with_cursor: bool,
    #[serde(default = "default_true")]
    pub minimize_on_start: bool,
    #[serde(default = "default_true")]
    pub hotkey_enabled: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            codec: default_codec(),
            preset: default_preset(),
            fps: default_fps(),
            save_dir: default_save_dir(),
            with_audio: default_true(),
            with_cursor: default_true(),
            minimize_on_start: default_true(),
            hotkey_enabled: default_true(),
        }
    }
}

impl Codec {
    pub fn bitrate(self, preset: Preset) -> u32 {
        match (self, preset) {
            (Self::H264, Preset::Low) => 8_000_000,
            (Self::H264, Preset::Standard) => 15_000_000,
            (Self::H264, Preset::High) => 30_000_000,
            (Self::Hevc, Preset::Low) => 5_000_000,
            (Self::Hevc, Preset::Standard) => 10_000_000,
            (Self::Hevc, Preset::High) => 20_000_000,
            (Self::Lossless, _) => 0,
        }
    }
}

pub struct SettingsState {
    path: PathBuf,
    settings: Mutex<Settings>,
}

impl SettingsState {
    pub fn new(path: PathBuf) -> Self {
        let settings = load(&path);
        Self {
            path,
            settings: Mutex::new(settings),
        }
    }

    pub fn get(&self) -> Settings {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Settings> {
        match self.settings.lock() {
            Ok(settings) => settings,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

pub fn load(path: &Path) -> Settings {
    fs::read(path)
        .ok()
        .and_then(|contents| serde_json::from_slice(&contents).ok())
        .map(|mut settings: Settings| {
            if !matches!(settings.fps, 30 | 60) {
                settings.fps = default_fps();
            }
            settings
        })
        .unwrap_or_default()
}

pub fn save(path: &Path, settings: &Settings) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create the settings folder: {error}"))?;
    }
    let contents = serde_json::to_vec_pretty(settings)
        .map_err(|error| format!("Could not convert the settings to JSON: {error}"))?;
    let mut temporary_path = path.as_os_str().to_os_string();
    temporary_path.push(".tmp");
    let temporary_path = PathBuf::from(temporary_path);
    fs::write(&temporary_path, contents)
        .map_err(|error| format!("Could not save the settings: {error}"))?;
    fs::rename(&temporary_path, path)
        .map_err(|error| format!("Could not save the settings: {error}"))
}

#[tauri::command(async)]
pub fn get_settings(state: State<'_, SettingsState>) -> Settings {
    state.get()
}

#[tauri::command(async)]
pub fn update_settings(
    settings: Settings,
    app: AppHandle,
    state: State<'_, SettingsState>,
) -> Result<(), String> {
    validate(&settings)?;

    let previous_hotkey_enabled = state.lock().hotkey_enabled;
    let hotkey_changed = previous_hotkey_enabled != settings.hotkey_enabled;
    if hotkey_changed {
        set_hotkey_registration(&app, settings.hotkey_enabled)?;
    }

    if let Err(error) = save(&state.path, &settings) {
        if hotkey_changed {
            if let Err(rollback_error) = set_hotkey_registration(&app, previous_hotkey_enabled) {
                eprintln!("Failed to roll back the hotkey setting: {rollback_error}");
            }
        }
        return Err(error);
    }

    *state.lock() = settings;
    Ok(())
}

pub fn set_hotkey_registration(app: &AppHandle, enabled: bool) -> Result<(), String> {
    let shortcuts = app.global_shortcut();
    if enabled {
        if !shortcuts.is_registered(HOTKEY) {
            shortcuts
                .register(HOTKEY)
                .map_err(|error| format!("Could not register the hotkey: {error}"))?;
        }
    } else if shortcuts.is_registered(HOTKEY) {
        shortcuts
            .unregister(HOTKEY)
            .map_err(|error| format!("Could not unregister the hotkey: {error}"))?;
    }
    Ok(())
}

fn validate(settings: &Settings) -> Result<(), String> {
    if !matches!(settings.fps, 30 | 60) {
        return Err("The frame rate must be 30 or 60".to_string());
    }
    if settings.save_dir.trim().is_empty() || !Path::new(&settings.save_dir).is_absolute() {
        return Err("The save folder must be an absolute path".to_string());
    }
    Ok(())
}

fn default_codec() -> Codec {
    Codec::H264
}

fn default_preset() -> Preset {
    Preset::Standard
}

fn default_fps() -> u32 {
    60
}

fn default_save_dir() -> String {
    env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join("Videos")
        .join("pixelspool")
        .to_string_lossy()
        .into_owned()
}

fn default_true() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temporary_settings_path(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after the Unix epoch")
            .as_nanos();
        env::temp_dir().join(format!(
            "pixelspool-{label}-{}-{unique}.json",
            std::process::id()
        ))
    }

    #[test]
    fn settings_serialize_round_trip() {
        let settings = Settings {
            codec: Codec::Hevc,
            preset: Preset::High,
            fps: 30,
            save_dir: r"C:\Recordings".to_string(),
            with_audio: false,
            with_cursor: false,
            minimize_on_start: false,
            hotkey_enabled: false,
        };

        let json = serde_json::to_string(&settings).expect("settings should serialize");
        let restored: Settings =
            serde_json::from_str(&json).expect("settings should deserialize");

        assert_eq!(restored, settings);
    }

    #[test]
    fn partial_json_uses_field_defaults() {
        let settings: Settings =
            serde_json::from_str(r#"{"fps":30}"#).expect("partial settings should deserialize");
        let defaults = Settings::default();

        assert_eq!(settings.fps, 30);
        assert_eq!(settings.codec, defaults.codec);
        assert_eq!(settings.preset, defaults.preset);
        assert_eq!(settings.save_dir, defaults.save_dir);
        assert_eq!(settings.with_audio, defaults.with_audio);
        assert_eq!(settings.with_cursor, defaults.with_cursor);
        assert_eq!(settings.minimize_on_start, defaults.minimize_on_start);
        assert_eq!(settings.hotkey_enabled, defaults.hotkey_enabled);
    }

    #[test]
    fn load_sanitizes_invalid_fps_without_resetting_other_fields() {
        let path = temporary_settings_path("invalid-fps");
        fs::write(&path, br#"{"codec":"hevc","fps":24}"#)
            .expect("test settings should be written");

        let settings = load(&path);

        assert_eq!(settings.codec, Codec::Hevc);
        assert_eq!(settings.fps, default_fps());
        fs::remove_file(path).expect("test settings should be removed");
    }

    #[test]
    fn validate_rejects_empty_and_relative_save_directories() {
        for save_dir in ["", "Recordings"] {
            let settings = Settings {
                save_dir: save_dir.to_string(),
                ..Settings::default()
            };

            assert_eq!(
                validate(&settings),
                Err("The save folder must be an absolute path".to_string())
            );
        }
    }

    #[test]
    fn save_atomically_replaces_existing_settings() {
        let path = temporary_settings_path("atomic-save");
        fs::write(&path, b"old contents").expect("old settings should be written");
        let settings = Settings {
            codec: Codec::Lossless,
            save_dir: env::temp_dir().to_string_lossy().into_owned(),
            ..Settings::default()
        };

        save(&path, &settings).expect("settings should be saved");

        assert_eq!(load(&path), settings);
        let mut temporary_path = path.as_os_str().to_os_string();
        temporary_path.push(".tmp");
        assert!(!PathBuf::from(temporary_path).exists());
        fs::remove_file(path).expect("test settings should be removed");
    }
}
