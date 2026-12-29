// Up to v0.3.0 the app identifier, which names the app's folders, was jp.adhi.pxlspool. This moves
// the settings to the folder of the current identifier and removes the WebView data left behind.
// Remove this module and its call on 2027-06-24 or with the 1.0.0 release, whichever comes first.

use std::fs;
use std::io;
use std::path::Path;

use crate::settings::SETTINGS_FILE_NAME;

const OLD_IDENTIFIER: &str = "jp.adhi.pxlspool";

// The update check runs before migration. Even afterwards a move and
// its fallback copy can both fail while the old file is still readable.
pub(crate) fn read_settings(path: &Path) -> io::Result<Vec<u8>> {
    match fs::read(path) {
        Err(error) if path.ends_with(SETTINGS_FILE_NAME)
            && matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
            let Some(base) = path.parent().and_then(Path::parent) else {
                return Err(error);
            };
            fs::read(base.join(OLD_IDENTIFIER).join(SETTINGS_FILE_NAME))
        }
        result => result,
    }
}

// Only what the web engine created is listed, because the user can save recordings in this folder.
#[cfg(windows)]
const WEBVIEW_ENTRIES: &[&str] = &["EBWebView"];
#[cfg(target_os = "linux")]
const WEBVIEW_ENTRIES: &[&str] = &[
    "CacheStorage",
    "WebKitCache",
    "hsts-storage.sqlite",
    "mediakeys",
    "storage",
];

pub fn run(identifier: &str) {
    if let Some(config_base) = dirs::config_dir() {
        move_settings(&config_base, identifier);
    }
    // Not tied to the move, so that a removal that failed is tried again at the next start.
    if let Some(data_base) = dirs::data_local_dir() {
        remove_webview_data(&data_base);
    }
}

fn move_settings(config_base: &Path, identifier: &str) {
    let old_dir = config_base.join(OLD_IDENTIFIER);
    let old = old_dir.join(SETTINGS_FILE_NAME);
    let new_dir = config_base.join(identifier);
    let new = new_dir.join(SETTINGS_FILE_NAME);

    // Only a definite "not there" allows the move, so that newer settings are never overwritten.
    match new.try_exists() {
        Ok(false) => {}
        Ok(true) => return,
        Err(error) => {
            log_error!("Could not check for {}: {error}", new.display());
            return;
        }
    }
    match old.try_exists() {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            log_error!("Could not check for {}: {error}", old.display());
            return;
        }
    }

    let moved = fs::create_dir_all(&new_dir).and_then(|()| {
        fs::rename(&old, &new).or_else(|_| {
            // Another program can hold the file open, or the old folder can be read-only. A copy
            // still keeps the user's choices, such as recording without sound. The old file stays.
            let temporary = new_dir.join(format!("{SETTINGS_FILE_NAME}.tmp"));
            fs::copy(&old, &temporary)?;
            fs::rename(&temporary, &new)
        })
    });
    if let Err(error) = moved {
        log_error!(
            "Could not move the settings from {}: {error}",
            old.display()
        );
        return;
    }
    // This fails for a folder that still holds something, which then stays.
    let _ = fs::remove_dir(&old_dir);
}

fn remove_webview_data(data_base: &Path) {
    let old_dir = data_base.join(OLD_IDENTIFIER);
    for name in WEBVIEW_ENTRIES {
        let path = old_dir.join(name);
        let removed = fs::symlink_metadata(&path).and_then(|metadata| {
            if metadata.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            }
        });
        match removed {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                log_error!("Could not remove {}: {error}", path.display());
            }
            _ => {}
        }
    }
    // Never recursive: this folder, and settings that were not moved, can hold the user's files.
    let _ = fs::remove_dir(&old_dir);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    const IDENTIFIER: &str = "test.pxlspool";
    const OLD_SETTINGS: &[u8] = br#"{"fps":30,"with_audio":false,"auto_update":false}"#;
    const NEW_SETTINGS: &[u8] = br#"{"fps":60}"#;

    fn temporary_base(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after the Unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("pxlspool-{label}-{}-{unique}", std::process::id()))
    }

    fn write_file(path: &Path, contents: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).expect("test folder should be created");
        fs::write(path, contents).expect("test file should be written");
    }

    fn settings_path(base: &Path, identifier: &str) -> PathBuf {
        base.join(identifier).join(SETTINGS_FILE_NAME)
    }

    #[test]
    fn old_settings_move_to_the_new_folder_and_the_empty_old_folder_is_removed() {
        for new_folder_exists in [false, true] {
            let base = temporary_base("migration-move");
            write_file(&settings_path(&base, OLD_IDENTIFIER), OLD_SETTINGS);
            if new_folder_exists {
                fs::create_dir(base.join(IDENTIFIER)).unwrap();
            }

            move_settings(&base, IDENTIFIER);

            let new = settings_path(&base, IDENTIFIER);
            assert_eq!(fs::read(new).unwrap(), OLD_SETTINGS);
            assert_eq!(fs::read_dir(base.join(IDENTIFIER)).unwrap().count(), 1);
            assert!(!base.join(OLD_IDENTIFIER).exists());
            fs::remove_dir_all(base).unwrap();
        }
    }

    #[test]
    fn an_unrelated_file_stays_in_the_old_config_folder() {
        let base = temporary_base("migration-unrelated");
        write_file(&settings_path(&base, OLD_IDENTIFIER), OLD_SETTINGS);
        let unrelated = base.join(OLD_IDENTIFIER).join("notes.txt");
        write_file(&unrelated, b"notes");

        move_settings(&base, IDENTIFIER);

        assert!(!settings_path(&base, OLD_IDENTIFIER).exists());
        assert_eq!(fs::read(unrelated).unwrap(), b"notes");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn existing_new_settings_leave_both_files_unchanged() {
        let base = temporary_base("migration-both");
        write_file(&settings_path(&base, OLD_IDENTIFIER), OLD_SETTINGS);
        write_file(&settings_path(&base, IDENTIFIER), NEW_SETTINGS);

        move_settings(&base, IDENTIFIER);

        let old = settings_path(&base, OLD_IDENTIFIER);
        let new = settings_path(&base, IDENTIFIER);
        assert_eq!(fs::read(old).unwrap(), OLD_SETTINGS);
        assert_eq!(fs::read(new).unwrap(), NEW_SETTINGS);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn nothing_is_created_when_there_is_no_old_data() {
        let base = temporary_base("migration-none");

        move_settings(&base, IDENTIFIER);
        remove_webview_data(&base);

        assert!(!base.exists());
    }

    // Makes moving the file away fail while it can still be read, until the result is dropped.
    #[cfg(windows)]
    fn refuse_moving(old: &Path) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

        fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(old)
            .unwrap()
    }

    #[cfg(target_os = "linux")]
    fn refuse_moving(old: &Path) -> impl Drop {
        use std::os::unix::fs::PermissionsExt;

        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let dir = old.parent().unwrap().to_path_buf();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        Restore(dir)
    }

    #[test]
    fn settings_that_cannot_be_moved_are_copied_and_stay_when_the_copy_fails_too() {
        for copy_fails in [false, true] {
            let base = temporary_base("migration-copy");
            let old = settings_path(&base, OLD_IDENTIFIER);
            let new = settings_path(&base, IDENTIFIER);
            write_file(&old, OLD_SETTINGS);
            if copy_fails {
                let temporary = format!("{SETTINGS_FILE_NAME}.tmp");
                fs::create_dir_all(base.join(IDENTIFIER).join(temporary)).unwrap();
            }
            let refused = refuse_moving(&old);
            assert!(fs::rename(&old, base.join("moved")).is_err());

            move_settings(&base, IDENTIFIER);

            assert_eq!(fs::read(&old).unwrap(), OLD_SETTINGS);
            if copy_fails {
                assert!(!new.exists());
            } else {
                assert_eq!(fs::read(&new).unwrap(), OLD_SETTINGS);
            }
            drop(refused);
            fs::remove_dir_all(base).unwrap();
        }
    }

    #[test]
    fn failed_migration_keeps_old_choices_until_the_first_save_to_the_new_path() {
        let base = temporary_base("migration-fallback");
        let old = settings_path(&base, OLD_IDENTIFIER);
        let new = settings_path(&base, IDENTIFIER);
        write_file(&old, OLD_SETTINGS);
        // The update check reads the settings before migration.
        let before = crate::settings::load(&new);
        let temporary = base.join(IDENTIFIER).join(format!("{SETTINGS_FILE_NAME}.tmp"));
        fs::create_dir_all(&temporary).unwrap();
        let refused = refuse_moving(&old);
        move_settings(&base, IDENTIFIER);
        assert!(!new.exists());
        let state = crate::settings::SettingsState::new(new.clone());
        let mut settings = state.get();
        assert!(!settings.with_audio && !before.auto_update);
        drop(refused);
        fs::remove_dir(temporary).unwrap();
        settings.fps = 60;
        state.persist(&settings).unwrap();
        assert_eq!(fs::read(&old).unwrap(), OLD_SETTINGS);
        assert_eq!(crate::settings::load(&new), settings);
        // A present but malformed file follows normal recovery, not the old version.
        fs::write(&new, b"{").unwrap();
        assert_eq!(crate::settings::load(&new), crate::settings::Settings::default());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn old_settings_stay_when_the_new_folder_cannot_be_created() {
        let base = temporary_base("migration-blocked");
        write_file(&settings_path(&base, OLD_IDENTIFIER), OLD_SETTINGS);
        write_file(&base.join(IDENTIFIER), b"not a folder");

        move_settings(&base, IDENTIFIER);

        let old = settings_path(&base, OLD_IDENTIFIER);
        assert_eq!(fs::read(old).unwrap(), OLD_SETTINGS);
        assert!(base.join(IDENTIFIER).is_file());
        assert!(!crate::settings::load(&settings_path(&base, IDENTIFIER)).with_audio);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn only_webview_entries_are_removed_from_the_old_data_folder() {
        let base = temporary_base("migration-webview");
        let old_dir = base.join(OLD_IDENTIFIER);
        for name in WEBVIEW_ENTRIES {
            if name.ends_with(".sqlite") {
                write_file(&old_dir.join(name), b"data");
            } else {
                write_file(&old_dir.join(name).join("nested").join("file"), b"data");
            }
        }
        let recording = old_dir.join("recording.mp4");
        write_file(&recording, b"video");

        remove_webview_data(&base);

        assert_eq!(fs::read_dir(&old_dir).unwrap().count(), 1);
        assert_eq!(fs::read(&recording).unwrap(), b"video");

        // With every entry already gone, the folder goes once nothing else is left in it.
        fs::remove_file(recording).unwrap();
        remove_webview_data(&base);
        assert!(!old_dir.exists());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn unmoved_settings_survive_the_webview_cleanup_in_a_shared_folder() {
        let base = temporary_base("migration-shared");
        write_file(&settings_path(&base, OLD_IDENTIFIER), OLD_SETTINGS);
        write_file(&settings_path(&base, IDENTIFIER), NEW_SETTINGS);
        let entry = base.join(OLD_IDENTIFIER).join(WEBVIEW_ENTRIES[0]);
        write_file(&entry.join("file"), b"data");

        move_settings(&base, IDENTIFIER);
        remove_webview_data(&base);

        assert!(!entry.exists());
        let old = settings_path(&base, OLD_IDENTIFIER);
        assert_eq!(fs::read(old).unwrap(), OLD_SETTINGS);
        fs::remove_dir_all(base).unwrap();
    }
}
