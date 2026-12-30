// eprintln! panics when nobody reads stderr anymore, which ends the thread that reports the error.
macro_rules! log_error {
    ($($message:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($message)*);
    }};
}

#[cfg(windows)]
mod audio;
mod disk;
#[cfg(target_os = "linux")]
mod ffmpeg_keeper;
mod hotkey;
mod i18n;
mod identifier_migration;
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
mod update;
#[cfg(target_os = "linux")]
mod x11;

use std::ffi::OsStr;
use std::io::Write;

use recording::RecordingState;
use tauri::{Manager, RunEvent};
use tauri_plugin_global_shortcut::{Shortcut, ShortcutEvent, ShortcutState};
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MB_TOPMOST,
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

fn launched_in_background<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    args.into_iter().any(|arg| arg.as_ref() == OsStr::new(BACKGROUND_ARG))
}

// The label of the main window in tauri.conf.json (the default value of label).
const MAIN_WINDOW_LABEL: &str = "main";

// A CLI-only instance creates its first window and registers the shortcut only
// when a normal launch asks it to become an interactive app.
fn create_main_window(app: &tauri::AppHandle) -> tauri::Result<tauri::WebviewWindow> {
    let config = app
        .config()
        .app
        .windows
        .iter()
        .find(|config| config.label == MAIN_WINDOW_LABEL)
        .ok_or(tauri::Error::WindowNotFound)?;
    let window = tauri::WebviewWindowBuilder::from_config(app, config)?.build()?;
    #[cfg(windows)]
    region::watch_displays(&window);
    let settings = app.state::<settings::SettingsState>().get();
    // Even if another app has taken the hotkey, do not crash;
    // continue the launch without a hotkey (it can be re-enabled later in the settings).
    if let Err(error) = app.state::<hotkey::HotkeyState>().lock().register_stored(
        &settings,
        &mut hotkey::PluginRegistrar(app),
    ) {
        log_error!(
            "Could not initialize the global hotkey ({}). \
             Another app may be using the same key: {error}",
            settings.hotkey
        );
    }
    Ok(window)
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
        log_error!("Could not find the main window to restore");
        return;
    };
    // Queue the restore on the same path as any pending minimize request.
    if let Err(error) = window.unminimize() {
        log_error!("Could not restore the main window: {error}");
    }
    // A stop holds the recording lock. Do not wait for the UI thread.
    if let Err(error) = app.run_on_main_thread(move || {
        if let Err(error) = present_main_window(&window) {
            log_error!("{error}");
        }
    }) {
        log_error!("Could not restore the main window: {error}");
    }
}

fn close_from_cli(app: &tauri::AppHandle) {
    // Window and tray operations belong on the main thread. Exit even if the event loop is gone.
    let handle = app.clone();
    if let Err(error) = app.run_on_main_thread(move || close_app(&handle, true)) {
        log_error!("Could not close pxlspool on the main thread: {error}");
        finalize_and_exit(app, true);
    }
}

// Ctrl+C, a closed terminal and a session end save the recording as the close button does.
#[cfg(target_os = "linux")]
fn close_on_signals(app: &tauri::AppHandle) {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // nohup starts the app this way so that it outlives the terminal.
        if is_ignored(signal) {
            continue;
        }
        let app = app.clone();
        gtk::glib::unix_signal_add(signal, move || {
            if app.state::<RecordingState>().begin_closing().is_some() {
                // Nobody may be there to close a dialog.
                close_app(&app, false);
            }
            gtk::glib::ControlFlow::Continue
        });
    }
}

#[cfg(target_os = "linux")]
fn is_ignored(signal: i32) -> bool {
    // SAFETY: sigaction is a C struct for which zero is valid. Without a new action the call only
    // writes the current one to it.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut current) == 0
            && current.sa_sigaction == libc::SIG_IGN
    }
}

// Closing the main window finalizes the recording, then exits the app. Finalizing
// can take minutes, so hide the windows and wait on another thread without blocking the UI thread.
fn close_app(app: &tauri::AppHandle, show_errors: bool) {
    for (label, window) in app.webview_windows() {
        if let Err(error) = window.hide() {
            log_error!("Could not hide the window ({label}): {error}");
        }
    }
    // Nothing may show the window again while the recording is finalized.
    #[cfg(windows)]
    tray::remove_icon(app);
    let handle = app.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("pxlspool-exit-finalize".to_string())
        .spawn(move || finalize_and_exit(&handle, show_errors))
    {
        log_error!("Could not start the recording finalization thread: {error}");
        // Even without the thread, wait on the UI thread to finalize the recording, then exit.
        finalize_and_exit(app, show_errors);
    }
}

fn finalize_and_exit(app: &tauri::AppHandle, show_errors: bool) {
    // finalize_on_exit releases the lock before it returns. Even if the end of the session arrives while the
    // message is shown, the finalization in RunEvent::Exit does not wait for this message.
    let state = app.state::<RecordingState>();
    if let Err(error) = recording::finalize_on_exit(state.inner()) {
        log_error!("Failed to finalize the recording: {error}");
        if !show_errors {
            app.exit(0);
            return;
        }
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
        log_error!("Could not show the finalization error: {error}");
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
        log_error!("{text}\nCould not display the error dialog: {error}");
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
    if event.state == ShortcutState::Pressed {
        if let Some(registration) = app.state::<hotkey::HotkeyState>().registration(shortcut) {
            recording::toggle_from_hotkey(app, registration);
        }
    }
}

// Claims the CLI endpoint before Tauri and settings start. A second launch hands off to the owner.
// On Windows, endpoint failures allow the existing fallback launch without CLI control.
fn claim_instance(
    background: bool,
    identifier: &str,
    claim: Result<ipc::Listener, ipc::ListenError>,
) -> Option<ipc::Listener> {
    let endpoint = match claim {
        Ok(listener) => return Some(listener),
        Err(ipc::ListenError::NameTaken(endpoint)) => endpoint,
        #[cfg(windows)]
        Err(ipc::ListenError::Failed(error)) => {
            log_error!(
                "Could not create the named pipe for the CLI. The app cannot be controlled from the CLI: {error}"
            );
            return None;
        }
        #[cfg(target_os = "linux")]
        Err(ipc::ListenError::Failed(error)) => {
            log_error!("Could not claim the pxlspool CLI socket: {error}");
            std::process::exit(1);
        }
    };
    // For a launch from the CLI, the CLI only needs to connect to the running app, so exit showing nothing.
    if background {
        std::process::exit(0);
    }
    handle_handoff(identifier, ipc::show_running_instance(&endpoint));
    None
}

fn handle_handoff(identifier: &str, handoff: ipc::Handoff) {
    match handoff {
        ipc::Handoff::Shown => std::process::exit(0),
        #[cfg(windows)]
        ipc::Handoff::OtherOwner => {
            log_error!(
                "Did not connect because the pxlspool pipe belongs to another user. \
                 The app cannot be controlled from the CLI"
            );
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

// At a sign-out or shutdown, Windows ends the processes with the highest level first. If FFmpeg went
// before the app, a lossless recording would stay behind as temporary files.
#[cfg(windows)]
fn end_before_ffmpeg() {
    use windows_sys::Win32::System::Threading::SetProcessShutdownParameters;

    // Every process starts at 0x280, so FFmpeg stays there.
    // SAFETY: the function takes no pointers.
    if unsafe { SetProcessShutdownParameters(0x300, 0) } == 0 {
        log_error!("Could not set the order of the shutdown: {}", std::io::Error::last_os_error());
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    #[cfg(target_os = "linux")]
    if ffmpeg_keeper::selected(&arguments) {
        ffmpeg_keeper::run(&arguments[1..]);
    }
    if let Some(text) = startup_text(&arguments) {
        let _ = writeln!(std::io::stdout(), "{text}");
        return;
    }
    if arguments.iter().any(|argument| argument == update::start::RESTARTED_ARG)
        && !update::start::wait_for_hand_over()
    {
        return;
    }
    #[cfg(windows)]
    end_before_ffmpeg();
    let background = launched_in_background(&arguments);
    // Check before starting Tauri, so that a second launch does not duplicate recordings or settings.
    let context = tauri::generate_context!();
    let identifier = &context.config().identifier;
    let installation =
        update::Installation::find(context.config(), &context.package_info().version);
    let update_lock = match installation.as_ref().map_or(Ok(None), |installation| {
        update::start::begin(installation, &arguments, || settings::auto_update_at_launch(identifier))
    }) {
        Ok(lock) => lock,
        Err(update::start::StartError::Busy) => {
            if !background {
                handle_handoff(identifier, ipc::show_current_instance());
            }
            return;
        }
        Err(update::start::StartError::Incomplete(detail)) => {
            let message = i18n::launch_locale(identifier).incomplete_update();
            log_error!("{message}\n{detail}");
            if !background {
                show_error_message(message);
            }
            std::process::exit(1);
        }
    };
    let claim = ipc::listen();
    drop(update_lock);
    let listener = claim_instance(background, identifier, claim);
    let claimed = listener.is_some();
    // A background instance without a listener could never receive a command.
    if background && listener.is_none() {
        std::process::exit(1);
    }
    // Runs under the per-user claim, before anything reads the settings or creates the app folders.
    identifier_migration::run(&context.config().identifier);
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(RecordingState::default())
        .manage(hotkey::HotkeyState::default())
        .manage(region::RegionState::default())
        .manage(update::Updates::new(installation))
        .setup(move |app| {
            let settings_path = app
                .path()
                .app_config_dir()?
                .join(settings::SETTINGS_FILE_NAME);
            let settings_state = settings::SettingsState::new(settings_path);
            app.manage(settings_state);

            app.handle().plugin(
                tauri_plugin_global_shortcut::Builder::new()
                    .with_handler(hotkey_handler)
                    .build(),
            )?;
            #[cfg(target_os = "linux")]
            close_on_signals(app.handle());
            if !background {
                create_main_window(app.handle())?;
            }
            // The Windows fallback can start without CLI control.
            if let Some(listener) = listener {
                ipc::spawn_server(app.handle().clone(), listener);
            }
            update::spawn(app.handle(), claimed);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            recording::list_monitors,
            recording::list_windows,
            recording::start_recording,
            recording::stop_recording,
            recording::recording_status,
            recording::acknowledge_recording_failure,
            recording::set_hotkey_target,
            recording::confirm_hotkey_start,
            recording::reveal_in_folder,
            region::select_region,
            region::finish_region_select,
            region::region_loupe,
            region::region_loupe_hidden,
            settings::get_settings,
            settings::update_settings,
            i18n::system_locale,
            hotkey::begin_hotkey_capture,
            hotkey::end_hotkey_capture,
            hotkey::apply_hotkey,
            #[cfg(windows)]
            hotkey::hotkey_key_name,
            #[cfg(windows)]
            hotkey::hotkey_key_label,
            update::update_status,
            update::restart_for_update,
            update::open_release_page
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
                if window.state::<RecordingState>().begin_closing_from_window().is_some() {
                    close_app(window.app_handle(), true);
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
                log_error!("Failed to finalize the recording: {error}");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn keeper_argument_is_only_recognised_in_first_position() {
        assert!(ffmpeg_keeper::selected(&["--ffmpeg-keeper".into(), "program".into()]));
        assert!(!ffmpeg_keeper::selected(&["--version".into(), "--ffmpeg-keeper".into()]));
        assert!(!ffmpeg_keeper::selected(&[]));
    }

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
    fn logging_survives_a_stderr_that_nobody_reads() {
        const CHILD: &str = "PXLSPOOL_TEST_CLOSED_STDERR";
        if std::env::var_os(CHILD).is_some() {
            // The parent closes stdin once nobody reads stderr anymore.
            std::io::stdin().read_line(&mut String::new()).unwrap();
            log_error!("nobody reads {}", "this");
            return;
        }
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture", "tests::logging_survives_a_stderr_that_nobody_reads"])
            .env(CHILD, "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        drop(child.stderr.take());
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn background_launch_is_detected_only_with_the_background_argument() {
        let app = "C:\\pxlspool\\pxlspool.exe";
        assert!(launched_in_background([app, "--background"]));
        assert!(!launched_in_background([app]));
    }
}
