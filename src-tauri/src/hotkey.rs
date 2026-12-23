use std::sync::{Mutex, MutexGuard, TryLockError};

use tauri::{AppHandle, State};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Shortcut};

use crate::settings::{Settings, SettingsState};

pub(crate) fn parse(value: &str) -> Result<Shortcut, String> {
    let shortcut = value
        .parse::<Shortcut>()
        .map_err(|error| format!("Invalid hotkey format: {error}"))?;
    if shortcut.mods.is_empty()
        && !matches!(
            shortcut.key,
            Code::F13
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
        )
    {
        return Err("A hotkey must include Ctrl, Alt, Shift, or Win (F13 to F24 can be used alone)".to_string());
    }
    Ok(shortcut)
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
            .map_err(|error| format!("Could not register the hotkey: {error}"))
    }

    fn unregister(&mut self, shortcut: Shortcut) -> Result<(), String> {
        self.0
            .global_shortcut()
            .unregister(shortcut)
            .map_err(|error| format!("Could not unregister the hotkey: {error}"))
    }
}

#[derive(Default)]
pub struct HotkeyState(Mutex<Lifecycle>);

impl HotkeyState {
    pub(crate) fn lock(&self) -> MutexGuard<'_, Lifecycle> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn accepts(&self, shortcut: &Shortcut) -> bool {
        // During a plugin callback, do not wait for the registration lock.
        let lifecycle = match self.0.try_lock() {
            Ok(lifecycle) => lifecycle,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        !lifecycle.capturing && lifecycle.registered.as_ref() == Some(shortcut)
    }
}

#[derive(Default)]
pub(crate) struct Lifecycle {
    registered: Option<Shortcut>,
    capturing: bool,
}

impl Lifecycle {
    pub(crate) fn register_stored(
        &mut self,
        settings: &Settings,
        registrar: &mut impl Registrar,
    ) -> Result<(), String> {
        if settings.hotkey_enabled && self.registered.is_none() {
            let shortcut = parse(&settings.hotkey)?;
            registrar.register(shortcut)?;
            self.registered = Some(shortcut);
        }
        Ok(())
    }

    fn unregister_current(&mut self, registrar: &mut impl Registrar) -> Result<(), String> {
        if let Some(shortcut) = self.registered {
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

    fn end_capture(
        &mut self,
        settings: &Settings,
        registrar: &mut impl Registrar,
    ) -> Result<(), String> {
        if !self.capturing {
            return Ok(());
        }
        self.capturing = false;
        self.register_stored(settings, registrar)
            .map_err(|error| format!("{error} / No hotkey is currently registered"))
    }

    // End any capture, then retry a registration that failed earlier, such as at launch.
    fn restore(
        &mut self,
        settings: &Settings,
        registrar: &mut impl Registrar,
    ) -> Result<(), String> {
        self.end_capture(settings, registrar)?;
        self.register_stored(settings, registrar)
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
    ) -> Result<Settings, String> {
        let candidate = match parse(&hotkey) {
            Ok(candidate) => candidate,
            Err(error) => return Err(self.recover(stored, registrar, error)),
        };
        if parse(&stored.hotkey).ok() == Some(candidate) {
            self.restore(stored, registrar)?;
            return Ok(stored.clone());
        }
        self.capturing = false;
        let mut updated = stored.clone();
        updated.hotkey = hotkey;
        if !stored.hotkey_enabled {
            save(&updated)?;
            *stored = updated;
            return Ok(stored.clone());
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
        if let Some(previous) = self.registered {
            if let Err(mut error) = registrar.unregister(previous) {
                // If the old key cannot be unregistered, roll back the saved settings too.
                if let Err(rollback) = save(stored) {
                    *stored = updated;
                    self.registered = Some(candidate);
                    return Err(format!("{error} / Could not roll back the settings: {rollback}"));
                }
                if let Err(cleanup) = registrar.unregister(candidate) {
                    error = format!("{error} / {cleanup}");
                }
                return Err(error);
            }
        }
        *stored = updated;
        self.registered = Some(candidate);
        Ok(stored.clone())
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
                        error = format!("{error} / {rollback}");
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
    hotkeys: State<'_, HotkeyState>,
) -> Result<(), String> {
    hotkeys.lock().begin_capture(&mut PluginRegistrar(&app))
}

#[tauri::command(async)]
pub fn end_hotkey_capture(
    app: AppHandle,
    state: State<'_, SettingsState>,
    hotkeys: State<'_, HotkeyState>,
) -> Result<(), String> {
    let mut lifecycle = hotkeys.lock();
    lifecycle.restore(&state.get(), &mut PluginRegistrar(&app))
}

#[tauri::command(async)]
pub fn apply_hotkey(
    hotkey: String,
    app: AppHandle,
    state: State<'_, SettingsState>,
    hotkeys: State<'_, HotkeyState>,
) -> Result<Settings, String> {
    let mut lifecycle = hotkeys.lock();
    let mut stored = state.lock();
    lifecycle.apply(&mut stored, hotkey, &mut PluginRegistrar(&app), |settings| {
        state.persist(settings)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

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
        assert_eq!(lifecycle.registered, Some(shortcut));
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
            let result = lifecycle
                .apply(
                    &mut settings,
                    "ctrl+shift+f9".to_string(),
                    &mut registrar,
                    |_| panic!("equivalent hotkeys must not save settings"),
                )
                .unwrap();
            assert_eq!(result, previous);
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
            let result = lifecycle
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
            assert_eq!(saved, Some(result.clone()));
            assert_eq!(settings, result);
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
                assert_eq!(result, Err("Registration failed".to_string()));
                assert!(!lifecycle.capturing);
                assert!(lifecycle.registered.is_none());
                assert!(registrar.registered.is_empty());
            } else {
                assert_eq!(result, Ok(previous.clone()));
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
        lifecycle.end_capture(&settings, &mut registrar).unwrap();
        lifecycle.end_capture(&settings, &mut registrar).unwrap();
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
        lifecycle.end_capture(&settings, &mut registrar).unwrap();
        lifecycle.end_capture(&settings, &mut registrar).unwrap();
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
        lifecycle.end_capture(&settings, &mut registrar).unwrap();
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
        lifecycle.end_capture(&settings, &mut registrar).unwrap();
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
        let error = lifecycle.end_capture(&settings, &mut registrar).unwrap_err();
        assert!(error.contains("No hotkey is currently registered"));
        assert!(!lifecycle.capturing);
        assert!(lifecycle.registered.is_none());
        assert!(registrar.registered.is_empty());
        lifecycle.end_capture(&settings, &mut registrar).unwrap();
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
        assert_eq!(
            lifecycle.restore(&settings, &mut registrar),
            Err("Registration failed".to_string())
        );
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
        for enabled in [false, true] {
            let mut lifecycle = Lifecycle::default();
            let mut settings = Settings {
                hotkey_enabled: enabled,
                ..Settings::default()
            };
            let mut registrar = FakeRegistrar::default();
            lifecycle.register_stored(&settings, &mut registrar).unwrap();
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
            if enabled {
                assert_registered(&lifecycle, &registrar, &settings.hotkey);
            } else {
                assert!(lifecycle.registered.is_none());
                assert!(registrar.registered.is_empty());
            }
        }
    }

    #[test]
    fn handler_only_accepts_registered_identity_outside_capture() {
        let state = HotkeyState::default();
        let settings = Settings::default();
        let mut registrar = FakeRegistrar::default();
        let shortcut = parse("ctrl+shift+f9").unwrap();
        assert!(!state.accepts(&shortcut));
        state.lock().register_stored(&settings, &mut registrar).unwrap();
        assert!(state.accepts(&shortcut));
        assert!(!state.accepts(&parse("Ctrl+Alt+R").unwrap()));
        {
            let _locked = state.lock();
            assert!(!state.accepts(&shortcut));
        }
        state.lock().begin_capture(&mut registrar).unwrap();
        assert!(!state.accepts(&shortcut));
        state.lock().end_capture(&settings, &mut registrar).unwrap();
        assert!(state.accepts(&shortcut));
    }
}
