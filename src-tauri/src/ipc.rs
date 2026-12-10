// Named pipe server that accepts operations from pxlspool-cli.
// Only this app records; the CLI only sends requests and receives the results.
// There is one pipe per user, and the second launch of pxlspool uses this pipe to ask the running app
// to show itself, then exits.

use std::future::Future;
use std::io::ErrorKind;
use std::os::windows::io::{AsHandle, AsRawHandle};
use std::ptr;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tauri::{AppHandle, Manager};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY, FALSE};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
use windows_sys::Win32::System::Pipes::{GetNamedPipeServerProcessId, GetNamedPipeServerSessionId};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

use crate::ipc_protocol::{pipe_name, pipe_owned_by, LocalMemory, Request, UserSid};
use crate::recording;
use crate::settings::RecordingOverrides;

// This user's CLI pipe. Its name and its access permissions both come from the current Windows user.
pub struct PipeEndpoint {
    user: UserSid,
    name: String,
}

impl PipeEndpoint {
    fn current() -> std::io::Result<Self> {
        let user = UserSid::current()?;
        let name = pipe_name(&user);
        Ok(Self { user, name })
    }

    // Creates one instance of the pipe. Only the current user is its owner and only that user has access
    // (even when running as administrator, the owner is this user, not Administrators).
    // Call this inside an async runtime that has an IO driver.
    fn create(&self, first: bool) -> std::io::Result<NamedPipeServer> {
        let sddl = format!("O:{0}D:P(A;;GA;;;{0})", self.user.text());
        let sddl: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: sddl is NUL-terminated UTF-16. Only on success is a descriptor allocated with LocalAlloc
        // written to descriptor. The descriptor size is not used, so NULL is passed.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        // The descriptor is not needed once creation is done, so it is freed when this function returns.
        // SAFETY: descriptor is the descriptor just allocated with LocalAlloc and is not freed elsewhere.
        let descriptor = unsafe { LocalMemory::new(descriptor) };
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.as_ptr(),
            bInheritHandle: FALSE,
        };
        // SAFETY: attributes is a valid SECURITY_ATTRIBUTES, and its descriptor is not freed until creation
        // is done.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .create_with_security_attributes_raw(
                    &self.name,
                    (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
                )
        }
    }
}

// The first instance, already created, and the information for creating later instances.
pub struct PipeListener {
    endpoint: PipeEndpoint,
    first: NamedPipeServer,
}

pub enum ListenError {
    // A pipe with the same name already exists. Either this user's pxlspool is running, or
    // another user created the name first.
    NameTaken(PipeEndpoint),
    Failed(std::io::Error),
}

// Creates the first instance of the CLI pipe. To keep each user to a single pxlspool,
// returns NameTaken without creating anything if a pipe with the same name already exists.
pub fn listen() -> Result<PipeListener, ListenError> {
    let endpoint = PipeEndpoint::current().map_err(ListenError::Failed)?;
    // The pipe must be created inside an async runtime that has an IO driver.
    match tauri::async_runtime::block_on(async { endpoint.create(true) }) {
        Ok(first) => Ok(PipeListener { endpoint, first }),
        Err(error) if is_name_taken(&error) => Err(ListenError::NameTaken(endpoint)),
        Err(error) => Err(ListenError::Failed(error)),
    }
}

// Whether the error is the one for creating a first instance when a pipe with the same name already exists.
fn is_name_taken(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
}

pub fn spawn_server(app: AppHandle, listener: PipeListener) {
    tauri::async_runtime::spawn(async move {
        if let Err(error) = serve(&app, listener).await {
            eprintln!(
                "Could not create the named pipe for the CLI. The app cannot be controlled from the CLI: {error}"
            );
        }
    });
}

async fn serve(app: &AppHandle, listener: PipeListener) -> std::io::Result<()> {
    let PipeListener {
        endpoint,
        first: mut listener,
    } = listener;
    loop {
        let connected = listener.connect().await;
        // Create the next instance first so the next connection can be awaited while this one is handled.
        let next = endpoint.create(false)?;
        let pipe = std::mem::replace(&mut listener, next);
        if let Err(error) = connected {
            eprintln!("Could not accept a connection from the CLI: {error}");
            continue;
        }
        // Requests are handled one at a time, in order.
        if let Err(error) = serve_connection(app, pipe).await {
            eprintln!("Failed to communicate with the CLI: {error}");
        }
    }
}

// Deadlines for each stage of waiting on the client. Handling the request itself (recording start or stop) has none.
const READ_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

struct Deadlines {
    read_request: Duration,
    write_response: Duration,
    drain: Duration,
}

async fn serve_connection(app: &AppHandle, pipe: NamedPipeServer) -> std::io::Result<()> {
    let deadlines = Deadlines {
        read_request: READ_REQUEST_TIMEOUT,
        write_response: WRITE_RESPONSE_TIMEOUT,
        drain: DRAIN_TIMEOUT,
    };
    exchange(pipe, &deadlines, |request| async {
        let app = app.clone();
        let task = move || handle_request(&app, request);
        match tauri::async_runtime::spawn_blocking(task).await {
            Ok(result) => result,
            Err(error) => {
                eprintln!("Handling a request from the CLI terminated abnormally: {error}");
                Err(format!("An internal error occurred while handling the request: {error}"))
            }
        }
    })
    .await
}

// Returns TimedOut if the future does not finish within the deadline. The caller drops that pipe.
async fn within<T>(
    deadline: Duration,
    step: &str,
    future: impl Future<Output = std::io::Result<T>>,
) -> std::io::Result<T> {
    match tokio::time::timeout(deadline, future).await {
        Ok(result) => result,
        // serve logs this as the error.
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("The CLI did not {step} (waited {deadline:?}). Dropping the connection"),
        )),
    }
}

async fn exchange<S, H, F>(stream: S, deadlines: &Deadlines, handle: H) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
    H: FnOnce(Request) -> F,
    F: Future<Output = Result<Value, String>>,
{
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    within(
        deadlines.read_request,
        "send the request",
        reader.read_until(b'\n', &mut line),
    )
    .await?;
    let result = match serde_json::from_slice::<Request>(&line) {
        Ok(request) => handle(request).await,
        Err(error) => {
            eprintln!("Could not parse the request from the CLI: {error}");
            Err(format!("Could not parse the request: {error}"))
        }
    };
    let mut response = response_json(result).to_string();
    response.push('\n');
    within(
        deadlines.write_response,
        "receive the response",
        reader.get_mut().write_all(response.as_bytes()),
    )
    .await?;
    // DisconnectNamedPipe is not called because it discards an unread response.
    // Read and discard until the client closes, then drop the instance (waiting only until the deadline).
    within(
        deadlines.drain,
        "close the connection",
        tokio::io::copy(&mut reader, &mut tokio::io::sink()),
    )
    .await?;
    Ok(())
}

fn handle_request(app: &AppHandle, request: Request) -> Result<Value, String> {
    match request {
        Request::Start {
            target,
            max_duration_secs,
            codec,
            preset,
            fps,
            with_audio,
            with_cursor,
            output,
        } => {
            let overrides = RecordingOverrides {
                codec,
                preset,
                fps,
                with_audio,
                with_cursor,
            };
            let warning = recording::start_for_cli(
                app,
                target,
                max_duration_secs,
                &overrides,
                output.as_deref(),
            )?;
            Ok(match warning {
                Some(warning) => json!({ "warning": warning }),
                None => json!({}),
            })
        }
        Request::Stop => {
            let (saved_path, stopped_by_time_limit) = recording::stop_for_cli(app)?;
            Ok(json!({
                "saved_path": saved_path,
                "stopped_by_time_limit": stopped_by_time_limit,
            }))
        }
        Request::Status => {
            let state = app.state::<recording::RecordingState>();
            // A CLI status check does not move the window, even if it finalizes an ended recording.
            let status =
                recording::status_snapshot(app, &state, recording::WindowRestore::Skipped);
            serde_json::to_value(status)
                .map_err(|error| format!("Could not convert the recording status to JSON: {error}"))
        }
        Request::ListMonitors => {
            recording::list_monitors().map(|monitors| json!({ "monitors": monitors }))
        }
        Request::ListWindows => {
            recording::list_windows(app.clone()).map(|windows| json!({ "windows": windows }))
        }
        Request::Show => show_main_window(app).map(|()| json!({})),
    }
}

// Brings this app's main window to the front on behalf of the second launch of pxlspool.
fn show_main_window(app: &AppHandle) -> Result<(), String> {
    // During closing, the window is hidden and the recording is being finalized, so it is not shown again.
    if app.state::<recording::RecordingState>().is_closing() {
        return Err("pxlspool is closing. Launch it again after it exits".to_string());
    }
    let window = app
        .get_webview_window(crate::MAIN_WINDOW_LABEL)
        .ok_or_else(|| "Could not find the main window".to_string())?;
    window
        .unminimize()
        .map_err(|error| format!("Could not restore the window: {error}"))?;
    window
        .show()
        .map_err(|error| format!("Could not show the window: {error}"))?;
    window
        .set_focus()
        .map_err(|error| format!("Could not bring the window to the front: {error}"))
}

// The result of asking the running instance to show its main window.
#[derive(Debug, PartialEq, Eq)]
pub enum Handoff {
    // The window was shown.
    Shown,
    // The pipe was owned by another user. No request was sent.
    OtherOwner,
    // The running instance is in another sign-in session. No request was sent.
    OtherSession,
    // The window could not be shown. Holds the reason.
    Failed(String),
}

// The overall deadline from connecting to receiving the response.
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(5);
const HANDOFF_RETRY_INTERVAL: Duration = Duration::from_millis(100);

// When the same user's pxlspool is running, asks it to bring its main window to the front.
// Waits up to HANDOFF_TIMEOUT in total. Call it outside the async runtime (at the very start of launch).
pub fn show_running_instance(endpoint: &PipeEndpoint) -> Handoff {
    // The deadline timer can only be created inside the runtime, so it is created inside block_on.
    // On timeout, request_show is dropped partway through, and the pipe it opened is closed there too.
    let handoff = tauri::async_runtime::block_on(async {
        tokio::time::timeout(HANDOFF_TIMEOUT, request_show(endpoint)).await
    });
    match handoff {
        Ok(handoff) => handoff,
        Err(_) => Handoff::Failed(format!(
            "The running pxlspool did not respond within {} seconds",
            HANDOFF_TIMEOUT.as_secs()
        )),
    }
}

async fn request_show(endpoint: &PipeEndpoint) -> Handoff {
    let pipe = loop {
        match ClientOptions::new()
            // Keep a server that created the name first from acting with this process's privileges.
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&endpoint.name)
        {
            Ok(pipe) => break pipe,
            // The pipe is gone (such as while the running app is exiting) or busy with another request.
            // Wait until the deadline.
            Err(error)
                if error.kind() == ErrorKind::NotFound
                    || error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {}
            Err(error) => {
                return Handoff::Failed(format!("Could not connect to the running pxlspool: {error}"))
            }
        }
        tokio::time::sleep(HANDOFF_RETRY_INTERVAL).await;
    };
    match pipe_owned_by(&pipe, &endpoint.user) {
        Ok(true) => {}
        Ok(false) => return Handoff::OtherOwner,
        Err(error) => {
            return Handoff::Failed(format!(
                "Could not verify the owner of the pxlspool pipe: {error}"
            ))
        }
    }
    match same_session(&pipe) {
        Ok(true) => {}
        Ok(false) => return Handoff::OtherSession,
        Err(error) => {
            return Handoff::Failed(format!(
                "Could not verify the sign-in session of the running pxlspool: {error}"
            ))
        }
    }
    allow_server_foreground(&pipe);

    let mut reader = BufReader::new(pipe);
    let mut request = match serde_json::to_string(&Request::Show) {
        Ok(request) => request,
        Err(error) => return Handoff::Failed(format!("Could not create the request: {error}")),
    };
    request.push('\n');
    if let Err(error) = reader.get_mut().write_all(request.as_bytes()).await {
        return Handoff::Failed(format!("Lost the connection to the running pxlspool: {error}"));
    }
    let mut response = Vec::new();
    if let Err(error) = reader.read_until(b'\n', &mut response).await {
        return Handoff::Failed(format!("Lost the connection to the running pxlspool: {error}"));
    }
    show_reply(&response)
}

// Turns the one response line into the result.
fn show_reply(line: &[u8]) -> Handoff {
    if !line.ends_with(b"\n") {
        return Handoff::Failed(
            "Lost the connection to the running pxlspool: Could not receive the complete response"
                .to_string(),
        );
    }
    let response: Value = match serde_json::from_slice(line) {
        Ok(response) => response,
        Err(error) => {
            return Handoff::Failed(format!(
                "Received an invalid response from the running pxlspool: {error}"
            ))
        }
    };
    if response.get("ok") == Some(&Value::Bool(true)) {
        return Handoff::Shown;
    }
    let reason = response
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("The running pxlspool refused the request");
    Handoff::Failed(reason.to_string())
}

// Whether the pipe server (the running instance) is in the same sign-in session as this process.
fn same_session(pipe: &impl AsHandle) -> std::io::Result<bool> {
    let handle = pipe.as_handle().as_raw_handle();
    let mut server_session = 0u32;
    // SAFETY: handle is the client-side handle, open for the duration of the call. server_session receives
    // the result.
    if unsafe { GetNamedPipeServerSessionId(handle, &mut server_session) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut own_session = 0u32;
    // SAFETY: Passes this process's own ID; the result is written to own_session.
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut own_session) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(server_session == own_session)
}

// Gives the running instance permission to come to the foreground, so it can bring its window to the front.
// The show request is sent even if this fails (the window is shown but may not come to the front).
fn allow_server_foreground(pipe: &impl AsHandle) {
    let handle = pipe.as_handle().as_raw_handle();
    let mut server_process = 0u32;
    // SAFETY: handle is the client-side handle, open for the duration of the call. server_process receives
    // the result.
    if unsafe { GetNamedPipeServerProcessId(handle, &mut server_process) } == 0 {
        eprintln!(
            "Could not identify the process of the running pxlspool: {}",
            std::io::Error::last_os_error()
        );
        return;
    }
    // SAFETY: Only a process ID is passed, no pointer.
    if unsafe { AllowSetForegroundWindow(server_process) } == 0 {
        eprintln!(
            "Could not give the running pxlspool permission to come to the foreground: {}",
            std::io::Error::last_os_error()
        );
    }
}

fn response_json(result: Result<Value, String>) -> Value {
    match result {
        Ok(body) => {
            let mut response = Map::new();
            response.insert("ok".to_string(), Value::Bool(true));
            if let Value::Object(fields) = body {
                response.extend(fields);
            }
            Value::Object(response)
        }
        Err(error) => json!({ "ok": false, "error": error }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::Arc;
    use tokio::io::{duplex, AsyncReadExt};

    const SHORT: Duration = Duration::from_millis(100);
    // An outer limit so the test does not hang if a deadline does not take effect.
    const GUARD: Duration = Duration::from_secs(5);

    fn short() -> Deadlines {
        Deadlines {
            read_request: SHORT,
            write_response: SHORT,
            drain: SHORT,
        }
    }

    #[test]
    fn silent_client_times_out_without_running_the_handler() {
        tauri::async_runtime::block_on(async {
            let (server, _client) = duplex(1024);
            let called = Arc::new(AtomicBool::new(false));
            let flag = called.clone();
            let outcome = tokio::time::timeout(
                GUARD,
                exchange(server, &short(), |_| async move {
                    flag.store(true, Ordering::SeqCst);
                    Ok(json!({}))
                }),
            )
            .await
            .expect("read deadline did not take effect");
            let error = outcome.unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
            assert!(!called.load(Ordering::SeqCst));
        });
    }

    #[test]
    fn normal_request_gets_exactly_one_response_line() {
        tauri::async_runtime::block_on(async {
            let (server, mut client) = duplex(1024);
            // Lengthen only the drain so that the delay until the client reads the response and closes does not hit the drain deadline.
            let deadlines = Deadlines {
                drain: GUARD / 2,
                ..short()
            };
            let task = tauri::async_runtime::spawn(async move {
                exchange(server, &deadlines, |_| async { Ok(json!({ "x": 1 })) }).await
            });
            client.write_all(b"{\"cmd\":\"status\"}\n").await.unwrap();
            let mut received = Vec::new();
            let mut reader = BufReader::new(client);
            reader.read_until(b'\n', &mut received).await.unwrap();
            assert_eq!(received, b"{\"ok\":true,\"x\":1}\n");
            // Once the client closes, the exchange ends normally.
            drop(reader);
            tokio::time::timeout(GUARD, task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        });
    }

    #[test]
    fn client_that_never_closes_is_dropped_after_the_drain_deadline() {
        tauri::async_runtime::block_on(async {
            let (server, mut client) = duplex(1024);
            let task = tauri::async_runtime::spawn(async move {
                exchange(server, &short(), |_| async { Ok(json!({})) }).await
            });
            client.write_all(b"{\"cmd\":\"status\"}\n").await.unwrap();
            let mut received = vec![0u8; 64];
            let n = client.read(&mut received).await.unwrap();
            assert_eq!(&received[..n], b"{\"ok\":true}\n");
            let outcome = tokio::time::timeout(GUARD, task)
                .await
                .expect("drain deadline did not take effect")
                .unwrap();
            assert_eq!(outcome.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
            drop(client);
        });
    }

    #[test]
    fn success_merges_the_body_fields_next_to_ok() {
        assert_eq!(
            response_json(Ok(json!({ "saved_path": "C:\\a.mp4" }))),
            json!({ "ok": true, "saved_path": "C:\\a.mp4" })
        );
        assert_eq!(response_json(Ok(json!({}))), json!({ "ok": true }));
    }

    #[test]
    fn failure_carries_the_error_message() {
        assert_eq!(
            response_json(Err("x".to_string())),
            json!({ "ok": false, "error": "x" })
        );
    }

    // A per-test pipe name that does not collide with concurrent tests or the real app.
    fn test_endpoint() -> PipeEndpoint {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let user = UserSid::current().unwrap();
        let name = format!(
            r"\\.\pipe\pxlspool-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        );
        PipeEndpoint { user, name }
    }

    #[test]
    fn pipe_created_for_the_user_is_owned_by_that_user_and_its_name_is_held() {
        tauri::async_runtime::block_on(async {
            let endpoint = test_endpoint();
            let first = endpoint.create(true).unwrap();
            // Trying to create another first instance with the same name shows that the name is in use.
            let error = endpoint.create(true).unwrap_err();
            assert!(is_name_taken(&error), "{error:?}");
            // Second and later instances can be created with the same descriptor.
            let next = endpoint.create(false).unwrap();

            let client = ClientOptions::new()
                .security_qos_flags(SECURITY_IDENTIFICATION)
                .open(&endpoint.name)
                .unwrap();
            assert!(pipe_owned_by(&client, &endpoint.user).unwrap());
            let system = UserSid::parse("S-1-5-18").unwrap();
            assert!(!pipe_owned_by(&client, &system).unwrap());
            drop((client, first, next));
        });
    }

    #[test]
    fn show_request_reaches_the_running_instance_and_reports_its_reply() {
        for (reply, expected) in [
            (Ok(json!({})), Handoff::Shown),
            (Err("x".to_string()), Handoff::Failed("x".to_string())),
        ] {
            let endpoint = test_endpoint();
            let server =
                tauri::async_runtime::block_on(async { endpoint.create(true) }).unwrap();
            let task = tauri::async_runtime::spawn(async move {
                server.connect().await?;
                let deadlines = Deadlines {
                    read_request: GUARD / 2,
                    write_response: GUARD / 2,
                    drain: GUARD / 2,
                };
                exchange(server, &deadlines, |request| async move {
                    if request != Request::Show {
                        return Err(format!("Unexpected request: {request:?}"));
                    }
                    reply
                })
                .await
            });
            // Called from outside the async runtime, as at the very start of launch.
            assert_eq!(show_running_instance(&endpoint), expected);
            tauri::async_runtime::block_on(async { tokio::time::timeout(GUARD, task).await })
                .unwrap()
                .unwrap()
                .unwrap();
        }
    }

    #[test]
    fn show_reply_is_shown_only_for_a_complete_ok_line() {
        assert_eq!(show_reply(b"{\"ok\":true}\n"), Handoff::Shown);
        assert_eq!(
            show_reply(b"{\"ok\":false,\"error\":\"busy\"}\n"),
            Handoff::Failed("busy".to_string())
        );
        assert_eq!(
            show_reply(b"{\"ok\":false}\n"),
            Handoff::Failed("The running pxlspool refused the request".to_string())
        );
        assert!(matches!(
            show_reply(b"{\"ok\":true}"),
            Handoff::Failed(reason) if reason.contains("receive the complete response")
        ));
    }
}
