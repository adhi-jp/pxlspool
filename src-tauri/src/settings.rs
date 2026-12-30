use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tauri::{AppHandle, State};

use crate::hotkey::{self, HotkeyState, PluginRegistrar};
use crate::i18n::LanguagePreference;
use crate::ipc_protocol::{AUDIO_BITRATES_KBPS, VIDEO_BITRATE_KBPS};
use crate::update::Updates;

// Defined in the protocol module in order to use the same types as the CLI overrides.
pub use crate::ipc_protocol::{Audio, Codec, Preset, Quality};

pub const HOTKEY: &str = "Ctrl+Shift+F9";
pub(crate) const SETTINGS_FILE_NAME: &str = "settings.json";
// Default AAC bitrate for H.264 and HEVC recordings.
pub(crate) const AAC_BITRATE_KBPS: u32 = 192;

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
    #[serde(default)]
    pub with_input_log: bool,
    #[serde(default = "default_true")]
    pub minimize_on_start: bool,
    // Only the GUI record button waits. Hotkeys and IPC start immediately.
    #[serde(default)]
    pub start_countdown: bool,
    // Windows only. Linux has no tray to store the window in and ignores it.
    #[serde(default)]
    pub minimize_to_tray: bool,
    #[serde(default = "default_true")]
    pub hotkey_enabled: bool,
    #[serde(default = "default_hotkey")]
    pub hotkey: String,
    #[serde(default)]
    pub(crate) language: LanguagePreference,
    #[serde(default = "default_true")]
    pub auto_update: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_bitrate_kbps: Option<u32>,
    // The AAC bitrate override applies to one recording and never reaches settings.json or the GUI.
    #[serde(skip)]
    pub(crate) audio_bitrate_kbps: Option<u32>,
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
            with_input_log: false,
            minimize_on_start: default_true(),
            start_countdown: false,
            minimize_to_tray: false,
            hotkey_enabled: default_true(),
            hotkey: default_hotkey(),
            language: LanguagePreference::System,
            auto_update: default_true(),
            video_bitrate_kbps: None,
            audio_bitrate_kbps: None,
        }
    }
}

// Setting overrides used for one recording only. Fields that are None use the saved settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecordingOverrides {
    pub codec: Option<Codec>,
    pub preset: Option<Quality>,
    pub fps: Option<u32>,
    pub with_audio: Option<Audio>,
    pub with_cursor: Option<bool>,
    pub with_input_log: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct RecordingTargets {
    codec: Codec,
    fps: u32,
    video_bitrate_kbps: Option<u32>,
    with_audio: bool,
    audio_bitrate_kbps: Option<u32>,
    with_cursor: bool,
    with_input_log: bool,
}

impl Settings {
    // Returns a copy with the overrides applied. The saved settings (settings.json) are not changed.
    pub fn with_overrides(&self, overrides: &RecordingOverrides) -> Result<Self, String> {
        let mut settings = self.clone();
        if let Some(codec) = overrides.codec {
            settings.codec = codec;
        }
        match overrides.preset {
            Some(Quality::Preset(preset)) => {
                settings.preset = preset;
                settings.video_bitrate_kbps = None;
            }
            // Checked here too, because a request may come from a client other than this CLI.
            Some(Quality::VideoBitrate { video_bitrate_kbps }) => {
                if !VIDEO_BITRATE_KBPS.contains(&video_bitrate_kbps) {
                    return Err(format!(
                        "The explicit video bitrate must be from {} to {} kbps",
                        VIDEO_BITRATE_KBPS.start(),
                        VIDEO_BITRATE_KBPS.end()
                    ));
                }
                // The codec override has already been applied, so a saved lossless codec counts.
                if settings.codec == Codec::Lossless {
                    return Err(
                        "The explicit video bitrate applies only to h264 and hevc, not to lossless"
                            .to_string(),
                    );
                }
                settings.video_bitrate_kbps = Some(video_bitrate_kbps);
            }
            None => {}
        }
        if let Some(fps) = overrides.fps {
            settings.fps = fps;
        }
        match overrides.with_audio {
            Some(Audio::Enabled(enabled)) => settings.with_audio = enabled,
            Some(Audio::Bitrate { audio_bitrate_kbps }) => {
                if !AUDIO_BITRATES_KBPS.contains(&audio_bitrate_kbps) {
                    return Err("The audio bitrate must be 96, 128, 160 or 192 kbps".to_string());
                }
                if settings.codec == Codec::Lossless {
                    return Err("The audio bitrate cannot be used with the lossless codec".to_string());
                }
                settings.with_audio = true;
                settings.audio_bitrate_kbps = Some(audio_bitrate_kbps);
            }
            None => {}
        }
        if let Some(with_cursor) = overrides.with_cursor {
            settings.with_cursor = with_cursor;
        }
        if let Some(enabled) = overrides.with_input_log {
            settings.with_input_log = enabled;
        }
        validate_fps(settings.fps)?;
        Ok(settings)
    }

    // H.264 and HEVC use the custom bitrate when set, otherwise the preset's bitrate in bit/s.
    pub fn video_bitrate(&self) -> u32 {
        match self.video_bitrate_kbps {
            Some(kbps) => kbps * 1000,
            None => self.codec.bitrate(self.preset),
        }
    }

    // The target AAC bitrate in bit/s when recording audio with H.264 or HEVC.
    pub(crate) fn audio_bitrate(&self) -> u32 {
        self.audio_bitrate_kbps.unwrap_or(AAC_BITRATE_KBPS) * 1000
    }

    pub(crate) fn recording_targets(&self) -> RecordingTargets {
        let lossy = self.codec != Codec::Lossless;
        RecordingTargets {
            codec: self.codec,
            fps: self.fps,
            video_bitrate_kbps: lossy.then(|| self.video_bitrate() / 1000),
            with_audio: self.with_audio,
            audio_bitrate_kbps: (lossy && self.with_audio).then(|| self.audio_bitrate() / 1000),
            with_cursor: self.with_cursor,
            with_input_log: self.with_input_log,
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
    keep_original: Mutex<bool>,
}

impl SettingsState {
    pub fn new(path: PathBuf) -> Self {
        Self::with_reader(path, crate::identifier_migration::read_settings)
    }

    fn with_reader(path: PathBuf, mut read: impl FnMut(&Path) -> io::Result<Vec<u8>>) -> Self {
        let loaded = load_from(|| read(&path));
        let keep_original = matches!(loaded, Err(LoadError::Unreadable));
        Self {
            path,
            settings: Mutex::new(loaded.unwrap_or_default()),
            keep_original: Mutex::new(keep_original),
        }
    }

    pub fn get(&self) -> Settings {
        self.lock().clone()
    }

    pub(crate) fn persist(&self, settings: &Settings) -> Result<(), String> {
        let mut keep_original = self.keep_original.lock()
            .unwrap_or_else(|error| error.into_inner());
        save_settings(&self.path, settings, *keep_original)?;
        *keep_original = false;
        Ok(())
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Settings> {
        match self.settings.lock() {
            Ok(settings) => settings,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum LoadError {
    Missing,
    Unreadable,
}

pub fn load(path: &Path) -> Settings {
    load_from(|| crate::identifier_migration::read_settings(path)).unwrap_or_default()
}

fn load_from(mut read: impl FnMut() -> io::Result<Vec<u8>>) -> Result<Settings, LoadError> {
    let mut retries = 4;
    let contents = loop {
        match read() {
            Ok(contents) => break contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(LoadError::Missing),
            Err(_) if retries == 0 => return Err(LoadError::Unreadable),
            // An editor or another process may only be holding the file briefly.
            Err(_) => {
                retries -= 1;
                thread::sleep(Duration::from_millis(100));
            }
        }
    };
    let fields = serde_json::from_slice(&contents).map_err(|_| LoadError::Unreadable)?;
    let mut settings = settings_from(fields);
    if !matches!(settings.fps, 30 | 60) {
        settings.fps = default_fps();
    }
    settings.video_bitrate_kbps = settings
        .video_bitrate_kbps
        .filter(|kbps| VIDEO_BITRATE_KBPS.contains(kbps));
    if hotkey::parse(&settings.hotkey).is_err() {
        settings.hotkey = default_hotkey();
    }
    Ok(settings)
}

// Before setup has installed SettingsState.
pub(crate) fn auto_update_at_launch(identifier: &str) -> bool {
    dirs::config_dir()
        .is_none_or(|dir| load(&dir.join(identifier).join(SETTINGS_FILE_NAME)).auto_update)
}

// A value of a wrong type loses only its own field.
fn settings_from(fields: Map<String, Value>) -> Settings {
    let mut settings = Settings::default();
    let mut accepted = Map::new();
    for (name, value) in fields {
        accepted.insert(name.clone(), value);
        match Settings::deserialize(&accepted) {
            Ok(read) => settings = read,
            Err(_) => {
                accepted.remove(&name);
            }
        }
    }
    settings
}

fn save_settings(path: &Path, settings: &Settings, keep_original: bool) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create the settings folder: {error}"))?;
    }
    let convert_error = |error| format!("Could not convert the settings to JSON: {error}");
    let save_error = |error| format!("Could not save the settings: {error}");
    let original = match fs::read(path) {
        Ok(contents) => Some(Ok(contents)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => Some(Err(())),
    };
    let old: Option<Map<String, Value>> = match &original {
        Some(Ok(contents)) => serde_json::from_slice(contents).ok(),
        _ => None,
    };
    let backup = original.filter(|_| keep_original || old.is_none());
    // A newer version may have written fields that this one does not know. Keep them for it.
    let mut fields = old.unwrap_or_default();
    // This field is left out when it is unset.
    fields.remove("video_bitrate_kbps");
    let known: Map<String, Value> = serde_json::to_value(settings)
        .and_then(serde_json::from_value)
        .map_err(convert_error)?;
    fields.extend(known);
    let contents = serde_json::to_vec_pretty(&fields).map_err(convert_error)?;
    // Copy a readable original before replacing it. If it cannot be read,
    // move it aside only after writing the new settings successfully.
    if let Some(Ok(original)) = &backup {
        replace_file(&broken_path(path), original, false).map_err(save_error)?;
    }
    replace_file(path, &contents, matches!(backup, Some(Err(())))).map_err(save_error)
}

fn replace_file(path: &Path, contents: &[u8], move_original: bool) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // A previous save may have left a temporary file behind. Only clean up our own.
    let mut temporary = path.with_added_extension("tmp");
    let mut file = match options.open(&temporary) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            temporary = temporary.with_added_extension(std::process::id().to_string());
            options.open(&temporary)?
        }
        result => result?,
    };
    let written = file.write_all(contents);
    drop(file);
    let publish = || {
        written?;
        if move_original {
            fs::rename(path, broken_path(path))?;
        }
        fs::rename(&temporary, path)
    };
    publish().inspect_err(|_| {
        let _ = fs::remove_file(&temporary);
    })
}

fn broken_path(path: &Path) -> PathBuf {
    let mut broken = path.as_os_str().to_os_string();
    broken.push(".broken");
    PathBuf::from(broken)
}

#[tauri::command(async)]
pub fn get_settings(state: State<'_, SettingsState>) -> Settings {
    state.get()
}

#[tauri::command(async)]
pub fn update_settings(
    mut settings: Settings,
    app: AppHandle,
    state: State<'_, SettingsState>,
    hotkeys: State<'_, HotkeyState>,
    updates: State<'_, Updates>,
) -> Result<hotkey::Status, hotkey::CommandError> {
    let mut lifecycle = hotkeys.lock();
    let mut stored = state.lock();
    settings.hotkey.clone_from(&stored.hotkey);
    let auto_update = stored.auto_update;
    let result = validate(&settings).and_then(|()| {
        lifecycle.update_settings(&mut stored, settings, &mut PluginRegistrar(&app), |settings| {
            state.persist(settings)
        })
    });
    if result.is_ok() && stored.auto_update != auto_update {
        updates.setting_changed();
    }
    lifecycle.command_result(&stored, result)
}

fn validate(settings: &Settings) -> Result<(), String> {
    validate_fps(settings.fps)?;
    if settings
        .video_bitrate_kbps
        .is_some_and(|kbps| !VIDEO_BITRATE_KBPS.contains(&kbps))
    {
        return Err("The video bitrate must be from 500 to 200000 kbps".to_string());
    }
    if settings.save_dir.trim().is_empty() || !Path::new(&settings.save_dir).is_absolute() {
        return Err("The save folder must be an absolute path".to_string());
    }
    hotkey::parse(&settings.hotkey)?;
    Ok(())
}

fn validate_fps(fps: u32) -> Result<(), String> {
    if matches!(fps, 30 | 60) {
        Ok(())
    } else {
        Err("The frame rate must be 30 or 60".to_string())
    }
}

fn default_hotkey() -> String {
    HOTKEY.to_string()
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

#[cfg(windows)]
fn default_save_dir() -> String {
    dirs::video_dir()
        .unwrap_or_else(|| {
            env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join("Videos")
        })
        .join("pxlspool")
        .to_string_lossy()
        .into_owned()
}

#[cfg(target_os = "linux")]
fn default_save_dir() -> String {
    dirs::video_dir()
        .or_else(|| dirs::home_dir().map(|dir| dir.join("Videos")))
        .unwrap_or_else(env::temp_dir)
        .join("pxlspool")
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

    fn save(path: &Path, settings: &Settings) -> Result<(), String> {
        save_settings(path, settings, false)
    }

    fn temporary_settings_path(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after the Unix epoch")
            .as_nanos();
        env::temp_dir().join(format!(
            "pxlspool-{label}-{}-{unique}.json",
            std::process::id()
        ))
    }

    #[test]
    fn settings_serialize_round_trip() {
        let mut settings = Settings {
            codec: Codec::Hevc,
            preset: Preset::High,
            fps: 30,
            save_dir: r"C:\Recordings".to_string(),
            with_audio: false,
            with_cursor: false,
            with_input_log: true,
            minimize_on_start: false,
            start_countdown: true,
            minimize_to_tray: true,
            hotkey_enabled: false,
            hotkey: "Ctrl+Alt+R".to_string(),
            language: LanguagePreference::System,
            auto_update: false,
            video_bitrate_kbps: None,
            audio_bitrate_kbps: None,
        };

        for (language, code) in [
            (LanguagePreference::System, "system"),
            (LanguagePreference::En, "en"),
            (LanguagePreference::Ja, "ja"),
        ] {
            settings.language = language;
            let json = serde_json::to_string(&settings).expect("settings should serialize");
            let contents: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(contents["language"].as_str(), Some(code));
            let restored: Settings =
                serde_json::from_str(&json).expect("settings should deserialize");

            assert_eq!(restored, settings);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn default_save_directory_uses_a_native_absolute_path() {
        let settings = Settings::default();
        let path = Path::new(&settings.save_dir);
        assert!(path.is_absolute(), "{path:?}");
        assert!(path.ends_with("pxlspool"), "{path:?}");
        let base = dirs::video_dir().or_else(|| dirs::home_dir().map(|dir| dir.join("Videos")));
        if let Some(base) = base {
            assert_eq!(path, base.join("pxlspool"));
        }
        assert!(validate(&settings).is_ok());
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
        assert!(!defaults.with_input_log);
        assert!(!settings.with_input_log);
        assert_eq!(settings.minimize_on_start, defaults.minimize_on_start);
        assert!(!settings.start_countdown);
        assert!(!defaults.minimize_to_tray);
        assert!(!settings.minimize_to_tray);
        assert_eq!(settings.hotkey_enabled, defaults.hotkey_enabled);
        assert_eq!(settings.hotkey, defaults.hotkey);
        assert_eq!(settings.language, LanguagePreference::System);
        assert!(settings.auto_update);
    }

    #[test]
    fn old_settings_file_keeps_values_and_defaults_hotkey() {
        let path = temporary_settings_path("old-hotkey");
        fs::write(
            &path,
            br#"{"codec":"hevc","preset":"high","fps":30,"save_dir":"C:\\Recordings","with_audio":false,"with_cursor":false,"minimize_on_start":false,"hotkey_enabled":false}"#,
        )
        .expect("old settings should be written");

        assert_eq!(
            load(&path),
            Settings {
                codec: Codec::Hevc,
                preset: Preset::High,
                fps: 30,
                save_dir: r"C:\Recordings".to_string(),
                with_audio: false,
                with_cursor: false,
                with_input_log: false,
                minimize_on_start: false,
                start_countdown: false,
                minimize_to_tray: false,
                hotkey_enabled: false,
                hotkey: HOTKEY.to_string(),
                language: LanguagePreference::System,
                auto_update: true,
                video_bitrate_kbps: None,
                audio_bitrate_kbps: None,
            }
        );
        fs::remove_file(path).expect("test settings should be removed");
    }

    #[test]
    fn load_defaults_invalid_language_without_resetting_other_fields() {
        let path = temporary_settings_path("invalid-language");
        let expected = Settings {
            codec: Codec::Hevc,
            preset: Preset::High,
            fps: 30,
            save_dir: r"C:\Recordings".to_string(),
            with_audio: false,
            with_cursor: false,
            with_input_log: false,
            minimize_on_start: false,
            start_countdown: false,
            minimize_to_tray: false,
            hotkey_enabled: false,
            hotkey: "Ctrl+Alt+R".to_string(),
            language: LanguagePreference::System,
            auto_update: false,
            video_bitrate_kbps: None,
            audio_bitrate_kbps: None,
        };
        for invalid in [
            serde_json::json!("fr"),
            serde_json::json!(null),
            serde_json::json!(42),
            serde_json::json!(true),
            serde_json::json!(["ja"]),
            serde_json::json!({"value": "ja"}),
        ] {
            let mut json = serde_json::to_value(&expected).unwrap();
            json["language"] = invalid;
            fs::write(&path, serde_json::to_vec(&json).unwrap())
                .expect("test settings should be written");

            assert_eq!(load(&path), expected, "language = {}", json["language"]);
        }
        fs::remove_file(path).expect("test settings should be removed");
    }

    #[test]
    fn a_value_of_a_wrong_type_resets_only_its_own_field() {
        let path = temporary_settings_path("wrong-type");
        let saved = Settings {
            codec: Codec::Hevc,
            preset: Preset::High,
            fps: 30,
            save_dir: r"C:\Recordings".to_string(),
            with_audio: false,
            with_cursor: false,
            with_input_log: true,
            minimize_on_start: false,
            start_countdown: true,
            minimize_to_tray: true,
            hotkey_enabled: false,
            hotkey: "Ctrl+Alt+R".to_string(),
            language: LanguagePreference::Ja,
            auto_update: false,
            video_bitrate_kbps: Some(12_000),
            audio_bitrate_kbps: None,
        };
        let json = serde_json::to_value(&saved).unwrap();
        let defaults = serde_json::to_value(Settings::default()).unwrap();
        for name in json.as_object().unwrap().keys() {
            let mut broken = json.clone();
            broken[name] = serde_json::json!({ "unexpected": [] });
            fs::write(&path, serde_json::to_vec(&broken).unwrap()).unwrap();
            let mut expected = json.clone();
            match defaults.get(name) {
                Some(value) => expected[name] = value.clone(),
                None => drop(expected.as_object_mut().unwrap().remove(name)),
            }
            assert_eq!(serde_json::to_value(load(&path)).unwrap(), expected, "{name}");
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn the_first_save_keeps_one_copy_of_an_unreadable_file() {
        let path = temporary_settings_path("unreadable");
        for contents in ["{\"fps\":30,", "first line"] {
            fs::write(&path, contents).unwrap();
            assert_eq!(load(&path), Settings::default());
            assert_eq!(fs::read_to_string(&path).unwrap(), contents);

            for fps in [30, 60] {
                let settings = Settings { fps, ..Settings::default() };
                save(&path, &settings).unwrap();
                assert_eq!(load(&path), settings);
                assert_eq!(fs::read_to_string(broken_path(&path)).unwrap(), contents);
            }
        }
        fs::remove_file(broken_path(&path)).unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn load_retries_a_read_error_but_not_missing_or_malformed_settings() {
        let mut reads = 0;
        let loaded = load_from(|| {
            reads += 1;
            if reads < 3 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(br#"{"with_audio":false}"#.to_vec())
        });
        assert!(!loaded.unwrap().with_audio);
        assert_eq!(reads, 3);

        for (read, expected) in [
            (Err(io::ErrorKind::NotFound), LoadError::Missing),
            (Ok(b"{".as_slice()), LoadError::Unreadable),
        ] {
            let mut reads = 0;
            let loaded = load_from(|| {
                reads += 1;
                read.map(|bytes| bytes.to_vec()).map_err(io::Error::from)
            });
            assert_eq!(loaded, Err(expected));
            assert_eq!(reads, 1);
        }
    }

    #[test]
    fn the_first_save_backs_up_settings_that_could_not_be_read_at_launch() {
        let path = temporary_settings_path("failed-read-at-launch");
        let original = b"{ \"fps\": 30, \"with_audio\": false }\n";
        fs::write(&path, original).unwrap();
        let state = SettingsState::with_reader(path.clone(), |_| {
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert_eq!(state.get(), Settings::default());

        let backup = broken_path(&path);
        let mut settings = Settings { with_cursor: false, ..state.get() };
        state.persist(&settings).unwrap();
        assert_eq!(fs::read(&backup).unwrap(), original);
        assert_eq!(load(&path), settings);

        settings.fps = 30;
        state.persist(&settings).unwrap();
        assert_eq!(fs::read(&backup).unwrap(), original);
        assert_eq!(load(&path), settings);
        fs::remove_file(backup).unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn the_first_save_does_not_back_up_missing_settings() {
        let path = temporary_settings_path("missing-at-launch");
        let state = SettingsState::new(path.clone());
        assert_eq!(state.get(), Settings::default());

        // A valid file created after launch does not need a backup either.
        fs::write(&path, br#"{"with_audio":false}"#).unwrap();
        let settings = Settings { fps: 30, ..state.get() };
        state.persist(&settings).unwrap();
        assert!(!broken_path(&path).exists());
        assert_eq!(load(&path), settings);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_failed_backup_leaves_the_original_settings_in_place() {
        let path = temporary_settings_path("failed-backup");
        fs::write(&path, b"{").unwrap();
        let state = SettingsState::new(path.clone());
        let original = br#"{"with_audio":false}"#;
        fs::write(&path, original).unwrap();
        let backup = broken_path(&path);
        fs::create_dir(&backup).unwrap();

        let settings = Settings { fps: 30, ..state.get() };
        assert!(state.persist(&settings).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);

        fs::remove_dir(&backup).unwrap();
        state.persist(&settings).unwrap();
        assert_eq!(fs::read(&backup).unwrap(), original);
        assert_eq!(load(&path), settings);
        fs::remove_file(backup).unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn settings_that_cannot_be_read_at_the_save_are_moved_aside() {
        let path = temporary_settings_path("unreadable-at-save");
        // A directory stands in for a file that cannot be read.
        fs::create_dir(&path).unwrap();
        let settings = Settings { fps: 30, ..Settings::default() };
        save(&path, &settings).unwrap();
        assert!(broken_path(&path).is_dir());
        assert_eq!(load(&path), settings);
        fs::remove_dir(broken_path(&path)).unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn save_keeps_the_fields_of_a_newer_version() {
        let path = temporary_settings_path("newer-version");
        let newer = serde_json::json!({
            "fps": 30, "video_bitrate_kbps": 12_000, "added_later": { "mode": "new" },
        });
        fs::write(&path, serde_json::to_vec(&newer).unwrap()).unwrap();
        let settings = Settings { fps: 60, video_bitrate_kbps: None, ..load(&path) };
        save(&path, &settings).unwrap();

        let mut expected = serde_json::to_value(&settings).unwrap();
        expected["added_later"] = newer["added_later"].clone();
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved, expected);
        assert_eq!(load(&path), settings);
        assert!(!broken_path(&path).exists());
        fs::remove_file(path).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn default_save_directory_follows_the_videos_folder() {
        let videos = dirs::video_dir().expect("Windows should know the Videos folder");
        assert_eq!(Path::new(&default_save_dir()), videos.join("pxlspool"));
    }

    #[test]
    fn validate_hotkey_boundaries() {
        for hotkey in [
            "Ctrl+Alt+R", "Super+Shift+S", "F1", "F5", "F12", "F13", "F24", "PageUp", "PageDown",
            "Home", "End", "Insert", "Delete", "ArrowRight", "Pause", "MediaPlayPause",
        ] {
            let settings = Settings {
                hotkey: hotkey.to_string(),
                save_dir: env::temp_dir().to_string_lossy().into_owned(),
                ..Settings::default()
            };
            assert!(validate(&settings).is_ok(), "{hotkey}");
        }
        for hotkey in [
            "F25", "R", "KeyR", "Digit5", "Space", "Numpad1", "Equal", "Enter", "NumLock",
            "CapsLock", "Tab", "Escape", "Ctrl+", "garbage",
        ] {
            let settings = Settings {
                hotkey: hotkey.to_string(),
                save_dir: env::temp_dir().to_string_lossy().into_owned(),
                ..Settings::default()
            };
            assert!(validate(&settings).is_err(), "{hotkey}");
        }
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
    fn load_keeps_single_key_hotkeys() {
        let path = temporary_settings_path("single-key");
        for hotkey in ["F5", "PageDown", "Home"] {
            let settings = Settings { hotkey: hotkey.to_string(), ..Settings::default() };
            save(&path, &settings).unwrap();
            let restored = load(&path);
            fs::remove_file(&path).unwrap();
            assert_eq!(restored.hotkey, hotkey);
        }
    }

    #[test]
    fn load_sanitizes_invalid_hotkey_without_resetting_other_fields() {
        for hotkey in ["garbage", "Win+Shift+R", "F25"] {
            let path = temporary_settings_path("invalid-hotkey");
            let mut expected = Settings {
                codec: Codec::Hevc,
                preset: Preset::High,
                fps: 30,
                save_dir: r"C:\Recordings".to_string(),
                with_audio: false,
                with_cursor: false,
                with_input_log: false,
                minimize_on_start: false,
                start_countdown: false,
                minimize_to_tray: false,
                hotkey_enabled: false,
                hotkey: hotkey.to_string(),
                language: LanguagePreference::En,
                auto_update: false,
                video_bitrate_kbps: None,
                audio_bitrate_kbps: None,
            };
            fs::write(&path, serde_json::to_vec(&expected).unwrap())
                .expect("test settings should be written");
            expected.hotkey = default_hotkey();

            assert_eq!(load(&path), expected);
            fs::remove_file(path).expect("test settings should be removed");
        }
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
    fn overrides_replace_only_the_given_fields_and_reject_other_frame_rates() {
        let saved = Settings {
            codec: Codec::H264,
            preset: Preset::Standard,
            fps: 60,
            save_dir: r"C:\Recordings".to_string(),
            with_audio: true,
            with_cursor: true,
            with_input_log: false,
            minimize_on_start: false,
            start_countdown: false,
            minimize_to_tray: false,
            hotkey_enabled: false,
            hotkey: "Ctrl+Alt+R".to_string(),
            language: LanguagePreference::Ja,
            auto_update: false,
            video_bitrate_kbps: None,
            audio_bitrate_kbps: None,
        };
        let cases = [
            (RecordingOverrides::default(), saved.clone()),
            (
                RecordingOverrides {
                    with_input_log: Some(true),
                    ..RecordingOverrides::default()
                },
                Settings {
                    with_input_log: true,
                    ..saved.clone()
                },
            ),
            (
                RecordingOverrides {
                    codec: Some(Codec::Lossless),
                    ..RecordingOverrides::default()
                },
                Settings {
                    codec: Codec::Lossless,
                    ..saved.clone()
                },
            ),
            (
                RecordingOverrides {
                    preset: Some(Quality::Preset(Preset::High)),
                    ..RecordingOverrides::default()
                },
                Settings {
                    preset: Preset::High,
                    ..saved.clone()
                },
            ),
            (
                RecordingOverrides {
                    fps: Some(30),
                    ..RecordingOverrides::default()
                },
                Settings {
                    fps: 30,
                    ..saved.clone()
                },
            ),
            (
                RecordingOverrides {
                    with_audio: Some(Audio::Enabled(false)),
                    ..RecordingOverrides::default()
                },
                Settings {
                    with_audio: false,
                    ..saved.clone()
                },
            ),
            (
                RecordingOverrides {
                    with_cursor: Some(false),
                    ..RecordingOverrides::default()
                },
                Settings {
                    with_cursor: false,
                    ..saved.clone()
                },
            ),
        ];
        for (overrides, expected) in cases {
            assert_eq!(saved.with_overrides(&overrides), Ok(expected), "{overrides:?}");
        }

        let rejected = RecordingOverrides {
            fps: Some(24),
            ..RecordingOverrides::default()
        };
        assert_eq!(
            saved.with_overrides(&rejected),
            Err("The frame rate must be 30 or 60".to_string())
        );
    }

    #[test]
    fn recording_targets_report_resolved_bitrates_and_capture_options() {
        let saved = Settings {
            codec: Codec::Hevc,
            fps: 30,
            preset: Preset::Low,
            with_audio: false,
            with_cursor: false,
            with_input_log: true,
            ..Settings::default()
        };
        for (audio, kbps) in [
            (Audio::Enabled(true), 192),
            (Audio::Bitrate { audio_bitrate_kbps: 128 }, 128),
        ] {
            let recording = saved
                .with_overrides(&RecordingOverrides {
                    codec: Some(Codec::H264),
                    fps: Some(60),
                    preset: Some(Quality::VideoBitrate { video_bitrate_kbps: 4000 }),
                    with_audio: Some(audio),
                    with_cursor: Some(true),
                    with_input_log: Some(false),
                })
                .unwrap();
            assert_eq!(
                serde_json::to_value(recording.recording_targets()).unwrap(),
                serde_json::json!({
                    "codec": "h264", "fps": 60, "video_bitrate_kbps": 4000,
                    "with_audio": true, "audio_bitrate_kbps": kbps,
                    "with_cursor": true, "with_input_log": false
                })
            );
        }
        assert_eq!(
            serde_json::to_value(saved.recording_targets()).unwrap(),
            serde_json::json!({
                "codec": "hevc", "fps": 30, "video_bitrate_kbps": 5000,
                "with_audio": false, "audio_bitrate_kbps": null,
                "with_cursor": false, "with_input_log": true
            })
        );
        for with_audio in [true, false] {
            let lossless = saved
                .with_overrides(&RecordingOverrides {
                    codec: Some(Codec::Lossless),
                    with_audio: Some(Audio::Enabled(with_audio)),
                    ..RecordingOverrides::default()
                })
                .unwrap();
            assert_eq!(
                serde_json::to_value(lossless.recording_targets()).unwrap(),
                serde_json::json!({
                    "codec": "lossless", "fps": 30, "video_bitrate_kbps": null,
                    "with_audio": with_audio, "audio_bitrate_kbps": null,
                    "with_cursor": false, "with_input_log": true
                })
            );
        }
    }

    #[test]
    fn an_audio_bitrate_enables_audio_for_one_recording_and_is_never_saved() {
        for codec in [Codec::H264, Codec::Hevc] {
            for with_audio in [true, false] {
                let saved = Settings { codec, with_audio, ..Settings::default() };
                let recording = |audio| {
                    saved
                        .with_overrides(&RecordingOverrides {
                            with_audio: Some(audio),
                            ..RecordingOverrides::default()
                        })
                        .unwrap()
                };
                for enabled in [true, false] {
                    let switched = recording(Audio::Enabled(enabled));
                    assert_eq!(switched.with_audio, enabled);
                    assert_eq!(switched.audio_bitrate(), 192_000);
                }
                let without_bitrate = recording(Audio::Enabled(true));
                for audio_bitrate_kbps in [96, 128, 160, 192] {
                    let explicit = recording(Audio::Bitrate { audio_bitrate_kbps });
                    assert!(explicit.with_audio);
                    assert_eq!(explicit.audio_bitrate(), audio_bitrate_kbps * 1000);
                    assert_eq!(
                        serde_json::to_string(&explicit).unwrap(),
                        serde_json::to_string(&without_bitrate).unwrap()
                    );
                }
                assert_eq!(saved.with_audio, with_audio);
                assert_eq!(saved.audio_bitrate_kbps, None);
            }
        }
        let loaded: Settings = serde_json::from_str(r#"{"audio_bitrate_kbps":128}"#).unwrap();
        assert_eq!(loaded.audio_bitrate(), 192_000);
    }

    #[test]
    fn audio_bitrate_checks_the_value_then_the_codec_after_overrides() {
        let explicit = |audio_bitrate_kbps, codec| RecordingOverrides {
            codec,
            with_audio: Some(Audio::Bitrate { audio_bitrate_kbps }),
            ..RecordingOverrides::default()
        };
        let saved = Settings::default();
        let lossless = Settings { codec: Codec::Lossless, ..Settings::default() };
        let invalid = Err("The audio bitrate must be 96, 128, 160 or 192 kbps".to_string());
        for kbps in [0, 64] {
            assert_eq!(saved.with_overrides(&explicit(kbps, None)), invalid);
            assert_eq!(lossless.with_overrides(&explicit(kbps, None)), invalid);
        }
        let incompatible = Err("The audio bitrate cannot be used with the lossless codec".to_string());
        assert_eq!(saved.with_overrides(&explicit(128, Some(Codec::Lossless))), incompatible);
        assert_eq!(lossless.with_overrides(&explicit(128, None)), incompatible);
        let recording = lossless.with_overrides(&explicit(128, Some(Codec::Hevc))).unwrap();
        assert_eq!(recording.audio_bitrate(), 128_000);
    }

    #[test]
    fn custom_video_bitrate_round_trips_and_is_omitted_when_unset() {
        let path = temporary_settings_path("video-bitrate");
        let mut settings = Settings {
            preset: Preset::High,
            video_bitrate_kbps: Some(12_000),
            ..Settings::default()
        };
        save(&path, &settings).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(json["video_bitrate_kbps"], 12_000);
        assert_eq!(load(&path), settings);

        settings.video_bitrate_kbps = None;
        save(&path, &settings).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(json.get("video_bitrate_kbps").is_none());
        assert_eq!(load(&path), settings);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn invalid_video_bitrates_are_refused_on_save_and_dropped_on_load() {
        let path = temporary_settings_path("invalid-video-bitrate");
        let saved = Settings {
            codec: Codec::Hevc,
            preset: Preset::High,
            fps: 30,
            save_dir: env::temp_dir().to_string_lossy().into_owned(),
            ..Settings::default()
        };
        for kbps in [499, 500, 200_000, 200_001] {
            let settings = Settings {
                video_bitrate_kbps: Some(kbps),
                ..saved.clone()
            };
            fs::write(&path, serde_json::to_vec(&settings).unwrap()).unwrap();
            if matches!(kbps, 500 | 200_000) {
                assert_eq!(validate(&settings), Ok(()));
                assert_eq!(load(&path), settings);
            } else {
                assert_eq!(
                    validate(&settings),
                    Err("The video bitrate must be from 500 to 200000 kbps".to_string())
                );
                assert_eq!(load(&path), saved);
            }
        }
        for value in ["-1", "12.5", r#""12000""#, "4294967296"] {
            let json = format!(r#"{{"fps":30,"video_bitrate_kbps":{value}}}"#);
            fs::write(&path, json).unwrap();
            assert_eq!(load(&path), Settings { fps: 30, ..Settings::default() }, "{value}");
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_custom_video_bitrate_replaces_the_preset_unless_quality_is_overridden() {
        let explicit = |video_bitrate_kbps, codec| RecordingOverrides {
            codec,
            preset: Some(Quality::VideoBitrate { video_bitrate_kbps }),
            ..RecordingOverrides::default()
        };
        for (codec, preset, bitrate) in [
            (Codec::H264, Preset::Low, 8_000_000),
            (Codec::H264, Preset::Standard, 15_000_000),
            (Codec::H264, Preset::High, 30_000_000),
            (Codec::Hevc, Preset::Low, 5_000_000),
            (Codec::Hevc, Preset::Standard, 10_000_000),
            (Codec::Hevc, Preset::High, 20_000_000),
        ] {
            let saved = Settings {
                codec,
                preset,
                ..Settings::default()
            };
            let recording = saved.with_overrides(&RecordingOverrides::default()).unwrap();
            assert_eq!(recording.video_bitrate(), bitrate, "{codec:?} {preset:?}");
        }

        for saved_codec in [Codec::H264, Codec::Hevc, Codec::Lossless] {
            for preset in [Preset::Low, Preset::Standard, Preset::High] {
                let saved = Settings {
                    codec: saved_codec,
                    preset,
                    video_bitrate_kbps: Some(12_000),
                    ..Settings::default()
                };
                let before = saved.clone();
                let recording = saved.with_overrides(&RecordingOverrides::default()).unwrap();
                assert_eq!(recording, saved);
                let target = recording.recording_targets().video_bitrate_kbps;
                if saved_codec == Codec::Lossless {
                    assert_eq!(target, None);
                    assert!(validate(&saved).is_ok());
                } else {
                    assert_eq!(target, Some(12_000));
                    assert_eq!(recording.video_bitrate(), 12_000_000);
                    let low = saved
                        .with_overrides(&RecordingOverrides {
                            preset: Some(Quality::Preset(Preset::Low)),
                            ..RecordingOverrides::default()
                        })
                        .unwrap();
                    assert_eq!(low.preset, Preset::Low);
                    assert_eq!(low.video_bitrate_kbps, None);
                    assert_eq!(low.video_bitrate(), saved_codec.bitrate(Preset::Low));
                }
                let mut codecs = vec![Some(Codec::H264), Some(Codec::Hevc)];
                if saved_codec != Codec::Lossless {
                    codecs.push(None);
                }
                for codec in codecs {
                    let recording = saved.with_overrides(&explicit(4000, codec)).unwrap();
                    assert_eq!(recording.video_bitrate(), 4_000_000, "{saved_codec:?} {codec:?}");
                    assert_eq!(recording.codec, codec.unwrap_or(saved_codec));
                    assert_eq!(recording.preset, preset);
                    assert_eq!(recording.recording_targets().video_bitrate_kbps, Some(4000));
                }
                assert_eq!(saved, before);
            }
        }

        let saved = Settings::default();
        for (kbps, bitrate) in [(500, 500_000), (200_000, 200_000_000)] {
            let recording = saved.with_overrides(&explicit(kbps, None)).unwrap();
            assert_eq!(recording.video_bitrate(), bitrate);
        }
        let out_of_range =
            Err("The explicit video bitrate must be from 500 to 200000 kbps".to_string());
        for kbps in [0, 499, 200_001, u32::MAX] {
            assert_eq!(saved.with_overrides(&explicit(kbps, None)), out_of_range, "{kbps}");
        }

        let lossless = Err(
            "The explicit video bitrate applies only to h264 and hevc, not to lossless".to_string(),
        );
        assert_eq!(
            saved.with_overrides(&explicit(4000, Some(Codec::Lossless))),
            lossless
        );
        let saved_lossless = Settings {
            codec: Codec::Lossless,
            video_bitrate_kbps: Some(12_000),
            ..Settings::default()
        };
        assert_eq!(saved_lossless.with_overrides(&explicit(4000, None)), lossless);
        // The range is checked before the codec.
        assert_eq!(saved_lossless.with_overrides(&explicit(499, None)), out_of_range);
    }

    #[test]
    fn saving_leaves_an_existing_temporary_file_alone() {
        let path = temporary_settings_path("existing-temporary");
        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, b"previous save").unwrap();
        fs::write(&path, b"{").unwrap();
        let settings = Settings { fps: 30, ..Settings::default() };
        save(&path, &settings).unwrap();
        assert_eq!(load(&path), settings);
        assert_eq!(fs::read(broken_path(&path)).unwrap(), b"{");
        assert_eq!(fs::read(&temporary).unwrap(), b"previous save");
        fs::remove_file(temporary).unwrap();
        fs::remove_file(broken_path(&path)).unwrap();
        fs::remove_file(path).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn saving_keeps_settings_and_the_backup_private() {
        use std::os::unix::fs::PermissionsExt;
        let path = temporary_settings_path("private");
        fs::write(&path, b"{").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        save(&path, &Settings::default()).unwrap();
        for file in [broken_path(&path), path] {
            assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o077, 0);
            fs::remove_file(file).unwrap();
        }
    }

    #[test]
    fn save_atomically_replaces_existing_settings() {
        let path = temporary_settings_path("atomic-save");
        save(&path, &Settings::default()).expect("old settings should be written");
        let settings = Settings {
            codec: Codec::Lossless,
            save_dir: env::temp_dir().to_string_lossy().into_owned(),
            language: LanguagePreference::Ja,
            ..Settings::default()
        };

        save(&path, &settings).expect("settings should be saved");

        assert_eq!(load(&path), settings);
        let mut temporary_path = path.as_os_str().to_os_string();
        temporary_path.push(".tmp");
        assert!(!PathBuf::from(temporary_path).exists());
        assert!(!broken_path(&path).exists());
        fs::remove_file(path).expect("test settings should be removed");
    }
}
