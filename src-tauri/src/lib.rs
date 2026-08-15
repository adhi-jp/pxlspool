mod audio;
mod lossless;
mod recording;

use recording::RecordingState;
use tauri::Manager;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .manage(RecordingState::default())
        .invoke_handler(tauri::generate_handler![
            recording::list_monitors,
            recording::list_windows,
            recording::start_recording,
            recording::stop_recording,
            recording::is_recording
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
