// Console client that sends requests to the running pixelspool app over a named pipe.
// Prints exactly one JSON object (ASCII only) on stdout; exit codes are 0 success / 1 failure / 2 usage error.

#[path = "../ipc_protocol.rs"]
mod ipc_protocol;

use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::{Display, Write as _};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::mem;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::process;
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use ipc_protocol::{CaptureTarget, Request, PIPE_NAME};
use serde_json::{json, Value};
use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
use windows_sys::Win32::System::Threading::{CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW};

const USAGE: &str = "\
Usage:
  pixelspool-cli start --max-duration <SECONDS> [--monitor <INDEX> | --window <HWND>]
  pixelspool-cli stop
  pixelspool-cli status
  pixelspool-cli list monitors
  pixelspool-cli list windows

Controls the running pixelspool app and prints one JSON object on stdout.
start and list launch pixelspool.exe from this folder when it is not running.

  start   Starts recording with the settings saved in the app. --max-duration is
          required: the recording stops by itself after that many seconds.
          Without --monitor or --window it records the primary monitor.
  stop    Stops recording, waits until the file is saved, and prints saved_path.
  status  Prints recording, saved_path, error, saved_by_hotkey, and warning.
  list    Prints monitor indexes for --monitor or window handles for --window.

Exit codes: 0 ok, 1 failed or app not reachable, 2 usage error.
";

const EXIT_USAGE: i32 = 2;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_RETRY_INTERVAL: Duration = Duration::from_millis(100);
const ERROR_PIPE_BUSY: i32 = 231;
// Keep a server that took the pipe name first from acting with the caller's privileges.
const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;

#[derive(Debug, PartialEq, Eq)]
enum UsageError {
    Help,
    Invalid(String),
}

fn main() {
    let args: Vec<String> = env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let request = match parse_args(&args) {
        Ok(request) => request,
        Err(error) => {
            if let UsageError::Invalid(reason) = error {
                eprintln!("error: {reason}\n");
            }
            eprint!("{USAGE}");
            process::exit(EXIT_USAGE);
        }
    };
    let response = send_request(&request)
        .unwrap_or_else(|error| json!({ "ok": false, "error": error }));
    println!("{}", ascii_json(&response));
    process::exit(exit_code(&response));
}

fn parse_args<S: AsRef<str>>(args: &[S]) -> Result<Request, UsageError> {
    let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    match args.as_slice() {
        [] | ["--help" | "-h"] => Err(UsageError::Help),
        ["start", options @ ..] => parse_start(options),
        ["stop"] => Ok(Request::Stop),
        ["status"] => Ok(Request::Status),
        ["list", "monitors"] => Ok(Request::ListMonitors),
        ["list", "windows"] => Ok(Request::ListWindows),
        [command @ ("stop" | "status"), ..] => {
            Err(invalid(format!("{command} takes no arguments")))
        }
        ["list", ..] => Err(invalid("list takes exactly one of: monitors, windows")),
        [command, ..] => Err(invalid(format!("unknown command: {command}"))),
    }
}

fn parse_start(options: &[&str]) -> Result<Request, UsageError> {
    let mut max_duration_secs = None;
    let mut target = None;
    let mut options = options.iter().copied();
    while let Some(option) = options.next() {
        match option {
            "--max-duration" if max_duration_secs.is_some() => {
                return Err(invalid("--max-duration is given more than once"));
            }
            "--max-duration" => match option_value(&mut options, option)?.parse::<u64>() {
                Ok(secs) if secs > 0 => max_duration_secs = Some(secs),
                _ => return Err(invalid("--max-duration must be a positive whole number")),
            },
            "--monitor" | "--window" if target.is_some() => {
                return Err(invalid("give only one of --monitor or --window"));
            }
            "--monitor" => {
                let monitor_index = number_value(&mut options, option, "monitors")?;
                target = Some(CaptureTarget::Monitor { monitor_index });
            }
            "--window" => {
                let hwnd = number_value(&mut options, option, "windows")?;
                target = Some(CaptureTarget::Window { hwnd });
            }
            _ => return Err(invalid(format!("unknown option for start: {option}"))),
        }
    }
    let Some(max_duration_secs) = max_duration_secs else {
        return Err(invalid("start requires --max-duration <SECONDS>"));
    };
    Ok(Request::Start {
        target,
        max_duration_secs,
    })
}

fn option_value<'a>(
    options: &mut impl Iterator<Item = &'a str>,
    option: &str,
) -> Result<&'a str, UsageError> {
    options
        .next()
        .ok_or_else(|| invalid(format!("{option} needs a value")))
}

fn number_value<'a>(
    options: &mut impl Iterator<Item = &'a str>,
    option: &str,
    list: &str,
) -> Result<usize, UsageError> {
    option_value(options, option)?
        .parse()
        .map_err(|_| invalid(format!("{option} needs a number from `pixelspool-cli list {list}`")))
}

fn invalid(reason: impl Into<String>) -> UsageError {
    UsageError::Invalid(reason.into())
}

fn send_request(request: &Request) -> Result<Value, String> {
    let may_launch = matches!(
        request,
        Request::Start { .. } | Request::ListMonitors | Request::ListWindows
    );
    let mut pipe = connect(may_launch)?;
    let mut line = serde_json::to_string(request)
        .map_err(|error| format!("Could not create the request: {error}"))?;
    line.push('\n');
    pipe.write_all(line.as_bytes()).map_err(connection_lost)?;
    let mut response = String::new();
    BufReader::new(pipe)
        .read_line(&mut response)
        .map_err(connection_lost)?;
    if !response.ends_with('\n') {
        return Err(connection_lost("Could not receive the complete response"));
    }
    serde_json::from_str(&response)
        .map_err(|error| format!("Received an invalid response from pixelspool: {error}"))
}

fn connection_lost(detail: impl Display) -> String {
    format!("Lost the connection to pixelspool. Check the recording status with status: {detail}")
}

fn connect(may_launch: bool) -> Result<File, String> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let mut launched = false;
    loop {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(PIPE_NAME)
        {
            Ok(pipe) => return Ok(pipe),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if !may_launch {
                    return Err("pixelspool is not running".to_string());
                }
                if !launched {
                    launch_app()?;
                    launched = true;
                }
            }
            // Busy with another request. Wait until it is free.
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {}
            Err(error) => return Err(format!("Could not connect to pixelspool: {error}")),
        }
        if Instant::now() >= deadline {
            return Err(if launched {
                "Launched pixelspool, but it did not respond within 10 seconds".to_string()
            } else {
                "Could not connect because pixelspool is handling another request. Try again later"
                    .to_string()
            });
        }
        thread::sleep(CONNECT_RETRY_INTERVAL);
    }
}

fn launch_app() -> Result<(), String> {
    let executable = env::current_exe()
        .map_err(|error| format!("Could not determine the location of pixelspool.exe: {error}"))?;
    let Some(directory) = executable.parent() else {
        return Err("Could not determine the location of pixelspool.exe".to_string());
    };
    let app = directory.join("pixelspool.exe");
    let application_name = wide_nul(app.as_os_str());
    let mut quoted_app = OsString::from("\"");
    quoted_app.push(&app);
    quoted_app.push("\"");
    let mut command_line = wide_nul(&quoted_app);
    let current_directory = wide_nul(directory.as_os_str());
    let startup_info = STARTUPINFOW {
        cb: mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut process_info = PROCESS_INFORMATION::default();
    // If the launched app inherits even one handle of the CLI, a caller that reads the output to the end
    // ($(...), | jq, PowerShell, an agent harness) keeps waiting until the app exits.
    // Besides the standard handles of the CLI, pipes and other handles inherited from the caller
    // remain inheritable, so the app is launched with handle inheritance itself disabled.
    // SAFETY: All strings are NUL-terminated UTF-16 and stay alive during the call.
    // command_line is a mutable buffer that CreateProcessW may modify. The process and thread
    // handles returned on success are closed exactly once here.
    unsafe {
        if CreateProcessW(
            application_name.as_ptr(),
            command_line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            FALSE,
            0,
            ptr::null(),
            current_directory.as_ptr(),
            &startup_info,
            &mut process_info,
        ) == FALSE
        {
            let error = io::Error::last_os_error();
            return Err(format!("Could not launch {}: {error}", app.display()));
        }
        CloseHandle(process_info.hThread);
        CloseHandle(process_info.hProcess);
    }
    Ok(())
}

fn wide_nul(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain([0]).collect()
}

// So that a shell with any code page gets back the same string, non-ASCII characters become \uXXXX
// (surrogate pairs outside the BMP). In JSON, non-ASCII appears only inside strings, so
// the replacement can be applied to the whole output.
fn ascii_json(value: &Value) -> String {
    let mut output = String::new();
    for character in value.to_string().chars() {
        if character.is_ascii() {
            output.push(character);
        } else {
            for unit in character.encode_utf16(&mut [0; 2]) {
                let _ = write!(output, "\\u{unit:04x}");
            }
        }
    }
    output
}

fn exit_code(response: &Value) -> i32 {
    if response.get("ok") == Some(&Value::Bool(true)) {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_commands_map_to_requests() {
        let cases: [(&[&str], Request); 8] = [
            (
                &["start", "--max-duration", "5"],
                Request::Start {
                    target: None,
                    max_duration_secs: 5,
                },
            ),
            (
                &["start", "--max-duration", "30", "--monitor", "1"],
                Request::Start {
                    target: Some(CaptureTarget::Monitor { monitor_index: 1 }),
                    max_duration_secs: 30,
                },
            ),
            (
                &["start", "--max-duration", "60", "--window", "42"],
                Request::Start {
                    target: Some(CaptureTarget::Window { hwnd: 42 }),
                    max_duration_secs: 60,
                },
            ),
            (
                &["start", "--window", "42", "--max-duration", "60"],
                Request::Start {
                    target: Some(CaptureTarget::Window { hwnd: 42 }),
                    max_duration_secs: 60,
                },
            ),
            (&["stop"], Request::Stop),
            (&["status"], Request::Status),
            (&["list", "monitors"], Request::ListMonitors),
            (&["list", "windows"], Request::ListWindows),
        ];
        for (args, expected) in cases {
            assert_eq!(parse_args(args), Ok(expected), "{args:?}");
        }
    }

    #[test]
    fn invalid_usage_is_rejected_before_any_request() {
        let cases: [&[&str]; 16] = [
            &[],
            &["--help"],
            &["start"],
            &["start", "--max-duration"],
            &["start", "--max-duration", "0"],
            &["start", "--max-duration", "abc"],
            &["start", "--max-duration", "-5"],
            &["start", "--max-duration", "5", "--max-duration", "6"],
            &["start", "--max-duration", "5", "--monitor", "1", "--window", "42"],
            &["start", "--max-duration", "5", "--monitor", "first"],
            &["start", "--max-duration", "5", "--fps", "30"],
            &["record"],
            &["stop", "now"],
            &["status", "--verbose"],
            &["list"],
            &["list", "monitors", "windows"],
        ];
        for args in cases {
            assert!(parse_args(args).is_err(), "{args:?}");
        }
        assert_eq!(parse_args::<&str>(&[]), Err(UsageError::Help));
    }

    #[test]
    fn output_is_ascii_and_round_trips_accented_and_non_bmp_text() {
        let response = json!({ "ok": false, "error": "naïve café 🎬" });
        let output = ascii_json(&response);
        assert!(output.is_ascii(), "{output}");
        assert!(output.contains("\\ud83c\\udfac"), "{output}");
        assert_eq!(serde_json::from_str::<Value>(&output).unwrap(), response);
    }

    #[test]
    fn exit_code_follows_the_ok_field() {
        assert_eq!(exit_code(&json!({ "ok": true })), 0);
        assert_eq!(exit_code(&json!({ "ok": true, "saved_path": "C:\\a.mp4" })), 0);
        assert_eq!(exit_code(&json!({ "ok": false, "error": "Already recording" })), 1);
        assert_eq!(exit_code(&json!({ "error": "The response has no ok" })), 1);
    }
}
