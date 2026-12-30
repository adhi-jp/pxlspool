use std::sync::{Arc, Mutex, MutexGuard, TryLockError, Weak};

use serde::Serialize;
use tauri::{AppHandle, State};
use tauri_plugin_global_shortcut::{Code, Error, GlobalShortcutExt, Shortcut};

use crate::settings::{Settings, SettingsState};

#[derive(Debug, Serialize)]
pub struct Status {
    hotkey: String,
    hotkey_enabled: bool,
    registered: bool,
    #[cfg(windows)]
    key_label: Option<char>,
}

#[derive(Debug, Serialize)]
pub struct CommandError {
    message: String,
    status: Status,
}

pub(crate) fn parse(value: &str) -> Result<Shortcut, String> {
    let shortcut = value
        .parse::<Shortcut>()
        .map_err(|error| format!("Invalid hotkey format: {error}"))?;
    if shortcut.mods.is_empty()
        && !matches!(
            shortcut.key,
            Code::F1
                | Code::F2
                | Code::F3
                | Code::F4
                | Code::F5
                | Code::F6
                | Code::F7
                | Code::F8
                | Code::F9
                | Code::F10
                | Code::F11
                | Code::F12
                | Code::F13
                | Code::F14
                | Code::F15
                | Code::F16
                | Code::F17
                | Code::F18
                | Code::F19
                | Code::F20
                | Code::F21
                | Code::F22
                | Code::F23
                | Code::F24
                | Code::Home
                | Code::End
                | Code::PageUp
                | Code::PageDown
                | Code::ArrowUp
                | Code::ArrowDown
                | Code::ArrowLeft
                | Code::ArrowRight
                | Code::Insert
                | Code::Delete
                | Code::Backspace
                | Code::Pause
                | Code::PrintScreen
                | Code::ScrollLock
                | Code::AudioVolumeDown
                | Code::AudioVolumeUp
                | Code::AudioVolumeMute
                | Code::MediaPlay
                | Code::MediaPause
                | Code::MediaPlayPause
                | Code::MediaStop
                | Code::MediaTrackNext
                | Code::MediaTrackPrevious
        )
    {
        return Err("Use Ctrl, Alt, Shift, or Win with this key".to_string());
    }
    Ok(shortcut)
}

// The key names are positions on a US keyboard, but Windows matches the virtual key, which each
// keyboard layout assigns to its own positions and characters.
#[cfg(windows)]
mod virtual_key {
    use tauri_plugin_global_shortcut::{Code, Shortcut};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetGUIThreadInfo, GetWindowThreadProcessId, GUITHREADINFO,
    };

    // Both tables and `name` must match key_to_vk in the Windows backend of global-hotkey. It also
    // registers NumpadEnter as Enter, MediaPause as Pause and NumpadEqual as E.
    const LAYOUT_KEYS: [(Code, VIRTUAL_KEY); 11] = [
        (Code::Semicolon, VK_OEM_1),
        (Code::Equal, VK_OEM_PLUS),
        (Code::Comma, VK_OEM_COMMA),
        (Code::Minus, VK_OEM_MINUS),
        (Code::Period, VK_OEM_PERIOD),
        (Code::Slash, VK_OEM_2),
        (Code::Backquote, VK_OEM_3),
        (Code::BracketLeft, VK_OEM_4),
        (Code::Backslash, VK_OEM_5),
        (Code::BracketRight, VK_OEM_6),
        (Code::Quote, VK_OEM_7),
    ];
    const NAMED_KEYS: [(Code, VIRTUAL_KEY); 33] = [
        (Code::Backspace, VK_BACK),
        (Code::Tab, VK_TAB),
        (Code::Enter, VK_RETURN),
        (Code::Pause, VK_PAUSE),
        (Code::CapsLock, VK_CAPITAL),
        (Code::Escape, VK_ESCAPE),
        (Code::Space, VK_SPACE),
        (Code::PageUp, VK_PRIOR),
        (Code::PageDown, VK_NEXT),
        (Code::End, VK_END),
        (Code::Home, VK_HOME),
        (Code::ArrowLeft, VK_LEFT),
        (Code::ArrowUp, VK_UP),
        (Code::ArrowRight, VK_RIGHT),
        (Code::ArrowDown, VK_DOWN),
        (Code::PrintScreen, VK_SNAPSHOT),
        (Code::Insert, VK_INSERT),
        (Code::Delete, VK_DELETE),
        (Code::NumpadMultiply, VK_MULTIPLY),
        (Code::NumpadAdd, VK_ADD),
        (Code::NumpadSubtract, VK_SUBTRACT),
        (Code::NumpadDecimal, VK_DECIMAL),
        (Code::NumpadDivide, VK_DIVIDE),
        (Code::NumLock, VK_NUMLOCK),
        (Code::ScrollLock, VK_SCROLL),
        (Code::AudioVolumeMute, VK_VOLUME_MUTE),
        (Code::AudioVolumeDown, VK_VOLUME_DOWN),
        (Code::AudioVolumeUp, VK_VOLUME_UP),
        (Code::MediaTrackNext, VK_MEDIA_NEXT_TRACK),
        (Code::MediaTrackPrevious, VK_MEDIA_PREV_TRACK),
        (Code::MediaStop, VK_MEDIA_STOP),
        (Code::MediaPlayPause, VK_MEDIA_PLAY_PAUSE),
        (Code::MediaPlay, VK_PLAY),
    ];

    pub(super) fn name(virtual_key: VIRTUAL_KEY) -> Option<String> {
        Some(match virtual_key {
            VK_0..=VK_9 => format!("Digit{}", virtual_key - VK_0),
            VK_A..=VK_Z => format!("Key{}", char::from(virtual_key as u8)),
            VK_NUMPAD0..=VK_NUMPAD9 => format!("Numpad{}", virtual_key - VK_NUMPAD0),
            VK_F1..=VK_F24 => format!("F{}", virtual_key - VK_F1 + 1),
            _ => LAYOUT_KEYS
                .iter()
                .chain(&NAMED_KEYS)
                .find(|(_, key)| *key == virtual_key)?
                .0
                .to_string(),
        })
    }

    // The character that the active keyboard layout gives the key, if the layout decides it.
    pub(super) fn label(hotkey: &str) -> Option<char> {
        let key = hotkey.parse::<Shortcut>().ok()?.key;
        let (_, virtual_key) = LAYOUT_KEYS.iter().find(|(code, _)| *code == key)?;
        let layout = active_layout()?;
        // SAFETY: the call only reads its arguments.
        character(unsafe { MapVirtualKeyExW(u32::from(*virtual_key), MAPVK_VK_TO_CHAR, layout) })
    }

    // Each thread has its own layout, and the focused window of the app belongs to WebView2.
    fn active_layout() -> Option<HKL> {
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: info is writable and has its size set. The window may close at any time, and
        // then has no thread.
        unsafe {
            GetGUIThreadInfo(0, &mut info);
            let thread = GetWindowThreadProcessId(info.hwndFocus, std::ptr::null_mut());
            (thread != 0).then(|| GetKeyboardLayout(thread))
        }
    }

    fn character(mapped: u32) -> Option<char> {
        // The high bit marks a dead key.
        char::from_u32(mapped & 0x7FFF_FFFF).filter(|character| !character.is_control())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_virtual_key_has_the_name_that_registers_it() {
            for (name, virtual_key) in [
                ("Semicolon", 0xBA),
                ("Equal", 0xBB),
                ("Comma", 0xBC),
                ("Minus", 0xBD),
                ("Period", 0xBE),
                ("Slash", 0xBF),
                ("Backquote", 0xC0),
                ("BracketLeft", 0xDB),
                ("Backslash", 0xDC),
                ("BracketRight", 0xDD),
                ("Quote", 0xDE),
            ] {
                let key = format!("Ctrl+{name}").parse::<Shortcut>().unwrap().key;
                let (_, registered) = LAYOUT_KEYS.iter().find(|(code, _)| *code == key).unwrap();
                assert_eq!(*registered, virtual_key, "{name}");
                assert_eq!(super::name(virtual_key).as_deref(), Some(name));
            }
            for (name, virtual_key) in [
                ("KeyA", 0x41),
                ("KeyZ", 0x5A),
                ("Digit0", 0x30),
                ("Digit9", 0x39),
                ("Numpad0", 0x60),
                ("Numpad9", 0x69),
                ("F1", 0x70),
                ("F24", 0x87),
                ("End", 0x23),
                ("Enter", 0x0D),
                ("Pause", 0x13),
            ] {
                assert_eq!(super::name(virtual_key).as_deref(), Some(name));
            }
        }

        #[test]
        fn every_name_is_a_valid_hotkey_and_other_keys_have_none() {
            let names: Vec<_> = (0..=0xFF).filter_map(name).collect();
            assert_eq!(names.len(), 26 + 10 + 10 + 24 + LAYOUT_KEYS.len() + NAMED_KEYS.len());
            for name in names {
                let key = format!("Ctrl+{name}").parse::<Shortcut>().unwrap().key;
                assert_eq!(key.to_string(), name);
            }
            // Keypad 5 without NumLock, the key beside the left Shift, and a key that an IME handles.
            for virtual_key in [VK_CLEAR, VK_OEM_102, VK_PROCESSKEY] {
                assert_eq!(name(virtual_key), None);
            }
        }

        #[test]
        fn only_keys_that_depend_on_the_layout_get_a_character() {
            for hotkey in ["Ctrl+Shift+F9", "Ctrl+KeyA", "Ctrl+Digit1", "Ctrl+Space", "Ctrl+NumpadDecimal"] {
                assert_eq!(label(hotkey), None, "{hotkey}");
            }
            assert_eq!(character(u32::from(';')), Some(';'));
            assert_eq!(character(0x8000_0000 | u32::from('^')), Some('^'));
            assert_eq!(character(0), None);
        }
    }
}

pub(crate) trait Registrar {
    fn register(&mut self, shortcut: Shortcut) -> Result<(), String>;
    fn unregister(&mut self, shortcut: Shortcut) -> Result<(), String>;
}

pub(crate) struct PluginRegistrar<'a>(pub &'a AppHandle);

impl Registrar for PluginRegistrar<'_> {
    fn register(&mut self, shortcut: Shortcut) -> Result<(), String> {
        self.0
            .global_shortcut()
            .register(shortcut)
            .map_err(registration_error)
    }

    fn unregister(&mut self, shortcut: Shortcut) -> Result<(), String> {
        self.0
            .global_shortcut()
            .unregister(shortcut)
            .map_err(|error| format!("Could not unregister the hotkey: {error}"))
    }
}

fn registration_error(error: Error) -> String {
    // The plugin keeps only the text of the library error, not its variant.
    if error.to_string().starts_with("HotKey already registered") {
        log_error!("Could not register the hotkey: {error}");
        return "Could not register the hotkey: Another app already uses this key combination. Choose another one".to_string();
    }
    format!("Could not register the hotkey: {error}")
}

pub(crate) type Registration = Weak<Shortcut>;

#[derive(Default)]
pub struct HotkeyState(Mutex<Lifecycle>);

impl HotkeyState {
    pub(crate) fn lock(&self) -> MutexGuard<'_, Lifecycle> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // The lifecycle owns the only strong reference. Even re-registering
    // the same key must invalidate a start awaiting target confirmation.
    pub(crate) fn registration(&self, shortcut: &Shortcut) -> Option<Registration> {
        // During a plugin callback, do not wait for the registration lock.
        let lifecycle = match self.0.try_lock() {
            Ok(lifecycle) => lifecycle,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        let registered = lifecycle.registered.as_ref()?;
        (!lifecycle.capturing && registered.as_ref() == shortcut).then(|| Arc::downgrade(registered))
    }
}

#[derive(Default)]
pub(crate) struct Lifecycle {
    registered: Option<Arc<Shortcut>>,
    capturing: bool,
}

impl Lifecycle {
    pub(crate) fn command_result(
        &self,
        settings: &Settings,
        result: Result<(), String>,
    ) -> Result<Status, CommandError> {
        let status = Status {
            hotkey: settings.hotkey.clone(),
            hotkey_enabled: settings.hotkey_enabled,
            registered: settings.hotkey_enabled && !self.capturing && self.registered.is_some(),
            #[cfg(windows)]
            key_label: virtual_key::label(&settings.hotkey),
        };
        match result {
            Ok(()) => Ok(status),
            Err(message) => Err(CommandError { message, status }),
        }
    }

    pub(crate) fn register_stored(
        &mut self,
        settings: &Settings,
        registrar: &mut impl Registrar,
    ) -> Result<(), String> {
        if settings.hotkey_enabled && self.registered.is_none() {
            let shortcut = parse(&settings.hotkey)?;
            registrar.register(shortcut)?;
            self.registered = Some(Arc::new(shortcut));
        }
        Ok(())
    }

    fn unregister_current(&mut self, registrar: &mut impl Registrar) -> Result<(), String> {
        if let Some(shortcut) = self.registered.as_deref().copied() {
            registrar.unregister(shortcut)?;
            self.registered = None;
        }
        Ok(())
    }

    fn begin_capture(&mut self, registrar: &mut impl Registrar) -> Result<(), String> {
        if !self.capturing {
            self.unregister_current(registrar)?;
            self.capturing = true;
        }
        Ok(())
    }

    // End any capture, then retry a registration that failed earlier, such as at launch.
    fn restore(
        &mut self,
        settings: &Settings,
        registrar: &mut impl Registrar,
    ) -> Result<(), String> {
        self.capturing = false;
        self.register_stored(settings, registrar)
            .map_err(|error| format!("{error} / No hotkey is currently registered"))
    }

    fn recover(
        &mut self,
        settings: &Settings,
        registrar: &mut impl Registrar,
        error: String,
    ) -> String {
        self.capturing = false;
        match self.register_stored(settings, registrar) {
            Ok(()) => error,
            Err(rollback) => {
                format!("{error} / {rollback} / No hotkey is currently registered")
            }
        }
    }

    fn apply(
        &mut self,
        stored: &mut Settings,
        hotkey: String,
        registrar: &mut impl Registrar,
        mut save: impl FnMut(&Settings) -> Result<(), String>,
    ) -> Result<(), String> {
        let candidate = match parse(&hotkey) {
            Ok(candidate) => candidate,
            Err(error) => return Err(self.recover(stored, registrar, error)),
        };
        if parse(&stored.hotkey).ok() == Some(candidate) {
            return self.restore(stored, registrar);
        }
        self.capturing = false;
        let mut updated = stored.clone();
        updated.hotkey = hotkey;
        if !stored.hotkey_enabled {
            save(&updated)?;
            *stored = updated;
            return Ok(());
        }

        if let Err(error) = registrar.register(candidate) {
            return Err(self.recover(stored, registrar, error));
        }
        if let Err(mut error) = save(&updated) {
            if let Err(cleanup) = registrar.unregister(candidate) {
                error = format!("{error} / {cleanup}");
            }
            return Err(self.recover(stored, registrar, error));
        }
        if let Some(previous) = self.registered.as_deref().copied() {
            if let Err(mut error) = registrar.unregister(previous) {
                // If the old key cannot be unregistered, roll back the saved settings too.
                if let Err(rollback) = save(stored) {
                    *stored = updated;
                    self.registered = Some(Arc::new(candidate));
                    return Err(format!("{error} / Could not roll back the settings: {rollback}"));
                }
                if let Err(cleanup) = registrar.unregister(candidate) {
                    error = format!("{error} / {cleanup}");
                }
                return Err(error);
            }
        }
        *stored = updated;
        self.registered = Some(Arc::new(candidate));
        Ok(())
    }

    pub(crate) fn update_settings(
        &mut self,
        stored: &mut Settings,
        mut updated: Settings,
        registrar: &mut impl Registrar,
        save: impl FnOnce(&Settings) -> Result<(), String>,
    ) -> Result<(), String> {
        updated.hotkey.clone_from(&stored.hotkey);
        let changed = stored.hotkey_enabled != updated.hotkey_enabled;
        let was_capturing = self.capturing;
        if changed {
            if updated.hotkey_enabled {
                self.register_stored(&updated, registrar)?;
                self.capturing = false;
            } else {
                self.unregister_current(registrar)?;
            }
        }
        if let Err(mut error) = save(&updated) {
            if changed {
                if updated.hotkey_enabled {
                    if let Err(rollback) = self.unregister_current(registrar) {
                        // The OS may keep the key, but the saved setting is still disabled.
                        self.registered = None;
                        error = format!("{error} / {rollback} / The system may keep this shortcut reserved until pxlspool restarts");
                    }
                } else if !was_capturing {
                    error = self.recover(stored, registrar, error);
                }
                self.capturing = was_capturing;
            }
            return Err(error);
        }
        *stored = updated;
        Ok(())
    }
}

#[tauri::command(async)]
pub fn begin_hotkey_capture(
    app: AppHandle,
    state: State<'_, SettingsState>,
    hotkeys: State<'_, HotkeyState>,
) -> Result<Status, CommandError> {
    let mut lifecycle = hotkeys.lock();
    let result = lifecycle.begin_capture(&mut PluginRegistrar(&app));
    lifecycle.command_result(&state.lock(), result)
}

#[tauri::command(async)]
pub fn end_hotkey_capture(
    app: AppHandle,
    state: State<'_, SettingsState>,
    hotkeys: State<'_, HotkeyState>,
) -> Result<Status, CommandError> {
    let mut lifecycle = hotkeys.lock();
    // The lifecycle lock serializes settings changes. Release the settings
    // lock before the plugin waits for the main thread.
    let stored = state.get();
    let result = lifecycle.restore(&stored, &mut PluginRegistrar(&app));
    lifecycle.command_result(&stored, result)
}

#[tauri::command(async)]
pub fn apply_hotkey(
    hotkey: String,
    app: AppHandle,
    state: State<'_, SettingsState>,
    hotkeys: State<'_, HotkeyState>,
) -> Result<Status, CommandError> {
    let mut lifecycle = hotkeys.lock();
    let mut stored = state.lock();
    let result = lifecycle.apply(&mut stored, hotkey, &mut PluginRegistrar(&app), |settings| {
        state.persist(settings)
    });
    lifecycle.command_result(&stored, result)
}

// The stored name of a key that the page received as a Windows virtual key.
#[cfg(windows)]
#[tauri::command]
pub fn hotkey_key_name(virtual_key: u16) -> Option<String> {
    virtual_key::name(virtual_key)
}

// The page asks again after the user may have switched the keyboard layout.
#[cfg(windows)]
#[tauri::command(async)]
pub fn hotkey_key_label(state: State<'_, SettingsState>) -> Option<char> {
    virtual_key::label(&state.get().hotkey)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn a_key_in_use_by_another_app_is_reported_without_library_details() {
        let message = |text: &str| registration_error(Error::GlobalHotkey(text.to_string()));
        assert_eq!(
            message("HotKey already registered: HotKey { mods: Modifiers(ALT | CONTROL), key: KeyK, id: 851979 }"),
            "Could not register the hotkey: Another app already uses this key combination. Choose another one"
        );
        assert_eq!(
            message("Unable to register hotkey: denied"),
            "Could not register the hotkey: Unable to register hotkey: denied"
        );
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Operation {
        Register(Shortcut),
        Unregister(Shortcut),
    }

    #[derive(Default)]
    struct FakeRegistrar {
        registered: HashSet<Shortcut>,
        fail_registration: Option<Shortcut>,
        fail_unregistration: Option<Shortcut>,
        operations: Vec<Operation>,
        registrations: usize,
        unregistrations: usize,
    }

    impl Registrar for FakeRegistrar {
        fn register(&mut self, shortcut: Shortcut) -> Result<(), String> {
            self.operations.push(Operation::Register(shortcut));
            self.registrations += 1;
            if self.fail_registration == Some(shortcut) || !self.registered.insert(shortcut) {
                return Err("Registration failed".to_string());
            }
            Ok(())
        }

        fn unregister(&mut self, shortcut: Shortcut) -> Result<(), String> {
            self.operations.push(Operation::Unregister(shortcut));
            self.unregistrations += 1;
            if self.fail_unregistration == Some(shortcut) {
                return Err("Unregistration failed".to_string());
            }
            assert!(self.registered.remove(&shortcut));
            Ok(())
        }
    }

    fn fixture() -> (Lifecycle, Settings, FakeRegistrar) {
        let mut lifecycle = Lifecycle::default();
        let settings = Settings::default();
        let mut registrar = FakeRegistrar::default();
        lifecycle.register_stored(&settings, &mut registrar).unwrap();
        (lifecycle, settings, registrar)
    }

    fn assert_registered(lifecycle: &Lifecycle, registrar: &FakeRegistrar, hotkey: &str) {
        let shortcut = parse(hotkey).unwrap();
        assert_eq!(lifecycle.registered.as_deref(), Some(&shortcut));
        assert_eq!(registrar.registered, HashSet::from([shortcut]));
        assert!(!lifecycle.capturing);
    }

    #[test]
    fn equivalent_spelling_is_noop_and_ends_capture() {
        for capturing in [false, true] {
            let (mut lifecycle, mut settings, mut registrar) = fixture();
            let previous = settings.clone();
            if capturing {
                lifecycle.begin_capture(&mut registrar).unwrap();
            }
            lifecycle
                .apply(
                    &mut settings,
                    "ctrl+shift+f9".to_string(),
                    &mut registrar,
                    |_| panic!("equivalent hotkeys must not save settings"),
                )
                .unwrap();
            assert_eq!(settings, previous);
            assert_registered(&lifecycle, &registrar, &previous.hotkey);
            assert_eq!(registrar.registrations, if capturing { 2 } else { 1 });
            assert_eq!(registrar.unregistrations, usize::from(capturing));
        }
    }

    #[test]
    fn register_failure_keeps_old_settings_and_registration() {
        for capturing in [false, true] {
            let (mut lifecycle, mut settings, mut registrar) = fixture();
            let previous = settings.clone();
            if capturing {
                lifecycle.begin_capture(&mut registrar).unwrap();
            }
            registrar.fail_registration = Some(parse("Ctrl+Alt+R").unwrap());
            registrar.operations.clear();
            let result = lifecycle.apply(
                &mut settings,
                "Ctrl+Alt+R".to_string(),
                &mut registrar,
                |_| panic!("failed registration must not save settings"),
            );
            assert!(result.is_err());
            assert_eq!(settings, previous);
            assert_registered(&lifecycle, &registrar, &previous.hotkey);
            let mut expected = vec![Operation::Register(parse("Ctrl+Alt+R").unwrap())];
            if capturing {
                expected.push(Operation::Register(parse(&previous.hotkey).unwrap()));
            }
            assert_eq!(registrar.operations, expected);
        }
    }

    #[test]
    fn save_failure_restores_old_registration() {
        for capturing in [false, true] {
            let (mut lifecycle, mut settings, mut registrar) = fixture();
            let previous = settings.clone();
            if capturing {
                lifecycle.begin_capture(&mut registrar).unwrap();
            }
            registrar.operations.clear();
            let result = lifecycle.apply(
                &mut settings,
                "Ctrl+Alt+R".to_string(),
                &mut registrar,
                |candidate| {
                    assert_eq!(candidate.hotkey, "Ctrl+Alt+R");
                    Err("Save failed".to_string())
                },
            );
            assert_eq!(result, Err("Save failed".to_string()));
            assert_eq!(settings, previous);
            assert_registered(&lifecycle, &registrar, &previous.hotkey);
            let candidate = parse("Ctrl+Alt+R").unwrap();
            let mut expected = vec![
                Operation::Register(candidate),
                Operation::Unregister(candidate),
            ];
            if capturing {
                expected.push(Operation::Register(parse(&previous.hotkey).unwrap()));
            }
            assert_eq!(registrar.operations, expected);
        }
    }

    #[test]
    fn successful_apply_replaces_registration_and_settings() {
        for capturing in [false, true] {
            let (mut lifecycle, mut settings, mut registrar) = fixture();
            if capturing {
                lifecycle.begin_capture(&mut registrar).unwrap();
            }
            let previous = parse(&settings.hotkey).unwrap();
            registrar.operations.clear();
            let mut saved = None;
            lifecycle
                .apply(
                    &mut settings,
                    "Ctrl+Alt+R".to_string(),
                    &mut registrar,
                    |candidate| {
                        saved = Some(candidate.clone());
                        Ok(())
                    },
                )
                .unwrap();
            assert_eq!(saved, Some(settings.clone()));
            assert_eq!(settings.hotkey, "Ctrl+Alt+R");
            assert_registered(&lifecycle, &registrar, "Ctrl+Alt+R");
            let mut expected = vec![Operation::Register(parse("Ctrl+Alt+R").unwrap())];
            if !capturing {
                expected.push(Operation::Unregister(previous));
            }
            assert_eq!(registrar.operations, expected);
        }
    }

    #[test]
    fn old_unregistration_failure_restores_saved_settings_and_removes_candidate() {
        let (mut lifecycle, mut settings, mut registrar) = fixture();
        let previous = settings.clone();
        let old = parse(&previous.hotkey).unwrap();
        let candidate = parse("Ctrl+Alt+R").unwrap();
        registrar.fail_unregistration = Some(old);
        registrar.operations.clear();
        let mut saves = Vec::new();
        let result = lifecycle.apply(
            &mut settings,
            "Ctrl+Alt+R".to_string(),
            &mut registrar,
            |settings| {
                saves.push(settings.clone());
                Ok(())
            },
        );

        assert_eq!(result, Err("Unregistration failed".to_string()));
        assert_eq!(
            saves,
            vec![
                Settings {
                    hotkey: "Ctrl+Alt+R".to_string(),
                    ..previous.clone()
                },
                previous.clone(),
            ]
        );
        assert_eq!(settings, previous);
        assert_registered(&lifecycle, &registrar, &previous.hotkey);
        assert_eq!(
            registrar.operations,
            vec![
                Operation::Register(candidate),
                Operation::Unregister(old),
                Operation::Unregister(candidate),
            ]
        );
    }

    #[test]
    fn a_failed_apply_reports_the_new_key_if_the_saved_change_cannot_be_rolled_back() {
        let mut registrar = FakeRegistrar::default();
        let mut settings = Settings::default();
        let old = parse(&settings.hotkey).unwrap();
        let new_key = "Ctrl+Alt+R";
        let new = parse(new_key).unwrap();
        let state = HotkeyState::default();
        let mut lifecycle = state.lock();
        lifecycle.register_stored(&settings, &mut registrar).unwrap();
        registrar.fail_unregistration = Some(old);
        let mut saved = settings.clone();
        let result = lifecycle.apply(&mut settings, new_key.to_string(), &mut registrar, |next| {
            if next.hotkey != new_key {
                return Err("Save failed".to_string());
            }
            saved = next.clone();
            Ok(())
        });

        let error = lifecycle.command_result(&settings, result).unwrap_err();
        assert!(error.message.contains("Could not roll back the settings"));
        assert_eq!(saved, settings);
        assert_eq!(error.status.hotkey, new_key);
        assert!(error.status.hotkey_enabled && error.status.registered);
        drop(lifecycle);
        assert_eq!(registrar.registered, HashSet::from([old, new]));
        assert!(state.registration(&old).is_none());
        assert!(state.registration(&new).is_some());
    }

    #[test]
    fn equivalent_apply_retries_failed_startup_registration() {
        for retry_fails in [false, true] {
            let mut lifecycle = Lifecycle::default();
            let mut settings = Settings::default();
            let previous = settings.clone();
            let shortcut = parse(&settings.hotkey).unwrap();
            let mut registrar = FakeRegistrar {
                fail_registration: Some(shortcut),
                ..FakeRegistrar::default()
            };
            assert!(lifecycle.register_stored(&settings, &mut registrar).is_err());
            registrar.operations.clear();
            if !retry_fails {
                registrar.fail_registration = None;
            }

            let result = lifecycle.apply(
                &mut settings,
                crate::settings::HOTKEY.to_string(),
                &mut registrar,
                |_| panic!("equivalent hotkeys must not save settings"),
            );

            assert_eq!(settings, previous);
            assert_eq!(registrar.operations, vec![Operation::Register(shortcut)]);
            if retry_fails {
                let error = result.unwrap_err();
                assert!(error.contains("Registration failed"));
                assert!(error.contains("No hotkey is currently registered"));
                assert!(!lifecycle.capturing);
                assert!(lifecycle.registered.is_none());
                assert!(registrar.registered.is_empty());
            } else {
                assert_eq!(result, Ok(()));
                assert_registered(&lifecycle, &registrar, &previous.hotkey);
            }
        }
    }

    #[test]
    fn capture_begin_and_end_are_idempotent() {
        let (mut lifecycle, settings, mut registrar) = fixture();
        lifecycle.begin_capture(&mut registrar).unwrap();
        lifecycle.begin_capture(&mut registrar).unwrap();
        assert!(lifecycle.capturing);
        assert!(lifecycle.registered.is_none());
        assert!(registrar.registered.is_empty());
        assert_eq!(registrar.unregistrations, 1);
        lifecycle.restore(&settings, &mut registrar).unwrap();
        lifecycle.restore(&settings, &mut registrar).unwrap();
        assert_registered(&lifecycle, &registrar, &settings.hotkey);
        assert_eq!(registrar.registrations, 2);
    }

    #[test]
    fn ending_capture_after_disable_registers_nothing() {
        let (mut lifecycle, mut settings, mut registrar) = fixture();
        lifecycle.begin_capture(&mut registrar).unwrap();
        let disabled = Settings {
            hotkey_enabled: false,
            ..settings.clone()
        };
        lifecycle
            .update_settings(&mut settings, disabled, &mut registrar, |_| Ok(()))
            .unwrap();
        lifecycle.restore(&settings, &mut registrar).unwrap();
        lifecycle.restore(&settings, &mut registrar).unwrap();
        assert!(!lifecycle.capturing);
        assert!(lifecycle.registered.is_none());
        assert!(registrar.registered.is_empty());
        assert_eq!(registrar.registrations, 1);
    }

    #[test]
    fn enabling_during_capture_registers_stored_hotkey_and_ends_capture() {
        let mut lifecycle = Lifecycle::default();
        let mut settings = Settings {
            hotkey_enabled: false,
            hotkey: "Ctrl+Alt+R".to_string(),
            ..Settings::default()
        };
        let mut registrar = FakeRegistrar::default();
        lifecycle.begin_capture(&mut registrar).unwrap();
        assert!(lifecycle.capturing);
        let enabled = Settings {
            hotkey_enabled: true,
            ..settings.clone()
        };
        let mut saved = None;
        lifecycle
            .update_settings(&mut settings, enabled.clone(), &mut registrar, |candidate| {
                saved = Some(candidate.clone());
                Ok(())
            })
            .unwrap();

        assert_eq!(saved, Some(enabled.clone()));
        assert_eq!(settings, enabled);
        assert_registered(&lifecycle, &registrar, &settings.hotkey);
        lifecycle.restore(&settings, &mut registrar).unwrap();
        assert_registered(&lifecycle, &registrar, &settings.hotkey);
        assert_eq!(
            registrar.operations,
            vec![Operation::Register(parse(&settings.hotkey).unwrap())]
        );
    }

    #[test]
    fn disabled_apply_only_saves_and_ends_capture() {
        let mut lifecycle = Lifecycle::default();
        let mut settings = Settings {
            hotkey_enabled: false,
            ..Settings::default()
        };
        let mut registrar = FakeRegistrar::default();
        lifecycle.begin_capture(&mut registrar).unwrap();
        let mut saved = false;
        lifecycle
            .apply(&mut settings, "F13".to_string(), &mut registrar, |_| {
                saved = true;
                Ok(())
            })
            .unwrap();
        lifecycle.restore(&settings, &mut registrar).unwrap();
        assert!(saved);
        assert_eq!(settings.hotkey, "F13");
        assert!(!lifecycle.capturing);
        assert_eq!(registrar.registrations, 0);
        assert_eq!(registrar.unregistrations, 0);
    }

    #[test]
    fn invalid_candidate_ends_capture_without_saving() {
        let (mut lifecycle, mut settings, mut registrar) = fixture();
        let previous = settings.clone();
        lifecycle.begin_capture(&mut registrar).unwrap();
        assert!(lifecycle
            .apply(&mut settings, "R".to_string(), &mut registrar, |_| {
                panic!("invalid hotkeys must not save settings")
            })
            .is_err());
        assert_eq!(settings, previous);
        assert_registered(&lifecycle, &registrar, &settings.hotkey);
    }

    #[test]
    fn end_capture_registration_failure_reports_missing_hotkey() {
        let (mut lifecycle, settings, mut registrar) = fixture();
        lifecycle.begin_capture(&mut registrar).unwrap();
        registrar.fail_registration = Some(parse(&settings.hotkey).unwrap());
        let error = lifecycle.restore(&settings, &mut registrar).unwrap_err();
        assert!(error.contains("No hotkey is currently registered"));
        assert!(!lifecycle.capturing);
        assert!(lifecycle.registered.is_none());
        assert!(registrar.registered.is_empty());
        registrar.fail_registration = None;
        lifecycle.restore(&settings, &mut registrar).unwrap();
        assert_registered(&lifecycle, &registrar, &settings.hotkey);
    }

    #[test]
    fn restoring_retries_a_failed_launch_registration_and_reports_it() {
        let mut lifecycle = Lifecycle::default();
        let mut settings = Settings::default();
        let shortcut = parse(&settings.hotkey).unwrap();
        let mut registrar = FakeRegistrar {
            fail_registration: Some(shortcut),
            ..FakeRegistrar::default()
        };
        assert!(lifecycle.register_stored(&settings, &mut registrar).is_err());
        let error = lifecycle.restore(&settings, &mut registrar).unwrap_err();
        assert!(error.contains("Registration failed"));
        assert!(error.contains("No hotkey is currently registered"));
        assert!(lifecycle.registered.is_none());

        // A failed restoration after capture is reported once, without a second attempt.
        lifecycle.begin_capture(&mut registrar).unwrap();
        registrar.operations.clear();
        let error = lifecycle.restore(&settings, &mut registrar).unwrap_err();
        assert!(error.contains("No hotkey is currently registered"));
        assert_eq!(registrar.operations, vec![Operation::Register(shortcut)]);

        registrar.fail_registration = None;
        registrar.operations.clear();
        lifecycle.restore(&settings, &mut registrar).unwrap();
        lifecycle.restore(&settings, &mut registrar).unwrap();
        assert_registered(&lifecycle, &registrar, &settings.hotkey);
        assert_eq!(registrar.operations, vec![Operation::Register(shortcut)]);

        settings.hotkey_enabled = false;
        lifecycle = Lifecycle::default();
        registrar.operations.clear();
        lifecycle.restore(&settings, &mut registrar).unwrap();
        assert!(registrar.operations.is_empty());
    }

    #[test]
    fn save_failure_reports_failed_restoration() {
        let (mut lifecycle, mut settings, mut registrar) = fixture();
        let previous = settings.clone();
        lifecycle.begin_capture(&mut registrar).unwrap();
        registrar.fail_registration = Some(parse(&settings.hotkey).unwrap());
        let error = lifecycle
            .apply(&mut settings, "F13".to_string(), &mut registrar, |_| {
                Err("Save failed".to_string())
            })
            .unwrap_err();
        assert!(error.contains("Save failed"));
        assert!(error.contains("No hotkey is currently registered"));
        assert_eq!(settings, previous);
        assert!(!lifecycle.capturing);
        assert!(lifecycle.registered.is_none());
        assert!(registrar.registered.is_empty());
    }

    #[test]
    fn settings_update_preserves_hotkey() {
        let (mut lifecycle, mut settings, mut registrar) = fixture();
        let updated = Settings {
            hotkey: "garbage".to_string(),
            fps: 30,
            ..settings.clone()
        };
        lifecycle
            .update_settings(&mut settings, updated, &mut registrar, |candidate| {
                assert_eq!(candidate.hotkey, crate::settings::HOTKEY);
                Ok(())
            })
            .unwrap();
        assert_eq!(settings.fps, 30);
        assert_eq!(settings.hotkey, crate::settings::HOTKEY);
        assert_eq!(registrar.registrations, 1);
        assert_registered(&lifecycle, &registrar, &settings.hotkey);
    }

    #[test]
    fn enabling_conflict_leaves_disabled_settings_unsaved() {
        let mut lifecycle = Lifecycle::default();
        let mut settings = Settings {
            hotkey_enabled: false,
            ..Settings::default()
        };
        let mut registrar = FakeRegistrar {
            fail_registration: Some(parse(&settings.hotkey).unwrap()),
            ..FakeRegistrar::default()
        };
        let previous = settings.clone();
        let enabled = Settings {
            hotkey_enabled: true,
            ..settings.clone()
        };
        assert!(lifecycle
            .update_settings(&mut settings, enabled, &mut registrar, |_| {
                panic!("failed enabling must not save settings")
            })
            .is_err());
        assert_eq!(settings, previous);
        assert!(lifecycle.registered.is_none());
        assert!(registrar.registered.is_empty());
    }

    #[test]
    fn settings_save_failure_rolls_back_enabling_and_disabling() {
        for (enabled, capturing) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut lifecycle = Lifecycle::default();
            let mut settings = Settings {
                hotkey_enabled: enabled,
                ..Settings::default()
            };
            let mut registrar = FakeRegistrar::default();
            lifecycle.register_stored(&settings, &mut registrar).unwrap();
            if capturing {
                lifecycle.begin_capture(&mut registrar).unwrap();
            }
            let previous = settings.clone();
            let updated = Settings {
                hotkey_enabled: !enabled,
                ..settings.clone()
            };
            let result = lifecycle.update_settings(&mut settings, updated, &mut registrar, |_| {
                Err("Save failed".to_string())
            });
            assert_eq!(result, Err("Save failed".to_string()));
            assert_eq!(settings, previous);
            assert_eq!(lifecycle.capturing, capturing);
            if enabled && !capturing {
                assert_registered(&lifecycle, &registrar, &settings.hotkey);
            } else {
                assert!(lifecycle.registered.is_none());
                assert!(registrar.registered.is_empty());
            }
        }
    }

    #[test]
    fn failed_enable_ignores_a_shortcut_the_os_kept_and_can_enable_another_key() {
        let state = HotkeyState::default();
        let mut settings = Settings { hotkey_enabled: false, ..Settings::default() };
        let old = parse(&settings.hotkey).unwrap();
        let mut registrar = FakeRegistrar {
            fail_unregistration: Some(old),
            ..FakeRegistrar::default()
        };
        let enabled = Settings { hotkey_enabled: true, ..settings.clone() };
        let mut lifecycle = state.lock();
        let result = lifecycle.update_settings(&mut settings, enabled, &mut registrar, |_| {
            Err("Save failed".to_string())
        });
        let error = lifecycle.command_result(&settings, result).unwrap_err();
        assert!(error.message.contains("until pxlspool restarts"));
        assert_eq!(error.status.hotkey, settings.hotkey);
        assert!(!error.status.hotkey_enabled && !error.status.registered);
        assert!(!settings.hotkey_enabled);
        assert_eq!(registrar.registered, HashSet::from([old]));
        drop(lifecycle);
        assert!(state.registration(&old).is_none());

        let mut lifecycle = state.lock();
        lifecycle.apply(&mut settings, "F13".to_string(), &mut registrar, |_| Ok(())).unwrap();
        let enabled = Settings { hotkey_enabled: true, ..settings.clone() };
        let result = lifecycle.update_settings(&mut settings, enabled, &mut registrar, |_| Ok(()));
        let status = lifecycle.command_result(&settings, result).unwrap();
        assert_eq!(status.hotkey, "F13");
        assert!(status.hotkey_enabled && status.registered);
        let new = parse(&settings.hotkey).unwrap();
        drop(lifecycle);
        assert_eq!(registrar.registered, HashSet::from([old, new]));
        assert!(state.registration(&old).is_none());
        assert!(state.registration(&new).is_some());
    }

    #[test]
    fn handler_only_accepts_registered_identity_outside_capture() {
        let state = HotkeyState::default();
        let settings = Settings::default();
        let mut registrar = FakeRegistrar::default();
        let shortcut = parse("ctrl+shift+f9").unwrap();
        assert!(state.registration(&shortcut).is_none());
        state.lock().register_stored(&settings, &mut registrar).unwrap();
        assert!(state.registration(&shortcut).is_some());
        assert!(state.registration(&parse("Ctrl+Alt+R").unwrap()).is_none());
        {
            let _locked = state.lock();
            assert!(state.registration(&shortcut).is_none());
        }
        let first = state.registration(&shortcut).unwrap();
        state.lock().begin_capture(&mut registrar).unwrap();
        assert!(state.registration(&shortcut).is_none());
        state.lock().restore(&settings, &mut registrar).unwrap();
        assert!(first.upgrade().is_none());
        assert!(state.registration(&shortcut).unwrap().upgrade().is_some());
    }
}
