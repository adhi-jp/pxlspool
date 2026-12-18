#[cfg(windows)]
mod audio;
mod hotkey;
mod i18n;
mod input_log;
mod ipc;
mod ipc_protocol;
#[cfg(windows)]
mod lossless;
mod recording;
mod region;
mod settings;
#[cfg(windows)]
mod tray;
#[cfg(target_os = "linux")]
mod x11;

use std::ffi::OsStr;
use std::io::Write;

use recording::RecordingState;
use tauri::{Manager, RunEvent};
use tauri_plugin_global_shortcut::{Shortcut, ShortcutEvent, ShortcutState};
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, ShowWindow, MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MB_TOPMOST,
    SW_SHOWMINNOACTIVE,
};

const VERSION: &str = concat!("pxlspool ", env!("CARGO_PKG_VERSION"));
const HELP: &str = concat!(
    "pxlspool ",
    env!("CARGO_PKG_VERSION"),
    "\n",
    "Run pxlspool without arguments to open the app.\n",
    "  -h, --help   Show this help.\n",
    "  --version    Show the version.\n",
    "Scripts and agents control the app with pxlspool-cli. Run pxlspool-cli --help for commands."
);

fn startup_text<I, S>(args: I) -> Option<&'static str>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut text = None;
    for arg in args {
        match arg.as_ref().to_str() {
            Some("--help" | "-h") => return Some(HELP),
            Some("--version") => text = Some(VERSION),
            _ => {}
        }
    }
    text
}

// The argument pxlspool-cli adds when it launches the app.
const BACKGROUND_ARG: &str = "--background";

// Whether the CLI launched the app. In that case, so as not to take focus, the window is
// shown minimized without activating it.
fn launched_in_background<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    args.into_iter().any(|arg| arg.as_ref() == OsStr::new(BACKGROUND_ARG))
}

// The label of the main window in tauri.conf.json (the default value of label).
const MAIN_WINDOW_LABEL: &str = "main";

// tauri.conf.json turns off automatic creation of the main window, so it is created here from that config.
// A normal launch creates it as configured, then shows and activates it as before.
// A launch from the CLI creates it hidden and not focused on creation,
// and shows it minimized without activating it.
// If the window cannot be created, the launch is aborted, as when Tauri fails to create it automatically.
fn create_main_window(app: &tauri::App, background: bool) -> tauri::Result<()> {
    let config = app
        .config()
        .app
        .windows
        .iter()
        .find(|config| config.label == MAIN_WINDOW_LABEL)
        .ok_or(tauri::Error::WindowNotFound)?;
    let builder = tauri::WebviewWindowBuilder::from_config(app.handle(), config)?;
    if !background {
        builder.build()?;
        return Ok(());
    }
    // Begin hidden without focus so setup can apply the platform's minimized state before activation.
    let window = builder.visible(false).focused(false).build()?;
    show_minimized_without_activation(&window);
    Ok(())
}

// Shows a window created hidden and not focused on creation, without activating it,
// in the minimized state. On failure, logs it and continues the launch.
#[cfg(windows)]
fn show_minimized_without_activation(window: &tauri::WebviewWindow) {
    // show on a window with this setting does not activate it.
    if let Err(error) = window.show() {
        eprintln!("Could not show the main window: {error}");
        return;
    }
    let hwnd = match window.hwnd() {
        Ok(hwnd) => hwnd.0,
        Err(error) => {
            eprintln!("Could not get the main window handle: {error}");
            return;
        }
    };
    // Tauri's minimize performs a minimize that activates another window (SW_MINIMIZE),
    // so minimize directly with Win32 without activating. show restores a minimized
    // window, so it is done before minimizing.
    // setup runs on the main thread that owns the window, so ShowWindow completes
    // here. The return value is the previous visibility state and does not indicate failure.
    // SAFETY: hwnd is the handle of the main window, which is already created.
    unsafe { ShowWindow(hwnd, SW_SHOWMINNOACTIVE) };
    // Tauri (tao) operates the window based on the state it recorded itself, so have it
    // record the minimize. minimize only rereads and records the actual minimized state, and
    // does nothing to a window that is already minimized.
    if let Err(error) = window.minimize() {
        eprintln!("Could not sync the state of the minimized main window: {error}");
    }
}

#[cfg(target_os = "linux")]
fn show_minimized_without_activation(window: &tauri::WebviewWindow) {
    use gtk::prelude::{GtkWindowExt, WidgetExt};

    // Setup is on the UI thread. Apply the minimize and focus hints before mapping the window.
    match window.gtk_window() {
        Ok(window) => {
            window.set_focus_on_map(false);
            window.set_accept_focus(true);
            window.iconify();
            window.show();
        }
        Err(error) => eprintln!("Could not get the main window: {error}"),
    }
}

// Run on the UI thread. Tao can discard a focus request made immediately after
// unminimize, before the window manager reports the new state.
#[cfg(target_os = "linux")]
fn present_main_window(window: &tauri::WebviewWindow) -> Result<(), String> {
    use gtk::prelude::GtkWindowExt;

    if window.state::<RecordingState>().is_closing() {
        return Err("pxlspool is closing. Launch it again after it exits".to_string());
    }
    window
        .gtk_window()
        .map_err(|error| format!("Could not access the main window: {error}"))?
        .present();
    Ok(())
}

// A stop holds the recording lock. Do not wait for the UI thread.
#[cfg(windows)]
fn restore_main_window(app: &tauri::AppHandle) {
    tray::restore_later(app);
}

#[cfg(target_os = "linux")]
fn restore_main_window(app: &tauri::AppHandle) {
    if app.state::<RecordingState>().is_closing() {
        return;
    }
    let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) else {
        eprintln!("Could not find the main window to restore");
        return;
    };
    // Queue the restore on the same path as any pending minimize request.
    if let Err(error) = window.unminimize() {
        eprintln!("Could not restore the main window: {error}");
    }
    // A stop holds the recording lock. Do not wait for the UI thread.
    if let Err(error) = app.run_on_main_thread(move || {
        if let Err(error) = present_main_window(&window) {
            eprintln!("{error}");
        }
    }) {
        eprintln!("Could not restore the main window: {error}");
    }
}

fn close_from_cli(app: &tauri::AppHandle) {
    // Window and tray operations belong on the main thread. Exit even if the event loop is gone.
    let handle = app.clone();
    if let Err(error) = app.run_on_main_thread(move || close_app(&handle)) {
        eprintln!("Could not close pxlspool on the main thread: {error}");
        finalize_and_exit(app);
    }
}

// Closing the main window finalizes the recording, then exits the app. Finalizing
// can take minutes, so hide the windows and wait on another thread without blocking the UI thread.
fn close_app(app: &tauri::AppHandle) {
    for (label, window) in app.webview_windows() {
        if let Err(error) = window.hide() {
            eprintln!("Could not hide the window ({label}): {error}");
        }
    }
    // Nothing may show the window again while the recording is finalized.
    #[cfg(windows)]
    tray::remove_icon(app);
    let handle = app.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("pxlspool-exit-finalize".to_string())
        .spawn(move || finalize_and_exit(&handle))
    {
        eprintln!("Could not start the recording finalization thread: {error}");
        // Even without the thread, wait on the UI thread to finalize the recording, then exit.
        finalize_and_exit(app);
    }
}

fn finalize_and_exit(app: &tauri::AppHandle) {
    // finalize_on_exit releases the lock before it returns. Even if the end of the session arrives while the
    // message is shown, the finalization in RunEvent::Exit does not wait for this message.
    let state = app.state::<RecordingState>();
    if let Err(error) = recording::finalize_on_exit(state.inner()) {
        eprintln!("Failed to finalize the recording: {error}");
        let language = app.state::<settings::SettingsState>().lock().language;
        let locale = language.resolve(i18n::os_locale());
        show_finalization_error(app, locale.finalize_failed(&error));
    } else {
        app.exit(0);
    }
}

#[cfg(windows)]
fn show_finalization_error(app: &tauri::AppHandle, message: String) {
    show_error_message(&message);
    app.exit(0);
}

#[cfg(target_os = "linux")]
fn show_finalization_error(app: &tauri::AppHandle, message: String) {
    use gtk::prelude::{DialogExt, GtkWindowExt, WidgetExt};

    let app_handle = app.clone();
    if let Err(error) = app.run_on_main_thread(move || {
        let dialog = error_dialog(&message);
        dialog.connect_response(move |dialog, _| {
            dialog.hide();
            app_handle.exit(0);
        });
        dialog.present();
    }) {
        eprintln!("Could not show the finalization error: {error}");
        app.exit(0);
    }
}

// Every window is hidden or not yet created, so show an ownerless message box
// topmost and wait until it is closed.
#[cfg(windows)]
fn show_error_message(text: &str) {
    let text: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let caption: Vec<u16> = "pxlspool".encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: text and caption are NUL-terminated UTF-16 and live for the duration of the call.
    // NULL is passed for the owner window.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND | MB_TOPMOST,
        )
    };
}

#[cfg(target_os = "linux")]
fn show_error_message(text: &str) {
    use gtk::prelude::{DialogExt, GtkWindowExt, WidgetExt};

    if let Err(error) = gtk::init() {
        eprintln!("{text}\nCould not display the error dialog: {error}");
        return;
    }
    let dialog = error_dialog(text);
    dialog.present();
    dialog.run();
    dialog.hide();
}

#[cfg(target_os = "linux")]
fn error_dialog(text: &str) -> gtk::MessageDialog {
    use gtk::prelude::GtkWindowExt;

    let dialog = gtk::MessageDialog::builder()
        .title("pxlspool")
        .modal(true)
        .message_type(gtk::MessageType::Error)
        .buttons(gtk::ButtonsType::Ok)
        .text(text)
        .build();
    dialog.set_keep_above(true);
    dialog
}

fn hotkey_handler(app: &tauri::AppHandle, shortcut: &Shortcut, event: ShortcutEvent) {
    if event.state != ShortcutState::Pressed
        || !app.state::<hotkey::HotkeyState>().accepts(shortcut)
    {
        return;
    }

    let app = app.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("pxlspool-hotkey-toggle".to_string())
        .spawn(move || {
            if let Err(error) = recording::toggle_from_hotkey(&app) {
                eprintln!("Failed to run the hotkey action: {error}");
            }
        })
    {
        eprintln!("Could not start the hotkey handling thread: {error}");
    }
}

// Claims the CLI endpoint before Tauri and settings start. A second launch hands off to the owner.
// On Windows, endpoint failures allow the existing fallback launch without CLI control.
fn claim_instance(background: bool, identifier: &str) -> Option<ipc::Listener> {
    let endpoint = match ipc::listen() {
        Ok(listener) => return Some(listener),
        Err(ipc::ListenError::NameTaken(endpoint)) => endpoint,
        #[cfg(windows)]
        Err(ipc::ListenError::Failed(error)) => {
            eprintln!(
                "Could not create the named pipe for the CLI. The app cannot be controlled from the CLI: {error}"
            );
            return None;
        }
        #[cfg(target_os = "linux")]
        Err(ipc::ListenError::Failed(error)) => {
            eprintln!("Could not claim the pxlspool CLI socket: {error}");
            std::process::exit(1);
        }
    };
    // For a launch from the CLI, the CLI only needs to connect to the running app, so exit showing nothing.
    if background {
        std::process::exit(0);
    }
    match ipc::show_running_instance(&endpoint) {
        ipc::Handoff::Shown => std::process::exit(0),
        #[cfg(windows)]
        ipc::Handoff::OtherOwner => {
            eprintln!(
                "Did not connect because the pxlspool pipe belongs to another user. \
                 The app cannot be controlled from the CLI"
            );
            None
        }
        #[cfg(target_os = "linux")]
        ipc::Handoff::OtherOwner => {
            let locale = i18n::launch_locale(identifier);
            show_error_message(&locale.handoff_failed("The pxlspool socket belongs to another user"));
            std::process::exit(1);
        }
        #[cfg(windows)]
        ipc::Handoff::OtherSession => {
            let locale = i18n::launch_locale(identifier);
            show_error_message(locale.other_session());
            std::process::exit(0);
        }
        ipc::Handoff::Failed(reason) => {
            let locale = i18n::launch_locale(identifier);
            show_error_message(&locale.handoff_failed(&reason));
            #[cfg(windows)]
            std::process::exit(0);
            #[cfg(target_os = "linux")]
            std::process::exit(1);
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if let Some(text) = startup_text(std::env::args_os().skip(1)) {
        let _ = writeln!(std::io::stdout(), "{text}");
        return;
    }
    let background = launched_in_background(std::env::args_os());
    // Check before starting Tauri, so that a second launch does not duplicate recordings or settings.
    let context = tauri::generate_context!();
    let listener = claim_instance(background, &context.config().identifier);
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .manage(RecordingState::default())
        .manage(hotkey::HotkeyState::default())
        .manage(region::RegionState::default())
        .setup(move |app| {
            create_main_window(app, background)?;
            let settings_path = app
                .path()
                .app_config_dir()?
                .join(settings::SETTINGS_FILE_NAME);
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
            // The Windows fallback can start without CLI control.
            if let Some(listener) = listener {
                ipc::spawn_server(app.handle().clone(), listener);
            }
            // The window was minimized before the settings were available to move it to the tray.
            #[cfg(windows)]
            if background {
                let locale = settings.language.resolve(i18n::os_locale());
                tray::store(app.handle(), settings.minimize_to_tray, locale);
            }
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
            region::select_region,
            region::finish_region_select,
            settings::get_settings,
            settings::update_settings,
            i18n::system_locale,
            hotkey::begin_hotkey_capture,
            hotkey::end_hotkey_capture,
            hotkey::apply_hotkey
        ])
        .on_window_event(|window, event| match event {
            // Only closing the main window finalizes the recording and then exits.
            // Closing the region selection window does not touch the recording.
            tauri::WindowEvent::CloseRequested { api, .. }
                if window.label() == MAIN_WINDOW_LABEL =>
            {
                // Do not close while waiting for finalization; exit the app from another thread afterward.
                // Even if the region selection window is open, closing the main window exits the app.
                api.prevent_close();
                // Only the first close starts the exit. A close during finalization does nothing.
                if window.state::<RecordingState>().begin_closing().is_some() {
                    close_app(window.app_handle());
                }
            }
            #[cfg(windows)]
            tauri::WindowEvent::Resized(_) if window.label() == MAIN_WINDOW_LABEL => {
                tray::window_resized(window);
            }
            tauri::WindowEvent::Destroyed => {
                window
                    .state::<region::RegionState>()
                    .cancel_if_overlay(window.label());
            }
            _ => {}
        });
    // Each tray icon is built while the window is stored. Handlers given to an icon would be added
    // again on every build, so the app handles the events of every icon once.
    #[cfg(windows)]
    let builder = builder
        .on_menu_event(tray::menu_event)
        .on_tray_icon_event(tray::icon_event);
    let app = builder
        .build(context)
        .expect("error while building tauri application");
    app.run(|handle, event| {
        // On sign-out, restart, or shutdown, the event loop ends without a close action, and
        // once this handler returns, Windows ends the process. So for every way of ending,
        // finalize the recording here. If a close is already finalizing, wait for it on the same lock.
        if let RunEvent::Exit = event {
            let state = handle.state::<RecordingState>();
            // Even for an exit that starts here, refuse any later recording start.
            state.begin_closing();
            // The UI cannot be shown while the session is ending, so failures are only logged.
            if let Err(error) = recording::finalize_on_exit(state.inner()) {
                eprintln!("Failed to finalize the recording: {error}");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_help_and_version_print_text_instead_of_launching() {
        assert_eq!(startup_text(["--help"]), Some(HELP));
        assert_eq!(startup_text(["-h"]), Some(HELP));
        assert_eq!(startup_text(["--version"]), Some(VERSION));
        assert_eq!(startup_text(["--version", "--help"]), Some(HELP));
        assert_eq!(startup_text(["-h", "--version"]), Some(HELP));
        assert_eq!(startup_text(["--background", "--version"]), Some(VERSION));
        assert_eq!(startup_text(["--background"]), None);
        assert_eq!(startup_text(std::iter::empty::<&str>()), None);
        assert_eq!(startup_text(["--unknown"]), None);
        assert_eq!(startup_text(["--helpful", "--version=1"]), None);
    }

    #[test]
    fn background_launch_is_detected_only_with_the_background_argument() {
        let app = "C:\\pxlspool\\pxlspool.exe";
        assert!(launched_in_background([app, "--background"]));
        assert!(!launched_in_background([app]));
    }
}
