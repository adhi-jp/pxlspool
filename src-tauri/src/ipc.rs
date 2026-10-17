// Named pipe server that accepts operations from pixelspool-cli.
// Only this app records; the CLI only sends requests and receives the results.

use serde_json::{json, Map, Value};
use tauri::{AppHandle, Manager};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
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

async fn serve_connection(app: &AppHandle, pipe: NamedPipeServer) -> std::io::Result<()> {
    let mut reader = BufReader::new(pipe);
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line).await?;
    let result = match serde_json::from_slice::<Request>(&line) {
        Ok(request) => {
            let app = app.clone();
            let task = move || handle_request(&app, request);
            match tauri::async_runtime::spawn_blocking(task).await {
                Ok(result) => result,
                Err(error) => {
                    eprintln!("Handling a request from the CLI terminated abnormally: {error}");
                    Err(format!("An internal error occurred while handling the request: {error}"))
                }
            }
        }
        Err(error) => {
            eprintln!("Could not parse the request from the CLI: {error}");
            Err(format!("Could not parse the request: {error}"))
        }
    };
    let mut response = response_json(result).to_string();
    response.push('\n');
    reader.get_mut().write_all(response.as_bytes()).await?;
    // DisconnectNamedPipe is not called because it discards an unread response.
    // Read and discard until the client closes, then drop the instance.
    tokio::io::copy(&mut reader, &mut tokio::io::sink()).await?;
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
