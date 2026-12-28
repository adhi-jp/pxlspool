use std::io;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::mpsc;
use std::time::Instant;

use windows_sys::Win32::Foundation::{HWND, POINT, RECT, WAIT_FAILED};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MapVirtualKeyW, MAPVK_VK_TO_VSC_EX, VK_SHIFT};
use windows_sys::Win32::UI::Input::{
    GetRawInputData, GetRegisteredRawInputDevices, RegisterRawInputDevices, RAWINPUT,
    RAWINPUTDEVICE, RAWINPUTHEADER, RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT, RIM_TYPEKEYBOARD,
    RIM_TYPEMOUSE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetCursorPos, GetForegroundWindow,
    GetMessageTime, GetSystemMetrics, GetWindow, IsWindow, MsgWaitForMultipleObjectsEx,
    PeekMessageW, GW_OWNER, HWND_MESSAGE, MSG, MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT,
    RI_KEY_BREAK, RI_KEY_E0, RI_KEY_E1, RI_MOUSE_BUTTON_4_DOWN, RI_MOUSE_BUTTON_4_UP,
    RI_MOUSE_BUTTON_5_DOWN, RI_MOUSE_BUTTON_5_UP, RI_MOUSE_HWHEEL, RI_MOUSE_LEFT_BUTTON_DOWN,
    RI_MOUSE_LEFT_BUTTON_UP, RI_MOUSE_MIDDLE_BUTTON_DOWN, RI_MOUSE_MIDDLE_BUTTON_UP,
    RI_MOUSE_RIGHT_BUTTON_DOWN, RI_MOUSE_RIGHT_BUTTON_UP, RI_MOUSE_WHEEL, SM_SWAPBUTTON,
    WHEEL_DELTA, WM_INPUT,
};

use super::{keys, Button, Capture, Event, Key, Keys, Pointer, Position, STALE_MS};
use crate::recording::CaptureRegion;

const MOUSE: u16 = 2;
const KEYBOARD: u16 = 6;
// Owner links followed per focus check.
const OWNERS: usize = 32;

pub(crate) enum Target {
    Monitor(usize, Option<CaptureRegion>),
    Window(usize),
}

impl Target {
    fn origin(&self) -> io::Result<(i32, i32)> {
        // SAFETY: all output buffers are sized for the requested structure.
        unsafe {
            Ok(match *self {
                Self::Window(hwnd) => {
                    let mut rect = RECT::default();
                    let hr = DwmGetWindowAttribute(
                        hwnd as HWND, DWMWA_EXTENDED_FRAME_BOUNDS as u32,
                        (&raw mut rect).cast(), size_of::<RECT>() as u32,
                    );
                    if hr < 0 {
                        // The target may have closed before WGC delivers on_closed.
                        if IsWindow(hwnd as HWND) == 0 {
                            return Err(io::Error::new(io::ErrorKind::NotFound, "Window closed"));
                        }
                        return Err(io::Error::other(format!("Could not locate window ({hr:#x})")));
                    }
                    (rect.left, rect.top)
                }
                Self::Monitor(handle, region) => {
                    let mut info = MONITORINFO {
                        cbSize: size_of::<MONITORINFO>() as u32,
                        ..MONITORINFO::default()
                    };
                    if GetMonitorInfoW(handle as _, &mut info) == 0 {
                        // Like a closed window: the video signals its own end.
                        return Err(io::Error::new(io::ErrorKind::NotFound, "Monitor removed"));
                    }
                    let (x, y) = region.map_or((0, 0), |r| (r.x as i32, r.y as i32));
                    (info.rcMonitor.left + x, info.rcMonitor.top + y)
                }
            })
        }
    }

    // None while a UAC prompt or the lock screen owns the input desktop.
    fn position(&self) -> io::Result<Option<Position>> {
        let mut point = POINT::default();
        // SAFETY: point is a valid output buffer.
        if unsafe { GetCursorPos(&mut point) } == 0 {
            return Ok(None);
        }
        let (x, y) = self.origin()?;
        Ok(Some(Position { x: point.x - x, y: point.y - y }))
    }

    pub(super) fn run(
        self,
        capture: &Capture,
        ready: mpsc::Sender<()>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let registration = Registration::install()?;
        self.origin()?;
        // Queue the initial state first, so a fast first frame finds it.
        let mut keys = Keys::default();
        let mut last = None;
        self.tick(capture, &mut keys, &mut last)?;
        ready.send(())?;
        match self.pump(capture, &registration, keys, last) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn tick(&self, capture: &Capture, keys: &mut Keys, last: &mut Option<Position>) -> io::Result<()> {
        let now = Instant::now();
        if let Some(pos) = self.position()? {
            *last = Some(pos);
            capture.send(now, Event::Pointer(Pointer::Move, pos))?;
        }
        if let Self::Window(hwnd) = *self {
            keys.focus(capture, now, focused(hwnd as HWND))?;
        }
        Ok(())
    }

    fn pump(
        &self,
        capture: &Capture,
        registration: &Registration,
        mut keys: Keys,
        mut last: Option<Position>,
    ) -> io::Result<()> {
        let mut next = Instant::now() + capture.tick;
        let mut message = MSG::default();
        while !capture.stopped() {
            let now = Instant::now();
            if now >= next {
                self.tick(capture, &mut keys, &mut last)?;
                next += capture.tick;
                if next <= now {
                    next = now + capture.tick;
                }
            }
            // SAFETY: this thread owns the message queue and dispatches each
            // message after reading its data so Windows can release the packet.
            unsafe {
                if PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    let result = if message.hwnd == registration.hwnd && message.message == WM_INPUT {
                        self.input(capture, &message, Instant::now(), &mut keys, &mut last)
                    } else {
                        Ok(())
                    };
                    DispatchMessageW(&message);
                    result?;
                } else {
                    let wait = next.saturating_duration_since(Instant::now()).as_micros().div_ceil(1000);
                    if MsgWaitForMultipleObjectsEx(0, null(), wait as u32, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
                        == WAIT_FAILED
                    {
                        return Err(io::Error::last_os_error());
                    }
                }
            }
        }
        Ok(())
    }

    fn input(
        &self,
        capture: &Capture,
        message: &MSG,
        at: Instant,
        keys: &mut Keys,
        last: &mut Option<Position>,
    ) -> io::Result<()> {
        let mut raw = RAWINPUT::default();
        let mut size = size_of::<RAWINPUT>() as u32;
        // SAFETY: WM_INPUT is still live and mouse and keyboard payloads have a fixed size.
        unsafe {
            if GetRawInputData(message.lParam as _, RID_INPUT, (&raw mut raw).cast(),
                &mut size, size_of::<RAWINPUTHEADER>() as u32) == u32::MAX
            {
                return Err(io::Error::last_os_error());
            }
            if raw.header.dwType == RIM_TYPEMOUSE {
                let fields = raw.data.mouse.Anonymous.Anonymous;
                let pos = self.position()?;
                *last = pos.or(*last);
                // Without the cursor, motion is skipped but buttons keep the last position.
                if let Some(known) = *last {
                    if pos.is_some() || fields.usButtonFlags != 0 {
                        decode(u32::from(fields.usButtonFlags), fields.usButtonData as i16,
                            GetSystemMetrics(SM_SWAPBUTTON) != 0,
                            |event| capture.send(at, Event::Pointer(event, known)))?;
                    }
                }
            } else if raw.header.dwType == RIM_TYPEKEYBOARD {
                let fields = raw.data.keyboard;
                if let Some((key, down)) = key(fields.MakeCode, fields.Flags, fields.VKey) {
                    let (open, fresh) = match *self {
                        Self::Window(hwnd) => (
                            keys.focus(capture, at, focused(hwnd as HWND))?,
                            fresh(GetTickCount(), GetMessageTime()),
                        ),
                        Self::Monitor(..) => (true, true),
                    };
                    if down {
                        // The message time, so a stall of this thread is no gap.
                        keys.end_lost_hold(capture, at, key, GetMessageTime() as u32, open)?;
                    }
                    keys.key(capture, at, key, down, open, fresh)?;
                }
            }
        }
        Ok(())
    }
}

// The foreground window is the target or a window it owns, such as a dialog.
fn focused(target: HWND) -> bool {
    // SAFETY: both calls accept any handle, including one destroyed meanwhile.
    let mut window = unsafe { GetForegroundWindow() };
    for _ in 0..OWNERS {
        if window.is_null() {
            return false;
        }
        if window == target {
            return true;
        }
        window = unsafe { GetWindow(window, GW_OWNER) };
    }
    false
}

// Both values come from the same millisecond counter, which wraps every 49.7 days.
fn fresh(now: u32, sent: i32) -> bool {
    now.wrapping_sub(sent as u32) <= STALE_MS
}

// Raw Input reports scan code set 1 split into E0 and E1 sequences:
// https://www.win.tue.nl/~aeb/linux/kbd/scancodes-1.html
fn key(make: u16, flags: u16, vkey: u16) -> Option<(Key, bool)> {
    let flags = u32::from(flags);
    // VKey 0xFF marks the second half of Pause and other fake parts of a sequence.
    if vkey == 0xff {
        return None;
    }
    let prefix = if flags & RI_KEY_E0 != 0 {
        0xe000
    } else if flags & RI_KEY_E1 != 0 {
        0xe100
    } else {
        0
    };
    let scan = match make {
        0 => mapped(vkey, prefix),
        make => u32::from(make) | prefix,
    };
    let scan = match scan {
        // Shifts faked around navigation keys, and a Shift release faked by
        // NumLock that reports the numpad key's scan code.
        0xe02a | 0xe036 => return None,
        scan if vkey == VK_SHIFT && !matches!(scan, 0x2a | 0x36) => return None,
        // Ctrl+Pause and Alt+PrintScreen send other codes for the same keys.
        0xe046 => 0xe11d,
        0x54 => 0xe037,
        scan => scan,
    };
    let key = Key { id: scan, code: keys::windows(scan), native: u32::from(vkey) };
    Some((key, flags & RI_KEY_BREAK == 0))
}

// Synthetic input and some media keys carry no scan code.
fn mapped(vkey: u16, prefix: u32) -> u32 {
    // SAFETY: a table lookup that accepts any value.
    let scan = unsafe { MapVirtualKeyW(u32::from(vkey), MAPVK_VK_TO_VSC_EX) };
    if scan == 0 {
        return u32::from(vkey) << 16;
    }
    // The packet tells the right Ctrl from the left, but senders also set E0
    // for keys that have no second code, such as NumLock.
    let extended = scan | prefix;
    if keys::windows(extended).is_some() { extended } else { scan }
}

fn decode(
    flags: u32,
    data: i16,
    swapped: bool,
    mut send: impl FnMut(Pointer) -> io::Result<()>,
) -> io::Result<()> {
    if flags == 0 {
        return send(Pointer::Move);
    }
    let (left, right) = if swapped {
        (Button::Right, Button::Left)
    } else {
        (Button::Left, Button::Right)
    };
    for (down, up, button) in [
        (RI_MOUSE_LEFT_BUTTON_DOWN, RI_MOUSE_LEFT_BUTTON_UP, left),
        (RI_MOUSE_RIGHT_BUTTON_DOWN, RI_MOUSE_RIGHT_BUTTON_UP, right),
        (RI_MOUSE_MIDDLE_BUTTON_DOWN, RI_MOUSE_MIDDLE_BUTTON_UP, Button::Middle),
        (RI_MOUSE_BUTTON_4_DOWN, RI_MOUSE_BUTTON_4_UP, Button::Back),
        (RI_MOUSE_BUTTON_5_DOWN, RI_MOUSE_BUTTON_5_UP, Button::Forward),
    ] {
        if flags & down != 0 {
            send(Pointer::ButtonDown { button })?;
        }
        if flags & up != 0 {
            send(Pointer::ButtonUp { button })?;
        }
    }
    let delta = f64::from(data) / f64::from(WHEEL_DELTA);
    if flags & RI_MOUSE_WHEEL != 0 {
        send(Pointer::Wheel { dx: 0.0, dy: -delta })?;
    }
    if flags & RI_MOUSE_HWHEEL != 0 {
        send(Pointer::Wheel { dx: delta, dy: 0.0 })?;
    }
    Ok(())
}

const DEVICE_SIZE: u32 = size_of::<RAWINPUTDEVICE>() as u32;

fn registered() -> io::Result<Vec<RAWINPUTDEVICE>> {
    let mut count = 0;
    // SAFETY: query the count first, then pass the allocated capacity.
    unsafe {
        if GetRegisteredRawInputDevices(null_mut(), &mut count, DEVICE_SIZE) == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut devices = vec![RAWINPUTDEVICE::default(); count as usize];
        let used = GetRegisteredRawInputDevices(devices.as_mut_ptr(), &mut count, DEVICE_SIZE);
        if used == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        devices.truncate(used as usize);
        Ok(devices)
    }
}

fn find(devices: &[RAWINPUTDEVICE], usage: u16) -> Option<RAWINPUTDEVICE> {
    devices.iter().copied().find(|d| d.usUsagePage == 1 && d.usUsage == usage)
}

fn register(device: RAWINPUTDEVICE) -> io::Result<()> {
    // SAFETY: pass exactly one initialized device for the duration of the call.
    if unsafe { RegisterRawInputDevices(&device, 1, DEVICE_SIZE) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

struct Registration {
    hwnd: HWND,
    saved: [(u16, Option<RAWINPUTDEVICE>); 2],
}

impl Registration {
    fn install() -> io::Result<Self> {
        let devices = registered()?;
        let saved = [MOUSE, KEYBOARD].map(|usage| (usage, find(&devices, usage)));
        // SAFETY: STATIC is a system class. The message-only window has no user data.
        let hwnd = unsafe {
            CreateWindowExW(0, windows_sys::w!("STATIC"), null(), 0, 0, 0, 0, 0,
                HWND_MESSAGE, null_mut(), null_mut(), null())
        };
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }
        // Dropping a partial setup restores whichever class is already ours.
        let registration = Self { hwnd, saved };
        for usage in [MOUSE, KEYBOARD] {
            register(RAWINPUTDEVICE {
                usUsagePage: 1, usUsage: usage, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd,
            })?;
        }
        Ok(registration)
    }

    fn restore(&self) -> io::Result<()> {
        let current = registered()?;
        for (usage, saved) in self.saved {
            // Raw Input is process-wide. Never replace a newer owner's registration.
            if find(&current, usage).is_some_and(|d| d.hwndTarget == self.hwnd && d.dwFlags == RIDEV_INPUTSINK) {
                // The earlier owner's window may be gone. Then leave the class unregistered.
                if !saved.is_some_and(|device| register(device).is_ok()) {
                    register(RAWINPUTDEVICE {
                        usUsagePage: 1, usUsage: usage, dwFlags: RIDEV_REMOVE, hwndTarget: null_mut(),
                    })?;
                }
            }
        }
        Ok(())
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            // The log itself is complete, so this is not its failure.
            log_error!("Could not restore the input registration: {error}");
        }
        // SAFETY: only the creating thread owns this window.
        unsafe { DestroyWindow(self.hwnd); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swapped_buttons_and_fractional_wheel_steps_survive_combined_packets() {
        let mut events = Vec::new();
        let flags = RI_MOUSE_LEFT_BUTTON_DOWN | RI_MOUSE_RIGHT_BUTTON_UP | RI_MOUSE_WHEEL;
        decode(flags, 30, true, |event| { events.push(event); Ok(()) }).unwrap();
        decode(RI_MOUSE_HWHEEL, -60, false, |event| { events.push(event); Ok(()) }).unwrap();
        assert!(matches!(events.as_slice(), [
            Pointer::ButtonDown { button: Button::Right },
            Pointer::ButtonUp { button: Button::Left },
            Pointer::Wheel { dx: 0.0, dy: -0.25 },
            Pointer::Wheel { dx: -0.5, dy: 0.0 },
        ]));
    }

    #[test]
    fn raw_keys_decode_extended_codes_pause_numlock_and_skip_fake_shifts() {
        let e0 = RI_KEY_E0 as u16;
        let up = RI_KEY_BREAK as u16;
        let decoded = |make, flags, vkey| key(make, flags, vkey).map(|(key, down)| {
            (key.code.unwrap_or("Unidentified"), key.native, down)
        });
        for (make, flags, vkey, code) in [
            (0x1e, 0, 0x41, "KeyA"), (0x1d, e0, 0x11, "ControlRight"), (0x38, 0, 0x12, "AltLeft"),
            (0x38, e0, 0x12, "AltRight"), (0x2a, 0, 0x10, "ShiftLeft"), (0x36, 0, 0x10, "ShiftRight"),
            (0x5b, e0, 0x5b, "MetaLeft"), (0x1c, 0, 0x0d, "Enter"), (0x1c, e0, 0x0d, "NumpadEnter"),
            (0x47, 0, 0x24, "Numpad7"), (0x47, e0, 0x24, "Home"), (0x35, e0, 0x6f, "NumpadDivide"),
            (0x1d, RI_KEY_E1 as u16, 0x13, "Pause"), (0x45, 0, 0x90, "NumLock"),
            (0x46, e0, 0x03, "Pause"), (0x54, 0, 0x2c, "PrintScreen"), (0x7d, 0, 0xdc, "IntlYen"),
        ] {
            assert_eq!(decoded(make, flags, vkey), Some((code, u32::from(vkey), true)), "{code}");
        }
        assert_eq!(decoded(0x36, up, 0x10), Some(("ShiftRight", 0x10, false)));
        for (make, flags, vkey) in [
            (0x45, 0, 0xff), (0x2a, e0, 0x10), (0x2a, e0 | up, 0xff), (0x36, e0, 0x10), (0x47, up, 0x10),
        ] {
            assert_eq!(decoded(make, flags, vkey), None);
        }
        let (unknown, _) = key(0x5f, e0, 0x5f).unwrap();
        assert_eq!(serde_json::to_string(&unknown).unwrap(), r#"{"code":"Unidentified","vk":95,"scan":57439}"#);
    }

    #[test]
    fn a_key_without_a_scan_code_is_found_by_its_virtual_key() {
        let e0 = RI_KEY_E0 as u16;
        for (flags, vkey, code) in [
            (0, 0x11, "ControlLeft"), (e0, 0x11, "ControlRight"), (0, 0x53, "KeyS"),
            (0, 0x10, "ShiftLeft"), (e0, 0x10, "ShiftLeft"), (0, 0x5b, "MetaLeft"),
            (e0, 0x25, "ArrowLeft"), (e0, 0x0d, "NumpadEnter"), (e0, 0x90, "NumLock"),
            (0, 0x2c, "PrintScreen"), (e0, 0x2c, "PrintScreen"), (0, 0xad, "AudioVolumeMute"),
        ] {
            let decoded = |flags| key(0, flags, vkey).map(|(key, down)| (key.code, key.native, down));
            assert_eq!(decoded(flags), Some((Some(code), u32::from(vkey), true)), "{code}");
            assert_eq!(decoded(flags | RI_KEY_BREAK as u16), Some((Some(code), u32::from(vkey), false)), "{code}");
        }
        // Virtual keys that no layout gives a scan code.
        let [(a, _), (b, _)] = [0x88, 0x89].map(|vkey| key(0, 0, vkey).unwrap());
        assert_ne!(a.id, b.id);
        assert_eq!(serde_json::to_string(&a).unwrap(), r#"{"code":"Unidentified","vk":136,"scan":0}"#);
    }

    #[test]
    fn message_age_survives_tick_count_wraparound() {
        assert!(fresh(100, 50));
        assert!(!fresh(100, 49));
        assert!(fresh(20, -20));
        assert!(!fresh(20, -40));
    }
}
