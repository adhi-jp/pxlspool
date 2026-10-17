// The wire format shared by the app (pipe server) and pixelspool-cli.
// Both binaries compile this one file, so the format cannot drift apart.

use serde::{Deserialize, Serialize};

pub const PIPE_NAME: &str = r"\\.\pipe\pixelspool";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CaptureTarget {
    Monitor { monitor_index: usize },
    Window { hwnd: usize },
}

// Each connection exchanges one line of this request (JSON) and one line of response (JSON).
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Start {
        target: Option<CaptureTarget>,
        max_duration_secs: u64,
    },
    Stop,
    Status,
    ListMonitors,
    ListWindows,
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
            }
        );
    }

    #[test]
    fn commands_without_arguments_use_snake_case_names() {
        for (line, expected) in [
            (r#"{"cmd":"stop"}"#, Request::Stop),
            (r#"{"cmd":"status"}"#, Request::Status),
            (r#"{"cmd":"list_monitors"}"#, Request::ListMonitors),
            (r#"{"cmd":"list_windows"}"#, Request::ListWindows),
        ] {
            assert_eq!(serde_json::from_str::<Request>(line).unwrap(), expected);
        }
    }

    #[test]
    fn capture_target_keeps_the_shape_the_frontend_sends() {
        let monitor: CaptureTarget =
            serde_json::from_str(r#"{"kind":"monitor","monitor_index":1}"#).unwrap();
        assert_eq!(monitor, CaptureTarget::Monitor { monitor_index: 1 });
    }
}
