// With "Minimize to the system tray" on, a minimized main window leaves the taskbar and waits behind a
// tray icon that exists only while the window is stored there. Storing and restoring run as one closure
// on the main thread and read the live state when they run, because a request can arrive late: a minimize
// that has been undone, a region selection, or an app that has begun closing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use tauri::menu::{Menu, MenuEvent, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, UserAttentionType, WebviewWindow};
use windows_sys::Win32::Foundation::{FALSE, HWND};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IsIconic, IsWindowVisible, ShowWindow, SW_SHOWMINNOACTIVE,
};

use crate::i18n::{self, Locale};
use crate::recording::RecordingState;
use crate::region::RegionState;
use crate::settings::SettingsState;

const TRAY_ID: &str = "main";
const SHOW_ITEM: &str = "tray-show";
const EXIT_ITEM: &str = "tray-exit";
const CLOSING: &str = "pxlspool is closing. Launch it again after it exits";

// Set while the size warning of a CLI start keeps the minimized window on the taskbar so that its
// button can flash. It lasts until the window is restored, also after the recording has ended.
static KEPT_ON_TASKBAR: AtomicBool = AtomicBool::new(false);

// What decides whether a minimized main window goes to the tray.
#[derive(Clone, Copy)]
struct Conditions {
    enabled: bool,
    minimized: bool,
    closing: bool,
    // The window is minimized only for the moment the region overlay is open.
    selecting_region: bool,
    kept_on_taskbar: bool,
}

fn stores(conditions: Conditions) -> bool {
    conditions.enabled
        && conditions.minimized
        && !conditions.closing
        && !conditions.selecting_region
        && !conditions.kept_on_taskbar
}

// Called on the main thread for every size change of the main window, including a minimize by the
// title bar, the system menu, the taskbar, or a quiet minimize from the CLI.
pub(crate) fn window_resized(window: &tauri::Window) {
    if !window.is_minimized().unwrap_or(false) {
        // The window is back, so a later minimize stores it again.
        KEPT_ON_TASKBAR.store(false, Ordering::SeqCst);
        return;
    }
    // Settings are managed after the main window is created. A launch from the CLI is stored at the
    // end of setup instead.
    if window.try_state::<SettingsState>().is_none() {
        return;
    }
    // A settings change holds the settings lock while it waits for the main thread to register the
    // hotkey, so the settings are read on another thread. Queuing the store from there also makes it
    // run after the native minimize, which is still running during this event, has returned.
    let app = window.app_handle().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (enabled, language) = {
            let settings = app.state::<SettingsState>();
            let settings = settings.lock();
            (settings.minimize_to_tray, settings.language)
        };
        if !enabled {
            return;
        }
        let locale = language.resolve(i18n::os_locale());
        let handle = app.clone();
        if let Err(error) = app.run_on_main_thread(move || store(&handle, enabled, locale)) {
            eprintln!("Could not move the main window to the tray: {error}");
        }
    });
}

// Run on the main thread, with the setting and the menu language read by the caller. Moves the
// minimized main window to the tray if the live state allows it. If the icon cannot be shown, the
// window stays minimized on the taskbar.
pub(crate) fn store(app: &AppHandle, enabled: bool, locale: Locale) {
    let Some(window) = app.get_webview_window(crate::MAIN_WINDOW_LABEL) else {
        return;
    };
    let conditions = Conditions {
        enabled,
        minimized: window.is_minimized().unwrap_or(false),
        closing: app.state::<RecordingState>().is_closing(),
        selecting_region: app.state::<RegionState>().is_selecting(),
        kept_on_taskbar: KEPT_ON_TASKBAR.load(Ordering::SeqCst),
    };
    if !stores(conditions) || app.tray_by_id(TRAY_ID).is_some() {
        return;
    }
    // Tao acts on the state it has recorded. A minimize it did not perform itself (the taskbar or a
    // quiet minimize from the CLI) must be recorded before hiding, or tao rewrites the window style
    // and the window can no longer be restored. minimize only rereads the real state here.
    if let Err(error) = window.minimize() {
        eprintln!("Could not record the minimized state of the main window: {error}");
        return;
    }
    match add_icon(app, locale) {
        Ok(true) => {}
        Ok(false) => {
            eprintln!("The shell did not show the tray icon. The window stays on the taskbar");
            return;
        }
        Err(error) => {
            eprintln!("Could not create the tray icon. The window stays on the taskbar: {error}");
            remove_icon(app);
            return;
        }
    }
    if let Err(error) = window.hide() {
        eprintln!("Could not hide the main window: {error}");
        remove_icon(app);
    }
}

// Returns whether the shell shows the icon. Building succeeds even when the shell refused it, and only
// an icon the shell knows has a position.
fn add_icon(app: &AppHandle, locale: Locale) -> tauri::Result<bool> {
    let Some(image) = app.default_window_icon().cloned() else {
        return Ok(false);
    };
    let show = MenuItem::with_id(app, SHOW_ITEM, locale.tray_show(), true, None::<&str>)?;
    let exit = MenuItem::with_id(app, EXIT_ITEM, locale.tray_exit(), true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &exit])?;
    let icon = TrayIconBuilder::with_id(TRAY_ID)
        .icon(image)
        .tooltip("pxlspool")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .build(app)?;
    if icon.rect()?.is_some() {
        return Ok(true);
    }
    remove_icon(app);
    Ok(false)
}

// Run on the main thread. Tauri keeps the icon until it is removed by its id.
pub(crate) fn remove_icon(app: &AppHandle) {
    drop(app.remove_tray_by_id(TRAY_ID));
}

// Run on the main thread. Brings the main window back from the tray or the taskbar to its previous size
// or maximized state, and to the front as far as Windows allows.
fn restore(app: &AppHandle) -> Result<(), String> {
    if app.state::<RecordingState>().is_closing() {
        return Err(CLOSING.to_string());
    }
    let window = app
        .get_webview_window(crate::MAIN_WINDOW_LABEL)
        .ok_or_else(|| "Could not find the main window".to_string())?;
    KEPT_ON_TASKBAR.store(false, Ordering::SeqCst);
    // Show before restoring: tao hides again a window it has recorded as hidden whenever it changes the
    // window state, and it focuses only a window it has recorded as visible and not minimized.
    window
        .show()
        .map_err(|error| format!("Could not show the window: {error}"))?;
    window
        .unminimize()
        .map_err(|error| format!("Could not restore the window: {error}"))?;
    let focused = window
        .set_focus()
        .map_err(|error| format!("Could not bring the window to the front: {error}"));
    // Remove the icon only once the window is back, so the window is never hidden without one.
    remove_icon(app);
    focused
}

// For a stop or the end of a region selection. Those hold locks, so this only queues the restore,
// behind any minimize that is already queued, and never waits for the main thread.
pub(crate) fn restore_later(app: &AppHandle) {
    let handle = app.clone();
    if let Err(error) = app.run_on_main_thread(move || restore_unless_closing(&handle)) {
        eprintln!("Could not restore the main window: {error}");
    }
}

// For a second launch, which holds no lock and must learn whether the window came back.
pub(crate) fn restore_and_wait(app: &AppHandle, timeout: Duration) -> Result<(), String> {
    let (result, reply) = mpsc::channel();
    let handle = app.clone();
    app.run_on_main_thread(move || {
        let _ = result.send(restore(&handle));
    })
    .map_err(|error| format!("Could not bring the window to the front: {error}"))?;
    reply
        .recv_timeout(timeout)
        .map_err(|error| format!("Could not bring the window to the front: {error}"))?
}

// For "Minimize when recording starts" on a CLI start, which must not move the focus, while Tauri's own
// minimize activates another window. The caller holds the recording lock, so this only queues the work
// and never waits for the main thread.
pub(crate) fn minimize_quietly(app: &AppHandle) {
    let handle = app.clone();
    if let Err(error) = app.run_on_main_thread(move || minimize_without_activation(&handle)) {
        eprintln!("Could not minimize the window after recording started: {error}");
    }
}

fn minimize_without_activation(app: &AppHandle) {
    if app.state::<RecordingState>().is_closing() {
        return;
    }
    let Some(window) = app.get_webview_window(crate::MAIN_WINDOW_LABEL) else {
        eprintln!("Could not find the main window to minimize after recording started");
        return;
    };
    match window.hwnd() {
        // A window in the tray is hidden. Minimizing it would put it back on the taskbar, so leave it there.
        // SAFETY: the handle belongs to the main window, which this thread owns.
        Ok(hwnd) => unsafe {
            if IsWindowVisible(hwnd.0) != FALSE {
                ShowWindow(hwnd.0, SW_SHOWMINNOACTIVE);
            }
        },
        Err(error) => eprintln!("Could not get the main window handle: {error}"),
    }
}

// The size warning of a CLI start flashes the taskbar button, which a window in the tray does not have.
// It is queued behind the minimize of that start. One closure keeps the window on the taskbar and
// flashes, so that a store queued in between cannot hide the button again. Nothing here activates the window.
pub(crate) fn request_attention(app: &AppHandle) {
    let handle = app.clone();
    if let Err(error) = app.run_on_main_thread(move || flash_on_taskbar(&handle)) {
        eprintln!("Could not flash the taskbar for the size warning: {error}");
    }
}

fn flash_on_taskbar(app: &AppHandle) {
    if app.state::<RecordingState>().is_closing() {
        return;
    }
    let Some(window) = app.get_webview_window(crate::MAIN_WINDOW_LABEL) else {
        eprintln!("Could not find the main window to notify of the size warning");
        return;
    };
    match window.hwnd() {
        Ok(hwnd) => keep_on_taskbar(app, &window, hwnd.0),
        Err(error) => eprintln!("Could not get the main window handle: {error}"),
    }
    if let Err(error) = window.request_user_attention(Some(UserAttentionType::Critical)) {
        eprintln!("Could not flash the taskbar for the size warning: {error}");
    }
}

fn keep_on_taskbar(app: &AppHandle, window: &WebviewWindow, hwnd: HWND) {
    // SAFETY: hwnd is the handle of the main window, which this thread owns, so the calls below
    // complete here.
    let (visible, minimized) = unsafe { (IsWindowVisible(hwnd) != FALSE, IsIconic(hwnd) != FALSE) };
    if !minimized {
        return;
    }
    // Set before anything changes, so that a store already queued leaves the window alone.
    KEPT_ON_TASKBAR.store(true, Ordering::SeqCst);
    if !visible {
        // Tao's own show would activate the stored window.
        // SAFETY: as above.
        unsafe { ShowWindow(hwnd, SW_SHOWMINNOACTIVE) };
        // Have tao record that the window is visible again, or its next state change hides it. The
        // window is already shown, so this changes nothing on screen.
        if let Err(error) = window.show() {
            eprintln!("Could not record the visible state of the main window: {error}");
        }
        remove_icon(app);
    }
    // Have tao record a minimize it did not perform itself, so that it flashes a minimized window.
    // minimize only rereads the real state here.
    if let Err(error) = window.minimize() {
        eprintln!("Could not record the minimized state of the main window: {error}");
    }
}

// Registered once on the app builder. Only the release of the left button restores the window, so a
// double click does not restore it twice.
pub(crate) fn icon_event(app: &AppHandle, event: TrayIconEvent) {
    if let TrayIconEvent::Click {
        button: MouseButton::Left,
        button_state: MouseButtonState::Up,
        ..
    } = event
    {
        restore_unless_closing(app);
    }
}

// Registered once on the app builder. Exit takes the same path as the close button.
pub(crate) fn menu_event(app: &AppHandle, event: MenuEvent) {
    if event.id().0 == SHOW_ITEM {
        restore_unless_closing(app);
    } else if event.id().0 == EXIT_ITEM && app.state::<RecordingState>().begin_closing().is_some() {
        crate::close_app(app);
    }
}

// A closing app hides its windows on purpose, so a late request is dropped without a message.
fn restore_unless_closing(app: &AppHandle) {
    if app.state::<RecordingState>().is_closing() {
        return;
    }
    if let Err(error) = restore(app) {
        eprintln!("{error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STORED: Conditions = Conditions {
        enabled: true,
        minimized: true,
        closing: false,
        selecting_region: false,
        kept_on_taskbar: false,
    };

    #[test]
    fn a_minimized_window_is_stored_only_when_nothing_holds_it_on_the_taskbar() {
        assert!(stores(STORED));
        for (case, conditions) in [
            (
                "setting off",
                Conditions {
                    enabled: false,
                    ..STORED
                },
            ),
            (
                "not minimized",
                Conditions {
                    minimized: false,
                    ..STORED
                },
            ),
            (
                "closing",
                Conditions {
                    closing: true,
                    ..STORED
                },
            ),
            (
                "region selection",
                Conditions {
                    selecting_region: true,
                    ..STORED
                },
            ),
            (
                "size warning",
                Conditions {
                    kept_on_taskbar: true,
                    ..STORED
                },
            ),
        ] {
            assert!(!stores(conditions), "{case}");
        }
    }
}
