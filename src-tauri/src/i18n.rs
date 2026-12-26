use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize};
#[cfg(windows)]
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

    #[cfg(windows)]
    pub(crate) fn other_session(self) -> &'static str {
        match self {
            Self::En => "pxlspool is running in another sign-in session",
            Self::Ja => "pxlspool は別のサインイン セッションで実行されています。",
        }
    }

    #[cfg(windows)]
    pub(crate) fn tray_show(self) -> &'static str {
        match self {
            Self::En => "Show pxlspool",
            Self::Ja => "pxlspool を表示",
        }
    }

    #[cfg(windows)]
    pub(crate) fn tray_exit(self) -> &'static str {
        match self {
            Self::En => "Exit",
            Self::Ja => "終了",
        }
    }

    pub(crate) fn handoff_failed(self, detail: &str) -> String {
        let message = match self {
            Self::En => "Could not show the running pxlspool.",
            Self::Ja => "実行中の pxlspool を表示できませんでした。",
        };
        format!("{message}\n{detail}")
    }

    pub(crate) fn incomplete_update(self) -> &'static str {
        match (self, cfg!(windows)) {
            (Self::En, true) => "A pxlspool update did not finish. Try starting pxlspool again. If that fails, run the latest pxlspool Setup again. If the problem persists, uninstall and reinstall pxlspool.",
            (Self::Ja, true) => "pxlspool の更新が完了していません。もう一度起動してください。起動できない場合は、最新版のセットアップを再実行してください。それでも直らない場合は、アンインストールしてからインストールし直してください。",
            (Self::En, false) => "A pxlspool update did not finish. Try starting pxlspool again. If it still fails, extract a fresh archive into a new folder and start pxlspool from there.",
            (Self::Ja, false) => "pxlspool の更新が完了していません。もう一度起動してください。それでも起動できない場合は、アーカイブを新しいフォルダーに展開し、そこから起動してください。",
        }
    }

    pub(crate) fn finalize_failed(self, detail: &str) -> String {
        let message = match self {
            Self::En => "Failed to finalize the recording.",
            Self::Ja => "録画ファイルを確定できませんでした。",
        };
        format!("{message}\n{detail}")
    }
}

#[cfg(windows)]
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

#[cfg(windows)]
pub(crate) fn os_locale() -> Locale {
    // SAFETY: GetUserDefaultUILanguage takes no arguments and returns a LANGID by value.
    locale_from_windows_ui_language(unsafe { GetUserDefaultUILanguage() })
}

#[cfg(target_os = "linux")]
pub(crate) fn os_locale() -> Locale {
    locale_from_environment(|name| std::env::var_os(name))
}

#[cfg(target_os = "linux")]
fn locale_from_environment(mut get: impl FnMut(&str) -> Option<std::ffi::OsString>) -> Locale {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(&mut get)
        .find(|value| !value.is_empty());
    let language = locale
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
        .and_then(|locale| locale.split(['_', '-', '.', '@']).next());
    if language.is_some_and(|language| language.eq_ignore_ascii_case("ja")) {
        Locale::Ja
    } else {
        Locale::En
    }
}

#[tauri::command]
pub fn system_locale() -> &'static str {
    os_locale().as_str()
}

pub(crate) fn launch_locale(identifier: &str) -> Locale {
    launch_locale_from_config(dirs::config_dir().as_deref(), identifier, os_locale())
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

    #[cfg(windows)]
    #[test]
    fn windows_ui_language_uses_the_primary_language() {
        assert_eq!(locale_from_windows_ui_language(0x0411), Locale::Ja);
        assert_eq!(locale_from_windows_ui_language(0x0011), Locale::Ja);
        assert_eq!(locale_from_windows_ui_language(0x0409), Locale::En);
        assert_eq!(locale_from_windows_ui_language(0x040c), Locale::En);
        assert_eq!(locale_from_windows_ui_language(0), Locale::En);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_locale_respects_posix_message_locale_precedence() {
        let resolve = |lc_all: Option<&str>, lc_messages: Option<&str>, lang: Option<&str>| {
            locale_from_environment(|name| {
                match name {
                    "LC_ALL" => lc_all,
                    "LC_MESSAGES" => lc_messages,
                    "LANG" => lang,
                    _ => unreachable!(),
                }
                .map(std::ffi::OsString::from)
            })
        };
        assert_eq!(resolve(Some("C"), Some("ja_JP"), Some("ja")), Locale::En);
        assert_eq!(resolve(Some(""), Some("ja_JP.UTF-8"), Some("en")), Locale::Ja);
        assert_eq!(resolve(None, Some("en_US.UTF-8"), Some("ja")), Locale::En);
        assert_eq!(resolve(None, None, Some("ja-JP")), Locale::Ja);
        assert_eq!(resolve(None, None, Some("ja@modifier")), Locale::Ja);
        assert_eq!(resolve(None, None, Some("japanese")), Locale::En);
        assert_eq!(resolve(None, None, None), Locale::En);
    }

    #[test]
    fn language_preference_can_override_the_system_language() {
        assert_eq!(LanguagePreference::System.resolve(Locale::En), Locale::En);
        assert_eq!(LanguagePreference::System.resolve(Locale::Ja), Locale::Ja);
        assert_eq!(LanguagePreference::En.resolve(Locale::Ja), Locale::En);
        assert_eq!(LanguagePreference::Ja.resolve(Locale::En), Locale::Ja);
    }

    #[cfg(windows)]
    #[test]
    fn tray_menu_follows_the_language() {
        assert_eq!(Locale::En.tray_show(), "Show pxlspool");
        assert_eq!(Locale::Ja.tray_show(), "pxlspool を表示");
        assert_eq!(Locale::En.tray_exit(), "Exit");
        assert_eq!(Locale::Ja.tray_exit(), "終了");
    }

    #[test]
    fn dialogs_localize_the_notice_and_keep_raw_details() {
        let detail = r"Access is denied. C:\Recordings\capture.mkv";
        #[cfg(windows)]
        {
            assert_eq!(
                Locale::En.other_session(),
                "pxlspool is running in another sign-in session"
            );
            assert_eq!(
                Locale::Ja.other_session(),
                "pxlspool は別のサインイン セッションで実行されています。"
            );
        }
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
