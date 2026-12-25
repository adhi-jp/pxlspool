use std::io::ErrorKind;
use std::os::windows::io::{AsHandle, AsRawHandle};
use std::ptr;

use tauri::{AppHandle, Manager};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY,
    ERROR_SEM_TIMEOUT, FALSE,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
use windows_sys::Win32::System::Pipes::{
    GetNamedPipeServerProcessId, GetNamedPipeServerSessionId, PeekNamedPipe, WaitNamedPipeW,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

use super::{
    answer_connected, handle_request, serve_connection, show_reply, Accept, Handoff, ListenError,
    HANDOFF_RETRY_INTERVAL,
};
use crate::ipc_protocol::windows::{pipe_name, pipe_owned_by, LocalMemory, UserSid};
use crate::ipc_protocol::Request;

// This user's CLI pipe. Its name and its access permissions both come from the current Windows user.
pub struct PipeEndpoint {
    user: UserSid,
    name: String,
}

impl PipeEndpoint {
    pub(super) fn current() -> std::io::Result<Self> {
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

// The instance for the next client, already created, and the information for creating later instances.
pub struct Listener {
    endpoint: PipeEndpoint,
    next: NamedPipeServer,
}

impl Listener {
    fn take_connected(&mut self) -> std::io::Result<NamedPipeServer> {
        let next = self.endpoint.create(false)?;
        Ok(std::mem::replace(&mut self.next, next))
    }
}

impl Accept for Listener {
    type Stream = NamedPipeServer;

    async fn accept(&mut self) -> Option<NamedPipeServer> {
        self.next.connect().await.ok()?;
        self.take_connected().ok()
    }
}

// Creates the first instance of the CLI pipe. To keep each user to a single pxlspool,
// returns NameTaken without creating anything if a pipe with the same name already exists.
pub fn listen() -> Result<Listener, ListenError> {
    let endpoint = PipeEndpoint::current().map_err(ListenError::Failed)?;
    // The pipe must be created inside an async runtime that has an IO driver.
    match tauri::async_runtime::block_on(async { endpoint.create(true) }) {
        Ok(next) => Ok(Listener { endpoint, next }),
        Err(error) if is_name_taken(&error) => Err(ListenError::NameTaken(endpoint)),
        Err(error) => Err(ListenError::Failed(error)),
    }
}

// Whether the error is the one for creating a first instance when a pipe with the same name already exists.
fn is_name_taken(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
}

// Whether a pxlspool of this user runs. Asks without connecting to it.
pub fn name_is_held() -> std::io::Result<bool> {
    is_held(&PipeEndpoint::current()?.name)
}

fn is_held(name: &str) -> std::io::Result<bool> {
    let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // SAFETY: name is NUL-terminated UTF-16. The wait ends after 1 ms.
    if unsafe { WaitNamedPipeW(name.as_ptr(), 1) } != FALSE {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error().map(|code| code as u32) {
        Some(ERROR_FILE_NOT_FOUND) => Ok(false),
        Some(ERROR_SEM_TIMEOUT) => Ok(true),
        _ => Err(error),
    }
}

pub fn spawn_server(app: AppHandle, listener: Listener) {
    tauri::async_runtime::spawn(async move {
        if let Err(error) = serve(&app, listener).await {
            log_error!(
                "Could not create the named pipe for the CLI. The app cannot be controlled from the CLI: {error}"
            );
            // A windowless app has no other way to receive a stop or quit.
            if app.get_webview_window(crate::MAIN_WINDOW_LABEL).is_none()
                && app.state::<crate::recording::RecordingState>().begin_closing().is_some()
            {
                crate::close_from_cli(&app);
            }
        }
    });
}

async fn serve(app: &AppHandle, mut listener: Listener) -> std::io::Result<()> {
    while let Some(connected) = super::wait_for_client(app, listener.next.connect()).await {
        // Create the next instance first so the next connection can be awaited while this one is handled.
        let pipe = listener.take_connected()?;
        if let Err(error) = connected {
            log_error!("Could not accept a connection from the CLI: {error}");
            continue;
        }
        // Requests are handled one at a time, in order.
        let disconnected = disconnect_probe(&pipe);
        if serve_connection(app, pipe, disconnected).await {
            break;
        }
    }
    let handle = app.clone();
    answer_connected(&mut listener, move |request| handle_request(&handle, request, &|| false)).await;
    // From here on a client finds no server, rather than one that exits without an answer.
    drop(listener);
    crate::close_from_cli(app);
    Ok(())
}

fn disconnect_probe(server: &NamedPipeServer) -> impl Fn() -> bool + Send + 'static {
    let pipe = server.as_handle().try_clone_to_owned().ok();
    move || {
        pipe.as_ref().is_some_and(|pipe| {
            let mut available = 0;
            // SAFETY: pipe owns a live handle, available is writable, and no data buffer is requested.
            unsafe {
                PeekNamedPipe(
                    pipe.as_raw_handle(),
                    ptr::null_mut(),
                    0,
                    ptr::null_mut(),
                    &mut available,
                    ptr::null_mut(),
                ) == FALSE && GetLastError() == ERROR_BROKEN_PIPE
            }
        })
    }
}

pub(super) async fn request_show(endpoint: &PipeEndpoint) -> Handoff {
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
                return Handoff::Failed(format!(
                    "Could not connect to the running pxlspool: {error}"
                ))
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
        log_error!(
            "Could not identify the process of the running pxlspool: {}",
            std::io::Error::last_os_error()
        );
        return;
    }
    // SAFETY: Only a process ID is passed, no pointer.
    if unsafe { AllowSetForegroundWindow(server_process) } == 0 {
        log_error!(
            "Could not give the running pxlspool permission to come to the foreground: {}",
            std::io::Error::last_os_error()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{exchange, show_running_instance, Action, Deadlines};
    use serde_json::json;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    // An outer limit so the test does not hang if a deadline does not take effect.
    const GUARD: Duration = Duration::from_secs(5);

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
    fn a_name_is_held_by_a_free_and_by_a_busy_pipe_and_asking_leaves_it_free() {
        tauri::async_runtime::block_on(async {
            let endpoint = test_endpoint();
            assert!(!is_held(&endpoint.name).unwrap());
            let _server = endpoint.create(true).expect("the question left the name taken");
            assert!(is_held(&endpoint.name).unwrap());
            let _client = ClientOptions::new().open(&endpoint.name).unwrap();
            assert!(is_held(&endpoint.name).unwrap());
        });
    }

    #[test]
    fn disconnect_probe_detects_when_the_cli_closes_the_pipe() {
        use std::os::windows::fs::OpenOptionsExt;

        tauri::async_runtime::block_on(async {
            let endpoint = test_endpoint();
            let server = endpoint.create(true).unwrap();
            let client = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .security_qos_flags(SECURITY_IDENTIFICATION)
                .open(&endpoint.name)
                .unwrap();
            tokio::time::timeout(GUARD, server.connect()).await.unwrap().unwrap();
            let disconnected = disconnect_probe(&server);
            assert!(!disconnected());
            drop(client);
            assert!(disconnected());
        });
    }

    #[test]
    fn an_exit_answers_the_clients_waiting_on_the_pipe() {
        tauri::async_runtime::block_on(async {
            let endpoint = test_endpoint();
            let name = endpoint.name.clone();
            let next = endpoint.create(true).unwrap();
            let mut listener = Listener { endpoint, next };
            let clients = tauri::async_runtime::spawn(async move {
                let mut replies = Vec::new();
                for _ in 0..2 {
                    let pipe = loop {
                        match ClientOptions::new().open(&name) {
                            Ok(pipe) => break pipe,
                            Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
                        }
                    };
                    let mut reader = BufReader::new(pipe);
                    reader.get_mut().write_all(b"{\"cmd\":\"status\"}\n").await.unwrap();
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    replies.push(line);
                }
                replies
            });
            answer_connected(&mut listener, |_| Ok(Action::Reply(json!({})))).await;
            let replies = tokio::time::timeout(GUARD, clients).await.unwrap().unwrap();
            assert_eq!(replies, ["{\"ok\":true}\n"; 2]);
        });
    }

    #[test]
    fn show_request_reaches_the_running_instance_and_reports_its_reply() {
        for (reply, expected) in [
            (Ok(json!({})), Handoff::Shown),
            (Err("x".to_string()), Handoff::Failed("x".to_string())),
        ] {
            let endpoint = test_endpoint();
            let server = tauri::async_runtime::block_on(async { endpoint.create(true) }).unwrap();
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
}
