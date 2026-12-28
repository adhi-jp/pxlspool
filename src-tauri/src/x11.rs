use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::{env, fs, process};

use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::randr::{self, ConnectionExt as _, Notify, NotifyMask, SetConfig};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, MapState, Window,
    WindowClass,
};
use x11rb::protocol::Event;

use crate::ipc_protocol::CaptureTarget;
use crate::recording::{CaptureRegion, MonitorInfo, WindowInfo};

pub(crate) mod stream;
use stream::{X11Connection, TIMEOUT};

const WINDOW_ONLY: &str = "Only X11 windows can be recorded on XWayland";
pub(crate) const MONITOR_UNAVAILABLE: &str =
    "The selected X11 monitor is unavailable. Select a monitor again";
pub(crate) const WINDOW_UNAVAILABLE: &str =
    "The selected X11 window is unavailable. Refresh the window list and select again";

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_CLIENT_LIST,
        _NET_WM_NAME,
        _NET_WM_PID,
        UTF8_STRING,
        WM_STATE,
    }
}

pub(crate) struct Source {
    pub display: String,
    pub window_id: Option<u32>,
    pub watch: Option<TargetWatch>,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Source {
    pub(crate) fn monitor_area(&self) -> Option<CaptureRegion> {
        self.watch.as_ref()?.output.as_ref().map(|output| output.area)
    }
}

// The worker must never wait for a server reply, even if X11 stops responding.
pub(crate) struct TargetWatch {
    connection: X11Connection,
    output: Option<Output>,
}

impl TargetWatch {
    pub(crate) fn check(&self) -> Result<(), String> {
        for _ in 0..256 {
            match self.connection.poll_for_event() {
                Ok(None) => return Ok(()),
                Ok(Some(Event::DestroyNotify(_))) | Err(_) => break,
                Ok(Some(event)) if self.output.as_ref().is_some_and(|o| o.changed(&event)) => break,
                Ok(Some(_)) => {}
            }
        }
        // Fail closed if a backlog could hide a pending target change.
        Err(if self.output.is_some() {
            MONITOR_UNAVAILABLE
        } else {
            WINDOW_UNAVAILABLE
        }
        .into())
    }
}

struct Scanout {
    crtc: randr::Crtc,
    rotation: randr::Rotation,
    connection: randr::Connection,
}

struct Output {
    index: usize,
    name: String,
    primary: bool,
    area: CaptureRegion,
    scanout: Option<Scanout>,
}

impl Output {
    // x11grab reads a fixed rectangle of the root. The same coordinates can
    // belong to another display after a layout change, even on a root of the same size.
    fn changed(&self, event: &Event) -> bool {
        match (event, &self.scanout) {
            (Event::RandrNotify(event), Some(initial)) if event.sub_code == Notify::CRTC_CHANGE => {
                let crtc = event.u.as_cc();
                crtc.crtc == initial.crtc
                    && (crtc.mode == 0
                        || crtc.rotation != initial.rotation
                        || u32::try_from(crtc.x) != Ok(self.area.x)
                        || u32::try_from(crtc.y) != Ok(self.area.y)
                        || u32::from(crtc.width) != self.area.width
                        || u32::from(crtc.height) != self.area.height)
            }
            (Event::RandrNotify(event), Some(initial))
                if event.sub_code == Notify::OUTPUT_CHANGE =>
            {
                let output = event.u.as_oc();
                output.output as usize == self.index
                    && (output.crtc != initial.crtc
                        || output.mode == 0
                        || output.connection != initial.connection)
            }
            (Event::ConfigureNotify(root), None) => {
                u32::from(root.width) != self.area.width
                    || u32::from(root.height) != self.area.height
            }
            _ => false,
        }
    }

    fn region(&self, region: CaptureRegion) -> Result<CaptureRegion, String> {
        region.check_on_monitor(self.area.width, self.area.height)?;
        Ok(CaptureRegion {
            x: self.area.x + region.x,
            y: self.area.y + region.y,
            ..region
        })
    }
}

struct Client {
    title: String,
    pid: Option<u32>,
    width: u32,
    height: u32,
}

struct X11 {
    display: String,
    connection: X11Connection,
    root: Window,
    xwayland: bool,
}

impl X11 {
    fn connect() -> Result<Self, String> {
        let display = env::var("DISPLAY")
            .ok()
            .filter(|display| !display.is_empty())
            .ok_or_else(|| "DISPLAY is not set. Start the app in an X11 session".to_string())?;
        let (connection, screen) = stream::connect(&display)
            .map_err(|error| format!("Could not connect to X11: {error}"))?;
        let root = connection.setup().roots[screen].root;
        let xwayland = (|| -> Result<_, ReplyError> {
            Ok(connection.query_extension(b"XWAYLAND")?.reply()?.present)
        })()
        .map_err(|error| format!("Could not query X11 extensions: {error}"))?;
        Ok(Self {
            display,
            connection,
            root,
            xwayland,
        })
    }

    fn timed_out(&self) -> bool {
        self.connection.stream().timed_out()
    }

    fn outputs(&self, watch: bool) -> Result<Vec<Output>, ReplyError> {
        if self.xwayland {
            return Ok(Vec::new());
        }

        let conn = &self.connection;
        let randr_version = if conn.query_extension(b"RANDR")?.reply()?.present {
            let reply = conn.randr_query_version(1, 3)?.reply()?;
            (reply.major_version, reply.minor_version)
        } else {
            (0, 0)
        };
        // Subscribe before taking the snapshot used to configure FFmpeg.
        if watch {
            if randr_version >= (1, 2) {
                conn.randr_select_input(
                    self.root,
                    NotifyMask::CRTC_CHANGE | NotifyMask::OUTPUT_CHANGE,
                )?
                .check()?;
            } else {
                self.subscribe(self.root)?;
            }
        }
        let root = conn.get_geometry(self.root)?.reply()?;
        if randr_version < (1, 2) {
            return Ok(vec![Output {
                index: 1,
                name: self.display.clone(),
                primary: true,
                scanout: None,
                area: CaptureRegion {
                    x: 0,
                    y: 0,
                    width: u32::from(root.width),
                    height: u32::from(root.height),
                },
            }]);
        }

        let (timestamp, outputs, primary) = if randr_version >= (1, 3) {
            let resources = conn
                .randr_get_screen_resources_current(self.root)?
                .reply()?;
            let primary = conn.randr_get_output_primary(self.root)?.reply()?.output;
            (resources.config_timestamp, resources.outputs, primary)
        } else {
            let resources = conn.randr_get_screen_resources(self.root)?.reply()?;
            (resources.config_timestamp, resources.outputs, 0)
        };
        let mut monitors = Vec::new();
        for output in outputs {
            let info = conn.randr_get_output_info(output, timestamp)?.reply()?;
            if info.status != SetConfig::SUCCESS || info.crtc == 0 {
                continue;
            }
            let crtc = conn.randr_get_crtc_info(info.crtc, timestamp)?.reply()?;
            if crtc.status != SetConfig::SUCCESS
                || crtc.mode == 0
                || crtc.width == 0
                || crtc.height == 0
                || !crtc.outputs.contains(&output)
            {
                continue;
            }
            let (Ok(x), Ok(y)) = (u32::try_from(crtc.x), u32::try_from(crtc.y)) else {
                continue;
            };
            let (width, height) = (u32::from(crtc.width), u32::from(crtc.height));
            if x + width > u32::from(root.width) || y + height > u32::from(root.height) {
                continue;
            }
            monitors.push(Output {
                index: output as usize,
                name: String::from_utf8_lossy(&info.name).into_owned(),
                primary: output == primary,
                scanout: Some(Scanout {
                    crtc: info.crtc,
                    rotation: crtc.rotation,
                    connection: info.connection,
                }),
                area: CaptureRegion {
                    x,
                    y,
                    width,
                    height,
                },
            });
        }
        // Keep the output ID as the index so an index cannot move to another output when
        // a connector is unplugged. The primary output is the default when present.
        monitors.sort_by_key(|output| (!output.primary, output.index));
        Ok(monitors)
    }

    fn output(&self, index: Option<usize>) -> Result<Output, String> {
        if self.xwayland {
            return Err(WINDOW_ONLY.to_string());
        }
        self.outputs(true)
            .map_err(|error| format!("Could not get the monitor list: {error}"))?
            .into_iter()
            .find(|output| index.is_none_or(|index| output.index == index))
            .ok_or_else(|| MONITOR_UNAVAILABLE.to_string())
    }

    fn client_ids(&self, atoms: &Atoms) -> Result<Vec<Window>, ReplyError> {
        let conn = &self.connection;
        let clients = conn
            .get_property(
                false,
                self.root,
                atoms._NET_CLIENT_LIST,
                AtomEnum::WINDOW,
                0,
                u32::MAX,
            )?
            .reply()?;
        if let Some(ids) = clients
            .value32()
            .filter(|_| clients.type_ == u32::from(AtomEnum::WINDOW))
        {
            return Ok(ids.collect());
        }

        // Without an EWMH list (including Xvfb without a window manager), look for
        // managed clients inside frames and allow named top-level windows.
        let children = conn.query_tree(self.root)?.reply()?.children;
        let mut clients = Vec::with_capacity(children.len());
        for child in children {
            let client = self.client_in_frame(child, atoms.WM_STATE).unwrap_or(child);
            conn.stream().check_timeout()?;
            clients.push(client);
        }
        Ok(clients)
    }

    fn client_in_frame(&self, frame: Window, wm_state: Atom) -> Option<Window> {
        let conn = &self.connection;
        let mut pending = vec![frame];
        while let Some(id) = pending.pop() {
            let state = conn
                .get_property(false, id, wm_state, wm_state, 0, 2)
                .ok()?
                .reply()
                .ok();
            if state.is_some_and(|state| state.type_ == wm_state && state.value32().is_some()) {
                return Some(id);
            }
            if let Ok(tree) = conn.query_tree(id).ok()?.reply() {
                pending.extend(tree.children);
            }
        }
        None
    }

    fn subscribe(&self, id: Window) -> Result<(), ReplyError> {
        let changes = ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY);
        self.connection
            .change_window_attributes(id, &changes)?
            .check()
    }

    fn subscribed(&self, id: Window) -> bool {
        self.connection
            .get_window_attributes(id)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|attributes| {
                attributes
                    .your_event_mask
                    .contains(EventMask::STRUCTURE_NOTIFY)
            })
    }

    fn client(&self, id: Window, atoms: &Atoms) -> Option<Client> {
        let conn = &self.connection;
        let geometry = conn.get_geometry(id).ok()?.reply().ok()?;
        if geometry.root != self.root || geometry.width == 0 || geometry.height == 0 {
            return None;
        }
        // _NET_WM_PID is relative to the client machine. A remote PID may
        // match our own GUI or an unrelated executable in the local /proc.
        let pid = conn
            .get_property(false, id, atoms._NET_WM_PID, AtomEnum::CARDINAL, 0, 1)
            .ok()?
            .reply()
            .ok()?
            .value32()
            .and_then(|mut values| values.next())
            .filter(|_| {
                self.text_property(id, AtomEnum::WM_CLIENT_MACHINE.into(), AtomEnum::ANY.into())
                    .is_none_or(|host| host.eq_ignore_ascii_case(&gtk::glib::host_name()))
            });
        if pid == Some(process::id()) {
            return None;
        }

        // XStoreName sets the older WM_NAME property with type STRING.
        let title = self
            .text_property(id, atoms._NET_WM_NAME, atoms.UTF8_STRING)
            .or_else(|| self.text_property(id, AtomEnum::WM_NAME.into(), AtomEnum::ANY.into()))?;
        // Read this last. A window recreated at the same XID during the
        // metadata queries cannot inherit our subscription.
        let attributes = conn.get_window_attributes(id).ok()?.reply().ok()?;
        if !attributes
            .your_event_mask
            .contains(EventMask::STRUCTURE_NOTIFY)
            || attributes.map_state != MapState::VIEWABLE
            || attributes.class != WindowClass::INPUT_OUTPUT
            || attributes.override_redirect
        {
            return None;
        }
        Some(Client {
            title,
            pid,
            width: u32::from(geometry.width),
            height: u32::from(geometry.height),
        })
    }

    fn text_property(&self, id: Window, name: Atom, kind: Atom) -> Option<String> {
        let property = self
            .connection
            .get_property(false, id, name, kind, 0, 4096)
            .ok()?
            .reply()
            .ok()?;
        if property.format != 8 {
            return None;
        }
        let title: String = if property.type_ == u32::from(AtomEnum::STRING) {
            property.value.into_iter().map(char::from).collect()
        } else {
            String::from_utf8_lossy(&property.value).into_owned()
        };
        let title = title.trim_end_matches('\0');
        (!title.trim().is_empty()).then(|| title.to_string())
    }

    fn clients(&self) -> Result<(Atoms, Vec<Window>), String> {
        (|| -> Result<_, ReplyError> {
            // Listing uses the server's current subscription mask as proof of
            // identity. Discard notifications, including ones for old XIDs.
            for _ in 0..4096 {
                if self.connection.poll_for_event()?.is_none() {
                    break;
                }
            }
            let atoms = Atoms::new(&self.connection)?.reply()?;
            let ids = self.client_ids(&atoms)?;
            Ok((atoms, ids))
        })()
        .map_err(|error| format!("Could not get the window list: {error}"))
    }
}

fn process_name(executable: &Path) -> Option<String> {
    let name = executable.file_name()?.to_string_lossy();
    // The kernel adds this to the link when the file was removed, as an update of a running program does.
    Some(name.strip_suffix(" (deleted)").unwrap_or(&name).to_string())
}

fn checked_window_id(root: Window, hwnd: usize) -> Option<Window> {
    u32::try_from(hwnd).ok().filter(|&id| id != 0 && id != root)
}

pub(crate) fn monitors() -> Result<Vec<MonitorInfo>, String> {
    Ok(X11::connect()?
        .outputs(false)
        .map_err(|error| format!("Could not get the monitor list: {error}"))?
        .into_iter()
        .map(|output| MonitorInfo {
            index: output.index,
            name: output.name,
            primary: output.primary,
            width: output.area.width,
            height: output.area.height,
        })
        .collect())
}

// CLI and GUI selections outlive individual X11 requests. A dedicated listing
// connection binds each opaque handle to the lifetime of one server resource.
struct WindowRegistry {
    listing: Option<X11>,
    handles: HashMap<Window, usize>,
    next: usize,
}

// Keep the high bit of the JavaScript-safe range set and leave room to
// increment without wrapping. Randomize the starting point across GUI launches.
const MAX_HANDLE: usize = ((1_u64 << 53) - 1) as usize;
static WINDOWS: LazyLock<Mutex<WindowRegistry>> = LazyLock::new(|| {
    let seed = RandomState::new().hash_one(process::id()) as usize;
    Mutex::new(WindowRegistry {
        listing: None,
        handles: HashMap::new(),
        next: MAX_HANDLE / 2 + 1 + (seed & (MAX_HANDLE / 4)),
    })
});

impl WindowRegistry {
    fn windows(&mut self) -> Result<Vec<WindowInfo>, String> {
        let result = (|| {
            if self.listing.is_none() {
                self.listing = Some(X11::connect()?);
            }
            let (atoms, ids) = self.listing.as_ref().unwrap().clients()?;
            self.list_windows(&atoms, ids)
        })();
        if result.is_err() {
            self.clear_listing();
        }
        result
    }

    fn list_windows(&mut self, atoms: &Atoms, ids: Vec<Window>) -> Result<Vec<WindowInfo>, String> {
        let x11 = self.listing.as_ref().unwrap();
        // Drop stale mappings before selecting events on any replacement.
        self.handles.retain(|&id, _| x11.subscribed(id));
        if x11.timed_out() {
            return Err(format!("Could not get the window list: {TIMEOUT}"));
        }
        let mut windows = Vec::new();
        for id in ids {
            if checked_window_id(x11.root, id as usize).is_none() {
                continue;
            }
            let client = if self.handles.contains_key(&id) || x11.subscribe(id).is_ok() {
                x11.client(id, atoms)
            } else {
                None
            };
            // A disappearing window is normal. A silent server invalidates the
            // entire snapshot and its subscription proofs.
            if x11.timed_out() {
                return Err(format!("Could not get the window list: {TIMEOUT}"));
            }
            let Some(client) = client else {
                continue;
            };
            if self.next >= MAX_HANDLE {
                return Err("Could not get the window list: Window handles exhausted".into());
            }
            let hwnd = *self.handles.entry(id).or_insert_with(|| {
                let handle = self.next;
                self.next += 1;
                handle
            });
            windows.push(WindowInfo {
                hwnd,
                title: client.title,
                process: client.pid.and_then(|pid| {
                    let executable = fs::read_link(format!("/proc/{pid}/exe")).ok()?;
                    process_name(&executable)
                }),
            });
        }
        Ok(windows)
    }

    fn clear_listing(&mut self) {
        self.listing = None;
        self.handles.clear();
    }

    fn select(&mut self, hwnd: usize, capture: &X11) -> Result<(Window, Client), String> {
        let selected = self.select_window(hwnd, capture);
        // Check both connections even when selection returns early. Only the
        // listing connection owns the subscription proofs for opaque handles.
        if self.listing.as_ref().is_some_and(X11::timed_out) {
            self.clear_listing();
            return Err(TIMEOUT.into());
        }
        if capture.timed_out() {
            return Err(TIMEOUT.into());
        }
        selected.ok_or_else(|| WINDOW_UNAVAILABLE.into())
    }

    fn select_window(&self, hwnd: usize, capture: &X11) -> Option<(Window, Client)> {
        let listing = self.listing.as_ref()?;
        if listing.display != capture.display {
            return None;
        }
        let id = self
            .handles
            .iter()
            .find_map(|(&id, &handle)| (handle == hwnd).then_some(id))?;
        // Wait for the capture subscription to take effect BEFORE rechecking
        // ownership on the listing connection. The registry stays locked, so
        // no refresh can re-subscribe a reused XID between these round trips.
        capture.subscribe(id).ok()?;
        let (atoms, ids) = listing.clients().ok()?;
        if !ids.contains(&id) {
            return None;
        }
        Some((id, listing.client(id, &atoms)?))
    }
}

pub(crate) fn windows() -> Result<Vec<WindowInfo>, String> {
    WINDOWS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .windows()
}

pub(crate) fn resolve(target: Option<&CaptureTarget>) -> Result<Source, String> {
    let x11 = X11::connect()?;
    let (window_id, area, output) = match target {
        None => {
            let output = x11.output(None)?;
            (None, output.area, Some(output))
        }
        Some(CaptureTarget::Monitor { monitor_index }) => {
            let output = x11.output(Some(*monitor_index))?;
            (None, output.area, Some(output))
        }
        Some(CaptureTarget::Region {
            monitor_index,
            x,
            y,
            width,
            height,
        }) => {
            let output = x11.output(Some(*monitor_index))?;
            let area = output.region(CaptureRegion {
                x: *x,
                y: *y,
                width: *width,
                height: *height,
            })?;
            (None, area, Some(output))
        }
        Some(CaptureTarget::Window { hwnd }) => {
            let (id, client) = WINDOWS
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .select(*hwnd, &x11)?;
            (
                Some(id),
                CaptureRegion {
                    x: 0,
                    y: 0,
                    width: client.width,
                    height: client.height,
                },
                None,
            )
        }
    };
    Ok(Source {
        display: x11.display,
        window_id,
        watch: Some(TargetWatch {
            connection: x11.connection,
            output,
        }),
        x: area.x,
        y: area.y,
        width: area.width,
        height: area.height,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{ErrorKind, IoSlice, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;
    use x11rb::errors::ConnectError;
    use x11rb::protocol::xproto::Setup;
    use x11rb::rust_connection::{DefaultStream, PollMode, Stream};

    fn reply_stream() -> (stream::ReplyStream, UnixStream) {
        let (stream, peer) = UnixStream::pair().unwrap();
        let (stream, _) = DefaultStream::from_unix_stream(stream).unwrap();
        (
            stream::ReplyStream::new(stream, Duration::from_millis(20)),
            peer,
        )
    }

    fn silent_x11() -> (X11, UnixStream) {
        let (stream, peer) = reply_stream();
        let setup = Setup {
            maximum_request_length: u16::MAX,
            resource_id_mask: 0xffff,
            ..Setup::default()
        };
        let x11 = X11 {
            display: ":fixture".into(),
            connection: X11Connection::for_connected_stream(stream, setup).unwrap(),
            root: 1,
            xwayland: false,
        };
        (x11, peer)
    }

    // Dropping the peer loses the target.
    pub(crate) fn window_watch() -> (TargetWatch, UnixStream) {
        let (x11, peer) = silent_x11();
        (TargetWatch { connection: x11.connection, output: None }, peer)
    }

    #[test]
    fn a_silent_x11_peer_times_out_during_the_setup_handshake() {
        let (stream, _peer) = reply_stream();
        let result = X11Connection::connect_to_stream(stream, 0);
        assert!(matches!(result, Err(ConnectError::IoError(error))
            if error.kind() == ErrorKind::TimedOut && error.to_string() == TIMEOUT));
    }

    #[test]
    fn x11_socket_io_rejects_late_bytes_after_a_timeout() {
        let (stream, mut peer) = reply_stream();
        let mut buffer = [0];
        let mut fds = Vec::new();
        let blocked = stream.read(&mut buffer, &mut fds).unwrap_err();
        assert_eq!(blocked.kind(), ErrorKind::WouldBlock);
        assert!(!stream.timed_out());
        peer.write_all(b"a").unwrap();
        stream.poll(PollMode::Readable).unwrap();
        assert_eq!(stream.read(&mut buffer, &mut fds).unwrap(), 1);
        assert_eq!(&buffer, b"a");
        let error = stream.poll(PollMode::Readable).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(stream.timed_out());
        peer.write_all(b"b").unwrap();
        for error in [
            stream.poll(PollMode::Readable).unwrap_err(),
            stream.read(&mut buffer, &mut fds).unwrap_err(),
            stream.write(b"c", &mut fds).unwrap_err(),
            stream
                .write_vectored(&[IoSlice::new(b"d")], &mut fds)
                .unwrap_err(),
        ] {
            assert_eq!(error.kind(), ErrorKind::TimedOut);
        }
    }

    #[test]
    fn a_window_listing_timeout_discards_the_connection_and_aliases() {
        let (listing, _peer) = silent_x11();
        assert!(listing.connection.poll_for_event().unwrap().is_none());
        assert!(!listing.timed_out());
        let mut registry = WindowRegistry {
            listing: Some(listing),
            handles: HashMap::from([(42, 100)]),
            next: 101,
        };
        let Err(error) = registry.windows() else {
            panic!("a silent X11 server returned a window list");
        };
        assert_eq!(error, format!("Could not get the window list: {TIMEOUT}"));
        assert!(registry.listing.is_none());
        assert!(registry.handles.is_empty());
        assert_eq!(registry.next, 101);
    }

    #[test]
    fn a_timeout_after_listing_client_ids_cannot_return_a_window_list() {
        let atoms = Atoms {
            _NET_CLIENT_LIST: 50,
            _NET_WM_NAME: 51,
            _NET_WM_PID: 52,
            UTF8_STRING: 53,
            WM_STATE: 54,
        };
        for (handles, ids, stage) in [
            (HashMap::from([(42, 100)]), vec![], "checking an old alias"),
            (HashMap::new(), vec![42], "subscribing to a new window"),
        ] {
            let (listing, _peer) = silent_x11();
            let mut registry = WindowRegistry {
                listing: Some(listing),
                handles,
                next: 101,
            };
            let Err(error) = registry.list_windows(&atoms, ids) else {
                panic!("window list returned after a timeout while {stage}");
            };
            assert_eq!(error, format!("Could not get the window list: {TIMEOUT}"));
            assert_eq!(registry.next, 101);
        }
    }

    #[test]
    fn selection_discards_aliases_only_when_the_listing_times_out() {
        let (listing, _listing_peer) = silent_x11();
        let (capture, _capture_peer) = silent_x11();
        let mut registry = WindowRegistry {
            listing: Some(listing),
            handles: HashMap::from([(42, 100)]),
            next: 101,
        };
        let Err(error) = registry.select(100, &capture) else {
            panic!("a silent X11 server returned a capture target");
        };
        assert_eq!(error, TIMEOUT);
        assert!(capture.timed_out());
        assert_eq!(registry.handles.get(&42), Some(&100));

        let listing = registry.listing.as_ref().unwrap();
        assert!(!listing.timed_out());
        listing
            .connection
            .stream()
            .poll(PollMode::Readable)
            .unwrap_err();
        let (capture, _capture_peer) = silent_x11();
        // An unknown alias returns early inside selection. The listing's
        // expired connection still has to be cleared.
        let Err(error) = registry.select(99, &capture) else {
            panic!("an unknown alias returned a capture target");
        };
        assert_eq!(error, TIMEOUT);
        assert!(!capture.timed_out());
        assert!(registry.listing.is_none());
        assert!(registry.handles.is_empty());
        assert_eq!(registry.next, 101);
    }

    #[test]
    #[ignore = "requires an isolated X11 display without a window manager (xvfb-run)"]
    fn a_reused_xid_cannot_revive_a_closed_window_handle() {
        use x11rb::protocol::xproto::{CreateWindowAux, PropMode};
        use x11rb::wrapper::ConnectionExt as _;

        let x = X11::connect().unwrap();
        let conn = &x.connection;
        let id = conn.generate_id().unwrap();
        let create = || {
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                id,
                x.root,
                0,
                0,
                320,
                240,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new(),
            )
            .unwrap()
            .check()
            .unwrap();
            conn.change_property8(
                PropMode::REPLACE,
                id,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                b"pxlspool fixture",
            )
            .unwrap()
            .check()
            .unwrap();
            conn.map_window(id).unwrap().check().unwrap();
        };
        let listed = || {
            windows()
                .unwrap()
                .into_iter()
                .find(|window| window.title == "pxlspool fixture")
                .unwrap()
                .hwnd
        };
        let select = |hwnd| resolve(Some(&CaptureTarget::Window { hwnd }));
        create();
        let first = listed();
        assert_eq!(listed(), first);
        assert!(first <= MAX_HANDLE);
        if usize::BITS > 32 {
            assert!(first > u32::MAX as usize);
        }
        assert!(select(id as usize).is_err());
        let active = select(first).unwrap();
        assert_eq!(active.window_id, Some(id));
        let watch = active.watch.unwrap();
        assert_eq!(watch.check(), Ok(()));
        conn.destroy_window(id).unwrap().check().unwrap();
        create();
        assert!(select(first).is_err());
        let second = listed();
        assert_ne!(first, second);
        assert!(select(first).is_err());
        assert_eq!(watch.check(), Err(WINDOW_UNAVAILABLE.to_string()));
        let replacement = select(second).unwrap();
        assert_eq!(replacement.window_id, Some(id));
        assert_eq!(replacement.watch.unwrap().check(), Ok(()));
        assert_eq!(listed(), second);
    }

    #[test]
    fn a_program_updated_while_running_keeps_its_name() {
        let name = |path: &str| process_name(Path::new(path));
        assert_eq!(name("/usr/lib/firefox/firefox").as_deref(), Some("firefox"));
        assert_eq!(name("/usr/lib/firefox/firefox (deleted)").as_deref(), Some("firefox"));
        assert_eq!(name("/opt/a b/my (deleted) app").as_deref(), Some("my (deleted) app"));
        assert_eq!(name("/"), None);
    }

    #[test]
    fn window_ids_exclude_zero_and_the_root_without_truncation() {
        let root = 0x50d;
        assert_eq!(checked_window_id(root, 0), None);
        assert_eq!(checked_window_id(root, root as usize), None);
        assert_eq!(checked_window_id(root, 42), Some(42));
        if let Ok(out_of_range) = usize::try_from(u64::from(u32::MAX) + 1 + 42) {
            assert_eq!(checked_window_id(root, out_of_range), None);
        }
    }

    #[test]
    fn monitor_watch_rejects_reassigned_outputs_and_moved_capture_coordinates() {
        let output = Output {
            index: 44,
            name: "HDMI-1".into(),
            primary: false,
            area: CaptureRegion {
                x: 800,
                y: 0,
                width: 800,
                height: 600,
            },
            scanout: Some(Scanout {
                crtc: 7,
                rotation: randr::Rotation::ROTATE0,
                connection: randr::Connection::CONNECTED,
            }),
        };
        let changed = |sub_code, u| {
            output.changed(&Event::RandrNotify(randr::NotifyEvent {
                response_type: 0,
                sequence: 0,
                sub_code,
                u,
            }))
        };
        let crtc = randr::CrtcChange {
            crtc: 7,
            mode: 5,
            rotation: randr::Rotation::ROTATE0,
            x: 800,
            width: 800,
            height: 600,
            ..Default::default()
        };
        let moved = randr::CrtcChange { x: 0, ..crtc };
        assert!(!changed(Notify::CRTC_CHANGE, crtc.into()));
        for event in [
            moved,
            randr::CrtcChange { mode: 0, ..crtc },
            randr::CrtcChange { width: 640, ..crtc },
            randr::CrtcChange {
                rotation: randr::Rotation::ROTATE180,
                ..crtc
            },
        ] {
            assert!(changed(Notify::CRTC_CHANGE, event.into()));
        }
        assert!(!changed(
            Notify::CRTC_CHANGE,
            randr::CrtcChange { crtc: 8, ..moved }.into()
        ));

        let connected = randr::OutputChange {
            output: 44,
            crtc: 7,
            mode: 5,
            connection: randr::Connection::CONNECTED,
            ..Default::default()
        };
        let reassigned = randr::OutputChange {
            crtc: 8,
            ..connected
        };
        assert!(!changed(Notify::OUTPUT_CHANGE, connected.into()));
        for event in [
            reassigned,
            randr::OutputChange {
                mode: 0,
                ..connected
            },
            randr::OutputChange {
                connection: randr::Connection::DISCONNECTED,
                ..connected
            },
        ] {
            assert!(changed(Notify::OUTPUT_CHANGE, event.into()));
        }
        assert!(!changed(
            Notify::OUTPUT_CHANGE,
            randr::OutputChange {
                output: 45,
                ..reassigned
            }
            .into()
        ));

        let legacy = Output {
            scanout: None,
            ..output
        };
        let resize = |width| {
            Event::ConfigureNotify(x11rb::protocol::xproto::ConfigureNotifyEvent {
                width,
                height: 600,
                ..Default::default()
            })
        };
        assert!(!legacy.changed(&resize(800)));
        assert!(legacy.changed(&resize(640)));
    }

    #[test]
    fn region_uses_monitor_origin_and_refuses_odd_or_off_monitor_rectangles() {
        let output = Output {
            index: 44,
            name: "HDMI-1".to_string(),
            primary: false,
            scanout: None,
            area: CaptureRegion {
                x: 1920,
                y: 50,
                width: 1024,
                height: 768,
            },
        };
        let region = CaptureRegion {
            x: 824,
            y: 668,
            width: 200,
            height: 100,
        };
        assert_eq!(
            output.region(region),
            Ok(CaptureRegion {
                x: 2744,
                y: 718,
                ..region
            })
        );
        assert!(output.region(CaptureRegion { x: 825, ..region }).is_err());
        assert!(output
            .region(CaptureRegion {
                width: 199,
                ..region
            })
            .is_err());
        assert!(output
            .region(CaptureRegion {
                x: u32::MAX,
                ..region
            })
            .is_err());
    }
}
