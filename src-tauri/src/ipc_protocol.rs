// Both the app and the CLI compile this file to share the local IPC protocol.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[cfg(target_os = "linux")]
#[path = "ipc_protocol/linux.rs"]
pub mod linux;
#[cfg(windows)]
#[path = "ipc_protocol/windows.rs"]
pub mod windows;

// settings.json and the start overrides use the same (lowercase) names.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    H264,
    Hevc,
    Lossless,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    Low,
    Standard,
    High,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CaptureTarget {
    Monitor { monitor_index: usize },
    Window { hwnd: usize },
    // Physical-pixel rectangle, origin at the monitor's top-left. Width and height are even, 2 or more.
    Region {
        monitor_index: usize,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
}

// Each connection exchanges one line of this request (JSON) and one line of response (JSON).
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    // Fields from codec on are optional. Omitted fields use the settings saved in the app, and
    // without output the file is created in the save folder with an automatic name.
    Start {
        target: Option<CaptureTarget>,
        max_duration_secs: u64,
        #[serde(default)]
        codec: Option<Codec>,
        #[serde(default)]
        preset: Option<Preset>,
        #[serde(default)]
        fps: Option<u32>,
        #[serde(default)]
        with_audio: Option<bool>,
        #[serde(default)]
        with_cursor: Option<bool>,
        #[serde(default)]
        with_input_log: Option<bool>,
        #[serde(default)]
        output: Option<PathBuf>,
    },
    Stop,
    Status,
    Quit,
    ListMonitors,
    ListWindows,
    // The second launch of pxlspool asks the running app to bring its main window to the front.
    // Never sent from the CLI.
    Show,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_request_wire_format_carries_target_and_time_limit() {
        let window: Request = serde_json::from_str(
            r#"{"cmd":"start","target":{"kind":"window","hwnd":42},"max_duration_secs":5}"#,
        )
        .unwrap();
        assert_eq!(
            window,
            Request::Start {
                target: Some(CaptureTarget::Window { hwnd: 42 }),
                max_duration_secs: 5,
                codec: None,
                preset: None,
                fps: None,
                with_audio: None,
                with_cursor: None,
                with_input_log: None,
                output: None,
            }
        );

        let primary: Request =
            serde_json::from_str(r#"{"cmd":"start","target":null,"max_duration_secs":5}"#)
                .unwrap();
        assert_eq!(
            primary,
            Request::Start {
                target: None,
                max_duration_secs: 5,
                codec: None,
                preset: None,
                fps: None,
                with_audio: None,
                with_cursor: None,
                with_input_log: None,
                output: None,
            }
        );
    }

    #[test]
    fn start_request_wire_format_carries_overrides_and_output() {
        let request: Request = serde_json::from_str(
            r#"{"cmd":"start","target":null,"max_duration_secs":3,"codec":"lossless","preset":"high","fps":30,"with_audio":false,"with_cursor":true,"with_input_log":true,"output":"C:\\Rec\\demo.mkv"}"#,
        )
        .unwrap();
        assert_eq!(
            request,
            Request::Start {
                target: None,
                max_duration_secs: 3,
                codec: Some(Codec::Lossless),
                preset: Some(Preset::High),
                fps: Some(30),
                with_audio: Some(false),
                with_cursor: Some(true),
                with_input_log: Some(true),
                output: Some(PathBuf::from(r"C:\Rec\demo.mkv")),
            }
        );

        let round_trip: Request =
            serde_json::from_str(&serde_json::to_string(&request).unwrap()).unwrap();
        assert_eq!(round_trip, request);
    }

    #[test]
    fn commands_without_arguments_use_snake_case_names() {
        for (line, expected) in [
            (r#"{"cmd":"stop"}"#, Request::Stop),
            (r#"{"cmd":"status"}"#, Request::Status),
            (r#"{"cmd":"quit"}"#, Request::Quit),
            (r#"{"cmd":"list_monitors"}"#, Request::ListMonitors),
            (r#"{"cmd":"list_windows"}"#, Request::ListWindows),
        ] {
            assert_eq!(serde_json::from_str::<Request>(line).unwrap(), expected);
            assert_eq!(serde_json::to_string(&expected).unwrap(), line);
        }
    }

    #[test]
    fn show_request_wire_format_is_the_command_name_only() {
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"cmd":"show"}"#).unwrap(),
            Request::Show
        );
        assert_eq!(
            serde_json::to_string(&Request::Show).unwrap(),
            r#"{"cmd":"show"}"#
        );
    }

    #[test]
    fn capture_target_keeps_the_shape_the_frontend_sends() {
        let monitor: CaptureTarget =
            serde_json::from_str(r#"{"kind":"monitor","monitor_index":1}"#).unwrap();
        assert_eq!(monitor, CaptureTarget::Monitor { monitor_index: 1 });

        let line = r#"{"kind":"region","monitor_index":1,"x":100,"y":50,"width":640,"height":360}"#;
        let region: CaptureTarget = serde_json::from_str(line).unwrap();
        assert_eq!(
            region,
            CaptureTarget::Region {
                monitor_index: 1,
                x: 100,
                y: 50,
                width: 640,
                height: 360,
            }
        );
        assert_eq!(serde_json::to_string(&region).unwrap(), line);
    }
}
