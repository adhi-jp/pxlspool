use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::fd::AsFd;
use std::os::unix::net::UnixListener as StdUnixListener;

use rustix::net;
use tauri::AppHandle;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

use super::{
    answer_connected, handle_request, serve_connection, show_reply, Accept, Handoff, ListenError,
    HANDOFF_RETRY_INTERVAL,
};
use crate::ipc_protocol::{
    linux::{display_independent, encode_request, Endpoint, RequestWithDisplay},
    Request,
};

pub struct Listener {
    endpoint: Endpoint,
    socket: UnixListener,
}

pub fn listen() -> Result<Listener, ListenError> {
    listen_at(Endpoint::current().map_err(ListenError::Failed)?)
}

fn listen_at(endpoint: Endpoint) -> Result<Listener, ListenError> {
    let socket = Endpoint::socket().map_err(ListenError::Failed)?;
    match net::bind(&socket, &endpoint.addr) {
        Ok(()) => {}
        Err(rustix::io::Errno::ADDRINUSE) => return Err(ListenError::NameTaken(endpoint)),
        Err(error) => return Err(ListenError::Failed(error.into())),
    }
    net::listen(&socket, 128).map_err(|error| ListenError::Failed(error.into()))?;
    let socket = tauri::async_runtime::block_on(async {
        UnixListener::from_std(StdUnixListener::from(socket))
    })
    .map_err(ListenError::Failed)?;
    Ok(Listener { endpoint, socket })
}

// Whether a pxlspool of this user runs. The socket never listens, so no client can connect to it.
pub fn name_is_held() -> std::io::Result<bool> {
    is_held(&Endpoint::current()?)
}

fn is_held(endpoint: &Endpoint) -> std::io::Result<bool> {
    match net::bind(&Endpoint::socket()?, &endpoint.addr) {
        Ok(()) => Ok(false),
        Err(rustix::io::Errno::ADDRINUSE) => Ok(true),
        Err(error) => Err(error.into()),
    }
}

pub fn spawn_server(app: AppHandle, listener: Listener) {
    tauri::async_runtime::spawn(async move {
        serve(&app, listener).await;
    });
}

impl Accept for Listener {
    type Stream = UnixStream;

    async fn accept(&mut self) -> Option<UnixStream> {
        loop {
            let (stream, _) = self.socket.accept().await.ok()?;
            if is_from_owner(&self.endpoint, &stream) {
                return Some(stream);
            }
        }
    }
}

async fn serve(app: &AppHandle, mut listener: Listener) {
    while let Some(connection) = super::wait_for_client(app, listener.socket.accept()).await {
        let (stream, _) = match connection {
            Ok(connection) => connection,
            Err(error) => {
                log_error!("Could not accept a connection from the CLI: {error}");
                tokio::time::sleep(HANDOFF_RETRY_INTERVAL).await;
                continue;
            }
        };
        // Serve one request at a time, including the response and drain.
        if is_from_owner(&listener.endpoint, &stream) {
            let disconnected = disconnect_probe(&stream);
            if serve_connection(app, stream, disconnected).await {
                break;
            }
        }
    }
    let handle = app.clone();
    answer_connected(&mut listener, move |request| handle_request(&handle, request, &|| false)).await;
    // From here on a client finds no server, rather than one that exits without an answer.
    drop(listener);
    crate::close_from_cli(app);
}

fn disconnect_probe(stream: &impl AsFd) -> impl Fn() -> bool + Send + 'static {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};

    let fd = stream.as_fd().try_clone_to_owned().ok();
    move || {
        fd.as_ref().is_some_and(|fd| {
            // A client can close its write side and still wait for the reply.
            let mut fds = [PollFd::new(fd, PollFlags::empty())];
            let timeout = Timespec { tv_sec: 0, tv_nsec: 0 };
            poll(&mut fds, Some(&timeout)).is_ok() && fds[0].revents().contains(PollFlags::HUP)
        })
    }
}

fn is_from_owner(endpoint: &Endpoint, stream: &UnixStream) -> bool {
    match endpoint.peer_is_owner(stream) {
        Ok(true) => true,
        Ok(false) => {
            log_error!("Refused a CLI socket connection from another user");
            false
        }
        Err(error) => {
            log_error!("Could not verify the CLI socket peer: {error}");
            false
        }
    }
}

pub(super) fn request_for_display(
    envelope: RequestWithDisplay<Request>,
    current_display: Option<&OsStr>,
) -> Result<Request, String> {
    if let Some(display) = envelope.display {
        if !display_independent(&envelope.request)
            && !current_display.is_some_and(|current| same_display(&display, current))
        {
            return Err("pxlspool is running on a different X11 display".to_string());
        }
    }
    Ok(envelope.request)
}

fn same_display(display: &str, current: &OsStr) -> bool {
    if OsStr::new(display) == current {
        return true;
    }
    let Some(number) = local_default_screen_number(display) else { return false };
    current.to_str().and_then(local_default_screen_number) == Some(number)
}

fn local_default_screen_number(display: &str) -> Option<&str> {
    let number = display.strip_prefix(':')?;
    let number = number.strip_suffix(".0").unwrap_or(number);
    // x11rb parses the number as u16. Keep its spelling when comparing displays.
    (number.bytes().all(|byte| byte.is_ascii_digit()) && number.parse::<u16>().is_ok())
        .then_some(number)
}

pub(super) async fn request_show(endpoint: &Endpoint) -> Handoff {
    let stream = loop {
        match endpoint.connect() {
            Ok(stream) => break stream,
            // The older instance may still be setting up or serving another request.
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::ConnectionRefused | ErrorKind::WouldBlock
                ) => {}
            Err(error) => {
                return Handoff::Failed(format!(
                    "Could not connect to the running pxlspool: {error}"
                ));
            }
        }
        tokio::time::sleep(HANDOFF_RETRY_INTERVAL).await;
    };
    match endpoint.peer_is_owner(&stream) {
        Ok(true) => {}
        Ok(false) => return Handoff::OtherOwner,
        Err(error) => {
            return Handoff::Failed(format!(
                "Could not verify the owner of the pxlspool socket: {error}"
            ));
        }
    }
    let stream = match UnixStream::from_std(stream) {
        Ok(stream) => stream,
        Err(error) => {
            return Handoff::Failed(format!(
                "Could not connect to the running pxlspool: {error}"
            ))
        }
    };
    let mut reader = BufReader::new(stream);
    let mut request = match encode_request(&Request::Show) {
        Ok(request) => request,
        Err(error) => return Handoff::Failed(error),
    };
    request.push('\n');
    if let Err(error) = reader.get_mut().write_all(request.as_bytes()).await {
        return Handoff::Failed(format!(
            "Lost the connection to the running pxlspool: {error}"
        ));
    }
    let mut response = Vec::new();
    if let Err(error) = reader.read_until(b'\n', &mut response).await {
        return Handoff::Failed(format!(
            "Lost the connection to the running pxlspool: {error}"
        ));
    }
    show_reply(&response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{exchange, parse_request, show_running_instance, Deadlines, HANDOFF_TIMEOUT};
    use rustix::net::SocketAddrUnix;
    use rustix::process::{geteuid, Uid};
    use serde_json::json;
    use std::sync::atomic::{AtomicU32, Ordering};
    use tokio::io::AsyncReadExt;

    fn test_endpoint() -> Endpoint {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "pxlspool-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        Endpoint {
            addr: SocketAddrUnix::new_abstract_name(name.as_bytes()).unwrap(),
            uid: geteuid(),
        }
    }

    #[test]
    fn address_has_one_listener_until_it_is_dropped() {
        let endpoint = test_endpoint();
        let listener = listen_at(endpoint).ok().expect("bind first listener");
        let duplicate = Endpoint {
            addr: listener.endpoint.addr.clone(),
            uid: listener.endpoint.uid,
        };
        let Err(ListenError::NameTaken(endpoint)) = listen_at(duplicate) else {
            panic!("a second listener took the same abstract address");
        };
        drop(listener);
        // A parallel recording test can briefly hold the socket between fork
        // and exec, when CLOEXEC closes the child's copy.
        let mut address = endpoint;
        let deadline = std::time::Instant::now() + HANDOFF_TIMEOUT;
        loop {
            match listen_at(address) {
                Ok(_) => break,
                Err(ListenError::NameTaken(retry)) if std::time::Instant::now() < deadline => {
                    address = retry;
                    std::thread::sleep(HANDOFF_RETRY_INTERVAL);
                }
                Err(ListenError::NameTaken(_)) => panic!("address remained in use after drop"),
                Err(ListenError::Failed(error)) => panic!("could not rebind address: {error}"),
            }
        }
    }

    #[test]
    fn a_name_is_held_only_while_somebody_listens_and_asking_leaves_it_free() {
        let endpoint = test_endpoint();
        assert!(!is_held(&endpoint).unwrap());
        let address = Endpoint { addr: endpoint.addr.clone(), uid: endpoint.uid };
        let _listener = listen_at(endpoint).ok().expect("the question left the name taken");
        assert!(is_held(&address).unwrap());
    }

    #[test]
    fn disconnect_probe_accepts_a_client_that_only_closed_its_write_side() {
        use std::net::Shutdown;
        use std::os::unix::net::UnixStream as StdUnixStream;

        let (server, client) = StdUnixStream::pair().unwrap();
        let disconnected = disconnect_probe(&server);
        assert!(!disconnected());
        client.shutdown(Shutdown::Write).unwrap();
        assert!(!disconnected());
        drop(client);
        assert!(disconnected());
    }

    #[test]
    fn show_handoff_uses_the_authenticated_server_and_receives_its_reply() {
        let endpoint = test_endpoint();
        let listener = listen_at(Endpoint {
            addr: endpoint.addr.clone(),
            uid: endpoint.uid,
        })
        .ok()
        .expect("bind test listener");
        let task = tauri::async_runtime::spawn(async move {
            let (stream, _) = listener.socket.accept().await.unwrap();
            assert!(listener.endpoint.peer_is_owner(&stream).unwrap());
            let wrong_user = Endpoint {
                addr: listener.endpoint.addr,
                uid: Uid::from_raw(listener.endpoint.uid.as_raw() ^ 1),
            };
            assert!(!wrong_user.peer_is_owner(&stream).unwrap());
            let deadlines = Deadlines {
                read_request: HANDOFF_TIMEOUT / 2,
                write_response: HANDOFF_TIMEOUT / 2,
                drain: HANDOFF_TIMEOUT / 2,
            };
            exchange(stream, &deadlines, |request| async move {
                assert_eq!(request, Request::Show);
                Ok(json!({}))
            })
            .await
            .unwrap();
        });
        assert_eq!(show_running_instance(&endpoint), Handoff::Shown);
        tauri::async_runtime::block_on(async { tokio::time::timeout(HANDOFF_TIMEOUT, task).await })
            .unwrap()
            .unwrap();
    }

    #[test]
    fn show_handoff_checks_peer_credentials_before_writing() {
        let endpoint = test_endpoint();
        let wrong_user = Endpoint {
            addr: endpoint.addr.clone(),
            uid: Uid::from_raw(endpoint.uid.as_raw() ^ 1),
        };
        let listener = listen_at(endpoint).ok().expect("bind test listener");
        assert_eq!(show_running_instance(&wrong_user), Handoff::OtherOwner);
        tauri::async_runtime::block_on(async {
            tokio::time::timeout(HANDOFF_TIMEOUT, async {
                let (mut stream, _) = listener.socket.accept().await.unwrap();
                let mut line = [0; 32];
                assert_eq!(stream.read(&mut line).await.unwrap(), 0);
            })
            .await
            .unwrap();
        });
    }

    #[test]
    fn display_mismatch_rejects_capture_and_show_but_keeps_stop_status_and_quit() {
        let current = Some(OsStr::new(":31"));
        for (json, matches_display) in [
            (r#"{"cmd":"list_monitors","display":":31"}"#, true),
            (r#"{"cmd":"list_monitors","display":":32"}"#, false),
            (r#"{"cmd":"list_windows","display":":32"}"#, false),
            (r#"{"cmd":"show","display":":32"}"#, false),
            (
                r#"{"cmd":"start","max_duration_secs":5,"display":":32"}"#,
                false,
            ),
            (
                r#"{"cmd":"start","max_duration_secs":5,"display":":31"}"#,
                true,
            ),
            (r#"{"cmd":"stop","display":":32"}"#, true),
            (r#"{"cmd":"status","display":":32"}"#, true),
            (r#"{"cmd":"quit","display":":32"}"#, true),
            (r#"{"cmd":"show"}"#, true),
        ] {
            let envelope = serde_json::from_str(json).unwrap();
            assert_eq!(
                request_for_display(envelope, current).is_ok(),
                matches_display,
                "{json}"
            );
        }
        assert_eq!(parse_request(br#"{"cmd":"status"}"#), Ok(Request::Status));
    }

    #[test]
    fn only_local_default_screen_spellings_are_display_aliases() {
        for (display, current, matches_display) in [
            (":31", ":31.0", true),
            (":31.0", ":31", true),
            (":031", ":031.0", true),
            (":65535", ":65535.0", true),
            (":031", ":31.0", false),
            (":31.0", ":031", false),
            (":31", ":32.0", false),
            (":31", ":31.1", false),
            (":31", ":31.00", false),
            (":31", "localhost:31.0", false),
            ("host:31", "host:31.0", false),
            ("unix/:31", ":31.0", false),
            (":+31", ":+31.0", false),
            (":", ":.0", false),
            (":x", ":x.0", false),
            (":65536", ":65536.0", false),
            ("host:31", "host:31", true),
            (":31.1", ":31.1", true),
            (":31.00", ":31.00", true),
            (":+31", ":+31", true),
            (":x", ":x", true),
            (":65536", ":65536", true),
        ] {
            let envelope = RequestWithDisplay {
                request: Request::ListMonitors,
                display: Some(display.to_string()),
            };
            assert_eq!(
                request_for_display(envelope, Some(OsStr::new(current))).is_ok(),
                matches_display,
                "{display:?} with {current:?}"
            );
        }
    }

    #[test]
    fn old_requests_work_with_missing_or_non_utf8_display() {
        use std::os::unix::ffi::OsStrExt;

        for current in [None, Some(OsStr::from_bytes(b":31.\xff"))] {
            let old = serde_json::from_str(r#"{"cmd":"list_monitors"}"#).unwrap();
            assert_eq!(request_for_display(old, current), Ok(Request::ListMonitors));
            let explicit =
                serde_json::from_str(r#"{"cmd":"list_monitors","display":":31"}"#).unwrap();
            assert!(request_for_display(explicit, current).is_err());
        }
    }

    #[test]
    fn the_app_decodes_an_explicit_bitrate_and_the_older_preset_forms() {
        use crate::ipc_protocol::{Audio, Codec, Preset, Quality};
        let start = |preset, with_audio| Request::Start {
            target: None,
            max_duration_secs: 5,
            codec: Some(Codec::Hevc),
            preset,
            fps: None,
            with_audio,
            with_cursor: None,
            with_input_log: None,
            output: None,
        };
        for preset in [
            Some(Quality::VideoBitrate {
                video_bitrate_kbps: 4000,
            }),
            Some(Quality::Preset(Preset::High)),
            None,
        ] {
            for audio in [
                None,
                Some(Audio::Enabled(true)),
                Some(Audio::Enabled(false)),
                Some(Audio::Bitrate { audio_bitrate_kbps: 128 }),
            ] {
                let request = start(preset, audio);
                let line = encode_request(&request).unwrap();
                assert_eq!(parse_request(line.as_bytes()), Ok(request), "{line}");
            }
        }
        for (line, preset) in [
            (
                r#"{"cmd":"start","max_duration_secs":5,"codec":"hevc"}"#,
                None,
            ),
            (
                r#"{"cmd":"start","max_duration_secs":5,"codec":"hevc","preset":null}"#,
                None,
            ),
            (
                r#"{"cmd":"start","max_duration_secs":5,"codec":"hevc","preset":"low"}"#,
                Some(Quality::Preset(Preset::Low)),
            ),
        ] {
            assert_eq!(parse_request(line.as_bytes()), Ok(start(preset, None)), "{line}");
        }
    }
}
