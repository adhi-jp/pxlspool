// The GUI handles local CLI operations and second-launch handoffs in order until shutdown.

use std::future::Future;
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tauri::{AppHandle, Manager};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::ipc_protocol::Request;
use crate::recording;
use crate::settings::{RecordingOverrides, RecordingTargets};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use crate::ipc_protocol::linux::Endpoint;
#[cfg(target_os = "linux")]
pub use linux::{listen, name_is_held, spawn_server, Listener};
#[cfg(windows)]
use windows::PipeEndpoint as Endpoint;
#[cfg(windows)]
pub use windows::{listen, name_is_held, spawn_server, Listener};

pub enum ListenError {
    NameTaken(Endpoint),
    Failed(std::io::Error),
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

enum Action {
    Reply(Value),
    Quit(Value),
}

// Linux window handles and the last recording result live in this process.
// Allow time to use them after listing targets or an automatic stop. Only
// time out between exchanges, never during start, finalization or a reply.
const CLI_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

// Returns None if the app is to exit because no client came.
async fn wait_for_client<T>(app: &AppHandle, accept: impl Future<Output = T>) -> Option<T> {
    if app.get_webview_window(crate::MAIN_WINDOW_LABEL).is_some() {
        return Some(accept.await);
    }

    let mut accept = std::pin::pin!(accept);
    let state = app.state::<recording::RecordingState>();
    loop {
        if state.is_closing() {
            return Some(accept.await);
        }
        // Without the GUI's status polling, collect an early capture end here.
        let handle = app.clone();
        let recording = tauri::async_runtime::spawn_blocking(move || {
            recording::poll_headless_recording(&handle, &handle.state::<recording::RecordingState>())
        })
        .await
        .unwrap_or(true);
        let wait = if recording {
            Duration::from_secs(1)
        } else {
            CLI_IDLE_TIMEOUT
        };
        if let Ok(client) = tokio::time::timeout(wait, &mut accept).await {
            return Some(client);
        }
        if !recording {
            match state.begin_closing_if_idle() {
                Ok(true) => return None,
                // The app is already exiting for another reason.
                Ok(false) => return Some(accept.await),
                Err(_) => {}
            }
        }
    }
}

// Returns whether the app is to exit.
async fn serve_connection(
    app: &AppHandle,
    stream: impl AsyncRead + AsyncWrite + Unpin,
    disconnected: impl Fn() -> bool + Send + 'static,
) -> bool {
    let deadlines = Deadlines {
        read_request: READ_REQUEST_TIMEOUT,
        write_response: WRITE_RESPONSE_TIMEOUT,
        drain: DRAIN_TIMEOUT,
    };
    let handle = app.clone();
    let mut should_exit = false;
    if let Err(error) = exchange_with_exit(
        stream,
        &deadlines,
        move |request| handle_request(&handle, request, &disconnected),
        || should_exit = true,
    )
    .await
    {
        log_error!("Failed to communicate with the CLI: {error}");
    }
    should_exit
}

// Exiting must not lose clients that connected during the last request, but must not wait long either.
const EXIT_TOTAL_TIMEOUT: Duration = Duration::from_millis(500);
const EXIT_STEP_TIMEOUT: Duration = Duration::from_millis(200);
const EXIT_ACCEPT_TIMEOUT: Duration = Duration::from_millis(50);

trait Accept {
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    // Returns None if the listener failed. Canceling it loses no client.
    fn accept(&mut self) -> impl Future<Output = Option<Self::Stream>> + Send;
}

// Call this after the app has begun closing, so that no request can start a recording.
async fn answer_connected(
    listener: &mut impl Accept,
    handle: impl Fn(Request) -> Result<Action, String> + Clone + Send + 'static,
) {
    // Only during shutdown, let a ready client pass a silent one. Three
    // serial read timeouts would consume the entire budget. Bound both
    // the simultaneous exchanges and the time to drain the last replies.
    const MAX_REPLIES: usize = 8;
    let _ = tokio::time::timeout(EXIT_TOTAL_TIMEOUT, async {
        let mut replies = tokio::task::JoinSet::new();
        loop {
            while replies.try_join_next().is_some() {}
            if replies.len() == MAX_REPLIES {
                let _ = replies.join_next().await;
                continue;
            }
            let stream = match tokio::time::timeout(EXIT_ACCEPT_TIMEOUT, listener.accept()).await {
                Ok(Some(stream)) => stream,
                Err(_) if !replies.is_empty() => continue,
                _ => break,
            };
            let handle = handle.clone();
            replies.spawn(async move {
                let deadlines = Deadlines {
                    read_request: EXIT_STEP_TIMEOUT,
                    write_response: EXIT_STEP_TIMEOUT,
                    drain: EXIT_STEP_TIMEOUT,
                };
                if let Err(error) = exchange_with_exit(stream, &deadlines, handle, || {}).await {
                    log_error!("Failed to communicate with the CLI: {error}");
                }
            });
        }
        while replies.join_next().await.is_some() {}
    })
    .await;
}

async fn exchange_with_exit(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    deadlines: &Deadlines,
    handle: impl FnOnce(Request) -> Result<Action, String> + Send + 'static,
    exit: impl FnOnce(),
) -> std::io::Result<()> {
    let mut should_exit = false;
    let outcome = exchange(stream, deadlines, |request| async {
        let action = tauri::async_runtime::spawn_blocking(move || handle(request))
            .await
            .map_err(|error| {
                log_error!("Handling a request from the CLI terminated abnormally: {error}");
                format!("An internal error occurred while handling the request: {error}")
            })?;
        match action? {
            Action::Reply(body) => Ok(body),
            Action::Quit(body) => {
                should_exit = true;
                Ok(body)
            }
        }
    })
    .await;
    // Let the client read the reply first. A disconnect or timeout cannot cancel an accepted quit.
    if should_exit {
        exit();
    }
    outcome
}

// Returns TimedOut if the future does not finish within the deadline. The caller drops the connection.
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
    let result = match parse_request(&line) {
        Ok(request) => handle(request).await,
        Err(error) => Err(error),
    };
    let mut response = response_json(result).to_string();
    response.push('\n');
    within(
        deadlines.write_response,
        "receive the response",
        reader.get_mut().write_all(response.as_bytes()),
    )
    .await?;
    // Drain until the client closes, then drop the connection. On Windows, disconnecting
    // a pipe directly discards any unread response.
    within(
        deadlines.drain,
        "close the connection",
        tokio::io::copy(&mut reader, &mut tokio::io::sink()),
    )
    .await?;
    Ok(())
}

fn parse_request(line: &[u8]) -> Result<Request, String> {
    let parse_error = |error| {
        log_error!("Could not parse the request from the CLI: {error}");
        format!("Could not parse the request: {error}")
    };
    #[cfg(windows)]
    {
        serde_json::from_slice(line).map_err(parse_error)
    }
    #[cfg(target_os = "linux")]
    {
        let request = serde_json::from_slice(line).map_err(parse_error)?;
        linux::request_for_display(request, std::env::var_os("DISPLAY").as_deref())
    }
}

fn handle_request(
    app: &AppHandle,
    request: Request,
    disconnected: &dyn Fn() -> bool,
) -> Result<Action, String> {
    match request {
        Request::Start {
            target,
            max_duration_secs,
            codec,
            preset,
            fps,
            with_audio,
            with_cursor,
            with_input_log,
            output,
        } => {
            let overrides = RecordingOverrides {
                codec,
                preset,
                fps,
                with_audio,
                with_cursor,
                with_input_log,
            };
            let (output, settings, warning) = recording::start_for_cli(
                app,
                target,
                max_duration_secs,
                &overrides,
                output.as_deref(),
                disconnected,
            )?;
            Ok(start_body(&output, settings, warning))
        }
        Request::Stop => {
            let result = recording::stop_for_cli(app);
            return stop_reply(
                &app.state::<recording::RecordingState>(),
                app.get_webview_window(crate::MAIN_WINDOW_LABEL).is_some(),
                result,
            );
        }
        Request::Status => {
            let state = app.state::<recording::RecordingState>();
            // A CLI status check does not move the window, even if it finalizes an ended recording.
            let snapshot =
                recording::status_snapshot(app, &state, recording::WindowRestore::Skipped);
            serde_json::to_value(snapshot.status)
                .map_err(|error| format!("Could not convert the recording status to JSON: {error}"))
        }
        Request::Quit => return quit(&app.state::<recording::RecordingState>()),
        Request::ListMonitors => {
            recording::list_monitors_for_cli().map(|monitors| json!({ "monitors": monitors }))
        }
        Request::ListWindows => {
            recording::list_windows(app.clone()).map(|windows| json!({ "windows": windows }))
        }
        Request::Show => show_main_window(app).map(|()| json!({})),
    }
    .map(Action::Reply)
}

fn start_body(output: &Path, settings: RecordingTargets, warning: Option<String>) -> Value {
    let mut body = json!({ "output": output.to_string_lossy(), "settings": settings });
    if let Some(warning) = warning {
        body["warning"] = Value::String(warning);
    }
    body
}

fn stop_reply(
    state: &recording::RecordingState,
    interactive: bool,
    result: Result<(String, bool), String>,
) -> Result<Action, String> {
    let body = result.map(|(saved_path, stopped_by_time_limit)| {
        json!({ "saved_path": saved_path, "stopped_by_time_limit": stopped_by_time_limit })
    });
    if interactive || !matches!(state.begin_closing_if_idle(), Ok(true)) {
        return body.map(Action::Reply);
    }
    // Send even a failed finalization to the caller before closing. The client
    // consumes this private field so an immediate next start sees a free endpoint.
    let mut reply = response_json(body);
    reply["_exiting"] = Value::Bool(true);
    Ok(Action::Quit(reply))
}

fn quit(state: &recording::RecordingState) -> Result<Action, String> {
    if state.begin_closing_if_idle()? {
        Ok(Action::Quit(json!({})))
    } else {
        Ok(Action::Reply(json!({})))
    }
}

// Brings this app's main window to the front on behalf of the second launch of pxlspool.
fn show_main_window(app: &AppHandle) -> Result<(), String> {
    // During closing, the window is hidden and the recording is being finalized, so it is not shown again.
    if app.state::<recording::RecordingState>().is_closing() {
        return Err("pxlspool is closing. Launch it again after it exits".to_string());
    }
    let window = match app.get_webview_window(crate::MAIN_WINDOW_LABEL) {
        Some(window) => window,
        None => crate::create_main_window(app)
            .map_err(|error| format!("Could not open the main window: {error}"))?,
    };
    focus_main_window(window)
}

// Also brings the window back from the tray. This thread holds no lock, so it waits for the result.
#[cfg(windows)]
fn focus_main_window(window: tauri::WebviewWindow) -> Result<(), String> {
    crate::tray::restore_and_wait(window.app_handle(), HANDOFF_TIMEOUT)
}

#[cfg(target_os = "linux")]
fn focus_main_window(window: tauri::WebviewWindow) -> Result<(), String> {
    let (result, reply) = std::sync::mpsc::channel();
    let main_window = window.clone();
    window
        .run_on_main_thread(move || {
            let _ = result.send(crate::present_main_window(&main_window));
        })
        .map_err(|error| format!("Could not bring the window to the front: {error}"))?;
    reply.recv_timeout(HANDOFF_TIMEOUT)
        .map_err(|error| format!("Could not bring the window to the front: {error}"))?
}

// The result of asking the running instance to show its main window.
#[derive(Debug, PartialEq, Eq)]
pub enum Handoff {
    // The window was shown.
    Shown,
    // The endpoint was held by another user. No request was sent.
    OtherOwner,
    // The running instance is in another sign-in session. No request was sent.
    #[cfg(windows)]
    OtherSession,
    // The window could not be shown. Holds the reason.
    Failed(String),
}

// The overall deadline from connecting to receiving the response.
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(5);
const HANDOFF_RETRY_INTERVAL: Duration = Duration::from_millis(100);

// Connect without ever taking the name, even if another start is still installing.
pub fn show_current_instance() -> Handoff {
    match Endpoint::current() {
        Ok(endpoint) => show_running_instance(&endpoint),
        Err(error) => Handoff::Failed(error.to_string()),
    }
}

// When the same user's pxlspool is running, asks it to bring its main window to the front.
// Waits up to HANDOFF_TIMEOUT in total. Call it outside the async runtime (at the very start of launch).
pub fn show_running_instance(endpoint: &Endpoint) -> Handoff {
    // The deadline timer can only be created inside the runtime, so it is created inside block_on.
    // On timeout, request_show is dropped partway through, and the connection it opened is closed there too.
    #[cfg(target_os = "linux")]
    use linux::request_show;
    #[cfg(windows)]
    use windows::request_show;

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

    use std::sync::atomic::{AtomicBool, Ordering};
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
    fn stop_only_exits_cli_instances_and_preserves_the_result() {
        for result in [Ok(("demo.mp4".to_string(), true)), Err("mux failed".to_string())] {
            let gui = recording::RecordingState::default();
            let expected = stop_reply(&gui, true, result.clone()).map(|action| {
                let Action::Reply(body) = action else { panic!("GUI must stay open") };
                body
            });
            assert!(!gui.is_closing());

            let cli = recording::RecordingState::default();
            let Action::Quit(mut reply) = stop_reply(&cli, false, result).unwrap() else {
                panic!("CLI instance must exit after stop");
            };
            assert!(cli.is_closing());
            assert_eq!(reply.as_object_mut().unwrap().remove("_exiting"), Some(json!(true)));
            assert_eq!(reply, response_json(expected));
        }
    }

    const QUIT: &[u8] = b"{\"cmd\":\"quit\"}\n";

    fn accept_quit(request: Request) -> Result<Action, String> {
        assert_eq!(request, Request::Quit);
        quit(&recording::RecordingState::default())
    }

    #[test]
    fn quit_exits_once_after_the_client_reads_the_reply_and_closes() {
        tauri::async_runtime::block_on(async {
            let (server, mut client) = duplex(1024);
            client.write_all(QUIT).await.unwrap();
            let read = Arc::new(AtomicBool::new(false));
            let flag = read.clone();
            let task = tauri::async_runtime::spawn(async move {
                let deadlines = Deadlines {
                    drain: GUARD / 2,
                    ..short()
                };
                let mut exits = 0;
                exchange_with_exit(server, &deadlines, accept_quit, || {
                    assert!(flag.load(Ordering::SeqCst));
                    exits += 1;
                })
                .await
                .unwrap();
                exits
            });
            let mut reader = BufReader::new(client);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "{\"ok\":true}\n");
            read.store(true, Ordering::SeqCst);
            drop(reader);
            assert_eq!(tokio::time::timeout(GUARD, task).await.unwrap().unwrap(), 1);
        });
    }

    #[test]
    fn quit_replies_while_an_existing_exit_holds_the_recording_lock() {
        let state = Arc::new(recording::RecordingState::default());
        assert_eq!(state.begin_closing(), Some(0));
        recording::tests::with_lifecycle_locked(&state, || {
            let state = Arc::clone(&state);
            tauri::async_runtime::block_on(async move {
                let (server, mut client) = duplex(1024);
                client.write_all(QUIT).await.unwrap();
                client.shutdown().await.unwrap();
                tokio::time::timeout(
                    GUARD,
                    exchange_with_exit(
                        server,
                        &short(),
                        move |request| {
                            assert_eq!(request, Request::Quit);
                            quit(&state)
                        },
                        || panic!("quit started another exit"),
                    ),
                )
                .await
                .expect("quit waited for recording finalization")
                .unwrap();
                let mut reply = String::new();
                client.read_to_string(&mut reply).await.unwrap();
                assert_eq!(reply, "{\"ok\":true}\n");
            });
        });
    }

    #[test]
    fn quit_still_exits_once_if_the_client_disconnects_or_stalls() {
        use std::io::ErrorKind;

        async fn check_exit(server: tokio::io::DuplexStream) -> ErrorKind {
            let mut exits = 0;
            let outcome = tokio::time::timeout(
                GUARD,
                exchange_with_exit(server, &short(), accept_quit, || exits += 1),
            )
            .await
            .expect("write or drain deadline did not take effect");
            assert_eq!(exits, 1);
            outcome.unwrap_err().kind()
        }

        tauri::async_runtime::block_on(async {
            let (server, mut client) = duplex(32);
            client.write_all(QUIT).await.unwrap();
            drop(client);
            assert_eq!(check_exit(server).await, ErrorKind::BrokenPipe);

            // A full buffer blocks the write.
            let (mut server, mut client) = duplex(32);
            client.write_all(QUIT).await.unwrap();
            server.write_all(&[0; 32]).await.unwrap();
            assert_eq!(check_exit(server).await, ErrorKind::TimedOut);
            drop(client);

            // An open client with room for the response blocks the drain.
            let (server, mut client) = duplex(32);
            client.write_all(QUIT).await.unwrap();
            assert_eq!(check_exit(server).await, ErrorKind::TimedOut);
            let mut reply = String::new();
            client.read_to_string(&mut reply).await.unwrap();
            assert_eq!(reply, "{\"ok\":true}\n");
        });
    }

    struct Waiting(std::vec::IntoIter<tokio::io::DuplexStream>);

    impl Accept for Waiting {
        type Stream = tokio::io::DuplexStream;

        async fn accept(&mut self) -> Option<Self::Stream> {
            match self.0.next() {
                Some(stream) => Some(stream),
                None => std::future::pending().await,
            }
        }
    }

    #[test]
    fn an_exit_answers_the_connected_clients_even_behind_several_silent_ones() {
        tauri::async_runtime::block_on(async {
            // Three sequential read deadlines would exhaust the whole exit budget.
            let (mut waiting, _silent_clients): (Vec<_>, Vec<_>) =
                (0..3).map(|_| duplex(1024)).unzip();
            let mut clients = Vec::new();
            for _ in 0..2 {
                let (server, mut client) = duplex(1024);
                client.write_all(b"{\"cmd\":\"status\"}\n").await.unwrap();
                waiting.push(server);
                clients.push(tauri::async_runtime::spawn(async move {
                    let mut line = String::new();
                    BufReader::new(client).read_line(&mut line).await.unwrap();
                    line
                }));
            }
            let handle = |request| {
                assert_eq!(request, Request::Status);
                Ok(Action::Reply(json!({ "recording": false })))
            };
            let started = std::time::Instant::now();
            answer_connected(&mut Waiting(waiting.into_iter()), handle).await;
            assert!(started.elapsed() < Duration::from_secs(1));
            for client in clients {
                assert_eq!(client.await.unwrap(), "{\"ok\":true,\"recording\":false}\n");
            }
        });
    }

    #[test]
    fn ordinary_requests_refusals_and_repeated_quits_do_not_start_an_exit() {
        tauri::async_runtime::block_on(async {
            let closing = recording::RecordingState::default();
            closing.begin_closing();
            for (line, result, expected) in [
                (
                    b"{\"cmd\":\"status\"}\n".as_slice(),
                    Ok(Action::Reply(json!({}))),
                    json!({ "ok": true }),
                ),
                (
                    QUIT,
                    Err("busy".to_string()),
                    json!({ "ok": false, "error": "busy" }),
                ),
                (QUIT, quit(&closing), json!({ "ok": true })),
            ] {
                let (server, mut client) = duplex(1024);
                client.write_all(line).await.unwrap();
                client.shutdown().await.unwrap();
                exchange_with_exit(
                    server,
                    &short(),
                    move |_| result,
                    || panic!("unexpected exit"),
                )
                .await
                .unwrap();
                let mut reply = Vec::new();
                client.read_to_end(&mut reply).await.unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&reply).unwrap(), expected);
            }
        });
    }

    #[test]
    fn an_unsupported_audio_bitrate_decodes_but_the_app_refuses_it() {
        let line = br#"{"cmd":"start","max_duration_secs":5,"with_audio":{"audio_bitrate_kbps":64}}"#;
        let Request::Start { with_audio, .. } = parse_request(line).unwrap() else {
            panic!("expected a start request");
        };
        assert_eq!(with_audio, Some(crate::ipc_protocol::Audio::Bitrate { audio_bitrate_kbps: 64 }));
        let overrides = RecordingOverrides {
            with_audio,
            ..RecordingOverrides::default()
        };
        assert_eq!(
            crate::settings::Settings::default().with_overrides(&overrides),
            Err("The audio bitrate must be 96, 128, 160 or 192 kbps".to_string())
        );
    }

    #[test]
    fn start_reply_includes_the_output_and_settings_and_only_includes_a_warning_when_present() {
        let settings = crate::settings::Settings {
            with_audio: false,
            ..Default::default()
        }
        .recording_targets();
        let output = Path::new("/Videos/demo.mp4");
        let body = start_body(output, settings, None);
        assert_eq!(body, json!({ "output": "/Videos/demo.mp4", "settings": settings }));
        assert_eq!(
            response_json(Ok(body)),
            json!({ "ok": true, "output": "/Videos/demo.mp4", "settings": settings })
        );

        let warning = "The recording is expected to exceed 4 GiB";
        let body = start_body(output, settings, Some(warning.to_string()));
        assert_eq!(
            body,
            json!({ "output": "/Videos/demo.mp4", "settings": settings, "warning": warning })
        );
        assert_eq!(
            response_json(Ok(body)),
            json!({ "ok": true, "output": "/Videos/demo.mp4", "settings": settings, "warning": warning })
        );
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
