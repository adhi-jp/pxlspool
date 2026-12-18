// Both the app and the CLI compile this file to share the local IPC protocol.

use std::ops::RangeInclusive;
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

// Accepted bitrates in kbps (1 kbps = 1000 bit/s), checked by the CLI and the app.
pub const VIDEO_BITRATE_KBPS: RangeInclusive<u32> = 500..=200_000;
pub const AUDIO_BITRATES_KBPS: [u32; 4] = [96, 128, 160, 192];

// The start request's quality: a preset name, or an explicit video bitrate for that recording only.
// Never saved; settings.json keeps a Preset.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(untagged)]
pub enum Quality {
    Preset(Preset),
    VideoBitrate { video_bitrate_kbps: u32 },
}

// A bitrate turns audio on for this recording. Older apps expect a boolean and refuse the object.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(untagged)]
pub enum Audio {
    Enabled(bool),
    Bitrate { audio_bitrate_kbps: u32 },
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
        // An explicit bitrate travels in this field, not in a new one, so an app that knows only
        // the preset names fails to parse the request instead of recording at its saved preset.
        #[serde(default)]
        preset: Option<Quality>,
        #[serde(default)]
        fps: Option<u32>,
        #[serde(default)]
        with_audio: Option<Audio>,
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

        let null_preset: Request = serde_json::from_str(
            r#"{"cmd":"start","target":null,"max_duration_secs":5,"preset":null}"#,
        )
        .unwrap();
        assert_eq!(null_preset, primary);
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
                preset: Some(Quality::Preset(Preset::High)),
                fps: Some(30),
                with_audio: Some(Audio::Enabled(false)),
                with_cursor: Some(true),
                with_input_log: Some(true),
                output: Some(PathBuf::from(r"C:\Rec\demo.mkv")),
            }
        );

        let round_trip: Request =
            serde_json::from_str(&serde_json::to_string(&request).unwrap()).unwrap();
        assert_eq!(round_trip, request);

        let explicit = Request::Start {
            target: None,
            max_duration_secs: 5,
            codec: Some(Codec::H264),
            preset: Some(Quality::VideoBitrate {
                video_bitrate_kbps: 4000,
            }),
            fps: None,
            with_audio: None,
            with_cursor: None,
            with_input_log: None,
            output: None,
        };
        let line = r#"{"cmd":"start","target":null,"max_duration_secs":5,"codec":"h264","preset":{"video_bitrate_kbps":4000},"fps":null,"with_audio":null,"with_cursor":null,"with_input_log":null,"output":null}"#;
        assert_eq!(serde_json::to_string(&explicit).unwrap(), line);
        assert_eq!(serde_json::from_str::<Request>(line).unwrap(), explicit);
    }

    #[test]
    fn an_explicit_bitrate_that_is_not_a_32_bit_whole_number_is_unreadable() {
        for value in ["-1", "4294967296", "1.5"] {
            let line = format!(
                r#"{{"cmd":"start","max_duration_secs":5,"preset":{{"video_bitrate_kbps":{value}}}}}"#
            );
            assert!(serde_json::from_str::<Request>(&line).is_err(), "{line}");
        }
    }

    fn start_with_audio(with_audio: Option<Audio>) -> Request {
        Request::Start {
            target: None,
            max_duration_secs: 5,
            codec: None,
            preset: None,
            fps: None,
            with_audio,
            with_cursor: None,
            with_input_log: None,
            output: None,
        }
    }

    #[test]
    fn start_request_carries_an_audio_switch_or_bitrate() {
        let explicit = start_with_audio(Some(Audio::Bitrate { audio_bitrate_kbps: 128 }));
        let line = r#"{"cmd":"start","target":null,"max_duration_secs":5,"codec":null,"preset":null,"fps":null,"with_audio":{"audio_bitrate_kbps":128},"with_cursor":null,"with_input_log":null,"output":null}"#;
        assert_eq!(serde_json::to_string(&explicit).unwrap(), line);
        assert_eq!(serde_json::from_str::<Request>(line).unwrap(), explicit);

        for (value, expected) in [
            ("true", Some(Audio::Enabled(true))),
            ("false", Some(Audio::Enabled(false))),
            ("null", None),
        ] {
            let line = format!(r#"{{"cmd":"start","max_duration_secs":5,"with_audio":{value}}}"#);
            let request = start_with_audio(expected);
            assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), request);
            assert_eq!(serde_json::to_string(&expected).unwrap(), value);
        }
        let absent = r#"{"cmd":"start","max_duration_secs":5}"#;
        assert_eq!(serde_json::from_str::<Request>(absent).unwrap(), start_with_audio(None));
    }

    #[test]
    fn an_audio_bitrate_that_is_not_a_32_bit_whole_number_is_unreadable() {
        for value in ["-1", "4294967296", "1.5", r#""128""#, "null"] {
            let line = format!(
                r#"{{"cmd":"start","max_duration_secs":5,"with_audio":{{"audio_bitrate_kbps":{value}}}}}"#
            );
            assert!(serde_json::from_str::<Request>(&line).is_err(), "{line}");
        }
    }

    // The start request exactly as apps declared it before the explicit bitrate existed.
    #[allow(dead_code)]
    #[derive(Debug, Deserialize)]
    #[serde(tag = "cmd", rename_all = "snake_case")]
    enum PresetNamesOnlyRequest {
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
    }

    #[test]
    fn an_app_that_knows_only_preset_names_refuses_an_explicit_bitrate() {
        let start = |preset| Request::Start {
            target: Some(CaptureTarget::Window { hwnd: 42 }),
            max_duration_secs: 5,
            codec: Some(Codec::H264),
            preset,
            fps: Some(60),
            with_audio: Some(Audio::Enabled(false)),
            with_cursor: None,
            with_input_log: None,
            output: Some(PathBuf::from("/tmp/demo.mp4")),
        };
        let older_forms = [
            None,
            Some(Quality::Preset(Preset::Low)),
            Some(Quality::Preset(Preset::Standard)),
            Some(Quality::Preset(Preset::High)),
        ];
        let explicit = start(Some(Quality::VideoBitrate {
            video_bitrate_kbps: 4000,
        }));

        // Requests in the older forms still decode, so a refusal below comes from the bitrate.
        let without_preset = r#"{"cmd":"start","target":null,"max_duration_secs":5}"#;
        assert!(
            serde_json::from_str::<PresetNamesOnlyRequest>(without_preset).is_ok(),
            "{without_preset}"
        );
        for preset in older_forms {
            let line = serde_json::to_string(&start(preset)).unwrap();
            let decoded = serde_json::from_str::<PresetNamesOnlyRequest>(&line);
            assert!(decoded.is_ok(), "{line}: {decoded:?}");
        }
        let line = serde_json::to_string(&explicit).unwrap();
        let decoded = serde_json::from_str::<PresetNamesOnlyRequest>(&line);
        assert!(
            decoded.is_err(),
            "an app that knows only preset names accepted {line}: {decoded:?}"
        );

        #[cfg(target_os = "linux")]
        {
            use linux::{encode_request, RequestWithDisplay};
            for preset in older_forms {
                let line = encode_request(&start(preset)).unwrap();
                let decoded =
                    serde_json::from_str::<RequestWithDisplay<PresetNamesOnlyRequest>>(&line);
                assert!(decoded.is_ok(), "{line}");
            }
            let line = encode_request(&explicit).unwrap();
            let decoded =
                serde_json::from_str::<RequestWithDisplay<PresetNamesOnlyRequest>>(&line);
            assert!(
                decoded.is_err(),
                "an app that knows only preset names accepted {line}"
            );
        }
    }

    #[test]
    fn an_app_that_expects_a_switch_refuses_an_audio_bitrate() {
        for audio in [None, Some(Audio::Enabled(true)), Some(Audio::Enabled(false))] {
            let line = serde_json::to_string(&start_with_audio(audio)).unwrap();
            assert!(serde_json::from_str::<PresetNamesOnlyRequest>(&line).is_ok(), "{line}");
        }
        let explicit = start_with_audio(Some(Audio::Bitrate { audio_bitrate_kbps: 128 }));
        let line = serde_json::to_string(&explicit).unwrap();
        assert!(
            serde_json::from_str::<PresetNamesOnlyRequest>(&line).is_err(),
            "an app expecting a boolean accepted {line}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_app_that_expects_a_switch_refuses_an_audio_bitrate_with_display() {
        use linux::{encode_request, RequestWithDisplay};
        for audio in [None, Some(Audio::Enabled(true)), Some(Audio::Enabled(false))] {
            let line = encode_request(&start_with_audio(audio)).unwrap();
            let decoded = serde_json::from_str::<RequestWithDisplay<PresetNamesOnlyRequest>>(&line);
            assert!(decoded.is_ok(), "{line}");
        }
        let explicit = start_with_audio(Some(Audio::Bitrate { audio_bitrate_kbps: 128 }));
        let line = encode_request(&explicit).unwrap();
        let decoded = serde_json::from_str::<RequestWithDisplay<PresetNamesOnlyRequest>>(&line);
        assert!(decoded.is_err(), "an app expecting a boolean accepted {line}");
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
