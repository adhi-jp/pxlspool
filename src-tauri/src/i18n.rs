use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize};
use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;

use crate::settings::{load, SETTINGS_FILE_NAME};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum LanguagePreference {
    #[default]
    System,
    En,
    Ja,
}

impl<'de> Deserialize<'de> for LanguagePreference {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Consume any JSON value so a malformed language field cannot invalidate the other settings.
        let value = serde_json::Value::deserialize(deserializer)?;
        Ok(match value.as_str() {
            Some("en") => Self::En,
            Some("ja") => Self::Ja,
            _ => Self::System,
        })
    }
}

impl LanguagePreference {
    pub(crate) fn resolve(self, system: Locale) -> Locale {
        match self {
            Self::System => system,
            Self::En => Locale::En,
            Self::Ja => Locale::Ja,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Locale {
    En,
    Ja,
}

impl Locale {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Ja => "ja",
        }
    }

    pub(crate) fn region_title(self) -> &'static str {
        match self {
            Self::En => "Region selection",
            Self::Ja => "録画範囲の選択",
        }
    }

    pub(crate) fn other_session(self) -> &'static str {
        match self {
            Self::En => "pxlspool is running in another sign-in session",
            Self::Ja => "pxlspool は別のサインイン セッションで実行されています。",
        }
    }

    pub(crate) fn handoff_failed(self, detail: &str) -> String {
        let message = match self {
            Self::En => "Could not show the running pxlspool.",
            Self::Ja => "実行中の pxlspool を表示できませんでした。",
        };
        format!("{message}\n{detail}")
    }

    pub(crate) fn finalize_failed(self, detail: &str) -> String {
        let message = match self {
            Self::En => "Failed to finalize the recording.",
            Self::Ja => "録画ファイルを確定できませんでした。",
        };
        format!("{message}\n{detail}")
    }
}

fn locale_from_windows_ui_language(language: u16) -> Locale {
    // The primary language occupies the low ten bits of a Windows LANGID.
    const PRIMARY_LANGUAGE_MASK: u16 = 0x03ff;
    const LANG_JAPANESE: u16 = 0x11;

    if language & PRIMARY_LANGUAGE_MASK == LANG_JAPANESE {
        Locale::Ja
    } else {
        Locale::En
    }
}

pub(crate) fn windows_locale() -> Locale {
    // SAFETY: GetUserDefaultUILanguage takes no arguments and returns a LANGID by value.
    locale_from_windows_ui_language(unsafe { GetUserDefaultUILanguage() })
}

#[tauri::command]
pub fn system_locale() -> &'static str {
    windows_locale().as_str()
}

pub(crate) fn launch_locale(identifier: &str) -> Locale {
    launch_locale_from_config(dirs::config_dir().as_deref(), identifier, windows_locale())
}

fn launch_locale_from_config(config_dir: Option<&Path>, identifier: &str, system: Locale) -> Locale {
    // Match Tauri's app_config_dir before setup has installed SettingsState.
    config_dir
        .map(|dir| load(&dir.join(identifier).join(SETTINGS_FILE_NAME)).language)
        .unwrap_or_default()
        .resolve(system)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn windows_ui_language_uses_the_primary_language() {
        assert_eq!(locale_from_windows_ui_language(0x0411), Locale::Ja);
        assert_eq!(locale_from_windows_ui_language(0x0011), Locale::Ja);
        assert_eq!(locale_from_windows_ui_language(0x0409), Locale::En);
        assert_eq!(locale_from_windows_ui_language(0x040c), Locale::En);
        assert_eq!(locale_from_windows_ui_language(0), Locale::En);
    }

    #[test]
    fn language_preference_can_override_the_system_language() {
        assert_eq!(LanguagePreference::System.resolve(Locale::En), Locale::En);
        assert_eq!(LanguagePreference::System.resolve(Locale::Ja), Locale::Ja);
        assert_eq!(LanguagePreference::En.resolve(Locale::Ja), Locale::En);
        assert_eq!(LanguagePreference::Ja.resolve(Locale::En), Locale::Ja);
    }

    #[test]
    fn dialogs_localize_the_notice_and_keep_raw_details() {
        let detail = r"Access is denied. C:\Recordings\capture.mkv";
        assert_eq!(
            Locale::En.other_session(),
            "pxlspool is running in another sign-in session"
        );
        assert_eq!(
            Locale::Ja.other_session(),
            "pxlspool は別のサインイン セッションで実行されています。"
        );
        assert_eq!(
            Locale::En.handoff_failed(detail),
            format!("Could not show the running pxlspool.\n{detail}")
        );
        assert_eq!(
            Locale::Ja.handoff_failed(detail),
            format!("実行中の pxlspool を表示できませんでした。\n{detail}")
        );
        assert_eq!(
            Locale::En.finalize_failed(detail),
            format!("Failed to finalize the recording.\n{detail}")
        );
        assert_eq!(
            Locale::Ja.finalize_failed(detail),
            format!("録画ファイルを確定できませんでした。\n{detail}")
        );
    }

    #[test]
    fn launch_notices_use_the_saved_language_or_fall_back_without_writing() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after the Unix epoch")
            .as_nanos();
        let config_dir = std::env::temp_dir().join(format!(
            "pxlspool-launch-locale-{}-{unique}",
            std::process::id()
        ));
        let identifier = "test.pxlspool";
        let app_dir = config_dir.join(identifier);
        let path = app_dir.join("settings.json");
        let resolve = |system| launch_locale_from_config(Some(&config_dir), identifier, system);

        assert_eq!(
            launch_locale_from_config(None, identifier, Locale::En),
            Locale::En
        );
        assert_eq!(resolve(Locale::Ja), Locale::Ja);
        assert!(!config_dir.exists());

        fs::create_dir_all(&app_dir).expect("test config directory should be created");
        for (contents, system, expected) in [
            (br#"{"language":"ja"}"#.as_slice(), Locale::En, Locale::Ja),
            (br#"{"language":"en"}"#.as_slice(), Locale::Ja, Locale::En),
            (br#"{"fps":30}"#.as_slice(), Locale::Ja, Locale::Ja),
            (b"invalid JSON".as_slice(), Locale::Ja, Locale::Ja),
        ] {
            fs::write(&path, contents).expect("test settings should be written");
            assert_eq!(resolve(system), expected);
            assert_eq!(fs::read(&path).unwrap(), contents);
        }

        fs::remove_file(&path).expect("test settings should be removed");
        fs::create_dir(&path).expect("a directory should replace the test settings file");
        assert_eq!(resolve(Locale::Ja), Locale::Ja);
        assert!(path.is_dir());
        fs::remove_dir_all(config_dir).expect("test config directory should be removed");
    }
}
