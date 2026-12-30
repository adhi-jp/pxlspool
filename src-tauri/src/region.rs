// The overlay window for choosing the region. select_region opens a borderless, transparent window covering
// the chosen monitor and waits until the selection is confirmed or canceled there.
// Region selection only decides the recording target; it does not start or stop recording.

#[cfg(windows)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{
    AppHandle, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
};
use tokio::sync::oneshot;
#[cfg(windows)]
use windows_capture::monitor::Monitor;

use crate::i18n::{self, Locale};
use crate::ipc_protocol::CaptureTarget;
#[cfg(target_os = "windows")]
use crate::recording::find_selected_monitor;
use crate::recording::{CaptureRegion, ExpectedMonitor, RecordingState};
use crate::settings::SettingsState;

#[cfg(target_os = "linux")]
#[path = "region/linux.rs"]
mod platform;
#[cfg(windows)]
#[path = "region/windows.rs"]
mod platform;

// Physical screen coordinates. Each native window is exactly one pixel thick.
// No shadow, fill or input surface may extend into the captured rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Line {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    white: bool,
}

fn outline(
    position: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
    rect: CaptureRegion,
    recording: bool,
) -> Vec<Line> {
    let mut lines = Vec::with_capacity(8);
    let right = rect.x + rect.width;
    let bottom = rect.y + rect.height;
    // While idle a flush edge can be drawn inward. During capture, omit
    // any stroke without space outside, even for a full-monitor selection.
    for offset in [1, 2] {
        let white = offset == 1;
        let left = rect.x.checked_sub(offset);
        let top = rect.y.checked_sub(offset);
        let end_x = (right + offset - 1 < size.width).then_some(right + offset - 1);
        let end_y = (bottom + offset - 1 < size.height).then_some(bottom + offset - 1);
        let edges = |start: Option<u32>, end: Option<u32>, limit: u32| {
            if recording {
                [start, end]
            } else {
                [
                    Some(start.unwrap_or(offset - 1)),
                    Some(end.unwrap_or(limit - offset)),
                ]
            }
        };
        for x in edges(left, end_x, size.width).into_iter().flatten() {
            lines.push(Line {
                x: position.x + x as i32,
                y: position.y + rect.y as i32,
                width: 1,
                height: rect.height,
                white,
            });
        }
        for y in edges(top, end_y, size.height).into_iter().flatten() {
            let start = left.unwrap_or(0);
            let end = end_x.map_or(size.width, |x| x + 1);
            lines.push(Line {
                x: position.x + start as i32,
                y: position.y + y as i32,
                width: end - start,
                height: 1,
                white,
            });
        }
    }
    lines
}

pub(crate) struct Guide {
    lines: Vec<Line>,
    _native: platform::Guide,
}

impl Guide {
    pub(crate) fn update_idle(
        current: &mut Option<Self>,
        target: Option<(&CaptureTarget, Option<&ExpectedMonitor>)>,
    ) {
        let Some((
            CaptureTarget::Region {
                monitor_index,
                x,
                y,
                width,
                height,
            },
            expected,
        )) = target
        else {
            *current = None;
            return;
        };
        let rect = CaptureRegion {
            x: *x,
            y: *y,
            width: *width,
            height: *height,
        };
        let Ok((position, size)) = monitor_rect(*monitor_index, expected) else {
            *current = None;
            return;
        };
        if rect.check_on_monitor(size.width, size.height).is_err() {
            *current = None;
            return;
        }
        let lines = outline(position, size, rect, false);
        if current.as_ref().is_some_and(|guide| guide.lines == lines) {
            return;
        }
        *current = None;
        *current = Self::show(
            lines,
            #[cfg(windows)]
            None,
        );
    }

    // Use the monitor that the capture actually opened. A second lookup
    // by index could refer to a different display by the time it starts.
    pub(crate) fn recording(
        #[cfg(windows)] monitor: Monitor,
        #[cfg(target_os = "linux")] monitor: CaptureRegion,
        rect: CaptureRegion,
    ) -> Option<Self> {
        #[cfg(windows)]
        let (position, size) = monitor_bounds(monitor).ok()?;
        #[cfg(target_os = "linux")]
        let (position, size) = (
            PhysicalPosition::new(monitor.x as i32, monitor.y as i32),
            PhysicalSize::new(monitor.width, monitor.height),
        );
        rect.check_on_monitor(size.width, size.height).ok()?;
        let lines = outline(position, size, rect, true);
        Self::show(
            lines,
            #[cfg(windows)]
            Some((monitor, position, size)),
        )
    }

    fn show(lines: Vec<Line>, #[cfg(windows)] capture: Option<platform::CaptureDisplay>) -> Option<Self> {
        if lines.is_empty() {
            return None;
        }
        match platform::Guide::show(
            lines.clone(),
            #[cfg(windows)]
            capture,
        ) {
            Ok(native) => Some(Self {
                lines,
                _native: native,
            }),
            Err(error) => {
                log_error!("Could not show the region outline: {error}");
                None
            }
        }
    }
}

use platform::Snapshot;

impl Snapshot {
    // The top left of the first included pixel is the center of the lens.
    // Return transparent pixels beyond the edges of this monitor.
    fn sample(&self, x: u32, y: u32) -> Vec<u8> {
        const SIDE: usize = 20;
        let mut rgba = vec![0; SIDE * SIDE * 4];
        for (i, pixel) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let sx = i64::from(x) + (i % SIDE) as i64 - (SIDE / 2) as i64;
            let sy = i64::from(y) + (i / SIDE) as i64 - (SIDE / 2) as i64;
            if (0..i64::from(self.width)).contains(&sx) && (0..i64::from(self.height)).contains(&sy) {
                let [r, g, b] = self.rgb(sx as u32, sy as u32);
                pixel.copy_from_slice(&[r, g, b, 255]);
            }
        }
        rgba
    }
}

#[tauri::command]
pub fn region_loupe(
    window: WebviewWindow,
    state: tauri::State<'_, RegionState>,
    x: u32,
    y: u32,
) -> Result<tauri::ipc::Response, ()> {
    state
        .session()
        .as_mut()
        .filter(|s| s.label == window.label() && s.sender.is_some())
        .and_then(|s| {
            let pixels = s.snapshot.as_ref()?.sample(x, y);
            s.sampled = true;
            Some(tauri::ipc::Response::new(pixels))
        })
        .ok_or(())
}

#[tauri::command]
pub fn region_loupe_hidden(window: WebviewWindow, state: tauri::State<'_, RegionState>) {
    state.loupe_hidden(window.label());
}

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

// One open selection. Kept until the overlay is closed and the target is published.
struct Session {
    // Use a different name per selection so that a late destroy notification for the previous selection's overlay
    // does not end the new selection.
    label: String,
    snapshot: Option<Snapshot>,
    interrupted: bool,
    // From the first successful sample until the picker acknowledges removal.
    sampled: bool,
    // Used only by the first of confirm, cancel, and overlay destruction.
    sender: Option<oneshot::Sender<Option<CaptureRegion>>>,
}

#[derive(Default)]
pub struct RegionState {
    // Never hold the lock across an await.
    session: Mutex<Option<Session>>,
    loupe_cleared: Condvar,
    serial: AtomicU64,
    // A redraw after a display change waits for the recording lifecycle lock.
    #[cfg(windows)]
    redraw_waiting: AtomicBool,
}

pub(crate) type Selection = (String, oneshot::Receiver<Option<CaptureRegion>>);

impl RegionState {
    fn session(&self) -> MutexGuard<'_, Option<Session>> {
        match self.session.lock() {
            Ok(session) => session,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    pub(crate) fn begin(&self) -> Result<Selection, String> {
        let mut session = self.session();
        if session.is_some() {
            return Err("The region selection overlay is already open".to_string());
        }
        let serial = self.serial.fetch_add(1, Ordering::Relaxed) + 1;
        let label = format!("{OVERLAY_LABEL_PREFIX}{serial}");
        let (sender, receiver) = oneshot::channel();
        *session = Some(Session {
            label: label.clone(),
            snapshot: None,
            interrupted: false,
            sampled: false,
            sender: Some(sender),
        });
        Ok((label, receiver))
    }

    fn interrupt(&self) -> Option<(String, bool)> {
        let mut guard = self.session();
        let session = guard.as_mut()?;
        session.interrupted = true;
        let had_snapshot = session.snapshot.take().is_some();
        (had_snapshot || session.sampled).then(|| (session.label.clone(), session.sampled))
    }

    // Return a label only if the WebView received pixels that it could still be displaying.
    pub(crate) fn clear_loupe(&self, app: &AppHandle) -> Option<String> {
        let (label, sampled) = self.interrupt()?;
        if let Some(window) = app.get_webview_window(&label) {
            let _ = window.eval("window.dispatchEvent(new Event('region-snapshot-ended'))");
        }
        sampled.then_some(label)
    }

    fn loupe_hidden(&self, label: &str) {
        if let Some(session) = self
            .session()
            .as_mut()
            .filter(|s| s.label == label && s.interrupted)
        {
            session.sampled = false;
            self.loupe_cleared.notify_all();
        }
    }

    pub(crate) fn wait_for_loupe(&self, label: &str, timeout: Duration) -> Result<(), String> {
        let pending = |s: &Option<Session>| s.as_ref().is_some_and(|s| s.label == label && s.sampled);
        let (session, _) = self
            .loupe_cleared
            .wait_timeout_while(self.session(), timeout, |s| pending(s))
            .unwrap_or_else(|error| error.into_inner());
        if pending(&session) {
            return Err("Could not hide the magnifier. Close the region picker and retry".to_string());
        }
        Ok(())
    }

    fn end(&self) {
        *self.session() = None;
        self.loupe_cleared.notify_all();
    }

    // The recording shortcut must not see the previous target when selection ends.
    pub(crate) fn is_selecting(&self) -> bool {
        self.session().is_some()
    }

    // Windows sends several messages for one display change, and a start or stop can hold the
    // lifecycle lock for long. A redraw that still waits also covers the later messages.
    #[cfg(windows)]
    pub(crate) fn request_redraw(&self, start_worker: impl FnOnce()) {
        if !self.redraw_waiting.swap(true, Ordering::AcqRel) {
            start_worker();
        }
    }

    // Call with the lifecycle lock held and before reading the display, so that a change
    // during the redraw starts another one.
    #[cfg(windows)]
    pub(crate) fn begin_redraw(&self) {
        self.redraw_waiting.swap(false, Ordering::AcqRel);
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

// Keep the idle outline on its target through display changes. A region that does not fit for a
// while, or whose monitor is away, gets its outline back later. Only the main window selects a
// region, so there is nothing to watch without it.
#[cfg(windows)]
pub(crate) fn watch_displays(window: &WebviewWindow) {
    let main_window = window.clone();
    // The second launch creates the window from another thread, which cannot subclass it.
    let queued = window.run_on_main_thread(move || {
        let app = main_window.app_handle().clone();
        let result = main_window.hwnd().map_err(|error| error.to_string()).and_then(|hwnd| {
            platform::on_display_change(hwnd.0, move || {
                let handle = app.clone();
                app.state::<RegionState>().request_redraw(|| {
                    tauri::async_runtime::spawn_blocking(move || {
                        handle.state::<RecordingState>().redraw_region_guide(&handle.state::<RegionState>());
                    });
                });
            })
        });
        if let Err(error) = result {
            log_error!("Could not watch for display changes: {error}");
        }
    });
    if let Err(error) = queued {
        log_error!("Could not watch for display changes: {error}");
    }
}

// Lets the user select a region and returns the confirmed region, or None if canceled.
// Creating a window deadlocks in a synchronous command, so this is an async command.
#[tauri::command]
pub async fn select_region(
    app: AppHandle,
    monitor_index: usize,
    initial_region: Option<CaptureRegion>,
    expected_monitor: Option<ExpectedMonitor>,
) -> Result<Option<SelectedRegion>, String> {
    let state = app.state::<RegionState>();
    let recording = app.state::<RecordingState>();
    let (label, receiver) = recording.begin_region_selection(&state)?;
    let monitor = monitor_rect(monitor_index, expected_monitor.as_ref());
    let restore = monitor.is_ok();
    let result = match monitor {
        Ok((position, size)) => {
            #[cfg(windows)]
            set_main_window_transitions(&app, false);
            minimize_main_window(&app);
            let requested = Instant::now();
            let result = open_and_wait(&app, &label, position, size, initial_region, receiver, requested).await;
            // Close the overlay and restore the main window, including when it failed.
            if let Some(overlay) = app.get_webview_window(&label) {
                if let Err(error) = overlay.destroy() {
                    log_error!("Could not close the region selection window: {error}");
                }
            }
            result.and_then(|rect| {
                confirm_region(rect, || {
                    monitor_rect(monitor_index, expected_monitor.as_ref()).map(|(_, size)| size)
                })
            })
        }
        Err(error) => Err(error),
    };
    // Publish a confirmed move before re-enabling the recording shortcut.
    if let Ok(Some(rect)) = &result {
        recording.set_hotkey_target(
            Some(CaptureTarget::Region {
                monitor_index,
                x: rect.x,
                y: rect.y,
                width: rect.width,
                height: rect.height,
            }),
            expected_monitor,
            None,
        );
    }
    state.end();
    if restore {
        #[cfg(windows)]
        set_main_window_transitions(&app, true);
        crate::restore_main_window(&app);
    }
    recording.refresh_region_guide(&state);
    Ok(result?.map(|region| SelectedRegion {
        monitor_index,
        x: region.x,
        y: region.y,
        width: region.width,
        height: region.height,
    }))
}

fn confirm_region(
    rect: Option<CaptureRegion>,
    current_size: impl FnOnce() -> Result<PhysicalSize<u32>, String>,
) -> Result<Option<CaptureRegion>, String> {
    // The overlay still uses the dimensions from when it opened.
    if let Some(region) = rect {
        let size = current_size()?;
        region.check_on_monitor(size.width, size.height)?;
    }
    Ok(rect)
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

// Query the native display directly. Recording workers must not wait on
// the event loop while holding the recording lifecycle lock.
#[cfg(windows)]
fn monitor_rect(
    monitor_index: usize,
    expected_monitor: Option<&ExpectedMonitor>,
) -> Result<(PhysicalPosition<i32>, PhysicalSize<u32>), String> {
    monitor_bounds(find_selected_monitor(monitor_index, expected_monitor)?)
}

#[cfg(windows)]
fn monitor_bounds(monitor: Monitor) -> Result<(PhysicalPosition<i32>, PhysicalSize<u32>), String> {
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: info is writable and initialized with the required structure size.
    if unsafe { GetMonitorInfoW(monitor.as_raw_hmonitor(), &mut info) } == 0 {
        return Err("Could not get the position of the selected monitor".to_string());
    }
    let r = info.rcMonitor;
    Ok((
        PhysicalPosition::new(r.left, r.top),
        PhysicalSize::new((r.right - r.left) as u32, (r.bottom - r.top) as u32),
    ))
}

#[cfg(target_os = "linux")]
fn monitor_rect(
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
    initial: Option<CaptureRegion>,
    receiver: oneshot::Receiver<Option<CaptureRegion>>,
    minimize_requested: Instant,
) -> Result<Option<CaptureRegion>, String> {
    let open_error = |error: tauri::Error| format!("Could not open the region selection: {error}");
    let language = app.state::<SettingsState>().lock().language;
    let locale = language.resolve(i18n::os_locale());
    let url = region_url(size, locale, initial);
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
    // Finish positioning the hidden picker first. This also lets the main
    // window process its minimize request before we sample the desktop.
    let main_window = app.get_webview_window(crate::MAIN_WINDOW_LABEL);
    wait_for_minimize(minimize_requested, || {
        // Without a window, or if its state is unknown, there is nothing to wait for.
        main_window.as_ref().is_none_or(|window| window.is_minimized().unwrap_or(true))
    })
    .await;
    // The see-through picker shows a window that did not minimize as well, so the snapshot may too.
    app.state::<RecordingState>().prepare_region_snapshot(|| {
        match platform::snapshot(position.x, position.y, size.width, size.height) {
            Ok(image) => {
                if let Some(session) = app
                    .state::<RegionState>()
                    .session()
                    .as_mut()
                    .filter(|s| !s.interrupted)
                {
                    session.snapshot = Some(image);
                }
            }
            Err(error) => log_error!("Could not capture the region loupe image: {error}"),
        }
    });
    overlay.show().map_err(open_error)?;
    overlay.set_focus().map_err(open_error)?;
    // A sender dropped without being used is also treated as a cancel.
    Ok(receiver.await.unwrap_or(None))
}

fn region_url(size: PhysicalSize<u32>, locale: Locale, initial: Option<CaptureRegion>) -> String {
    // The overlay uses physical pixels for its selection limits.
    let mut url = format!(
        "region?width={}&height={}&lang={}",
        size.width,
        size.height,
        locale.as_str()
    );
    if let Some(r) = initial.filter(|r| r.check_on_monitor(size.width, size.height).is_ok()) {
        url.push_str(&format!("&x={}&y={}&w={}&h={}", r.x, r.y, r.width, r.height));
    }
    url
}

// On X11 nothing reports the end of the window manager's animation or the compositor's next paint.
// This also covers the paint after the removal of the old outline.
const MINIMIZE_SETTLE: Duration = Duration::from_millis(if cfg!(target_os = "linux") { 300 } else { 0 });

async fn wait_for_minimize(requested: Instant, is_minimized: impl Fn() -> bool) {
    // GTK receives the window manager's acknowledgement asynchronously, and some never send it.
    for _ in 0..10 {
        if is_minimized() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(MINIMIZE_SETTLE.saturating_sub(requested.elapsed())).await;
}

#[cfg(windows)]
fn set_main_window_transitions(app: &AppHandle, enabled: bool) {
    let Some(window) = app.get_webview_window(crate::MAIN_WINDOW_LABEL) else {
        return;
    };
    let result = window
        .hwnd()
        .map_err(|error| error.to_string())
        .and_then(|hwnd| platform::set_transitions(hwnd.0, enabled));
    if let Err(error) = result {
        log_error!("Could not switch the animations of the main window: {error}");
    }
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
pub(crate) mod tests {
    use super::*;
    use tokio::sync::oneshot::error::TryRecvError;

    // It opens no window.
    #[cfg(windows)]
    pub(crate) fn guide_without_lines() -> Guide {
        Guide {
            lines: Vec::new(),
            _native: platform::Guide::show(Vec::new(), None).unwrap(),
        }
    }

    #[test]
    fn idle_edges_are_visible_but_recording_strokes_never_enter_the_crop() {
        let position = PhysicalPosition::new(-100, 40);
        let size = PhysicalSize::new(100, 80);
        for x in [0, 1, 2, 78, 79, 80] {
            for y in [0, 1, 2, 58, 59, 60] {
                let rect = CaptureRegion {
                    x,
                    y,
                    width: 20,
                    height: 20,
                };
                let idle = outline(position, size, rect, false);
                assert_eq!(idle.len(), 8);
                assert_eq!(idle.iter().filter(|line| line.white).count(), 4);
                for line in &idle {
                    assert!(line.x >= -100 && line.x + line.width as i32 <= 0);
                    assert!(line.y >= 40 && line.y + line.height as i32 <= 120);
                    assert!(line.width == 1 || line.height == 1);
                }
                let outside = outline(position, size, rect, true);
                let left = x as i32 - 100;
                let top = y as i32 + 40;
                assert_eq!(
                    outside.len() as u32,
                    x.min(2) + (80 - x).min(2) + y.min(2) + (60 - y).min(2)
                );
                for line in outside {
                    assert!(
                        line.x + line.width as i32 <= left
                            || line.x >= left + 20
                            || line.y + line.height as i32 <= top
                            || line.y >= top + 20
                    );
                }
            }
        }
        let full = CaptureRegion {
            x: 0,
            y: 0,
            width: 100,
            height: 80,
        };
        assert_eq!(outline(position, size, full, false).len(), 8);
        assert!(outline(position, size, full, true).is_empty());
    }

    #[test]
    fn the_snapshot_waits_from_the_minimize_request_and_not_for_a_report_that_never_comes() {
        for minimized in [true, false] {
            let requested = Instant::now();
            tauri::async_runtime::block_on(wait_for_minimize(requested, || minimized));
            assert!(requested.elapsed() >= MINIMIZE_SETTLE, "minimized: {minimized}");
        }
        // The time before the call counts.
        let called = Instant::now();
        tauri::async_runtime::block_on(wait_for_minimize(called - Duration::from_secs(10), || true));
        assert!(called.elapsed() < Duration::from_millis(250));
    }

    #[test]
    fn only_the_interrupted_picker_can_acknowledge_removal_of_sampled_pixels() {
        let state = RegionState::default();
        let (label, _receiver) = state.begin().unwrap();
        state.session().as_mut().unwrap().sampled = true;
        state.loupe_hidden(&label);
        assert_eq!(state.interrupt(), Some((label.clone(), true)));
        state.loupe_hidden("another-window");
        assert!(state.wait_for_loupe(&label, Duration::ZERO).is_err());
        // A concurrent CLI request must also wait for the outstanding paint.
        assert_eq!(state.interrupt(), Some((label.clone(), true)));
        state.loupe_hidden(&label);
        assert!(state.wait_for_loupe(&label, Duration::ZERO).is_ok());
        assert_eq!(state.interrupt(), None);
        state.end();
        let (next, _receiver) = state.begin().unwrap();
        state.session().as_mut().unwrap().sampled = true;
        assert_eq!(state.interrupt(), Some((next.clone(), true)));
        state.loupe_hidden(&label);
        assert!(state.wait_for_loupe(&next, Duration::ZERO).is_err());
        state.end();
        assert!(state.wait_for_loupe(&next, Duration::ZERO).is_ok());
    }

    #[test]
    fn confirmation_checks_the_current_screen_and_cancel_needs_no_screen() {
        let rect = CaptureRegion { x: 20, y: 10, width: 80, height: 70 };
        assert_eq!(confirm_region(Some(rect), || Ok(PhysicalSize::new(100, 80))), Ok(Some(rect)));
        assert!(confirm_region(Some(rect), || Ok(PhysicalSize::new(99, 80))).is_err());
        assert!(confirm_region(Some(rect), || Err("disconnected".into())).is_err());
        assert_eq!(confirm_region(None, || panic!("cancel queried the screen")), Ok(None));
    }

    #[test]
    fn picker_restores_only_a_region_that_still_fits() {
        let size = PhysicalSize::new(100, 80);
        let rect = CaptureRegion {
            x: 0,
            y: 1,
            width: 100,
            height: 78,
        };
        assert_eq!(
            region_url(size, Locale::Ja, Some(rect)),
            "region?width=100&height=80&lang=ja&x=0&y=1&w=100&h=78"
        );
        let moved = CaptureRegion { x: 1, ..rect };
        assert_eq!(
            region_url(size, Locale::Ja, Some(moved)),
            region_url(size, Locale::Ja, None)
        );
    }

    #[test]
    fn region_url_and_title_use_the_same_locale() {
        let size = PhysicalSize::new(1920, 1080);
        assert_eq!(
            region_url(size, Locale::En, None),
            "region?width=1920&height=1080&lang=en"
        );
        assert_eq!(Locale::En.region_title(), "Region selection");
        assert_eq!(
            region_url(size, Locale::Ja, None),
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
        let session = session
            .as_ref()
            .expect("the selection should remain until it is ended");
        assert_eq!(session.label, label);
        assert!(session.sender.is_none());
    }
}
