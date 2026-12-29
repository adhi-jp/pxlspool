// Console client that sends requests to the running pxlspool app.
// Prints exactly one JSON object (ASCII only) on stdout; exit codes are 0 success / 1 failure / 2 usage error.

#[path = "../ipc_protocol.rs"]
mod ipc_protocol;

use std::env;
#[cfg(windows)]
use std::ffi::{OsStr, OsString};
use std::fmt::{Display, Write as _};
#[cfg(windows)]
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, ErrorKind, Write};
#[cfg(windows)]
use std::mem;
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd as ProcessHandle;
#[cfg(target_os = "linux")]
use std::os::unix::{net::UnixStream, process::CommandExt};
#[cfg(target_os = "linux")]
use std::process::Child as LaunchedApp;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle as ProcessHandle};
#[cfg(windows)]
use std::os::windows::io::OwnedHandle as LaunchedApp;
#[cfg(windows)]
use std::path::Component;
use std::path::{Path, PathBuf};
use std::process;
#[cfg(windows)]
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use ipc_protocol::linux::{encode_request, Endpoint};
#[cfg(windows)]
use ipc_protocol::windows::{pipe_name, pipe_owned_by, UserSid};
use ipc_protocol::{
    Audio, CaptureTarget, Codec, Preset, Quality, Request, AUDIO_BITRATES_KBPS, VIDEO_BITRATE_KBPS,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
#[cfg(windows)]
use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW};

const USAGE_COMMANDS: &str = "\
Usage:
  pxlspool-cli start --max-duration <SECONDS> [TARGET] [OPTIONS]
                     [--preset low|standard|high | --video-bitrate <KBPS>]
  pxlspool-cli stop
  pxlspool-cli status
  pxlspool-cli quit
  pxlspool-cli list monitors
  pxlspool-cli list windows

Controls the running pxlspool app and prints one JSON object on stdout.
";

#[cfg(windows)]
const USAGE_LAUNCH: &str =
    "start and list launch pxlspool.exe from this folder when it is not running.\n";
#[cfg(target_os = "linux")]
const USAGE_LAUNCH: &str = "start and list launch pxlspool next to the CLI when it is not running.\n";

const USAGE_START: &str = "An app launched by start or list can install a prepared update.
A CLI-launched app runs without a window and exits after stop. After list or
an automatic stop, it stays available for 60 idle seconds.
Open pxlspool normally to keep it running and enable the configured hotkey.

  start   Starts recording. --max-duration is required: the recording stops by
          itself after that many seconds. Options that are not given use the
          settings saved in the app; the saved settings are never changed.
          On success, prints output (the file it writes), settings for this
          recording, and any size warning.
";

#[cfg(windows)]
const USAGE_DEFAULT_TARGET: &str = "          Without a target it records the primary monitor.\n";
#[cfg(target_os = "linux")]
const USAGE_DEFAULT_TARGET: &str = "          Without a target it records the primary monitor on native X11.
          Select an X11 window on XWayland, including WSLg.
";

const USAGE_OPTIONS: &str = "  stop    Stops recording, waits until the file is saved, and prints saved_path
          and stopped_by_time_limit.
  status  Prints recording, saved_path, error, saved_by_hotkey,
          stopped_by_time_limit, warning, and settings for the current or last
          recording. settings is null before the first recording and after
          a start that failed before recording began.
  quit    Closes the running app and waits for it to exit. If a recording
          is still open, run stop first, then quit.
  list    Prints monitor indexes for --monitor, or window handles, titles, and
          process names for --window.

The settings object gives the targets the app requested after overrides.
It contains codec, fps, video_bitrate_kbps, with_audio, audio_bitrate_kbps,
with_cursor, and with_input_log. Both bitrates are null for lossless.
audio_bitrate_kbps is also null with audio off. These values neither measure
the result nor confirm that the encoder accepted the targets.

start targets:
  --monitor <INDEX>            A monitor index from `list monitors`.
  --region <X,Y,WIDTH,HEIGHT>  Crop --monitor in physical pixels from its
                               top left. Width and height must be even and
                               at least 2. Example: --monitor 1 --region 0,0,1280,720
  --window <HWND>              A window handle from `list windows`.
  --window-title <TEXT>        The title contains TEXT (any case).
  --window-title-exact <TEXT>  The whole title equals TEXT (any case).
  --process <NAME>             The process name is NAME (any case, optional .exe).

  Use at most one title filter. Either can be combined with --process.
  These filters cannot be combined with --monitor or --window. If no window
  or more than one window matches, start fails and prints the candidates
  (hwnd, title, process).

start options (for this recording only):
  --codec h264|hevc|lossless
  --preset low|standard|high
  --video-bitrate <KBPS>  Target video bitrate in kbps (1000 bit/s) from
                          500 to 200000, h264 and hevc only: if lossless is
                          saved, also give --codec h264 or hevc. Cannot be used
                          with --preset. A target: the result depends on the
                          content, and an encoder can still refuse a value in
                          the range.
  --fps 30|60
  --audio on|off|on:<KBPS>
                          Record system audio. on keeps 192 kbps for AAC.
                          on:<KBPS> sets the AAC target to 96, 128, 160 or
                          192 kbps for H.264 and HEVC only. It is refused
                          when the codec in effect is lossless.
  --cursor on|off         Draw the mouse cursor.
  --input-log on|off      Save keyboard and mouse input next to the video.
  --output <FILE>         The exact file to create: .mp4 for h264 and hevc, .mkv
                          for lossless. Missing folders are created, and an
                          existing file is never overwritten. A relative path is
                          resolved against the current folder.";

#[cfg(windows)]
const USAGE_OUTPUT: &str = " Give a path on a
                          Windows drive or share, e.g. C:\\Videos\\demo.mp4. From
                          WSL, convert an absolute Windows-drive path such as
                          `wslpath -w /mnt/c/Users/<you>/Videos/demo.mp4`.
                          h264/hevc must be saved on a local Windows drive: not to
                          a share, \\\\wsl.localhost, or a mapped network drive
                          (use --codec lossless there).\n";
#[cfg(target_os = "linux")]
const USAGE_OUTPUT: &str = "\n";

const USAGE_EXIT_CODES: &str = "
Exit codes: 0 ok, 1 failed or app not reachable, 2 usage error.
";

const EXIT_USAGE: i32 = 2;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_RETRY_INTERVAL: Duration = Duration::from_millis(100);
// The system closes the connection shortly before it reports the exit of the app.
const LAUNCH_FAILURE_TIMEOUT: Duration = Duration::from_secs(1);
#[cfg(windows)]
const ERROR_PIPE_BUSY: i32 = 231;
// Keep a server that took the pipe name first from acting with the caller's privileges.
#[cfg(windows)]
const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;

#[derive(Debug, PartialEq, Eq)]
enum UsageError {
    Help,
    Invalid(String),
}

#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    // Send the parsed request as is.
    Send(Request),
    // Pick the one window in the window list that matches the filter, and send start targeting its hwnd.
    StartMatchingWindow { start: Request, filter: WindowFilter },
}

#[derive(Debug, PartialEq, Eq)]
enum TitleFilter {
    Contains(String),
    Exact(String),
}

// When a title and a process are given, the window must match both.
#[derive(Debug, Default, PartialEq, Eq)]
struct WindowFilter {
    title: Option<TitleFilter>,
    process: Option<String>,
}

impl WindowFilter {
    fn matches(&self, window: &WindowCandidate) -> bool {
        let title_matches = match &self.title {
            Some(TitleFilter::Contains(title)) => {
                window.title.to_lowercase().contains(&title.to_lowercase())
            }
            Some(TitleFilter::Exact(title)) => window.title.to_lowercase() == title.to_lowercase(),
            None => true,
        };
        // A window whose process name could not be obtained (null) does not match --process.
        let process_matches = match (&self.process, &window.process) {
            (Some(process), Some(name)) => process_key(name) == process_key(process),
            (Some(_), None) => false,
            (None, _) => true,
        };
        title_matches && process_matches
    }
}

// One entry of list windows. Printed as is as a candidate when there is no single match.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct WindowCandidate {
    hwnd: usize,
    title: String,
    // Treated as null for older apps that do not return process (a missing field becomes None).
    #[serde(default)]
    process: Option<String>,
}

fn main() {
    #[cfg(windows)]
    let args = Ok(env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>());
    #[cfg(target_os = "linux")]
    let args = env::args_os()
        .skip(1)
        .map(|arg| arg.into_string().map_err(|_| invalid("Command arguments must be valid UTF-8")))
        .collect::<Result<Vec<_>, _>>();
    let invocation = match args.and_then(|args| parse_args(&args)) {
        Ok(invocation) => invocation,
        Err(error) => {
            if let UsageError::Invalid(reason) = error {
                eprintln!("error: {reason}\n");
            }
            eprint!("{USAGE_COMMANDS}{USAGE_LAUNCH}{USAGE_START}{USAGE_DEFAULT_TARGET}{USAGE_OPTIONS}{USAGE_OUTPUT}{USAGE_EXIT_CODES}");
            process::exit(EXIT_USAGE);
        }
    };
    let result = match invocation {
        Invocation::Send(request) => send_request(&request),
        Invocation::StartMatchingWindow { start, filter } => {
            start_matching_window(start, &filter, send_request)
        }
    };
    let response = result.unwrap_or_else(|error| json!({ "ok": false, "error": error }));
    println!("{}", ascii_json(&response));
    process::exit(exit_code(&response));
}

fn parse_args<S: AsRef<str>>(args: &[S]) -> Result<Invocation, UsageError> {
    let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    match args.as_slice() {
        [] | ["--help" | "-h"] => Err(UsageError::Help),
        ["start", options @ ..] => parse_start(options),
        ["stop"] => Ok(Invocation::Send(Request::Stop)),
        ["status"] => Ok(Invocation::Send(Request::Status)),
        ["quit"] => Ok(Invocation::Send(Request::Quit)),
        ["list", "monitors"] => Ok(Invocation::Send(Request::ListMonitors)),
        ["list", "windows"] => Ok(Invocation::Send(Request::ListWindows)),
        [command @ ("stop" | "status" | "quit"), ..] => {
            Err(invalid(format!("{command} takes no arguments")))
        }
        ["list", ..] => Err(invalid("list takes exactly one of: monitors, windows")),
        [command, ..] => Err(invalid(format!("unknown command: {command}"))),
    }
}

fn parse_start(options: &[&str]) -> Result<Invocation, UsageError> {
    let mut max_duration_secs = None;
    let mut target = None;
    let mut region = None;
    let mut filter = WindowFilter::default();
    let mut codec = None;
    let mut preset = None;
    let mut video_bitrate_kbps = None;
    let mut fps = None;
    let mut with_audio = None;
    let mut with_cursor = None;
    let mut with_input_log = None;
    let mut output = None;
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
            "--region" => {
                let value = option_value(&mut options, option)?;
                set_once(&mut region, value, option)?;
            }
            "--window" => {
                let hwnd = number_value(&mut options, option, "windows")?;
                target = Some(CaptureTarget::Window { hwnd });
            }
            "--window-title" | "--window-title-exact" => {
                let text = option_value(&mut options, option)?.to_string();
                let title = match (option, &filter.title) {
                    ("--window-title", Some(TitleFilter::Exact(_)))
                    | ("--window-title-exact", Some(TitleFilter::Contains(_))) => {
                        return Err(invalid(
                            "give only one of --window-title or --window-title-exact",
                        ));
                    }
                    ("--window-title", _) => TitleFilter::Contains(text),
                    _ => TitleFilter::Exact(text),
                };
                set_once(&mut filter.title, title, option)?;
            }
            "--process" => {
                let name = option_value(&mut options, option)?.to_string();
                set_once(&mut filter.process, name, option)?;
            }
            "--codec" => {
                let value = match option_value(&mut options, option)? {
                    "h264" => Codec::H264,
                    "hevc" => Codec::Hevc,
                    "lossless" => Codec::Lossless,
                    _ => return Err(invalid("--codec must be one of: h264, hevc, lossless")),
                };
                set_once(&mut codec, value, option)?;
            }
            "--preset" => {
                let value = match option_value(&mut options, option)? {
                    "low" => Preset::Low,
                    "standard" => Preset::Standard,
                    "high" => Preset::High,
                    _ => return Err(invalid("--preset must be one of: low, standard, high")),
                };
                set_once(&mut preset, value, option)?;
            }
            "--video-bitrate" => {
                let value = match option_value(&mut options, option)?.parse::<u32>() {
                    Ok(kbps) if VIDEO_BITRATE_KBPS.contains(&kbps) => kbps,
                    _ => {
                        return Err(invalid(format!(
                            "--video-bitrate must be a whole number of kbps from {} to {}",
                            VIDEO_BITRATE_KBPS.start(),
                            VIDEO_BITRATE_KBPS.end()
                        )))
                    }
                };
                set_once(&mut video_bitrate_kbps, value, option)?;
            }
            "--fps" => {
                let value = match option_value(&mut options, option)?.parse::<u32>() {
                    Ok(value @ (30 | 60)) => value,
                    _ => return Err(invalid("--fps must be 30 or 60")),
                };
                set_once(&mut fps, value, option)?;
            }
            "--audio" => {
                let value = match option_value(&mut options, option)? {
                    "on" => Some(Audio::Enabled(true)),
                    "off" => Some(Audio::Enabled(false)),
                    value => AUDIO_BITRATES_KBPS
                        .into_iter()
                        .find(|kbps| value == format!("on:{kbps}"))
                        .map(|audio_bitrate_kbps| Audio::Bitrate { audio_bitrate_kbps }),
                }
                .ok_or_else(|| invalid("--audio must be on, off, on:96, on:128, on:160 or on:192"))?;
                set_once(&mut with_audio, value, option)?;
            }
            "--cursor" => {
                let value = switch_value(&mut options, option)?;
                set_once(&mut with_cursor, value, option)?;
            }
            "--input-log" => {
                let value = switch_value(&mut options, option)?;
                set_once(&mut with_input_log, value, option)?;
            }
            "--output" => {
                let path = output_path(option_value(&mut options, option)?)?;
                set_once(&mut output, path, option)?;
            }
            _ => return Err(invalid(format!("unknown option for start: {option}"))),
        }
    }
    let Some(max_duration_secs) = max_duration_secs else {
        return Err(invalid("start requires --max-duration <SECONDS>"));
    };
    if let Some(value) = region {
        let Some(CaptureTarget::Monitor { monitor_index }) = target else {
            return Err(invalid("--region requires --monitor"));
        };
        target = Some(region_target(monitor_index, value)?);
    }
    let match_window = filter.title.is_some() || filter.process.is_some();
    if match_window && target.is_some() {
        if matches!(filter.title, Some(TitleFilter::Exact(_))) {
            return Err(invalid(
                "--window-title-exact cannot be combined with --monitor or --window",
            ));
        }
        return Err(invalid(
            "--window-title and --process cannot be combined with --monitor or --window",
        ));
    }
    // Checked after all options are read, so the order of the options does not matter.
    let preset = match video_bitrate_kbps {
        Some(_) if preset.is_some() => {
            return Err(invalid("--video-bitrate cannot be combined with --preset"));
        }
        Some(_) if codec == Some(Codec::Lossless) => {
            return Err(invalid("--video-bitrate cannot be combined with --codec lossless"));
        }
        Some(video_bitrate_kbps) => Some(Quality::VideoBitrate { video_bitrate_kbps }),
        None => preset.map(Quality::Preset),
    };
    if matches!(with_audio, Some(Audio::Bitrate { .. })) && codec == Some(Codec::Lossless) {
        return Err(invalid("--audio on:<KBPS> cannot be combined with --codec lossless"));
    }
    let start = Request::Start {
        target,
        max_duration_secs,
        codec,
        preset,
        fps,
        with_audio,
        with_cursor,
        with_input_log,
        output,
    };
    Ok(if match_window {
        Invocation::StartMatchingWindow { start, filter }
    } else {
        Invocation::Send(start)
    })
}

fn region_target(monitor_index: usize, value: &str) -> Result<CaptureTarget, UsageError> {
    let mut fields = value.split(',');
    let mut rect = [0_u32; 4];
    let format_error = || invalid("--region requires X,Y,WIDTH,HEIGHT in whole pixels");
    for field in &mut rect {
        *field = fields
            .next()
            .and_then(|part| part.parse().ok())
            .ok_or_else(format_error)?;
    }
    if fields.next().is_some() {
        return Err(format_error());
    }
    let [x, y, width, height] = rect;
    if width < 2 || height < 2 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(invalid(
            "--region width and height must be even and at least 2",
        ));
    }
    if x.checked_add(width).is_none() || y.checked_add(height).is_none() {
        return Err(invalid("--region extends beyond the coordinate range"));
    }
    Ok(CaptureTarget::Region {
        monitor_index,
        x,
        y,
        width,
        height,
    })
}

fn set_once<T>(slot: &mut Option<T>, value: T, option: &str) -> Result<(), UsageError> {
    if slot.is_some() {
        return Err(invalid(format!("{option} is given more than once")));
    }
    *slot = Some(value);
    Ok(())
}

fn switch_value<'a>(
    options: &mut impl Iterator<Item = &'a str>,
    option: &str,
) -> Result<bool, UsageError> {
    match option_value(options, option)? {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err(invalid(format!("{option} must be on or off"))),
    }
}

// The app runs in a different working folder, so a relative path is made absolute here before sending.
fn output_path(value: &str) -> Result<PathBuf, UsageError> {
    let path = Path::new(value);
    #[cfg(windows)]
    if is_rooted_without_drive(path) {
        return Err(invalid(
            "--output needs a Windows path with a drive or share, such as C:\\Videos\\demo.mp4; \
             from WSL, convert an absolute Windows-drive path such as \
             `wslpath -w /mnt/c/Users/<you>/Videos/demo.mp4`; h264/hevc must be saved on a \
             local Windows drive: not to a share, \\\\wsl.localhost, or a mapped network \
             drive (use --codec lossless there)",
        ));
    }
    std::path::absolute(path)
        .map_err(|error| invalid(format!("--output cannot be resolved: {error}")))
}

// /x and \x are rooted paths with neither a drive nor a share name, and Windows reads them as
// paths rooted on the current drive (such as C:\x). Reject these forms because WSL paths (/home/...) would point elsewhere.
#[cfg(windows)]
fn is_rooted_without_drive(path: &Path) -> bool {
    matches!(path.components().next(), Some(Component::RootDir))
}

// Case-insensitive; a trailing .exe is optional.
fn process_key(name: &str) -> String {
    let name = name.to_lowercase();
    match name.strip_suffix(".exe") {
        Some(stem) => stem.to_string(),
        None => name,
    }
}

// Returns the hwnd when exactly one window matches. Otherwise returns a failure response with candidates
// (all windows when nothing matches, only the matches when several match).
fn select_window(windows: &[WindowCandidate], filter: &WindowFilter) -> Result<usize, Value> {
    let matched: Vec<&WindowCandidate> = windows
        .iter()
        .filter(|window| filter.matches(window))
        .collect();
    match matched.as_slice() {
        [window] => Ok(window.hwnd),
        [] => Err(json!({
            "ok": false,
            "error": "No window matches the filter",
            "candidates": windows,
        })),
        _ => Err(json!({
            "ok": false,
            "error": "More than one window matches the filter, so narrow it with \
                      --window-title-exact or --process, or pass the hwnd with --window",
            "candidates": matched,
        })),
    }
}

// Send the list and start requests over separate connections (one request per connection).
fn start_matching_window(
    mut start: Request,
    filter: &WindowFilter,
    mut send: impl FnMut(&Request) -> Result<Value, String>,
) -> Result<Value, String> {
    let listed = send(&Request::ListWindows)?;
    if exit_code(&listed) != 0 {
        return Ok(listed);
    }
    let windows = listed.get("windows").cloned().unwrap_or(Value::Null);
    let windows: Vec<WindowCandidate> = serde_json::from_value(windows)
        .map_err(|error| format!("Received an invalid response from pxlspool: {error}"))?;
    let hwnd = match select_window(&windows, filter) {
        Ok(hwnd) => hwnd,
        Err(failure) => return Ok(failure),
    };
    if let Request::Start { target, .. } = &mut start {
        *target = Some(CaptureTarget::Window { hwnd });
    }
    send(&start)
}

fn option_value<'a>(
    options: &mut impl Iterator<Item = &'a str>,
    option: &str,
) -> Result<&'a str, UsageError> {
    options
        .next()
        // In particular, an empty substring would match every window.
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid(format!("{option} needs a value")))
}

fn number_value<'a>(
    options: &mut impl Iterator<Item = &'a str>,
    option: &str,
    list: &str,
) -> Result<usize, UsageError> {
    option_value(options, option)?
        .parse()
        .map_err(|_| invalid(format!("{option} needs a number from `pxlspool-cli list {list}`")))
}

fn invalid(reason: impl Into<String>) -> UsageError {
    UsageError::Invalid(reason.into())
}

fn may_launch(request: &Request) -> bool {
    matches!(
        request,
        Request::Start { .. } | Request::ListMonitors | Request::ListWindows
    )
}

fn send_request(request: &Request) -> Result<Value, String> {
    let (mut stream, mut launched) = connect(may_launch(request))?;
    // An app that cannot start can accept the connection before it fails.
    let mut lost = |detail: &dyn Display| {
        launched
            .as_mut()
            .and_then(|app| wait_for_launch_failure(app, LAUNCH_FAILURE_TIMEOUT))
            .unwrap_or_else(|| connection_lost(detail))
    };
    // Take a handle on this instance before asking it to exit. Its PID can be reused later.
    let process = if matches!(request, Request::Quit) {
        Some(server_process(&stream).map_err(|error| {
            format!("Could not open the pxlspool process to wait for exit: {error}")
        })?)
    } else {
        None
    };
    #[cfg(windows)]
    let mut line = serde_json::to_string(request)
        .map_err(|error| format!("Could not create the request: {error}"))?;
    #[cfg(target_os = "linux")]
    let mut line = encode_request(request)?;
    line.push('\n');
    stream.write_all(line.as_bytes()).map_err(|error| lost(&error))?;
    let mut response = String::new();
    // Dropping the reader closes the connection so the server can finish draining it.
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut response).map_err(|error| lost(&error))?;
    if !response.ends_with('\n') {
        return Err(lost(&"Could not receive the complete response"));
    }
    let mut response: Value = serde_json::from_str(&response)
        .map_err(|error| format!("Received an invalid response from pxlspool: {error}"))?;
    // The server waits for EOF before exiting. Never discard a stop result
    // just because the OS cannot provide a process handle or exit was slow.
    let stopping = matches!(request, Request::Stop)
        && response.as_object_mut().and_then(|body| body.remove("_exiting"))
            == Some(Value::Bool(true));
    let stopping_process = stopping.then(|| server_process(reader.get_ref()));
    drop(reader);
    if let Some(process) = stopping_process {
        if let Err(error) = process
            .map_err(|error| error.to_string())
            .and_then(|process| wait_for_exit(&process, CONNECT_TIMEOUT))
        {
            eprintln!("Could not confirm pxlspool exited: {error}");
        }
    }
    if let Some(process) = process {
        if exit_code(&response) == 0 {
            wait_for_exit(&process, CONNECT_TIMEOUT)?;
        }
    }
    Ok(response)
}

#[cfg(windows)]
fn server_process(pipe: &File) -> io::Result<ProcessHandle> {
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;

    let mut pid = 0;
    // SAFETY: The connected pipe stays open for the call and pid receives the server ID.
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    open_process(pid)
}

#[cfg(windows)]
fn open_process(pid: u32) -> io::Result<ProcessHandle> {
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};

    // SAFETY: Only a process ID and flags are passed. Request just the right to wait.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, FALSE, pid) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcess returned a new handle. Its sole owner closes it on every path.
    Ok(unsafe { ProcessHandle::from_raw_handle(handle) })
}

#[cfg(target_os = "linux")]
fn server_process(stream: &UnixStream) -> io::Result<ProcessHandle> {
    use rustix::net::sockopt::socket_peercred;
    use rustix::process::{pidfd_open, PidfdFlags};

    let pid = socket_peercred(stream)?.pid;
    Ok(pidfd_open(pid, PidfdFlags::empty())?)
}

fn wait_for_exit(process: &ProcessHandle, timeout: Duration) -> Result<(), String> {
    match exited_within(process, timeout) {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!(
            "pxlspool did not exit within {timeout:?} and may still be closing"
        )),
        Err(error) => Err(format!("Could not wait for pxlspool to exit: {error}")),
    }
}

#[cfg(windows)]
fn exited_within(process: &ProcessHandle, timeout: Duration) -> io::Result<bool> {
    use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    // SAFETY: The process handle has synchronization access and stays open throughout the wait.
    match unsafe { WaitForSingleObject(process.as_raw_handle(), timeout.as_millis() as u32) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(target_os = "linux")]
fn exited_within(process: &ProcessHandle, timeout: Duration) -> io::Result<bool> {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};

    let mut fds = [PollFd::new(process, PollFlags::IN)];
    let timeout = Timespec {
        tv_sec: timeout.as_secs() as i64,
        tv_nsec: timeout.subsec_nanos().into(),
    };
    if poll(&mut fds, Some(&timeout))? == 0 {
        return Ok(false);
    }
    if !fds[0].revents().contains(PollFlags::IN) {
        return Err(io::Error::other("Unexpected event on the pxlspool pidfd"));
    }
    Ok(true)
}

fn connection_lost(detail: impl Display) -> String {
    format!("Lost the connection to pxlspool. Check the recording status with status: {detail}")
}

enum ConnectError {
    Unavailable,
    Busy,
    Failed(String),
}

#[cfg(windows)]
fn connect(may_launch: bool) -> Result<(File, Option<LaunchedApp>), String> {
    let user = UserSid::current()
        .map_err(|error| format!("Could not identify the current Windows user: {error}"))?;
    let name = pipe_name(&user);
    connect_before_request(may_launch, launch_app, || {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&name)
        {
            Ok(pipe) => check_owner(pipe, &user).map_err(ConnectError::Failed),
            Err(error) if error.kind() == ErrorKind::NotFound => Err(ConnectError::Unavailable),
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => Err(ConnectError::Busy),
            Err(error) => Err(ConnectError::Failed(format!("Could not connect to pxlspool: {error}"))),
        }
    })
}

#[cfg(target_os = "linux")]
fn connect(may_launch: bool) -> Result<(UnixStream, Option<LaunchedApp>), String> {
    let endpoint = Endpoint::current()
        .map_err(|error| format!("Could not identify the pxlspool socket: {error}"))?;
    connect_before_request(may_launch, launch_app, || {
        let stream = match endpoint.connect() {
            Ok(stream) => stream,
            Err(error) if error.kind() == ErrorKind::ConnectionRefused => {
                return Err(ConnectError::Unavailable);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Err(ConnectError::Busy),
            Err(error) => {
                return Err(ConnectError::Failed(format!("Could not connect to pxlspool: {error}")));
            }
        };
        match endpoint.peer_is_owner(&stream) {
            Ok(true) => {}
            Ok(false) => {
                return Err(ConnectError::Failed(
                    "Did not connect because the pxlspool socket belongs to another user".to_string(),
                ));
            }
            Err(error) => {
                return Err(ConnectError::Failed(format!(
                    "Could not verify the owner of the pxlspool socket: {error}"
                )));
            }
        }
        stream.set_nonblocking(false).map_err(|error| {
            ConnectError::Failed(format!("Could not configure the pxlspool socket: {error}"))
        })?;
        Ok(stream)
    })
}

// Retry only before sending a request, so a failure never repeats the operation.
fn connect_before_request<S>(
    may_launch: bool,
    launch: impl Fn() -> Result<LaunchedApp, String>,
    open: impl Fn() -> Result<S, ConnectError>,
) -> Result<(S, Option<LaunchedApp>), String> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let mut launched = None;
    loop {
        match open() {
            Ok(stream) => return Ok((stream, launched)),
            Err(ConnectError::Unavailable) => {
                if !may_launch {
                    return Err("pxlspool is not running".to_string());
                }
                match &mut launched {
                    None => launched = Some(launch()?),
                    // An app that ends without a failure has found another instance to connect to.
                    Some(app) => {
                        if let Some(error) = launch_failure(app) {
                            return Err(error);
                        }
                    }
                }
            }
            Err(ConnectError::Busy) => {}
            Err(ConnectError::Failed(error)) => return Err(error),
        }
        if Instant::now() >= deadline {
            return Err(if launched.is_some() {
                "Launched pxlspool, but it did not respond within 10 seconds".to_string()
            } else {
                "Could not connect because pxlspool is handling another request. Try again later"
                    .to_string()
            });
        }
        thread::sleep(CONNECT_RETRY_INTERVAL);
    }
}

fn wait_for_launch_failure(app: &mut LaunchedApp, timeout: Duration) -> Option<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let failure = launch_failure(app);
        if failure.is_some() || Instant::now() >= deadline {
            return failure;
        }
        thread::sleep(CONNECT_RETRY_INTERVAL);
    }
}

// Returns None while the app runs and when it ended with success.
fn launch_failure(app: &mut LaunchedApp) -> Option<String> {
    let status = exit_status(app).ok()?.filter(|status| !status.success())?;
    let hint = if cfg!(target_os = "linux") { ", and check DISPLAY" } else { "" };
    Some(format!(
        "pxlspool could not start ({status}). Run pxlspool in a terminal to see why{hint}"
    ))
}

#[cfg(windows)]
fn exit_status(app: &mut LaunchedApp) -> io::Result<Option<process::ExitStatus>> {
    use std::os::windows::process::ExitStatusExt;
    use windows_sys::Win32::System::Threading::GetExitCodeProcess;

    if !exited_within(app, Duration::ZERO)? {
        return Ok(None);
    }
    let mut code = 0;
    // SAFETY: The process handle stays open for the call and code receives the exit code.
    if unsafe { GetExitCodeProcess(app.as_raw_handle(), &mut code) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(process::ExitStatus::from_raw(code)))
}

#[cfg(target_os = "linux")]
fn exit_status(app: &mut LaunchedApp) -> io::Result<Option<process::ExitStatus>> {
    app.try_wait()
}

// Requests are never sent to a pipe of another user who created the name first.
#[cfg(windows)]
fn check_owner(pipe: File, user: &UserSid) -> Result<File, String> {
    match pipe_owned_by(&pipe, user) {
        Ok(true) => Ok(pipe),
        Ok(false) => {
            Err("Did not connect because the pxlspool pipe belongs to another user".to_string())
        }
        Err(error) => Err(format!(
            "Could not verify the owner of the pxlspool pipe: {error}"
        )),
    }
}

#[cfg(windows)]
fn launch_app() -> Result<LaunchedApp, String> {
    let executable = env::current_exe()
        .map_err(|error| format!("Could not determine the location of pxlspool.exe: {error}"))?;
    let Some(directory) = executable.parent() else {
        return Err("Could not determine the location of pxlspool.exe".to_string());
    };
    let app = directory.join("pxlspool.exe");
    let application_name = wide_nul(app.as_os_str());
    let mut command_line = wide_nul(&launch_command_line(&app));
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
    // command_line is a mutable buffer that CreateProcessW may modify. The thread handle returned on
    // success is closed exactly once here, and the process handle gets its sole owner.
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
        Ok(LaunchedApp::from_raw_handle(process_info.hProcess))
    }
}

// With --background, the app starts without a window.
#[cfg(windows)]
fn launch_command_line(app: &Path) -> OsString {
    let mut command_line = OsString::from("\"");
    command_line.push(app);
    command_line.push("\" --background");
    command_line
}

#[cfg(windows)]
fn wide_nul(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain([0]).collect()
}

#[cfg(target_os = "linux")]
fn launch_app() -> Result<LaunchedApp, String> {
    let executable = env::current_exe()
        .map_err(|error| format!("Could not determine the location of pxlspool: {error}"))?;
    let Some(directory) = executable.parent() else {
        return Err("Could not determine the location of pxlspool".to_string());
    };
    let app = directory.join("pxlspool");
    let mut command = process::Command::new(&app);
    command.arg("--background").current_dir(directory);
    spawn_background(&mut command)
        .map_err(|error| format!("Could not launch {}: {error}", app.display()))
}

#[cfg(target_os = "linux")]
fn spawn_background(command: &mut process::Command) -> io::Result<LaunchedApp> {
    use std::process::Stdio;

    // The GUI must not hold the caller's standard streams open or share the CLI's process group.
    command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: The hook uses only Linux syscalls and allocation-free parsing and errors.
    unsafe { command.pre_exec(cloexec_inherited_fds) };
    command.spawn()
}

#[cfg(target_os = "linux")]
fn cloexec_inherited_fds() -> io::Result<()> {
    // Mark the descriptors so Rust can still report an exec error through its own pipe.
    if unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) } == 0 {
        return Ok(());
    }
    cloexec_proc_fds()
}

#[cfg(target_os = "linux")]
fn cloexec_proc_fds() -> io::Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    // Older kernels still expose open descriptors here, even above a lowered descriptor limit.
    let directory = unsafe {
        libc::open(c"/proc/self/fd".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
    };
    if directory == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The successful open gave this process sole ownership of the descriptor.
    let directory = unsafe { OwnedFd::from_raw_fd(directory) };
    let mut buffer = [0u8; 4096];
    loop {
        let count = unsafe {
            libc::syscall(
                libc::SYS_getdents64, directory.as_raw_fd(), buffer.as_mut_ptr(), buffer.len(),
            )
        };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        if count == 0 {
            return Ok(());
        }
        let mut entries = &buffer[..count as usize];
        while !entries.is_empty() {
            // The kernel's linux_dirent64 has d_reclen at offset 16 and d_name at offset 19.
            let length = u16::from_ne_bytes([entries[16], entries[17]]) as usize;
            let name = entries[19..length].split(|&byte| byte == 0).next().unwrap_or_default();
            let name = std::str::from_utf8(name).unwrap_or_default();
            if let Ok(fd) = name.parse::<libc::c_int>() {
                if fd >= 3 && unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            entries = &entries[length..];
        }
    }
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

    fn start(target: Option<CaptureTarget>, max_duration_secs: u64) -> Request {
        Request::Start {
            target,
            max_duration_secs,
            codec: None,
            preset: None,
            fps: None,
            with_audio: None,
            with_cursor: None,
            with_input_log: None,
            output: None,
        }
    }

    #[test]
    fn valid_commands_map_to_requests() {
        let cases: [(&[&str], Invocation); 9] = [
            (
                &["start", "--max-duration", "5"],
                Invocation::Send(start(None, 5)),
            ),
            (
                &["start", "--max-duration", "30", "--monitor", "1"],
                Invocation::Send(start(
                    Some(CaptureTarget::Monitor { monitor_index: 1 }),
                    30,
                )),
            ),
            (
                &["start", "--max-duration", "60", "--window", "42"],
                Invocation::Send(start(Some(CaptureTarget::Window { hwnd: 42 }), 60)),
            ),
            (
                &["start", "--window", "42", "--max-duration", "60"],
                Invocation::Send(start(Some(CaptureTarget::Window { hwnd: 42 }), 60)),
            ),
            (
                &["start", "--max-duration", "5", "--fps", "30"],
                Invocation::Send(Request::Start {
                    target: None,
                    max_duration_secs: 5,
                    codec: None,
                    preset: None,
                    fps: Some(30),
                    with_audio: None,
                    with_cursor: None,
                    with_input_log: None,
                    output: None,
                }),
            ),
            (&["stop"], Invocation::Send(Request::Stop)),
            (&["status"], Invocation::Send(Request::Status)),
            (&["list", "monitors"], Invocation::Send(Request::ListMonitors)),
            (&["list", "windows"], Invocation::Send(Request::ListWindows)),
        ];
        for (args, expected) in cases {
            assert_eq!(parse_args(args), Ok(expected), "{args:?}");
        }
    }

    #[test]
    fn region_uses_monitor_relative_pixels_in_either_option_order() {
        for options in [
            ["--region", "3,5,640,480", "--monitor", "2"],
            ["--monitor", "2", "--region", "3,5,640,480"],
        ] {
            let mut args = vec!["start", "--max-duration", "10"];
            args.extend(options);
            let target = CaptureTarget::Region {
                monitor_index: 2,
                x: 3,
                y: 5,
                width: 640,
                height: 480,
            };
            assert_eq!(
                parse_args(&args),
                Ok(Invocation::Send(start(Some(target), 10)))
            );
        }
    }

    #[test]
    fn invalid_regions_never_fall_back_to_a_full_monitor() {
        for rect in [
            "",
            "1,2,4",
            "0,0,2,2,2",
            "-1,0,2,2",
            "0,0,0,2",
            "0,0,2,3",
            "0,0,3,2",
            "0,0,2,0",
            "4294967295,0,2,2",
            "0,4294967295,2,2",
        ] {
            assert!(
                parse_start(&["--max-duration", "5", "--monitor", "1", "--region", rect]).is_err()
            );
        }
        for extra in [
            &[][..],
            &["--window", "42"],
            &["--monitor", "1", "--process", "app"],
            &["--monitor", "1", "--region", "0,0,2,2"],
        ] {
            let mut args = vec!["--max-duration", "5", "--region", "0,0,2,2"];
            args.extend_from_slice(extra);
            assert!(parse_start(&args).is_err());
        }
    }

    #[test]
    fn quit_takes_no_arguments() {
        assert_eq!(parse_args(&["quit"]), Ok(Invocation::Send(Request::Quit)));
        assert_eq!(
            parse_args(&["quit", "now"]),
            Err(invalid("quit takes no arguments"))
        );
    }

    #[test]
    fn only_start_and_list_may_launch_the_app() {
        for (request, expected) in [
            (start(None, 5), true),
            (Request::ListMonitors, true),
            (Request::ListWindows, true),
            (Request::Stop, false),
            (Request::Status, false),
            (Request::Quit, false),
            (Request::Show, false),
        ] {
            assert_eq!(may_launch(&request), expected, "{request:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_background_app_does_not_inherit_the_callers_pipe() {
        use std::fs;
        use std::os::fd::AsRawFd;

        let (_reader, writer) = io::pipe().unwrap();
        let fd = writer.as_raw_fd();
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, 0) }, 0);
        let pipe = fs::read_link(format!("/proc/self/fd/{fd}")).unwrap();

        let spawn_with_fallback: fn(&mut process::Command) -> io::Result<LaunchedApp> = |command| {
            // SAFETY: This is the same allocation-free hook used on older kernels.
            unsafe { command.pre_exec(cloexec_proc_fds) };
            command.spawn()
        };
        for (spawn, inherit) in [
            (spawn_with_fallback, false),
            (process::Command::spawn, true),
            (spawn_background, false),
        ] {
            let mut command = process::Command::new("sleep");
            command.arg("60");
            let mut child = spawn(&mut command).unwrap();
            let child_fd = fs::read_link(format!("/proc/{}/fd/{fd}", child.id()));
            let running = child.try_wait().unwrap().is_none();
            child.kill().unwrap();
            child.wait().unwrap();

            assert!(running);
            match child_fd {
                Ok(target) => assert_eq!(target == pipe, inherit),
                Err(error) => {
                    assert_eq!(error.kind(), ErrorKind::NotFound);
                    assert!(!inherit);
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_background_app_reports_an_exec_error() {
        let mut command = process::Command::new("/dev/null/pxlspool");
        let error = spawn_background(&mut command).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOTDIR));
    }

    fn exiting_app(code: i32) -> LaunchedApp {
        #[cfg(target_os = "linux")]
        let command = ("sh", "-c");
        #[cfg(windows)]
        let command = ("cmd.exe", "/c");
        let app = process::Command::new(command.0)
            .args([command.1, &format!("exit {code}")])
            .spawn()
            .unwrap();
        #[cfg(windows)]
        let app = app.into();
        app
    }

    #[test]
    fn an_app_that_cannot_start_fails_at_once_with_its_exit_status() {
        let started = Instant::now();
        let error = connect_before_request(
            true,
            || Ok(exiting_app(3)),
            || Err::<(), _>(ConnectError::Unavailable),
        )
        .err()
        .unwrap();
        assert!(started.elapsed() < CONNECT_TIMEOUT / 2);
        #[cfg(windows)]
        let expected = "pxlspool could not start (exit code: 3). Run pxlspool in a terminal to see why";
        #[cfg(target_os = "linux")]
        let expected = "pxlspool could not start (exit status: 3). Run pxlspool in a terminal to see why, and check DISPLAY";
        assert_eq!(error, expected);
    }

    #[test]
    fn an_app_that_leaves_the_request_to_another_instance_is_no_failure() {
        let started = Instant::now();
        // The other instance needs longer than the launched app needs to exit.
        let open = || {
            if started.elapsed() < Duration::from_secs(1) {
                Err(ConnectError::Unavailable)
            } else {
                Ok("connected")
            }
        };
        let (stream, mut launched) =
            connect_before_request(true, || Ok(exiting_app(0)), open).unwrap();
        assert_eq!(stream, "connected");
        assert_eq!(launch_failure(launched.as_mut().unwrap()), None);
    }

    #[test]
    fn waiting_for_a_live_process_reports_the_exit_timeout() {
        #[cfg(windows)]
        let process = open_process(process::id()).unwrap();
        #[cfg(target_os = "linux")]
        let process = {
            let (stream, _peer) = UnixStream::pair().unwrap();
            server_process(&stream).unwrap()
        };
        let error = wait_for_exit(&process, Duration::from_millis(20)).unwrap_err();
        assert_eq!(
            error,
            "pxlspool did not exit within 20ms and may still be closing"
        );
    }

    #[test]
    fn start_options_map_to_overrides_output_and_window_filters() {
        #[cfg(windows)]
        let (mp4, mkv) = (r"C:\Rec\nested\demo.mp4", r"\\server\share\demo.mkv");
        #[cfg(target_os = "linux")]
        let (mp4, mkv) = ("/tmp/Rec/nested/demo.mp4", "/tmp/録画/demo.mkv");
        let cases: [(&[&str], Invocation); 5] = [
            (
                &[
                    "start",
                    "--max-duration",
                    "3",
                    "--codec",
                    "hevc",
                    "--preset",
                    "low",
                    "--fps",
                    "30",
                    "--audio",
                    "off",
                    "--cursor",
                    "on",
                    "--input-log",
                    "on",
                    "--output",
                    mp4,
                    "--monitor",
                    "1",
                ],
                Invocation::Send(Request::Start {
                    target: Some(CaptureTarget::Monitor { monitor_index: 1 }),
                    max_duration_secs: 3,
                    codec: Some(Codec::Hevc),
                    preset: Some(Quality::Preset(Preset::Low)),
                    fps: Some(30),
                    with_audio: Some(Audio::Enabled(false)),
                    with_cursor: Some(true),
                    with_input_log: Some(true),
                    output: Some(PathBuf::from(mp4)),
                }),
            ),
            (
                &[
                    "start",
                    "--max-duration",
                    "3",
                    "--codec",
                    "lossless",
                    "--preset",
                    "high",
                    "--fps",
                    "60",
                    "--audio",
                    "on",
                    "--cursor",
                    "off",
                    "--input-log",
                    "off",
                    "--output",
                    mkv,
                ],
                Invocation::Send(Request::Start {
                    target: None,
                    max_duration_secs: 3,
                    codec: Some(Codec::Lossless),
                    preset: Some(Quality::Preset(Preset::High)),
                    fps: Some(60),
                    with_audio: Some(Audio::Enabled(true)),
                    with_cursor: Some(false),
                    with_input_log: Some(false),
                    output: Some(PathBuf::from(mkv)),
                }),
            ),
            (
                &[
                    "start",
                    "--max-duration",
                    "3",
                    "--codec",
                    "h264",
                    "--preset",
                    "standard",
                ],
                Invocation::Send(Request::Start {
                    target: None,
                    max_duration_secs: 3,
                    codec: Some(Codec::H264),
                    preset: Some(Quality::Preset(Preset::Standard)),
                    fps: None,
                    with_audio: None,
                    with_cursor: None,
                    with_input_log: None,
                    output: None,
                }),
            ),
            (
                &["start", "--window-title", "pxlspool-cli-test", "--max-duration", "5"],
                Invocation::StartMatchingWindow {
                    start: start(None, 5),
                    filter: WindowFilter {
                        title: Some(TitleFilter::Contains("pxlspool-cli-test".to_string())),
                        process: None,
                    },
                },
            ),
            (
                &[
                    "start",
                    "--max-duration",
                    "5",
                    "--process",
                    "powershell",
                    "--window-title",
                    "cli-test",
                ],
                Invocation::StartMatchingWindow {
                    start: start(None, 5),
                    filter: WindowFilter {
                        title: Some(TitleFilter::Contains("cli-test".to_string())),
                        process: Some("powershell".to_string()),
                    },
                },
            ),
        ];
        for (args, expected) in cases {
            assert_eq!(parse_args(args), Ok(expected), "{args:?}");
        }

        for video_bitrate_kbps in [4000, 500, 200_000] {
            let value = video_bitrate_kbps.to_string();
            for codec in [None, Some(("h264", Codec::H264)), Some(("hevc", Codec::Hevc))] {
                let mut args = vec!["start", "--max-duration", "5", "--video-bitrate", &value];
                if let Some((name, _)) = codec {
                    args.extend(["--codec", name]);
                }
                let expected = Invocation::Send(Request::Start {
                    target: None,
                    max_duration_secs: 5,
                    codec: codec.map(|(_, codec)| codec),
                    preset: Some(Quality::VideoBitrate { video_bitrate_kbps }),
                    fps: None,
                    with_audio: None,
                    with_cursor: None,
                    with_input_log: None,
                    output: None,
                });
                assert_eq!(parse_args(&args), Ok(expected), "{args:?}");
            }
        }
    }

    #[test]
    fn audio_switches_and_bitrates_set_only_the_audio_override() {
        for (value, audio) in [
            ("on", Audio::Enabled(true)),
            ("off", Audio::Enabled(false)),
            ("on:96", Audio::Bitrate { audio_bitrate_kbps: 96 }),
            ("on:128", Audio::Bitrate { audio_bitrate_kbps: 128 }),
            ("on:160", Audio::Bitrate { audio_bitrate_kbps: 160 }),
            ("on:192", Audio::Bitrate { audio_bitrate_kbps: 192 }),
        ] {
            let args = ["start", "--max-duration", "5", "--audio", value];
            let expected = Invocation::Send(Request::Start {
                target: None,
                max_duration_secs: 5,
                codec: None,
                preset: None,
                fps: None,
                with_audio: Some(audio),
                with_cursor: None,
                with_input_log: None,
                output: None,
            });
            assert_eq!(parse_args(&args), Ok(expected), "{args:?}");
        }
    }

    #[test]
    fn audio_usage_errors_name_the_option_and_the_reason() {
        let values = "--audio must be on, off, on:96, on:128, on:160 or on:192";
        let lossless = "--audio on:<KBPS> cannot be combined with --codec lossless";
        let cases: &[(&[&str], &str)] = &[
            (&["--audio"], "--audio needs a value"),
            (&["--audio", "on:64"], values),
            (&["--audio", "on:"], values),
            (&["--audio", "on:abc"], values),
            (&["--audio", "128"], values),
            (&["--audio", "off:128"], values),
            (&["--audio", "on:0128"], values),
            (&["--audio", "on:+128"], values),
            (&["--audio", "on:128", "--audio", "off"], "--audio is given more than once"),
            (&["--audio", "on:128", "--codec", "lossless"], lossless),
            (&["--codec", "lossless", "--audio", "on:128"], lossless),
        ];
        for (options, reason) in cases {
            let mut args = vec!["start", "--max-duration", "5"];
            args.extend_from_slice(options);
            assert_eq!(parse_args(&args), Err(invalid(*reason)), "{args:?}");
        }
    }

    #[test]
    fn video_bitrate_usage_errors_name_the_option_and_the_reason() {
        assert!(USAGE_COMMANDS.contains("--video-bitrate <KBPS>"));
        assert!(USAGE_OPTIONS.contains("--video-bitrate <KBPS>"));
        assert!(USAGE_OPTIONS.contains(&format!(
            "{} to {}",
            VIDEO_BITRATE_KBPS.start(),
            VIDEO_BITRATE_KBPS.end()
        )));
        let range = "--video-bitrate must be a whole number of kbps from 500 to 200000";
        let with_preset = "--video-bitrate cannot be combined with --preset";
        let with_lossless = "--video-bitrate cannot be combined with --codec lossless";
        let cases: &[(&[&str], &str)] = &[
            (&["--video-bitrate", "499"], range),
            (&["--video-bitrate", "200001"], range),
            (&["--video-bitrate", "0"], range),
            (&["--video-bitrate", "-1"], range),
            (&["--video-bitrate", "1.5"], range),
            (&["--video-bitrate", "8M"], range),
            (&["--video-bitrate"], "--video-bitrate needs a value"),
            (
                &["--video-bitrate", "4000", "--video-bitrate", "5000"],
                "--video-bitrate is given more than once",
            ),
            (&["--video-bitrate", "4000", "--preset", "high"], with_preset),
            (&["--preset", "high", "--video-bitrate", "4000"], with_preset),
            (
                &["--video-bitrate", "4000", "--codec", "lossless"],
                with_lossless,
            ),
            (
                &["--codec", "lossless", "--video-bitrate", "4000"],
                with_lossless,
            ),
        ];
        for (options, reason) in cases {
            let args: Vec<&str> = ["start", "--max-duration", "5"]
                .iter()
                .chain(options.iter())
                .copied()
                .collect();
            assert_eq!(parse_args(&args), Err(invalid(*reason)), "{args:?}");
        }
    }

    #[test]
    fn invalid_usage_is_rejected_before_any_request() {
        assert!(USAGE_OPTIONS.contains("--input-log on|off"));
        let cases: &[&[&str]] = &[
            &["start", "--max-duration", "5", "--input-log", "yes"],
            &["start", "--max-duration", "5", "--input-log", "off", "--input-log", "on"],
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
            &["start", "--max-duration", "5", "--codec", "vp9"],
            &["start", "--max-duration", "5", "--preset", "max"],
            &["start", "--max-duration", "5", "--fps", "24"],
            &["start", "--max-duration", "5", "--fps", "sixty"],
            &["start", "--max-duration", "5", "--audio", "yes"],
            &["start", "--max-duration", "5", "--cursor", "true"],
            &["start", "--max-duration", "5", "--codec"],
            &["start", "--max-duration", "5", "--output"],
            &["start", "--max-duration", "5", "--window-title"],
            &["start", "--max-duration", "5", "--window-title", ""],
            &["start", "--max-duration", "5", "--window-title-exact", ""],
            &["start", "--max-duration", "5", "--process", ""],
            &["start", "--max-duration", "5", "--process"],
            &["start", "--max-duration", "5", "--codec", "h264", "--codec", "hevc"],
            &["start", "--max-duration", "5", "--window-title", "x", "--monitor", "1"],
            &["start", "--max-duration", "5", "--window", "42", "--process", "notepad"],
            #[cfg(windows)]
            &["start", "--max-duration", "5", "--output", "/tmp/x.mp4"],
            #[cfg(windows)]
            &["start", "--max-duration", "5", "--output", r"\x.mp4"],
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

    #[cfg(windows)]
    #[test]
    fn output_paths_without_a_drive_or_share_are_rejected() {
        for path in ["/x", r"\x", "/home/user/demo.mp4"] {
            assert!(is_rooted_without_drive(Path::new(path)), "{path}");
        }
        for path in [r"C:\x", r"\\server\share\x", "C:x", "demo.mp4"] {
            assert!(!is_rooted_without_drive(Path::new(path)), "{path}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn output_paths_resolve_against_the_callers_directory() {
        let cwd = env::current_dir().unwrap();
        assert_eq!(
            output_path("recordings/録画 demo.mkv").unwrap(),
            cwd.join("recordings/録画 demo.mkv"),
        );
        assert_eq!(
            output_path("/tmp/recordings/録画 demo.mkv").unwrap(),
            Path::new("/tmp/recordings/録画 demo.mkv"),
        );
        assert!(output_path("").is_err());
    }

    fn window(hwnd: usize, title: &str, process: Option<&str>) -> WindowCandidate {
        WindowCandidate {
            hwnd,
            title: title.to_string(),
            process: process.map(str::to_string),
        }
    }

    fn filter(title: Option<&str>, process: Option<&str>) -> WindowFilter {
        WindowFilter {
            title: title.map(|text| TitleFilter::Contains(text.to_string())),
            process: process.map(str::to_string),
        }
    }

    #[test]
    fn an_exact_title_alone_sends_the_matching_window_handle_to_start() {
        let args = [
            "start",
            "--max-duration",
            "5",
            "--window-title-exact",
            "Valheim",
        ];
        let Invocation::StartMatchingWindow {
            start: request,
            filter,
        } = parse_args(&args).unwrap()
        else {
            panic!("expected window selection");
        };
        let windows = [
            window(1, "BepInEx 5.4.23.5 - Valheim", Some("valheim.exe")),
            window(2, "Valheim", Some("valheim.exe")),
        ];
        let mut sent_start = false;
        let response = start_matching_window(request, &filter, |request| {
            if request == &Request::ListWindows {
                return Ok(json!({ "ok": true, "windows": windows }));
            }
            assert_eq!(request, &start(Some(CaptureTarget::Window { hwnd: 2 }), 5));
            sent_start = true;
            Ok(json!({ "ok": true }))
        });
        assert_eq!(response, Ok(json!({ "ok": true })));
        assert!(sent_start);
    }

    #[test]
    fn exact_title_and_process_must_both_match_ignoring_case() {
        let args = [
            "start",
            "--max-duration",
            "5",
            "--process",
            "valheim",
            "--window-title-exact",
            "VALHEIM",
        ];
        let Invocation::StartMatchingWindow { filter, .. } = parse_args(&args).unwrap() else {
            panic!("expected window selection");
        };
        let windows = [
            window(1, "Valheim", Some("other.exe")),
            window(2, "Valheim", Some("valheim.exe")),
            window(3, "Valheim console", Some("valheim.exe")),
        ];
        assert_eq!(select_window(&windows, &filter), Ok(2));
    }

    #[test]
    fn exact_title_rejects_conflicting_targets_in_either_order_and_repeated_use() {
        let exact = "--window-title-exact";
        let target_error = "--window-title-exact cannot be combined with --monitor or --window";
        for (option, value, error) in [
            (
                "--window-title",
                "x",
                "give only one of --window-title or --window-title-exact",
            ),
            ("--monitor", "1", target_error),
            ("--window", "42", target_error),
        ] {
            for args in [
                ["start", "--max-duration", "5", exact, "x", option, value],
                ["start", "--max-duration", "5", option, value, exact, "x"],
            ] {
                assert_eq!(parse_args(&args), Err(invalid(error)), "{args:?}");
            }
        }
        assert_eq!(
            parse_args(&["start", "--max-duration", "5", exact, "x", exact, "y"]),
            Err(invalid("--window-title-exact is given more than once"))
        );
    }

    #[test]
    fn exact_title_failures_list_all_windows_or_only_the_matching_windows() {
        let windows = [
            window(1, "Valheim", Some("valheim.exe")),
            window(2, "Valheim console", Some("valheim.exe")),
            window(3, "VALHEIM", Some("other.exe")),
        ];
        let filter = WindowFilter {
            title: Some(TitleFilter::Exact("Valheim".to_string())),
            process: None,
        };
        assert_eq!(
            select_window(&windows[1..2], &filter),
            Err(json!({
                "ok": false,
                "error": "No window matches the filter",
                "candidates": [windows[1]],
            }))
        );
        assert_eq!(
            select_window(&windows, &filter),
            Err(json!({
                "ok": false,
                "error": "More than one window matches the filter, so narrow it with \
                          --window-title-exact or --process, or pass the hwnd with --window",
                "candidates": [windows[0], windows[2]],
            }))
        );
    }

    #[test]
    fn window_filter_matches_title_part_and_process_name_ignoring_case() {
        let windows = [
            window(1, "pxlspool-cli-test A", Some("powershell.exe")),
            window(2, "Untitled - Notepad", Some("Notepad.exe")),
            window(3, "Administrator: PXLSPOOL-CLI-TEST B", None),
            window(4, "Windows PowerShell", Some("PowerShell.EXE")),
        ];
        for (title, process, hwnd) in [
            (Some("notepad"), None, 2),
            (Some("UNTITLED - notepad"), None, 2),
            (None, Some("notepad"), 2),
            (None, Some("NOTEPAD.EXE"), 2),
            (Some("cli-test"), Some("powershell"), 1),
            (Some("windows"), Some("powershell.exe"), 4),
        ] {
            assert_eq!(
                select_window(&windows, &filter(title, process)),
                Ok(hwnd),
                "{title:?} {process:?}"
            );
        }
    }

    #[test]
    fn a_partial_process_name_does_not_match() {
        let shell = window(1, "Windows PowerShell", Some("powershell.exe"));
        assert!(!filter(None, Some("power")).matches(&shell));
    }

    #[test]
    fn a_window_without_a_process_name_never_matches_a_process_filter() {
        let unnamed = window(3, "Administrator: Windows PowerShell", None);
        for process in ["powershell", "powershell.exe", "", ".exe"] {
            assert!(!filter(None, Some(process)).matches(&unnamed), "{process}");
        }
        assert!(filter(Some("administrator"), None).matches(&unnamed));
    }

    #[test]
    fn no_match_lists_every_window_and_several_matches_list_only_the_matches() {
        let windows = [
            window(1, "pxlspool-cli-test A", Some("powershell.exe")),
            window(2, "Untitled - Notepad", Some("Notepad.exe")),
            window(3, "pxlspool-cli-test B", None),
        ];

        assert_eq!(
            select_window(&windows, &filter(Some("zzz-none"), None)),
            Err(json!({
                "ok": false,
                "error": "No window matches the filter",
                "candidates": [
                    { "hwnd": 1, "title": "pxlspool-cli-test A", "process": "powershell.exe" },
                    { "hwnd": 2, "title": "Untitled - Notepad", "process": "Notepad.exe" },
                    { "hwnd": 3, "title": "pxlspool-cli-test B", "process": null },
                ],
            }))
        );
        assert_eq!(
            select_window(&windows, &filter(Some("CLI-TEST"), None)),
            Err(json!({
                "ok": false,
                "error": "More than one window matches the filter, so narrow it with \
                          --window-title-exact or --process, or pass the hwnd with --window",
                "candidates": [
                    { "hwnd": 1, "title": "pxlspool-cli-test A", "process": "powershell.exe" },
                    { "hwnd": 3, "title": "pxlspool-cli-test B", "process": null },
                ],
            }))
        );
    }

    #[test]
    fn output_is_ascii_and_round_trips_accented_and_non_bmp_text() {
        let response = json!({ "ok": false, "error": "naïve café 🎬" });
        let output = ascii_json(&response);
        assert!(output.is_ascii(), "{output}");
        assert!(output.contains("\\ud83c\\udfac"), "{output}");
        assert_eq!(serde_json::from_str::<Value>(&output).unwrap(), response);
    }

    #[cfg(windows)]
    #[test]
    fn launch_command_line_quotes_the_app_path_and_asks_for_a_background_start() {
        let app = Path::new("C:\\Program Files\\pxlspool\\pxlspool.exe");
        assert_eq!(
            launch_command_line(app),
            OsString::from("\"C:\\Program Files\\pxlspool\\pxlspool.exe\" --background")
        );
    }

    #[test]
    fn exit_code_follows_the_ok_field() {
        assert_eq!(exit_code(&json!({ "ok": true })), 0);
        assert_eq!(exit_code(&json!({ "ok": true, "saved_path": "C:\\a.mp4" })), 0);
        assert_eq!(exit_code(&json!({ "ok": false, "error": "Already recording" })), 1);
        assert_eq!(exit_code(&json!({ "error": "The response has no ok" })), 1);
    }
}
