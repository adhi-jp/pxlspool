// Named pipe server that accepts operations from pixelspool-cli.
// Only this app records; the CLI only sends requests and receives the results.

use std::future::Future;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tauri::{AppHandle, Manager};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

use crate::ipc_protocol::{Request, PIPE_NAME};
use crate::recording;
use crate::settings::RecordingOverrides;

pub fn spawn_server(app: AppHandle) {
    // The pipe must be created inside an async runtime that has an IO driver, so it is created in the task.
    tauri::async_runtime::spawn(async move {
        if let Err(error) = serve(&app).await {
            eprintln!(
                "Could not create the named pipe for the CLI. The app cannot be controlled from the CLI: {error}"
            );
        }
    });
}

async fn serve(app: &AppHandle) -> std::io::Result<()> {
    // Make creation fail if a pipe with the same name already exists (another instance is running, for example).
    let mut listener = ServerOptions::new()
        .first_pipe_instance(true)
        .create(PIPE_NAME)?;
    loop {
        let connected = listener.connect().await;
        // Create the next instance first so the next connection can be awaited while this one is handled.
        let next = ServerOptions::new().create(PIPE_NAME)?;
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
            // Lengthen only the drain so that the delay until the response is read and closed does not hit the drain deadline.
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
}
