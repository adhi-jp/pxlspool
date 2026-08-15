use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use chrono::Local;
use serde::Serialize;
use tauri::State;
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::encoder::{
    AudioSettingsBuilder, ContainerSettingsBuilder, VideoEncoder, VideoSettingsBuilder,
    VideoSettingsSubType,
};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};

const VIDEO_BITRATE: u32 = 15_000_000;

#[derive(Serialize)]
pub struct MonitorInfo {
    index: usize,
    name: String,
    width: u32,
    height: u32,
}

struct RecordingFlags {
    width: u32,
    height: u32,
    output_path: PathBuf,
}

struct RecordingHandler {
    encoder: Option<VideoEncoder>,
    pipeline_error: Option<String>,
}

impl RecordingHandler {
    fn finish_after_failure(&mut self, reason: String) {
        let reason = match self.encoder.take() {
            Some(encoder) => match encoder.finish() {
                Ok(()) => reason,
                Err(error) => format!("{reason}; also failed to finalize the MP4: {error}"),
            },
            None => reason,
        };

        self.pipeline_error = Some(reason);
    }
}

impl Drop for RecordingHandler {
    fn drop(&mut self) {
        if let Some(encoder) = self.encoder.take() {
            if let Err(error) = encoder.finish() {
                eprintln!("Failed to finalize the MP4: {error}");
            }
        }
    }
}

impl GraphicsCaptureApiHandler for RecordingHandler {
    type Flags = RecordingFlags;
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        let flags = ctx.flags;
        let video_settings = VideoSettingsBuilder::new(flags.width, flags.height)
            .sub_type(VideoSettingsSubType::H264)
            .frame_rate(60)
            .bitrate(VIDEO_BITRATE);
        let encoder = VideoEncoder::new(
            video_settings,
            AudioSettingsBuilder::new().disabled(true),
            ContainerSettingsBuilder::new(),
            &flags.output_path,
        )
        .map_err(|error| format!("Failed to initialize the encoder: {error}"))?;

        Ok(Self {
            encoder: Some(encoder),
            pipeline_error: None,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let send_result = match self.encoder.as_mut() {
            Some(encoder) => encoder.send_frame(frame),
            None => {
                capture_control.stop();
                return Ok(());
            }
        };

        if let Err(error) = send_result {
            self.finish_after_failure(format!("Failed to encode the frame: {error}"));
            capture_control.stop();
        }

        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        if self.pipeline_error.is_none() {
            self.finish_after_failure("The capture target was closed".to_string());
        }
        Ok(())
    }
}

struct HandlerOutcome {
    pipeline_error: Option<String>,
    finish_error: Option<String>,
}

type CallbackFinalizer = Box<dyn FnOnce() -> HandlerOutcome + Send>;

struct ActiveSession {
    control: CaptureControl<RecordingHandler, String>,
    callback_finalizer: CallbackFinalizer,
    output_path: PathBuf,
    started_at: Instant,
}

#[derive(Default)]
pub struct RecordingState {
    session: Mutex<Option<ActiveSession>>,
}

impl RecordingState {
    fn session(&self) -> MutexGuard<'_, Option<ActiveSession>> {
        match self.session.lock() {
            Ok(session) => session,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

#[tauri::command]
pub fn list_monitors() -> Result<Vec<MonitorInfo>, String> {
    Monitor::enumerate()
        .map_err(|error| format!("Could not get the monitor list: {error}"))?
        .into_iter()
        .map(|monitor| {
            let index = monitor
                .index()
                .map_err(|error| format!("Could not get the monitor index: {error}"))?;
            let name = monitor
                .name()
                .map_err(|error| format!("Could not get the monitor name: {error}"))?;
            let width = monitor
                .width()
                .map_err(|error| format!("Could not get the monitor width: {error}"))?;
            let height = monitor
                .height()
                .map_err(|error| format!("Could not get the monitor height: {error}"))?;

            Ok(MonitorInfo {
                index,
                name,
                width,
                height,
            })
        })
        .collect()
}

#[tauri::command(async)]
pub fn start_recording(
    monitor_index: usize,
    state: State<'_, RecordingState>,
) -> Result<(), String> {
    let mut session_slot = state.session();
    if let Some(existing) = session_slot.as_ref() {
        if !existing.control.is_finished() {
            return Err("Already recording".to_string());
        }
    }
    if let Some(finished) = session_slot.take() {
        // A leftover session whose capture thread has already exited (for example, after a reload while recording).
        // Finalize its file before accepting a new recording.
        let _ = stop_session(finished);
    }

    let monitor = Monitor::from_index(monitor_index)
        .map_err(|error| format!("Could not get the selected monitor: {error}"))?;
    let width = monitor
        .width()
        .map_err(|error| format!("Could not get the monitor width: {error}"))?;
    let height = monitor
        .height()
        .map_err(|error| format!("Could not get the monitor height: {error}"))?;
    let output_path = create_output_path()?;

    let settings = Settings::new(
        monitor,
        CursorCaptureSettings::Default,
        DrawBorderSettings::Default,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        RecordingFlags {
            width,
            height,
            output_path: output_path.clone(),
        },
    );
    let control = match RecordingHandler::start_free_threaded(settings) {
        Ok(control) => control,
        Err(error) => {
            let _ = fs::remove_file(&output_path);
            return Err(format!("Could not start recording: {error}"));
        }
    };
    let callback = control.callback();
    let callback_finalizer = Box::new(move || {
        let mut handler = callback.lock();
        let pipeline_error = handler.pipeline_error.take();
        let finish_error = match handler.encoder.take() {
            Some(encoder) => encoder
                .finish()
                .err()
                .map(|error| format!("Failed to finalize the MP4: {error}")),
            None if pipeline_error.is_none() => {
                Some("Encoder to finalize not found".to_string())
            }
            None => None,
        };

        HandlerOutcome {
            pipeline_error,
            finish_error,
        }
    });

    *session_slot = Some(ActiveSession {
        control,
        callback_finalizer,
        output_path,
        started_at: Instant::now(),
    });

    Ok(())
}

#[tauri::command(async)]
pub fn stop_recording(state: State<'_, RecordingState>) -> Result<String, String> {
    // Finalizing while holding the lock serializes it, so that no other start or
    // app exit (finalize_on_exit) runs during finalization.
    let mut session_slot = state.session();
    let session = session_slot
        .take()
        .ok_or_else(|| "Not recording".to_string())?;
    stop_session(session)
}

#[tauri::command(async)]
pub fn is_recording(state: State<'_, RecordingState>) -> bool {
    state
        .session()
        .as_ref()
        .is_some_and(|session| !session.control.is_finished())
}

pub fn finalize_on_exit(state: &RecordingState) -> Result<(), String> {
    // Taking the lock waits for an ongoing stop_recording to complete finalize before
    // the exit check (so the process does not end during finalize and corrupt the MP4).
    let mut session_slot = state.session();
    if let Some(session) = session_slot.take() {
        stop_session(session).map(|_| ())
    } else {
        Ok(())
    }
}

fn create_output_path() -> Result<PathBuf, String> {
    let user_profile = env::var_os("USERPROFILE")
        .ok_or_else(|| "USERPROFILE is not set".to_string())?;
    let output_directory = PathBuf::from(user_profile)
        .join("Videos")
        .join("pixelspool");
    fs::create_dir_all(&output_directory)
        .map_err(|error| format!("Could not create the save folder: {error}"))?;
    let timestamp = Local::now().format("%Y%m%d_%H%M%S").to_string();
    let mut counter = 1;
    loop {
        let filename = if counter == 1 {
            format!("pixelspool_{timestamp}.mp4")
        } else {
            format!("pixelspool_{timestamp}_{counter}.mp4")
        };
        let path = output_directory.join(filename);
        // Claim the file name atomically with create_new (so multiple instances do not overwrite each other).
        // The encoder overwrites the claimed empty file right after.
        match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => counter += 1,
            Err(error) => {
                return Err(format!("Could not create the output file: {error}"));
            }
        }
    }
}

fn stop_session(session: ActiveSession) -> Result<String, String> {
    let ActiveSession {
        control,
        callback_finalizer,
        output_path,
        started_at,
    } = session;
    let _recording_duration = started_at.elapsed();

    let stop_error = control
        .stop()
        .err()
        .map(|error| format!("Failed to stop the capture: {error}"));
    let outcome = callback_finalizer();

    let mut errors = Vec::new();
    if let Some(error) = outcome.pipeline_error {
        errors.push(error);
    }
    if let Some(error) = stop_error {
        errors.push(error);
    }
    if let Some(error) = outcome.finish_error {
        errors.push(error);
    }

    if errors.is_empty() {
        Ok(output_path.to_string_lossy().into_owned())
    } else {
        Err(format!("Recording failed: {}", errors.join(" / ")))
    }
}
