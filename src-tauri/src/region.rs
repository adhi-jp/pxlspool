// The overlay window for choosing the region. select_region opens a borderless, transparent window covering
// the chosen monitor and waits until the selection is confirmed or canceled there.
// Region selection only decides the recording target; it does not start or stop recording.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use serde::Serialize;
use tauri::{
    AppHandle, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder,
};
use tokio::sync::oneshot;

use crate::i18n::{self, Locale};
#[cfg(target_os = "linux")]
use crate::ipc_protocol::CaptureTarget;
#[cfg(target_os = "windows")]
use crate::recording::find_selected_monitor;
use crate::recording::{CaptureRegion, ExpectedMonitor};
use crate::settings::SettingsState;

// Prefix of the overlay labels. capabilities/region.json also matches on this name.
const OVERLAY_LABEL_PREFIX: &str = "region-selector-";

#[derive(Serialize)]
pub struct SelectedRegion {
    monitor_index: usize,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

// One open selection. Kept until the overlay is closed and the main window is restored.
struct Session {
    // Use a different name per selection so that a late destroy notification for the previous selection's overlay
    // does not end the new selection.
    label: String,
    // Used only by the first of confirm, cancel, and overlay destruction.
    sender: Option<oneshot::Sender<Option<CaptureRegion>>>,
}

#[derive(Default)]
pub struct RegionState {
    // Never hold the lock across an await.
    session: Mutex<Option<Session>>,
    serial: AtomicU64,
}

impl RegionState {
    fn session(&self) -> MutexGuard<'_, Option<Session>> {
        match self.session.lock() {
            Ok(session) => session,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn begin(&self) -> Result<(String, oneshot::Receiver<Option<CaptureRegion>>), String> {
        let mut session = self.session();
        if session.is_some() {
            return Err("The region selection overlay is already open".to_string());
        }
        let serial = self.serial.fetch_add(1, Ordering::Relaxed) + 1;
        let label = format!("{OVERLAY_LABEL_PREFIX}{serial}");
        let (sender, receiver) = oneshot::channel();
        *session = Some(Session {
            label: label.clone(),
            sender: Some(sender),
        });
        Ok((label, receiver))
    }

    fn end(&self) {
        *self.session() = None;
    }

    // True from the start of a selection until the main window has been queued to come back.
    pub(crate) fn is_selecting(&self) -> bool {
        self.session().is_some()
    }

    fn finish_if_overlay(&self, label: &str, region: Option<CaptureRegion>) {
        let sender = self
            .session()
            .as_mut()
            .filter(|session| session.label == label)
            .and_then(|session| session.sender.take());
        if let Some(sender) = sender {
            // Even if the receiver has stopped waiting, there is just no one to tell, which is fine.
            let _ = sender.send(region);
        }
    }

    // If the overlay closes without a confirm or cancel, end that selection as canceled.
    pub fn cancel_if_overlay(&self, label: &str) {
        self.finish_if_overlay(label, None);
    }
}

// Lets the user select a region and returns the confirmed region, or None if canceled.
// Creating a window deadlocks in a synchronous command, so this is an async command.
#[tauri::command]
pub async fn select_region(
    app: AppHandle,
    monitor_index: usize,
    expected_monitor: Option<ExpectedMonitor>,
) -> Result<Option<SelectedRegion>, String> {
    let state = app.state::<RegionState>();
    let (label, receiver) = state.begin()?;
    let result = match monitor_rect(&app, monitor_index, expected_monitor.as_ref()) {
        Ok((position, size)) => {
            minimize_main_window(&app);
            let result = open_and_wait(&app, &label, position, size, receiver).await;
            // Close the overlay and restore the main window, including when it failed.
            if let Some(overlay) = app.get_webview_window(&label) {
                if let Err(error) = overlay.destroy() {
                    log_error!("Could not close the region selection window: {error}");
                }
            }
            crate::restore_main_window(&app);
            result
        }
        Err(error) => Err(error),
    };
    state.end();
    Ok(result?.map(|region| SelectedRegion {
        monitor_index,
        x: region.x,
        y: region.y,
        width: region.width,
        height: region.height,
    }))
}

// Called by the overlay when the selection ends. A null region means canceled.
#[tauri::command]
pub fn finish_region_select(
    window: WebviewWindow,
    region: Option<CaptureRegion>,
    state: tauri::State<'_, RegionState>,
) {
    state.finish_if_overlay(window.label(), region);
}

// From a windows-capture monitor index, find the same monitor as Tauri handles it and its
// position and dimensions in physical pixels. Both have the same device name (\\.\DISPLAYn).
#[cfg(target_os = "windows")]
fn monitor_rect(
    app: &AppHandle,
    monitor_index: usize,
    expected_monitor: Option<&ExpectedMonitor>,
) -> Result<(PhysicalPosition<i32>, PhysicalSize<u32>), String> {
    let not_found = |detail: String| format!("Could not get the position of the selected monitor: {detail}");
    let device_name = find_selected_monitor(monitor_index, expected_monitor)?
        .device_name()
        .map_err(|error| not_found(error.to_string()))?;
    app.available_monitors()
        .map_err(|error| not_found(error.to_string()))?
        .into_iter()
        .find(|monitor| monitor.name() == Some(&device_name))
        .map(|monitor| (*monitor.position(), *monitor.size()))
        .ok_or_else(|| "Could not get the position of the selected monitor".to_string())
}

#[cfg(target_os = "linux")]
fn monitor_rect(
    _app: &AppHandle,
    monitor_index: usize,
    _expected_monitor: Option<&ExpectedMonitor>,
) -> Result<(PhysicalPosition<i32>, PhysicalSize<u32>), String> {
    let source = crate::x11::resolve(Some(&CaptureTarget::Monitor { monitor_index }))?;
    Ok((
        PhysicalPosition::new(source.x as i32, source.y as i32),
        PhysicalSize::new(source.width, source.height),
    ))
}

async fn open_and_wait(
    app: &AppHandle,
    label: &str,
    position: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
    receiver: oneshot::Receiver<Option<CaptureRegion>>,
) -> Result<Option<CaptureRegion>, String> {
    let open_error = |error: tauri::Error| format!("Could not open the region selection: {error}");
    let language = app.state::<SettingsState>().lock().language;
    let locale = language.resolve(i18n::os_locale());
    let url = region_url(size, locale);
    let overlay = WebviewWindowBuilder::new(app, label, WebviewUrl::App(url.into()))
        .title(locale.region_title())
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .shadow(false)
        .focused(true)
        // Show it only after matching the position and dimensions in physical pixels.
        .visible(false)
        .build()
        .map_err(open_error)?;
    overlay.set_position(position).map_err(open_error)?;
    overlay.set_size(size).map_err(open_error)?;
    overlay.show().map_err(open_error)?;
    overlay.set_focus().map_err(open_error)?;
    // A sender dropped without being used is also treated as a cancel.
    Ok(receiver.await.unwrap_or(None))
}

fn region_url(size: PhysicalSize<u32>, locale: Locale) -> String {
    // The overlay uses physical pixels for its selection limits.
    format!(
        "region?width={}&height={}&lang={}",
        size.width,
        size.height,
        locale.as_str()
    )
}

fn minimize_main_window(app: &AppHandle) {
    let Some(window) = app.get_webview_window(crate::MAIN_WINDOW_LABEL) else {
        log_error!("Could not find the main window to minimize during region selection");
        return;
    };
    if let Err(error) = window.minimize() {
        log_error!("Could not minimize the main window during region selection: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot::error::TryRecvError;

    #[test]
    fn region_url_and_title_use_the_same_locale() {
        let size = PhysicalSize::new(1920, 1080);
        assert_eq!(
            region_url(size, Locale::En),
            "region?width=1920&height=1080&lang=en"
        );
        assert_eq!(Locale::En.region_title(), "Region selection");
        assert_eq!(
            region_url(size, Locale::Ja),
            "region?width=1920&height=1080&lang=ja"
        );
        assert_eq!(Locale::Ja.region_title(), "録画範囲の選択");
    }

    #[test]
    fn region_state_delivers_only_the_first_result_of_its_own_overlay() {
        let state = RegionState::default();
        let (label, mut receiver) = state.begin().expect("the first selection should open");
        assert_eq!(
            state.begin().err().as_deref(),
            Some("The region selection overlay is already open")
        );

        // Closing the overlay of a different selection does not end this selection.
        state.cancel_if_overlay(&format!("{label}-other"));
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));

        let region = CaptureRegion {
            x: 10,
            y: 20,
            width: 640,
            height: 360,
        };
        state.finish_if_overlay(&format!("{label}-other"), Some(region));
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
        state.finish_if_overlay(&label, Some(region));
        assert_eq!(receiver.try_recv(), Ok(Some(region)));

        // A second or later confirm or cancel does nothing.
        state.finish_if_overlay(&label, None);
        state.cancel_if_overlay(&label);
        let session = state.session();
        let session = session.as_ref().expect("the selection should remain until it is ended");
        assert_eq!(session.label, label);
        assert!(session.sender.is_none());
    }
}
