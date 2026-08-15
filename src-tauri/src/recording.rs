use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use crate::audio::{AudioCapture, AudioErrorSink, AudioSink, AudioSinkResult, FirstFrameSignal};
use chrono::Local;
use serde::{Deserialize, Serialize};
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
    GraphicsCaptureItemType, MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

const VIDEO_BITRATE: u32 = 15_000_000;

#[derive(Serialize)]
pub struct MonitorInfo {
    index: usize,
    name: String,
    width: u32,
    height: u32,
}

#[derive(Serialize)]
pub struct WindowInfo {
    hwnd: usize,
    title: String,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CaptureTarget {
    Monitor { monitor_index: usize },
    Window { hwnd: usize },
}

struct RecordingFlags {
    output_path: PathBuf,
    first_frame: FirstFrameSignal,
    with_audio: bool,
}

enum EncoderSlot {
    Pending,
    Active(VideoEncoder),
    Done,
}

struct RecordingHandler {
    encoder: EncoderSlot,
    output_path: PathBuf,
    first_frame: FirstFrameSignal,
    with_audio: bool,
    pipeline_error: Option<String>,
    encoder_failed: bool,
    closed: bool,
}

impl RecordingHandler {
    fn record_pipeline_error(&mut self, reason: String) {
        if self.pipeline_error.is_none() {
            self.pipeline_error = Some(reason);
        }
    }
}

impl Drop for RecordingHandler {
    fn drop(&mut self) {
        if matches!(&self.encoder, EncoderSlot::Done) {
            return;
        }

        if let EncoderSlot::Active(encoder) =
            std::mem::replace(&mut self.encoder, EncoderSlot::Done)
        {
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
        Ok(Self {
            encoder: EncoderSlot::Pending,
            output_path: ctx.flags.output_path,
            first_frame: ctx.flags.first_frame,
            with_audio: ctx.flags.with_audio,
            pipeline_error: None,
            encoder_failed: false,
            closed: false,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if matches!(&self.encoder, EncoderSlot::Pending) {
            // The video timeline is zero-based at the capture time of this frame, so take
            // the audio base time before creating the encoder (which takes a few hundred ms) as well.
            let first_frame_at = Instant::now();
            let video_settings = VideoSettingsBuilder::new(frame.width(), frame.height())
                .sub_type(VideoSettingsSubType::H264)
                .frame_rate(60)
                .bitrate(VIDEO_BITRATE);
            let encoder = match VideoEncoder::new(
                video_settings,
                AudioSettingsBuilder::new().disabled(!self.with_audio),
                ContainerSettingsBuilder::new(),
                &self.output_path,
            ) {
                Ok(encoder) => encoder,
                Err(error) => {
                    self.encoder_failed = true;
                    self.record_pipeline_error(format!(
                        "Failed to initialize the encoder: {error}"
                    ));
                    self.encoder = EncoderSlot::Done;
                    capture_control.stop();
                    return Ok(());
                }
            };
            self.encoder = EncoderSlot::Active(encoder);
            let _ = self.first_frame.set(first_frame_at);
        }

        let send_result = match &mut self.encoder {
            EncoderSlot::Active(encoder) => encoder.send_frame(frame),
            EncoderSlot::Done => {
                capture_control.stop();
                return Ok(());
            }
            EncoderSlot::Pending => unreachable!(),
        };

        if let Err(error) = send_result {
            self.encoder_failed = true;
            self.record_pipeline_error(format!("Failed to encode the frame: {error}"));
            capture_control.stop();
        }

        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.closed = true;
        Ok(())
    }
}

struct HandlerOutcome {
    pipeline_error: Option<String>,
    finish_error: Option<String>,
    never_started: bool,
}

type CallbackFinalizer = Box<dyn FnOnce() -> HandlerOutcome + Send>;

struct ActiveSession {
    control: CaptureControl<RecordingHandler, String>,
    audio: Option<AudioCapture>,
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

#[tauri::command]
pub fn list_windows() -> Result<Vec<WindowInfo>, String> {
    let windows = Window::enumerate()
        .map_err(|error| format!("Could not get the window list: {error}"))?;

    Ok(windows
        .into_iter()
        .filter_map(|window| {
            let title = window.title().ok()?;
            if title.is_empty() {
                return None;
            }

            Some(WindowInfo {
                hwnd: window.as_raw_hwnd() as usize,
                title,
            })
        })
        .collect())
}

#[tauri::command(async)]
pub fn start_recording(
    target: CaptureTarget,
    with_cursor: bool,
    with_audio: bool,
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

    let cursor_capture = if with_cursor {
        CursorCaptureSettings::WithCursor
    } else {
        CursorCaptureSettings::WithoutCursor
    };
    match target {
        CaptureTarget::Monitor { monitor_index } => {
            let monitor = Monitor::from_index(monitor_index)
                .map_err(|error| format!("Could not get the selected monitor: {error}"))?;
            let output_path = create_output_path()?;
            let first_frame = Arc::new(OnceLock::new());
            let settings = Settings::new(
                monitor,
                cursor_capture,
                DrawBorderSettings::Default,
                SecondaryWindowSettings::Default,
                MinimumUpdateIntervalSettings::Default,
                DirtyRegionSettings::Default,
                ColorFormat::Bgra8,
                RecordingFlags {
                    output_path: output_path.clone(),
                    first_frame: first_frame.clone(),
                    with_audio,
                },
            );
            launch_session(
                settings,
                output_path,
                first_frame,
                with_audio,
                &mut session_slot,
            )
        }
        CaptureTarget::Window { hwnd } => {
            let window = Window::from_raw_hwnd(hwnd as *mut std::ffi::c_void);
            if !window.is_valid() {
                return Err("The selected window has already been closed. Refresh the window list and select again"
                    .to_string());
            }
            let output_path = create_output_path()?;
            let first_frame = Arc::new(OnceLock::new());
            let settings = Settings::new(
                window,
                cursor_capture,
                DrawBorderSettings::Default,
                SecondaryWindowSettings::Default,
                MinimumUpdateIntervalSettings::Default,
                DirtyRegionSettings::Default,
                ColorFormat::Bgra8,
                RecordingFlags {
                    output_path: output_path.clone(),
                    first_frame: first_frame.clone(),
                    with_audio,
                },
            );
            launch_session(
                settings,
                output_path,
                first_frame,
                with_audio,
                &mut session_slot,
            )
        }
    }
}

fn launch_session<T>(
    settings: Settings<RecordingFlags, T>,
    output_path: PathBuf,
    first_frame: FirstFrameSignal,
    with_audio: bool,
    session_slot: &mut Option<ActiveSession>,
) -> Result<(), String>
where
    T: TryInto<GraphicsCaptureItemType> + Send + 'static,
{
    let control = match RecordingHandler::start_free_threaded(settings) {
        Ok(control) => control,
        Err(error) => {
            let _ = fs::remove_file(&output_path);
            return Err(format!("Could not start recording: {error}"));
        }
    };
    let callback = control.callback();
    let finalizer_callback = callback.clone();
    let callback_finalizer = Box::new(move || {
        let mut handler = finalizer_callback.lock();
        let pipeline_error = handler.pipeline_error.take();
        let (finish_error, never_started) = if matches!(&handler.encoder, EncoderSlot::Done) {
            (None, false)
        } else {
            match std::mem::replace(&mut handler.encoder, EncoderSlot::Done) {
                EncoderSlot::Active(encoder) => (
                    encoder
                        .finish()
                        .err()
                        .map(|error| format!("Failed to finalize the MP4: {error}")),
                    false,
                ),
                EncoderSlot::Pending => (None, true),
                EncoderSlot::Done => unreachable!(),
            }
        };

        HandlerOutcome {
            pipeline_error,
            finish_error,
            never_started,
        }
    });

    let audio = if with_audio {
        let sink_callback = callback.clone();
        let sink: AudioSink = Arc::new(move |buffer| {
            let mut handler = sink_callback.lock();
            if handler.closed {
                return AudioSinkResult::Done;
            }
            if handler.encoder_failed {
                return AudioSinkResult::Failed;
            }
            let send_result = match &mut handler.encoder {
                EncoderSlot::Active(encoder) => encoder.send_audio_buffer(buffer, 0),
                EncoderSlot::Pending => return AudioSinkResult::Pending,
                EncoderSlot::Done => return AudioSinkResult::Done,
            };
            match send_result {
                Ok(()) => AudioSinkResult::Sent,
                Err(error) => {
                    handler.encoder_failed = true;
                    handler.record_pipeline_error(format!(
                        "Failed to encode system audio: {error}"
                    ));
                    AudioSinkResult::Failed
                }
            }
        });
        let error_callback = callback;
        let error_sink: AudioErrorSink = Arc::new(move |error| {
            error_callback.lock().record_pipeline_error(error);
        });
        let audio_stop = Arc::new(AtomicBool::new(false));
        match AudioCapture::start(sink, error_sink, first_frame, audio_stop) {
            Ok(audio) => Some(audio),
            Err(audio_error) => {
                let failed_session = ActiveSession {
                    control,
                    audio: None,
                    callback_finalizer,
                    output_path: output_path.clone(),
                    started_at: Instant::now(),
                };
                if let Err(error) = stop_session(failed_session) {
                    eprintln!("Failed to finalize after audio capture failed to start: {error}");
                }
                let _ = fs::remove_file(&output_path);
                return Err(format!("Could not start recording: {audio_error}"));
            }
        }
    } else {
        None
    };

    *session_slot = Some(ActiveSession {
        control,
        audio,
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
        audio,
        callback_finalizer,
        output_path,
        started_at,
    } = session;
    let _recording_duration = started_at.elapsed();

    // Stop order: set the flag first to stop the audio feed, and keep the order capture join → audio join → finalize.
    if let Some(audio) = audio.as_ref() {
        audio.signal_stop();
    }
    let stop_error = if control.is_finished() {
        /* The thread has already exited. stop() sends WM_QUIT, but the ID of an exited thread can be reused, so only join, and collect the error from the thread side. */
        control
            .wait()
            .err()
            .map(|error| format!("The capture thread exited with an error: {error}"))
    } else {
        control
            .stop()
            .err()
            .map(|error| format!("Failed to stop the capture: {error}"))
    };
    let audio_error = audio.and_then(|audio| {
        audio
            .stop()
            .err()
            .map(|error| format!("Failed to stop the audio capture: {error}"))
    });
    let outcome = callback_finalizer();

    let mut errors = Vec::new();
    if let Some(error) = outcome.pipeline_error {
        errors.push(error);
    }
    if let Some(error) = stop_error {
        errors.push(error);
    }
    if let Some(error) = audio_error {
        errors.push(error);
    }
    if let Some(error) = outcome.finish_error {
        errors.push(error);
    }

    if outcome.never_started && errors.is_empty() {
        let _ = fs::remove_file(&output_path);
        return Err("Failed to record: Could not receive any frames".to_string());
    }
    if errors.is_empty() {
        Ok(output_path.to_string_lossy().into_owned())
    } else {
        Err(format!("Recording failed: {}", errors.join(" / ")))
    }
}
