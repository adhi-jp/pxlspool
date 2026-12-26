use std::io;
use std::os::fd::AsRawFd;
use std::sync::mpsc;
use std::time::Instant;

use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::ErrorKind;
use x11rb::protocol::xinput::{ConnectionExt as _, Device, EventMask, XIEventMask};
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask as CoreMask, InputFocus, Mapping,
    PropMode, Window, WindowClass,
};
use x11rb::protocol::Event as XEvent;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::{keys, Button, Capture, Clock, Event, Key, Keys, Pointer, Position, STALE_MS};

type Error = Box<dyn std::error::Error>;

// Parents plus WM_TRANSIENT_FOR links visited per focus check.
const WALK: usize = 64;

pub(crate) struct Target {
    pub display: String,
    pub window: Option<u32>,
    pub x: u32,
    pub y: u32,
}

impl Target {
    fn position(&self, connection: &RustConnection, root: u32) -> Result<Option<Position>, Error> {
        let reply = match connection.query_pointer(self.window.unwrap_or(root))?.reply() {
            Ok(reply) => reply,
            Err(ReplyError::X11Error(error)) if error.error_kind == ErrorKind::Window => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        Ok(Some(Position {
            x: i32::from(reply.win_x) - self.x as i32,
            y: i32::from(reply.win_y) - self.y as i32,
        }))
    }

    pub(super) fn run(self, capture: &Capture, ready: mpsc::Sender<()>) -> Result<(), Error> {
        let (connection, screen) = x11rb::connect(Some(&self.display))?;
        let root = connection.setup().roots[screen].root;
        // XI 2.0 loses raw events during other clients' grabs.
        let version = connection.xinput_xi_query_version(2, 1)?.reply()?;
        if (version.major_version, version.minor_version) < (2, 1) {
            return Err("The input log requires XInput 2.1 or later".into());
        }
        let started = Instant::now();
        // The smallest local-minus-server time seen, in wrapping milliseconds.
        let mut delay = None;
        if self.window.is_some() {
            // Before the mapping queries and the event selection, because this discards events.
            measure_delay(&connection, root, started, &mut delay)?;
        }
        let mut mapping = connection.get_pointer_mapping()?.reply()?.map;
        let mut keysyms = keyboard_mapping(&connection)?;
        connection.xinput_xi_select_events(root, &[EventMask {
            deviceid: Device::ALL_MASTER.into(),
            mask: vec![XIEventMask::RAW_BUTTON_PRESS | XIEventMask::RAW_BUTTON_RELEASE
                | XIEventMask::RAW_MOTION | XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_KEY_RELEASE],
        }])?.check()?;
        // Queue the initial state first, so a fast first frame finds it.
        let pos = self.position(&connection, root)?.ok_or(crate::x11::WINDOW_UNAVAILABLE)?;
        let mut keys = Keys::default();
        capture.send(Clock::now(), Event::Pointer(Pointer::Move, pos))?;
        if let Some(window) = self.window {
            keys.focus(capture, Clock::now(), focused(&connection, window)?)?;
        }
        ready.send(())?;

        let mut next = Instant::now() + capture.tick;
        while !capture.stopped() {
            let now = Instant::now();
            if now >= next {
                let Some(pos) = self.position(&connection, root)? else { break };
                let at = Clock::now();
                capture.send(at, Event::Pointer(Pointer::Move, pos))?;
                if let Some(window) = self.window {
                    keys.focus(capture, at, focused(&connection, window)?)?;
                }
                next += capture.tick;
                if next <= now {
                    next = now + capture.tick;
                }
            }
            let Some(mut event) = connection.poll_for_event()? else {
                let mut fd = libc::pollfd {
                    fd: connection.stream().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ms = next.saturating_duration_since(Instant::now()).as_micros().div_ceil(1000);
                // SAFETY: fd describes one live connection and stays writable through poll.
                if unsafe { libc::poll(&mut fd, 1, ms as i32) } < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error.into());
                    }
                }
                continue;
            };
            // The pointer is queried now, so queued motion needs one query. A
            // fast mouse could otherwise outrun the round trips.
            while matches!(event, XEvent::XinputRawMotion(_)) {
                let Some(next) = connection.poll_for_event()? else { break };
                event = next;
            }
            let at = Clock::now();
            // Raw events carry no server autorepeat, and a repeated press
            // from a device is classified as a repeat by Keys.
            let key = match &event {
                XEvent::XinputRawKeyPress(e) => Some((e.detail, true, e.time)),
                XEvent::XinputRawKeyRelease(e) => Some((e.detail, false, e.time)),
                _ => None,
            };
            if let Some((detail, down, time)) = key {
                let fresh = fresh(&mut delay, started.elapsed().as_millis() as u32, time);
                let open = match self.window {
                    Some(window) => keys.focus(capture, at, focused(&connection, window)?)?,
                    None => true,
                };
                let key = Key {
                    id: detail,
                    code: detail.checked_sub(8).and_then(keys::evdev),
                    native: keysyms.get(detail as usize).copied().unwrap_or(0),
                };
                keys.key(capture, at, key, down, open, self.window.is_none() || fresh)?;
            }
            let pointer = match event {
                XEvent::XinputRawMotion(_) => Some(Pointer::Move),
                XEvent::XinputRawButtonPress(e) => button(&mapping, e.detail, true),
                XEvent::XinputRawButtonRelease(e) => button(&mapping, e.detail, false),
                XEvent::MappingNotify(e) if e.request == Mapping::POINTER => {
                    mapping = connection.get_pointer_mapping()?.reply()?.map;
                    None
                }
                XEvent::MappingNotify(e) if e.request == Mapping::KEYBOARD => {
                    keysyms = keyboard_mapping(&connection)?;
                    None
                }
                _ => None,
            };
            if let Some(pointer) = pointer {
                let Some(pos) = self.position(&connection, root)? else { break };
                capture.send(at, Event::Pointer(pointer, pos))?;
            }
        }
        Ok(())
    }
}

// Without this the first key would set its own baseline and pass however late it is.
// A slow round trip gives a larger delay, which only makes the check more lenient.
fn measure_delay(connection: &RustConnection, root: Window, started: Instant, delay: &mut Option<u32>)
    -> Result<(), Error>
{
    let window = connection.generate_id()?;
    connection.create_window(0, window, root, 0, 0, 1, 1, 0, WindowClass::INPUT_ONLY, 0,
        &CreateWindowAux::new().event_mask(CoreMask::PROPERTY_CHANGE))?.check()?;
    for _ in 0..5 {
        // The checked reply follows the event, so the event is already queued.
        connection.change_property8(PropMode::REPLACE, window, AtomEnum::WM_NAME,
            AtomEnum::STRING, b"")?.check()?;
        let now = started.elapsed().as_millis() as u32;
        while let Some(event) = connection.poll_for_event()? {
            if let XEvent::PropertyNotify(event) = event {
                fresh(delay, now, event.time);
            }
        }
    }
    connection.destroy_window(window)?.check()?;
    Ok(())
}

// Server and local clocks have different origins, so compare with the fastest delivery seen.
fn fresh(delay: &mut Option<u32>, now: u32, sent: u32) -> bool {
    let current = now.wrapping_sub(sent);
    let late = current.wrapping_sub(*delay.get_or_insert(current)) as i32;
    if late < 0 {
        *delay = Some(current);
    }
    late <= STALE_MS as i32
}

// The unshifted keysym of the first group, indexed by keycode.
fn keyboard_mapping(connection: &RustConnection) -> Result<Vec<u32>, Error> {
    let setup = connection.setup();
    let min = setup.min_keycode;
    let reply = connection.get_keyboard_mapping(min, setup.max_keycode - min + 1)?.reply()?;
    let mut first = vec![0; usize::from(min)];
    first.extend(reply.keysyms.chunks(usize::from(reply.keysyms_per_keycode).max(1)).map(|syms| syms[0]));
    Ok(first)
}

// The focus window, its ancestors or a WM_TRANSIENT_FOR of those must lead to
// the target. A window that vanishes during the walk counts as not focused.
fn focused(connection: &RustConnection, target: Window) -> Result<bool, Error> {
    let focus = connection.get_input_focus()?.reply()?.focus;
    if focus == x11rb::NONE || focus == u32::from(InputFocus::POINTER_ROOT) {
        return Ok(false);
    }
    let mut pending = vec![focus];
    for _ in 0..WALK {
        let Some(window) = pending.pop() else { break };
        if window == target {
            return Ok(true);
        }
        let tree = connection.query_tree(window)?;
        let owner = connection.get_property(false, window, AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW, 0, 1)?;
        let (tree, owner) = match (tree.reply(), owner.reply()) {
            (Ok(tree), Ok(owner)) => (tree, owner),
            (Err(ReplyError::X11Error(error)), _) | (_, Err(ReplyError::X11Error(error)))
                if error.error_kind == ErrorKind::Window => return Ok(false),
            (Err(error), _) | (_, Err(error)) => return Err(error.into()),
        };
        pending.extend(owner.value32().into_iter().flatten().filter(|&w| w != x11rb::NONE));
        if tree.parent != x11rb::NONE {
            pending.push(tree.parent);
        }
    }
    Ok(false)
}

fn button(mapping: &[u8], detail: u32, down: bool) -> Option<Pointer> {
    let mapped = *mapping.get(detail.checked_sub(1)? as usize)?;
    let button = match mapped {
        1 => Button::Left,
        2 => Button::Middle,
        3 => Button::Right,
        4..=7 if down => {
            let (dx, dy) = match mapped {
                4 => (0.0, -1.0),
                5 => (0.0, 1.0),
                6 => (-1.0, 0.0),
                _ => (1.0, 0.0),
            };
            return Some(Pointer::Wheel { dx, dy });
        }
        8 => Button::Back,
        9 => Button::Forward,
        _ => return None,
    };
    Some(if down { Pointer::ButtonDown { button } } else { Pointer::ButtonUp { button } })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use crate::input_log::Press;
    use x11rb::protocol::xinput::KeyEventFlags;
    use x11rb::protocol::xproto::{
        GrabMode, GrabStatus,
        BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
        MOTION_NOTIFY_EVENT,
    };
    use x11rb::protocol::xtest::ConnectionExt as _;

    // A queued event can satisfy recv_timeout even with a zero timeout.
    fn receive_before<T>(
        rx: &mpsc::Receiver<T>,
        deadline: Instant,
    ) -> Result<T, mpsc::RecvTimeoutError> {
        let now = Instant::now();
        if now >= deadline {
            return Err(mpsc::RecvTimeoutError::Timeout);
        }
        rx.recv_timeout(deadline - now)
    }

    #[test]
    fn a_key_delivered_late_is_not_fresh_whatever_the_clock_origins() {
        let mut delay = None;
        assert!(fresh(&mut delay, 100, u32::MAX - 50));
        assert!(fresh(&mut delay, 200, 45));
        assert!(fresh(&mut delay, 300, 101));
        assert!(!fresh(&mut delay, 400, 190));
        assert!(fresh(&mut delay, 500, 345));
    }

    #[test]
    fn pointer_mapping_applies_before_button_and_wheel_decoding() {
        let map = [3, 2, 1, 5, 4, 7, 6, 8, 9];
        assert!(matches!(button(&map, 1, true), Some(Pointer::ButtonDown { button: Button::Right })));
        assert!(matches!(button(&map, 6, true), Some(Pointer::Wheel { dx: 1.0, dy: 0.0 })));
        assert!(button(&map, 4, false).is_none());
    }

    #[test]
    #[ignore = "requires a dedicated Xvfb display with XTEST"]
    fn xinput_tracks_window_motion_and_buttons_during_a_grab() -> Result<(), Error> {
        let (conn, screen) = x11rb::connect(None)?;
        let root = conn.setup().roots[screen].root;
        let window = conn.generate_id()?;
        conn.create_window(0, window, root, 20, 30, 200, 200, 0,
            WindowClass::INPUT_OUTPUT, 0, &CreateWindowAux::new())?.check()?;
        conn.map_window(window)?.check()?;
        let target = Target { display: std::env::var("DISPLAY")?, window: Some(window), x: 0, y: 0 };
        let clock = Clock::default();
        let _end = super::super::EndGuard(clock.clone());
        let (ready, setup) = mpsc::channel();
        let (tx, rx) = mpsc::sync_channel(256);
        let capture = Capture { clock: clock.clone(), tx, tick: Duration::from_secs(1) };
        let worker = std::thread::spawn(move || target.run(&capture, ready).unwrap());
        setup.recv_timeout(Duration::from_secs(2))?;
        // Skip focus notifications and, when waiting for buttons, periodic motion reports.
        let pointer = |deadline, include_motion| -> Result<_, mpsc::RecvTimeoutError> {
            loop {
                match receive_before(&rx, deadline)?.event {
                    Event::Pointer(event, pos) if include_motion || !matches!(event, Pointer::Move) => {
                        return Ok((event, pos));
                    }
                    _ => {}
                }
            }
        };
        pointer(Instant::now() + Duration::from_secs(2), true)?;
        let grab = conn.grab_pointer(false, window, CoreMask::BUTTON_PRESS, GrabMode::ASYNC,
            GrabMode::ASYNC, 0u32, 0u32, 0u32)?.reply()?;
        assert_eq!(grab.status, GrabStatus::SUCCESS);
        conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, 55, 71, 0)?.check()?;
        let expected = Position { x: 35, y: 41 };
        let sample = pointer(Instant::now() + Duration::from_millis(500), true)?;
        assert!(matches!(sample, (Pointer::Move, pos) if pos == expected));
        for button in [1, 4, 7] {
            for kind in [BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT] {
                conn.xtest_fake_input(kind, button, 0, root, 0, 0, 0)?.check()?;
            }
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let receive = || -> Result<_, mpsc::RecvTimeoutError> {
            let (event, pos) = pointer(deadline, false)?;
            assert_eq!(pos, expected);
            Ok(event)
        };
        assert!(matches!(receive()?, Pointer::ButtonDown { button: Button::Left }));
        assert!(matches!(receive()?, Pointer::ButtonUp { button: Button::Left }));
        assert!(matches!(receive()?, Pointer::Wheel { dx: 0.0, dy: -1.0 }));
        assert!(matches!(receive()?, Pointer::Wheel { dx: 1.0, dy: 0.0 }));
        clock.stop();
        worker.join().unwrap();
        Ok(())
    }

    #[test]
    #[ignore = "requires a dedicated Xvfb display with XTEST"]
    fn xinput_logs_keys_only_while_the_window_or_its_dialog_has_focus() -> Result<(), Error> {
        let (conn, screen) = x11rb::connect(None)?;
        let root = conn.setup().roots[screen].root;
        let [window, child, other, dialog] = [(); 4].map(|_| conn.generate_id().unwrap());
        for (id, parent) in [(window, root), (child, window), (other, root), (dialog, root)] {
            conn.create_window(0, id, parent, 0, 0, 50, 50, 0, WindowClass::INPUT_OUTPUT, 0,
                &CreateWindowAux::new())?.check()?;
            conn.map_window(id)?.check()?;
        }
        conn.change_property32(PropMode::REPLACE, dialog, AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW, &[window])?.check()?;
        // Observe the server's autorepeat as the focused client sees it.
        conn.xinput_xi_select_events(child, &[EventMask {
            deviceid: Device::ALL_MASTER.into(), mask: vec![XIEventMask::KEY_PRESS],
        }])?.check()?;
        let target = Target { display: std::env::var("DISPLAY")?, window: Some(window), x: 0, y: 0 };
        let clock = Clock::default();
        let _end = super::super::EndGuard(clock.clone());
        let (ready, setup) = mpsc::channel();
        let (tx, rx) = mpsc::sync_channel(4096);
        let capture = Capture { clock: clock.clone(), tx, tick: Duration::from_millis(20) };
        let worker = std::thread::spawn(move || target.run(&capture, ready).unwrap());
        setup.recv_timeout(Duration::from_secs(2))?;
        // Ticks keep sending motion, so wait against a deadline.
        let receive = |deadline| receive_before(&rx, deadline);
        let next = || {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match receive(deadline).unwrap().event {
                    Event::Key(key, press) => break format!("{} {press:?}", key.code.unwrap()),
                    Event::Focus(focused) => break format!("focus {focused}"),
                    Event::Pointer(..) => {}
                }
            }
        };
        let focus = |id| -> Result<(), Error> {
            conn.set_input_focus(InputFocus::NONE, id, 0u32)?.check()?;
            Ok(())
        };
        let key = |code, down| -> Result<(), Error> {
            let kind = if down { KEY_PRESS_EVENT } else { KEY_RELEASE_EVENT };
            conn.xtest_fake_input(kind, code, 0, root, 0, 0, 0)?.check()?;
            Ok(())
        };
        // Capture handles events in order, so a motion it reports has seen every earlier key.
        let barrier = |x| -> Result<(), Error> {
            conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, x, 1, 0)?.check()?;
            let deadline = Instant::now() + Duration::from_secs(2);
            while !matches!(receive(deadline)?.event,
                Event::Pointer(Pointer::Move, pos) if pos.x == i32::from(x)) {}
            Ok(())
        };
        // Xvfb starts with PointerRoot, which never counts as focus.
        assert_eq!(next(), "focus false");
        focus(child)?;
        assert_eq!(next(), "focus true");
        // The reader cannot see this visit to another window, so the age of the
        // very first key has to give it away.
        conn.grab_server()?.check()?;
        std::thread::sleep(Duration::from_millis(100));
        focus(other)?;
        key(43, true)?;
        key(43, false)?;
        focus(child)?;
        std::thread::sleep(Duration::from_millis(200));
        conn.ungrab_server()?.check()?;
        key(38, true)?;
        key(38, false)?;
        let deadline = Instant::now() + Duration::from_secs(2);
        let first_key = loop {
            if let Event::Key(key, press) = receive(deadline)?.event {
                break (key, press);
            }
        };
        assert!(matches!(first_key, (Key { code: Some("KeyA"), native: 0x61, .. }, Press::Down)));
        assert_eq!(next(), "KeyA Up");
        key(39, true)?;
        std::thread::sleep(Duration::from_millis(900));
        key(39, false)?;
        assert_eq!([next(), next()], ["KeyS Down", "KeyS Up"]);
        let mut repeats = 0;
        while let Some(event) = conn.poll_for_event()? {
            if let XEvent::XinputKeyPress(e) = event {
                repeats += usize::from(e.flags.contains(KeyEventFlags::KEY_REPEAT));
            }
        }
        assert!(repeats > 0, "the server did not autorepeat");
        // Typed in another window, or released only after focus returned: not logged.
        focus(other)?;
        assert_eq!(next(), "focus false");
        key(40, true)?;
        key(40, false)?;
        key(41, true)?;
        barrier(7)?;
        focus(dialog)?;
        assert_eq!(next(), "focus true");
        key(41, false)?;
        key(42, true)?;
        assert_eq!(next(), "KeyG Down");
        focus(other)?;
        assert_eq!(next(), "focus false");
        key(42, false)?;
        assert_eq!(next(), "KeyG Up");
        clock.stop();
        worker.join().unwrap();
        Ok(())
    }
}
