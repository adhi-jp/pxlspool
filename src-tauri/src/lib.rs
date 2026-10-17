mod audio;
mod hotkey;
mod ipc;
mod ipc_protocol;
mod lossless;
mod recording;
mod settings;

use recording::RecordingState;
use tauri::Manager;
use tauri_plugin_global_shortcut::{Shortcut, ShortcutEvent, ShortcutState};

fn hotkey_handler(app: &tauri::AppHandle, shortcut: &Shortcut, event: ShortcutEvent) {
    if event.state != ShortcutState::Pressed
        || !app.state::<hotkey::HotkeyState>().accepts(shortcut)
    {
        return;
    }

    let app = app.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("pixelspool-hotkey-toggle".to_string())
        .spawn(move || {
            if let Err(error) = recording::toggle_from_hotkey(&app) {
                eprintln!("Failed to run the hotkey action: {error}");
            }
        })
    {
        eprintln!("Could not start the hotkey handling thread: {error}");
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .manage(RecordingState::default())
        .manage(hotkey::HotkeyState::default())
        .setup(|app| {
            let settings_path = app.path().app_config_dir()?.join("settings.json");
            let settings_state = settings::SettingsState::new(settings_path);
            let settings = settings_state.get();
            app.manage(settings_state);

            app.handle().plugin(
                tauri_plugin_global_shortcut::Builder::new()
                    .with_handler(hotkey_handler)
                    .build(),
            )?;
            // Even if another app has taken the hotkey, do not crash;
            // continue the launch without a hotkey (it can be re-enabled later in the settings).
            if let Err(error) = app.state::<hotkey::HotkeyState>().lock().register_stored(
                &settings,
                &mut hotkey::PluginRegistrar(app.handle()),
            ) {
                eprintln!(
                    "Could not initialize the global hotkey ({}). \
                     Another app may be using the same key: {error}",
                    settings.hotkey
                );
            }
            // Even if the pipe cannot be created (another instance is running, for example), log it and continue the launch.
            ipc::spawn_server(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            recording::list_monitors,
            recording::list_windows,
            recording::start_recording,
            recording::stop_recording,
            recording::recording_status,
            recording::set_hotkey_target,
            recording::reveal_in_folder,
            settings::get_settings,
            settings::update_settings,
            hotkey::begin_hotkey_capture,
            hotkey::end_hotkey_capture,
            hotkey::apply_hotkey
        ])
        .on_window_event(|window, event| {
            if matches!(event, tauri::WindowEvent::CloseRequested { .. }) {
                let state = window.state::<RecordingState>();
                if let Err(error) = recording::finalize_on_exit(state.inner()) {
                    eprintln!("Failed to finalize the recording: {error}");
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
