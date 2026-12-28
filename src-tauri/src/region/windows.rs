use std::io;
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::slice;
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};

use tauri::{PhysicalPosition, PhysicalSize};
use windows_capture::monitor::Monitor;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, SIZE, WAIT_OBJECT_0, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DwmFlush, DwmSetWindowAttribute, DWMNCRP_DISABLED, DWMWA_NCRENDERING_POLICY,
    DWMWA_TRANSITIONS_FORCEDISABLED,
};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC, ReleaseDC,
    SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CAPTUREBLT,
    DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, SRCCOPY,
};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, INFINITE};
use windows_sys::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, MsgWaitForMultipleObjectsEx, PeekMessageW,
    SetWindowDisplayAffinity, SetWindowPos, TranslateMessage, UpdateLayeredWindow, HWND_TOPMOST, MSG,
    MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE, WM_DISPLAYCHANGE, WM_NCDESTROY, WM_QUIT, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use super::Line;

pub(super) type CaptureDisplay = (Monitor, PhysicalPosition<i32>, PhysicalSize<u32>);

pub(super) struct Snapshot {
    pub(super) width: u32,
    pub(super) height: u32,
    bgra: Vec<u8>,
}

impl Snapshot {
    pub(super) fn rgb(&self, x: u32, y: u32) -> [u8; 3] {
        let p = (y as usize * self.width as usize + x as usize) * 4;
        [self.bgra[p + 2], self.bgra[p + 1], self.bgra[p]]
    }
}

pub(super) struct Guide {
    stop: Arc<OwnedHandle>,
    worker: Option<JoinHandle<()>>,
}

impl Guide {
    pub(super) fn show(lines: Vec<Line>, capture: Option<CaptureDisplay>) -> Result<Self, String> {
        let stop = unsafe { CreateEventW(null(), 1, 0, null()) };
        if stop.is_null() {
            return Err(win32_error("CreateEventW"));
        }
        // The worker and the caller both keep the event open until they stop using it.
        let stop = Arc::new(unsafe { OwnedHandle::from_raw_handle(stop) });
        let worker_stop = Arc::clone(&stop);
        let (ready, started) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("region-guide".into())
            .spawn(move || {
                let opened = PhysicalDpi::enter()
                    .and_then(|dpi| open_guide(lines, capture.is_some()).map(|windows| (dpi, windows)));
                match opened {
                    Ok((_dpi, _windows)) => {
                        if ready.send(Ok(())).is_ok() {
                            pump_messages(&worker_stop, capture);
                        }
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error));
                    }
                }
            })
            .map_err(|error| format!("Could not start the region guide thread: {error}"))?;
        let guide = Self {
            stop,
            worker: Some(worker),
        };
        started
            .recv()
            .map_err(|_| "The region guide thread exited during startup".to_string())??;
        Ok(guide)
    }
}

impl Drop for Guide {
    fn drop(&mut self) {
        // CreateEventW gave this handle EVENT_MODIFY_STATE access and both owners keep it open.
        unsafe { SetEvent(self.stop.as_raw_handle()) };
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        // The worker has destroyed its windows. Wait for the compositor before starting capture.
        if let Err(error) = flush_compositor() {
            log_error!("Could not synchronize removal of the region guide: {error}");
        }
    }
}

fn open_guide(lines: Vec<Line>, recording: bool) -> Result<Vec<GuideWindow>, String> {
    let windows = lines
        .into_iter()
        .map(|line| GuideWindow::new(line, recording))
        .collect::<Result<Vec<_>, _>>()?;
    for window in &windows {
        let shown = unsafe {
            SetWindowPos(
                window.0,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            )
        };
        if shown == 0 {
            return Err(win32_error("SetWindowPos"));
        }
    }
    Ok(windows)
}

fn pump_messages(stop: &OwnedHandle, capture: Option<CaptureDisplay>) {
    const MESSAGES_AVAILABLE: u32 = WAIT_OBJECT_0 + 1;
    let stop = stop.as_raw_handle();
    let mut message = MSG::default();
    loop {
        // A display broadcast can be dispatched inside PeekMessageW.
        // Retire the fixed guide if the captured monitor moves or changes size.
        if let Some((monitor, position, size)) = capture {
            if super::monitor_bounds(monitor) != Ok((position, size)) {
                break;
            }
        }
        // Processing one message per wait lets the stop event take priority over queued messages.
        match unsafe { MsgWaitForMultipleObjectsEx(1, &stop, INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE) } {
            WAIT_OBJECT_0 => break,
            MESSAGES_AVAILABLE => unsafe {
                if PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    if message.message == WM_QUIT {
                        break;
                    }
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            },
            _ => {
                log_error!("{}", win32_error("MsgWaitForMultipleObjectsEx"));
                break;
            }
        }
    }
}

struct GuideWindow(HWND);

impl GuideWindow {
    fn new(line: Line, recording: bool) -> Result<Self, String> {
        let dib = Dib::new(null_mut(), line.width, line.height)?;
        // An explicit per-pixel surface gives the line its exact color in every Windows theme.
        let color = if line.white { 255 } else { 0 };
        let pixels = unsafe { slice::from_raw_parts_mut(dib.bits, dib.byte_len) };
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[color, color, color, 255]);
        }
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                windows_sys::core::w!("STATIC"),
                null(),
                WS_POPUP,
                line.x,
                line.y,
                dib.size.cx,
                dib.size.cy,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            )
        };
        if hwnd.is_null() {
            return Err(win32_error("CreateWindowExW"));
        }
        let window = Self(hwnd);
        let policy = DWMNCRP_DISABLED;
        // The popup has no frame. Also turn off DWM nonclient rendering for the layer.
        unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_NCRENDERING_POLICY as u32,
                std::ptr::addr_of!(policy).cast(),
                size_of::<i32>() as u32,
            );
        }
        let origin = POINT { x: line.x, y: line.y };
        let source = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let updated = unsafe {
            UpdateLayeredWindow(
                hwnd,
                null_mut(),
                &origin,
                &dib.size,
                dib.dc,
                &source,
                0,
                &blend,
                ULW_ALPHA,
            )
        };
        if updated == 0 {
            return Err(win32_error("UpdateLayeredWindow"));
        }
        // A monitor can move between captured frames, before its display
        // notification is processed. Exclude every stroke before showing it.
        if recording && unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) } == 0 {
            return Err(win32_error("SetWindowDisplayAffinity"));
        }
        Ok(window)
    }
}

impl Drop for GuideWindow {
    fn drop(&mut self) {
        // The window is always dropped on the creating thread.
        unsafe { DestroyWindow(self.0) };
    }
}

type DisplayCallback = Box<dyn Fn()>;

const DISPLAY_SUBCLASS: usize = 1;

// Call on the thread of the window. The callback runs there for each display change, until the
// window is destroyed.
pub(super) fn on_display_change(hwnd: HWND, changed: impl Fn() + 'static) -> Result<(), String> {
    let changed: *mut DisplayCallback = Box::into_raw(Box::new(Box::new(changed)));
    // SAFETY: the callback stays valid until display_subclass frees it with the window.
    if unsafe { SetWindowSubclass(hwnd, Some(display_subclass), DISPLAY_SUBCLASS, changed as usize) } == 0 {
        // SAFETY: the window did not take the callback.
        drop(unsafe { Box::from_raw(changed) });
        return Err("SetWindowSubclass failed".to_string());
    }
    Ok(())
}

unsafe extern "system" fn display_subclass(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    changed: usize,
) -> LRESULT {
    let changed = changed as *mut DisplayCallback;
    match message {
        // SAFETY: the callback is freed only with the last message of the window.
        WM_DISPLAYCHANGE => unsafe { (*changed)() },
        // SAFETY: no later message reaches this function.
        WM_NCDESTROY => unsafe {
            RemoveWindowSubclass(hwnd, Some(display_subclass), DISPLAY_SUBCLASS);
            drop(Box::from_raw(changed));
        },
        _ => {}
    }
    // SAFETY: these are the arguments of this call.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

// Windows reports a window as minimized before its minimize animation ends.
pub(super) fn set_transitions(hwnd: HWND, enabled: bool) -> Result<(), String> {
    let disabled = i32::from(!enabled);
    // SAFETY: the value is a BOOL of the given size, and a stale handle only makes the call fail.
    let status = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED as u32,
            std::ptr::addr_of!(disabled).cast(),
            size_of::<i32>() as u32,
        )
    };
    if status < 0 {
        return Err(format!("DwmSetWindowAttribute failed (HRESULT 0x{:08X})", status as u32));
    }
    Ok(())
}

pub(super) fn snapshot(x: i32, y: i32, width: u32, height: u32) -> Result<Snapshot, String> {
    let _dpi = PhysicalDpi::enter()?;
    // The caller has waited for the main window to minimize and has yet to show the selection overlay.
    flush_compositor()?;
    let dc = unsafe { GetDC(null_mut()) };
    if dc.is_null() {
        return Err("Could not get the desktop device context".to_string());
    }
    let desktop = DesktopDc(dc);
    let dib = Dib::new(desktop.0, width, height)?;
    let copied = unsafe {
        BitBlt(
            dib.dc,
            0,
            0,
            dib.size.cx,
            dib.size.cy,
            desktop.0,
            x,
            y,
            SRCCOPY | CAPTUREBLT,
        )
    };
    if copied == 0 {
        return Err(win32_error("BitBlt"));
    }
    // GDI must finish writing before Rust reads the DIB memory.
    if unsafe { GdiFlush() } == 0 {
        return Err("Could not synchronize GDI screen capture".to_string());
    }
    let mut bgra = Vec::new();
    bgra.try_reserve_exact(dib.byte_len)
        .map_err(|error| format!("Could not allocate the region snapshot: {error}"))?;
    bgra.extend_from_slice(unsafe { slice::from_raw_parts(dib.bits, dib.byte_len) });
    Ok(Snapshot { width, height, bgra })
}

struct DesktopDc(HDC);

impl Drop for DesktopDc {
    fn drop(&mut self) {
        unsafe { ReleaseDC(null_mut(), self.0) };
    }
}

struct Dib {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u8,
    byte_len: usize,
    size: SIZE,
}

impl Dib {
    fn new(reference: HDC, width: u32, height: u32) -> Result<Self, String> {
        let invalid_size = || "Invalid dimensions for the region bitmap".to_string();
        let size = SIZE {
            cx: i32::try_from(width).map_err(|_| invalid_size())?,
            cy: i32::try_from(height).map_err(|_| invalid_size())?,
        };
        let byte_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .filter(|&bytes| bytes > 0 && bytes <= isize::MAX as usize)
            .ok_or_else(invalid_size)?;
        let dc = unsafe { CreateCompatibleDC(reference) };
        if dc.is_null() {
            return Err("Could not create a compatible device context".to_string());
        }
        let mut dib = Self {
            dc,
            bitmap: null_mut(),
            previous: null_mut(),
            bits: null_mut(),
            byte_len,
            size,
        };
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.cx,
                biHeight: -size.cy,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = null_mut();
        dib.bitmap = unsafe { CreateDIBSection(reference, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
        if dib.bitmap.is_null() || bits.is_null() {
            return Err(win32_error("CreateDIBSection"));
        }
        let previous = unsafe { SelectObject(dc, dib.bitmap) };
        if previous.is_null() {
            return Err("Could not select the region bitmap into its device context".to_string());
        }
        dib.previous = previous;
        dib.bits = bits.cast();
        // Initialize even the bytes GDI is free to leave unused, such as snapshot alpha.
        unsafe { dib.bits.write_bytes(0, byte_len) };
        Ok(dib)
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            if !self.previous.is_null() {
                SelectObject(self.dc, self.previous);
            }
            DeleteDC(self.dc);
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
        }
    }
}

struct PhysicalDpi(DPI_AWARENESS_CONTEXT);

impl PhysicalDpi {
    fn enter() -> Result<Self, String> {
        let previous = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if previous.is_null() {
            return Err(win32_error("SetThreadDpiAwarenessContext"));
        }
        Ok(Self(previous))
    }
}

impl Drop for PhysicalDpi {
    fn drop(&mut self) {
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

fn flush_compositor() -> Result<(), String> {
    let status = unsafe { DwmFlush() };
    if status < 0 {
        return Err(format!("DwmFlush failed (HRESULT 0x{:08X})", status as u32));
    }
    Ok(())
}

fn win32_error(operation: &str) -> String {
    format!("{operation} failed: {}", io::Error::last_os_error())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowDisplayAffinity, GetWindowRect, IsWindowVisible, SendMessageW, HWND_MESSAGE, WM_NULL,
    };

    #[test]
    fn each_display_change_calls_back_until_the_window_is_destroyed() {
        // A message-only window is never on the desktop.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                windows_sys::core::w!("STATIC"),
                null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                null_mut(),
                null(),
            )
        };
        assert!(!hwnd.is_null());
        let changes = Rc::new(Cell::new(0));
        let counted = Rc::clone(&changes);
        on_display_change(hwnd, move || counted.set(counted.get() + 1)).unwrap();
        for (message, expected) in [(WM_NULL, 0), (WM_DISPLAYCHANGE, 1), (WM_NULL, 1), (WM_DISPLAYCHANGE, 2)] {
            unsafe { SendMessageW(hwnd, message, 0, 0) };
            assert_eq!(changes.get(), expected);
        }
        assert_ne!(unsafe { DestroyWindow(hwnd) }, 0);
        assert_eq!(Rc::strong_count(&changes), 1, "the callback outlived its window");
        assert!(on_display_change(hwnd, || {}).is_err());
    }

    #[test]
    #[ignore = "requires Windows 11 with desktop composition"]
    fn recording_stroke_is_one_physical_pixel_and_excluded_before_showing() {
        let _dpi = PhysicalDpi::enter().unwrap();
        let line = Line {
            x: 101,
            y: 109,
            width: 1,
            height: 98,
            white: true,
        };
        let stroke = GuideWindow::new(line, true).unwrap();
        let mut rect = RECT::default();
        let mut affinity = 0;
        unsafe {
            assert_eq!(IsWindowVisible(stroke.0), 0);
            assert_ne!(GetWindowRect(stroke.0, &mut rect), 0);
            assert_ne!(GetWindowDisplayAffinity(stroke.0, &mut affinity), 0);
        }
        assert_eq!(
            (rect.left, rect.top, rect.right, rect.bottom),
            (101, 109, 102, 207)
        );
        assert_eq!(affinity, WDA_EXCLUDEFROMCAPTURE);
    }
}
