use std::env;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio::FirstFrameSignal;
use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;

const FFMPEG_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const WRITER_JOIN_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_STOP_CATCH_UP_FRAMES: u32 = 300;
const STDERR_LIMIT: usize = 500;

#[derive(Clone)]
pub struct LosslessShared {
    inner: Arc<LosslessSharedInner>,
}

struct LosslessSharedInner {
    first_frame: FirstFrameSignal,
    frame_received: AtomicBool,
    latest: Mutex<LatestFrame>,
    pipeline_error: Mutex<Option<String>>,
    audio_error: Mutex<Option<String>>,
    stop_capture: AtomicBool,
}

#[derive(Default)]
struct LatestFrame {
    width: u32,
    height: u32,
    sequence: u64,
    pixels: Vec<u8>,
}

pub struct LosslessFlags {
    shared: LosslessShared,
}

pub struct LosslessHandler {
    shared: LosslessShared,
    geometry: Option<(u32, u32)>,
    readback: Vec<u8>,
    staging: Vec<u8>,
}

pub struct LosslessTail {
    shared: LosslessShared,
    writer_stop: Arc<AtomicBool>,
    writer_stop_at: Arc<Mutex<Option<Instant>>>,
    writer_finished: Arc<AtomicBool>,
    writer_child: Arc<Mutex<Option<FfmpegChildHandle>>>,
    writer: Option<JoinHandle<()>>,
    paths: LosslessPaths,
    with_audio: bool,
}

#[derive(Clone)]
struct LosslessPaths {
    final_path: PathBuf,
    video_path: PathBuf,
    audio_path: PathBuf,
    finalizing_path: PathBuf,
}

struct ChildReport {
    status: ExitStatus,
    stderr: String,
}

struct FfmpegChild {
    process: Arc<Mutex<FfmpegProcess>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    stderr_reader: Option<JoinHandle<()>>,
}

struct FfmpegProcess {
    child: Child,
    reaped: bool,
}

#[derive(Clone)]
struct FfmpegChildHandle {
    process: Arc<Mutex<FfmpegProcess>>,
}

impl FfmpegChild {
    fn new(mut child: Child) -> Result<Self, String> {
        let Some(mut child_stderr) = child.stderr.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Could not open ffmpeg stderr".to_string());
        };
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let thread_stderr = stderr.clone();
        let stderr_reader = match thread::Builder::new()
            .name("lossless-ffmpeg-stderr".to_string())
            .spawn(move || {
                let mut chunk = [0_u8; 4096];
                loop {
                    match child_stderr.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(byte_count) => {
                            let mut buffer = match thread_stderr.lock() {
                                Ok(buffer) => buffer,
                                Err(poisoned) => poisoned.into_inner(),
                            };
                            buffer.extend_from_slice(&chunk[..byte_count]);
                        }
                    }
                }
            }) {
            Ok(reader) => reader,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "Could not start the ffmpeg stderr reader thread: {error}"
                ));
            }
        };

        Ok(Self {
            process: Arc::new(Mutex::new(FfmpegProcess {
                child,
                reaped: false,
            })),
            stderr,
            stderr_reader: Some(stderr_reader),
        })
    }

    fn handle(&self) -> FfmpegChildHandle {
        FfmpegChildHandle {
            process: self.process.clone(),
        }
    }

    fn take_stdin(&self) -> Option<std::process::ChildStdin> {
        let mut process = match self.process.lock() {
            Ok(process) => process,
            Err(poisoned) => poisoned.into_inner(),
        };
        process.child.stdin.take()
    }

    fn finish_stderr(&mut self) -> String {
        if let Some(reader) = self.stderr_reader.take() {
            let _ = reader.join();
        }
        self.stderr_snapshot()
    }

    fn stderr_snapshot(&self) -> String {
        let bytes = match self.stderr.lock() {
            Ok(bytes) => bytes,
            Err(poisoned) => poisoned.into_inner(),
        };
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

impl FfmpegChildHandle {
    fn kill(&self) -> std::io::Result<()> {
        let mut process = match self.process.lock() {
            Ok(process) => process,
            Err(poisoned) => poisoned.into_inner(),
        };
        if process.reaped {
            Ok(())
        } else {
            process.child.kill()
        }
    }
}

impl Drop for FfmpegChild {
    fn drop(&mut self) {
        let reaped = {
            let mut process = match self.process.lock() {
                Ok(process) => process,
                Err(poisoned) => poisoned.into_inner(),
            };
            if !process.reaped {
                let _ = process.child.kill();
                let wait_result = process.child.wait();
                process.reaped = wait_result.is_ok();
            }
            process.reaped
        };
        if reaped {
            let _ = self.finish_stderr();
        }
    }
}

impl LosslessShared {
    pub fn new(first_frame: FirstFrameSignal) -> Self {
        Self {
            inner: Arc::new(LosslessSharedInner {
                first_frame,
                frame_received: AtomicBool::new(false),
                latest: Mutex::new(LatestFrame::default()),
                pipeline_error: Mutex::new(None),
                audio_error: Mutex::new(None),
                stop_capture: AtomicBool::new(false),
            }),
        }
    }

    pub fn flags(&self) -> LosslessFlags {
        LosslessFlags {
            shared: self.clone(),
        }
    }

    pub fn record_error(&self, error: String) {
        let mut pipeline_error = match self.inner.pipeline_error.lock() {
            Ok(error) => error,
            Err(poisoned) => poisoned.into_inner(),
        };
        if pipeline_error.is_none() {
            *pipeline_error = Some(error);
        }
    }

    pub fn record_audio_error(&self, error: String) {
        let mut audio_error = match self.inner.audio_error.lock() {
            Ok(error) => error,
            Err(poisoned) => poisoned.into_inner(),
        };
        if audio_error.is_none() {
            *audio_error = Some(error);
        }
    }

    fn take_error(&self) -> Option<String> {
        match self.inner.pipeline_error.lock() {
            Ok(mut error) => error.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        }
    }

    fn take_audio_error(&self) -> Option<String> {
        match self.inner.audio_error.lock() {
            Ok(mut error) => error.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        }
    }

    fn request_capture_stop(&self) {
        self.inner.stop_capture.store(true, Ordering::Release);
    }

    fn take_capture_stop_request(&self) -> bool {
        self.inner.stop_capture.swap(false, Ordering::AcqRel)
    }

    fn first_frame(&self) -> &FirstFrameSignal {
        &self.inner.first_frame
    }

    fn never_received(&self) -> bool {
        !self.inner.frame_received.load(Ordering::Acquire)
    }

    fn copy_latest(&self, sequence: &mut u64, destination: &mut Vec<u8>) -> Option<(u32, u32)> {
        let latest = match self.inner.latest.lock() {
            Ok(latest) => latest,
            Err(poisoned) => poisoned.into_inner(),
        };
        if latest.sequence == 0 {
            return None;
        }
        if latest.sequence != *sequence {
            destination.clear();
            destination.extend_from_slice(&latest.pixels);
            *sequence = latest.sequence;
        }
        Some((latest.width, latest.height))
    }
}

impl GraphicsCaptureApiHandler for LosslessHandler {
    type Flags = LosslessFlags;
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            shared: ctx.flags.shared,
            geometry: None,
            readback: Vec::new(),
            staging: Vec::new(),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if self.shared.take_capture_stop_request() {
            capture_control.stop();
            return Ok(());
        }
        self.shared
            .inner
            .frame_received
            .store(true, Ordering::Release);
        let width = frame.width();
        let height = frame.height();
        if self
            .geometry
            .is_some_and(|geometry| geometry != (width, height))
        {
            // The ffmpeg rawvideo pipe is fixed to the dimensions of the first frame.
            // When the dimensions change, stop normally and complete the recording made so far.
            self.shared.request_capture_stop();
            if self.shared.take_capture_stop_request() {
                capture_control.stop();
            }
            return Ok(());
        }

        let first_frame_at = self.geometry.is_none().then(Instant::now);
        let frame_buffer = match frame.buffer() {
            Ok(buffer) => buffer,
            Err(error) => {
                self.shared
                    .record_error(format!("Could not read the frame back to the CPU: {error}"));
                capture_control.stop();
                return Ok(());
            }
        };
        let pixels = frame_buffer.as_nopadding_buffer(&mut self.readback);
        let expected_bytes = match (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
        {
            Some(expected_bytes) => expected_bytes,
            None => {
                self.shared
                    .record_error("The frame size is too large".to_string());
                capture_control.stop();
                return Ok(());
            }
        };
        if pixels.len() != expected_bytes {
            self.shared.record_error(format!(
                "Invalid BGRA frame size (expected {expected_bytes}, got {})",
                pixels.len()
            ));
            capture_control.stop();
            return Ok(());
        }

        self.staging.clear();
        self.staging.extend_from_slice(pixels);
        {
            let mut latest = match self.shared.inner.latest.lock() {
                Ok(latest) => latest,
                Err(poisoned) => poisoned.into_inner(),
            };
            std::mem::swap(&mut latest.pixels, &mut self.staging);
            latest.width = width;
            latest.height = height;
            latest.sequence = latest.sequence.saturating_add(1);
        }

        if let Some(first_frame_at) = first_frame_at {
            self.geometry = Some((width, height));
            let _ = self.shared.first_frame().set(first_frame_at);
        }

        Ok(())
    }
}

impl LosslessTail {
    pub fn start(
        shared: LosslessShared,
        halt_handle: Arc<AtomicBool>,
        final_path: PathBuf,
        with_audio: bool,
        fps: u32,
    ) -> Result<Self, String> {
        let paths = LosslessPaths::new(final_path)?;
        let writer_stop = Arc::new(AtomicBool::new(false));
        let writer_stop_at = Arc::new(Mutex::new(None));
        let writer_finished = Arc::new(AtomicBool::new(false));
        let writer_child = Arc::new(Mutex::new(None));
        let thread_shared = shared.clone();
        let thread_stop = writer_stop.clone();
        let thread_stop_at = writer_stop_at.clone();
        let thread_finished = writer_finished.clone();
        let thread_child = writer_child.clone();
        let video_path = paths.video_path.clone();
        let writer = thread::Builder::new()
            .name("lossless-ffmpeg-writer".to_string())
            .spawn(move || {
                let _finished = WriterFinishedGuard {
                    finished: thread_finished,
                    shared: thread_shared.clone(),
                    halt_handle: halt_handle.clone(),
                };
                run_writer(
                    thread_shared,
                    thread_stop,
                    thread_stop_at,
                    halt_handle,
                    video_path,
                    thread_child,
                    fps,
                );
            })
            .map_err(|error| {
                format!("Could not start the lossless video writer thread: {error}")
            })?;

        Ok(Self {
            shared,
            writer_stop,
            writer_stop_at,
            writer_finished,
            writer_child,
            writer: Some(writer),
            paths,
            with_audio,
        })
    }

    pub fn audio_path(&self) -> &Path {
        &self.paths.audio_path
    }

    pub fn signal_writer_stop(&self) {
        {
            let mut stop_at = match self.writer_stop_at.lock() {
                Ok(stop_at) => stop_at,
                Err(poisoned) => poisoned.into_inner(),
            };
            stop_at.get_or_insert_with(Instant::now);
        }
        self.writer_stop.store(true, Ordering::Release);
    }

    pub fn writer_finished(&self) -> bool {
        self.writer_finished.load(Ordering::Acquire)
    }

    pub fn stop_writer(&mut self) {
        self.signal_writer_stop();
        let Some(writer) = self.writer.take() else {
            return;
        };
        let deadline = Instant::now() + WRITER_JOIN_TIMEOUT;
        while !self.writer_finished.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        if !self.writer_finished.load(Ordering::Acquire) {
            let child = {
                let child = match self.writer_child.lock() {
                    Ok(child) => child,
                    Err(poisoned) => poisoned.into_inner(),
                };
                child.clone()
            };
            if let Some(child) = child {
                if let Err(error) = child.kill() {
                    eprintln!("Could not terminate ffmpeg, which did not respond to the stop: {error}");
                }
            }
        }
        if writer.join().is_err() {
            self.shared
                .record_error("The lossless video writer thread terminated abnormally".to_string());
        }
    }

    pub fn take_error(&self) -> Option<String> {
        self.shared.take_error()
    }

    pub fn take_audio_error(&self) -> Option<String> {
        self.shared.take_audio_error()
    }

    pub fn never_received(&self) -> bool {
        self.shared.never_received()
    }

    pub fn finalize_output(&self) -> Result<String, String> {
        if self.with_audio {
            if let Err(error) = self.mux_audio() {
                self.discard_claim();
                return Err(error);
            }
            if let Err(error) =
                replace_claimed_file(&self.paths.finalizing_path, &self.paths.final_path)
            {
                self.discard_claim();
                return Err(error);
            }
            remove_temp_nonfatal(&self.paths.video_path);
            remove_temp_nonfatal(&self.paths.audio_path);
        } else if let Err(error) =
            replace_claimed_file(&self.paths.video_path, &self.paths.final_path)
        {
            self.discard_claim();
            return Err(error);
        }

        Ok(self.paths.final_path.to_string_lossy().into_owned())
    }

    pub fn finalize_after_audio_error(&self) -> Result<(String, Option<String>), String> {
        let mux_error = if self.has_usable_audio() {
            match self.mux_audio() {
                Ok(()) => {
                    replace_claimed_file(&self.paths.finalizing_path, &self.paths.final_path)?;
                    remove_temp_nonfatal(&self.paths.video_path);
                    remove_temp_nonfatal(&self.paths.audio_path);
                    return Ok((
                        self.paths.final_path.to_string_lossy().into_owned(),
                        None,
                    ));
                }
                Err(error) => Some(error),
            }
        } else {
            None
        };

        replace_claimed_file(&self.paths.video_path, &self.paths.final_path)?;
        remove_temp_nonfatal(&self.paths.audio_path);
        remove_temp_nonfatal(&self.paths.finalizing_path);
        Ok((
            self.paths.final_path.to_string_lossy().into_owned(),
            mux_error,
        ))
    }

    pub fn discard_claim(&self) {
        let _ = fs::remove_file(&self.paths.final_path);
    }

    pub fn cleanup_all(&self) {
        let _ = fs::remove_file(&self.paths.final_path);
        let _ = fs::remove_file(&self.paths.video_path);
        let _ = fs::remove_file(&self.paths.audio_path);
        let _ = fs::remove_file(&self.paths.finalizing_path);
    }

    pub fn temp_paths(&self) -> String {
        if self.with_audio {
            format!(
                "{} / {} / {}",
                self.paths.video_path.display(),
                self.paths.audio_path.display(),
                self.paths.finalizing_path.display()
            )
        } else {
            self.paths.video_path.display().to_string()
        }
    }

    fn mux_audio(&self) -> Result<(), String> {
        let ffmpeg = ffmpeg_path()?;
        let mut command = Command::new(ffmpeg);
        command
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(&self.paths.video_path)
            .arg("-i")
            .arg(&self.paths.audio_path)
            .args([
                "-map", "0:v", "-map", "1:a", "-c:v", "copy", "-c:a", "flac", "-y",
            ])
            .arg(&self.paths.finalizing_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        hide_console(&mut command);
        let child = command
            .spawn()
            .map_err(|error| format!("Could not start the audio FLAC mux: {error}"))?;
        let mut child = FfmpegChild::new(child)?;
        let report = wait_for_child_blocking(&mut child, "audio FLAC mux")?;
        if report.status.success() {
            Ok(())
        } else {
            Err(format!(
                "The audio FLAC mux failed ({}): {}",
                report.status,
                stderr_message(&report.stderr)
            ))
        }
    }

    fn has_usable_audio(&self) -> bool {
        let Ok(mut file) = fs::File::open(&self.paths.audio_path) else {
            return false;
        };
        let Ok(metadata) = file.metadata() else {
            return false;
        };
        if metadata.len() <= 44 {
            return false;
        }
        let mut header = [0_u8; 44];
        if file.read_exact(&mut header).is_err() {
            return false;
        }
        let data_bytes = u32::from_le_bytes([header[40], header[41], header[42], header[43]]);
        header[0..4] == *b"RIFF"
            && header[8..12] == *b"WAVE"
            && header[12..16] == *b"fmt "
            && header[36..40] == *b"data"
            && data_bytes > 0
            && u64::from(data_bytes) <= metadata.len().saturating_sub(44)
    }
}

impl Drop for LosslessTail {
    fn drop(&mut self) {
        self.stop_writer();
    }
}

impl LosslessPaths {
    fn new(final_path: PathBuf) -> Result<Self, String> {
        let filename = final_path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| "Invalid output file name".to_string())?;
        let parent = final_path
            .parent()
            .ok_or_else(|| "Invalid save folder".to_string())?;
        Ok(Self {
            video_path: parent.join(format!("{filename}.video.tmp.mkv")),
            audio_path: parent.join(format!("{filename}.audio.tmp.wav")),
            finalizing_path: parent.join(format!("{filename}.finalizing.tmp.mkv")),
            final_path,
        })
    }
}

// Paths of the temporary files placed next to the output file (video, audio, muxing).
// Ones kept by a failed recording may be the only copy of that recording.
pub fn temp_paths_for(final_path: &Path) -> Result<[PathBuf; 3], String> {
    let paths = LosslessPaths::new(final_path.to_path_buf())?;
    Ok([paths.video_path, paths.audio_path, paths.finalizing_path])
}

fn run_writer(
    shared: LosslessShared,
    stop: Arc<AtomicBool>,
    shared_stop_at: Arc<Mutex<Option<Instant>>>,
    halt_handle: Arc<AtomicBool>,
    video_path: PathBuf,
    writer_child: Arc<Mutex<Option<FfmpegChildHandle>>>,
    fps: u32,
) {
    let t0 = loop {
        if let Some(first_frame) = shared.first_frame().get() {
            break *first_frame;
        }
        if stop.load(Ordering::Acquire) {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    };

    let mut sequence = 0;
    let mut frame = Vec::new();
    let (width, height) = loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        if let Some(geometry) = shared.copy_latest(&mut sequence, &mut frame) {
            break geometry;
        }
        thread::sleep(Duration::from_millis(1));
    };
    if width == 0 || height == 0 {
        report_writer_error(
            &shared,
            &halt_handle,
            format!("Invalid frame dimensions: {width}x{height}"),
        );
        return;
    }

    let mut child = match spawn_video_encoder(width, height, &video_path, fps) {
        Ok(child) => child,
        Err(error) => {
            report_writer_error(&shared, &halt_handle, error);
            return;
        }
    };
    let _child_registration = WriterChildRegistration::new(writer_child, child.handle());
    let mut stdin = match child.take_stdin() {
        Some(stdin) => stdin,
        None => {
            let _ = child.handle().kill();
            let _ = wait_for_child_timeout(&mut child, "lossless video encode");
            report_writer_error(
                &shared,
                &halt_handle,
                "Could not open ffmpeg stdin".to_string(),
            );
            return;
        }
    };

    let mut frame_index = 0_u64;
    let mut stop_at = None;
    let mut stop_catch_up_frames = 0_u32;
    let mut write_error = None;
    loop {
        if stop_at.is_none() && stop.load(Ordering::Acquire) {
            stop_at = writer_stop_instant(&shared_stop_at);
        }
        let elapsed_nanos = frame_index
            .saturating_mul(1_000_000_000)
            .checked_div(u64::from(fps))
            .unwrap_or(u64::MAX);
        let deadline = t0
            .checked_add(Duration::from_nanos(elapsed_nanos))
            .unwrap_or_else(Instant::now);
        if stop_at.is_some_and(|stop_at| deadline > stop_at) {
            break;
        }
        if stop_at.is_some() && stop_catch_up_frames >= MAX_STOP_CATCH_UP_FRAMES {
            eprintln!(
                "Late frames at stop exceeded {MAX_STOP_CATCH_UP_FRAMES}, so the video ends early"
            );
            break;
        }
        if let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            thread::sleep(remaining);
        }
        if stop_at.is_none() && stop.load(Ordering::Acquire) {
            stop_at = writer_stop_instant(&shared_stop_at);
            if stop_at.is_some_and(|stop_at| deadline > stop_at) {
                break;
            }
        }

        let _ = shared.copy_latest(&mut sequence, &mut frame);
        if let Err(error) = stdin.write_all(&frame) {
            write_error = Some(format!(
                "Could not send rawvideo to ffmpeg: {error}"
            ));
            shared.request_capture_stop();
            halt_handle.store(true, Ordering::Release);
            break;
        }
        frame_index = frame_index.saturating_add(1);
        if stop_at.is_some() {
            stop_catch_up_frames = stop_catch_up_frames.saturating_add(1);
        }
    }

    drop(stdin);
    let process_result = wait_for_child_timeout(&mut child, "lossless video encode");
    let process_error = match process_result {
        Ok(report) if report.status.success() => None,
        Ok(report) => Some(format!(
            "The lossless video encode failed ({}): {}",
            report.status,
            stderr_message(&report.stderr)
        )),
        Err(error) => Some(error),
    };
    let error = match (write_error, process_error) {
        (Some(write_error), Some(process_error)) => {
            Some(format!("{write_error} / {process_error}"))
        }
        (Some(error), None) | (None, Some(error)) => Some(error),
        (None, None) => None,
    };
    if let Some(error) = error {
        report_writer_error(&shared, &halt_handle, error);
    }
}

fn writer_stop_instant(stop_at: &Arc<Mutex<Option<Instant>>>) -> Option<Instant> {
    let stop_at = match stop_at.lock() {
        Ok(stop_at) => stop_at,
        Err(poisoned) => poisoned.into_inner(),
    };
    *stop_at
}

struct WriterFinishedGuard {
    finished: Arc<AtomicBool>,
    shared: LosslessShared,
    halt_handle: Arc<AtomicBool>,
}

impl Drop for WriterFinishedGuard {
    fn drop(&mut self) {
        if thread::panicking() {
            report_writer_error(
                &self.shared,
                &self.halt_handle,
                "The lossless video writer thread terminated abnormally".to_string(),
            );
        }
        self.finished.store(true, Ordering::Release);
    }
}

struct WriterChildRegistration {
    slot: Arc<Mutex<Option<FfmpegChildHandle>>>,
}

impl WriterChildRegistration {
    fn new(
        slot: Arc<Mutex<Option<FfmpegChildHandle>>>,
        child: FfmpegChildHandle,
    ) -> Self {
        {
            let mut registered = match slot.lock() {
                Ok(registered) => registered,
                Err(poisoned) => poisoned.into_inner(),
            };
            *registered = Some(child);
        }
        Self { slot }
    }
}

impl Drop for WriterChildRegistration {
    fn drop(&mut self) {
        let mut registered = match self.slot.lock() {
            Ok(registered) => registered,
            Err(poisoned) => poisoned.into_inner(),
        };
        *registered = None;
    }
}

fn report_writer_error(
    shared: &LosslessShared,
    halt_handle: &Arc<AtomicBool>,
    error: String,
) {
    shared.record_error(error);
    shared.request_capture_stop();
    halt_handle.store(true, Ordering::Release);
}

fn spawn_video_encoder(
    width: u32,
    height: u32,
    output: &Path,
    fps: u32,
) -> Result<FfmpegChild, String> {
    let ffmpeg = ffmpeg_path()?;
    let mut command = Command::new(ffmpeg);
    command
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgra",
            "-video_size",
        ])
        .arg(format!("{width}x{height}"))
        .arg("-framerate")
        .arg(fps.to_string())
        .args(["-i", "pipe:", "-pix_fmt", "gbrp", "-c:v", "utvideo", "-y"])
        .arg(output)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    hide_console(&mut command);
    let child = command
        .spawn()
        .map_err(|error| format!("Could not start ffmpeg for lossless video: {error}"))?;
    FfmpegChild::new(child)
}

fn ffmpeg_path() -> Result<PathBuf, String> {
    if let Ok(executable) = env::current_exe() {
        if let Some(parent) = executable.parent() {
            let bundled = parent.join("ffmpeg.exe");
            if bundled.is_file() {
                return Ok(bundled);
            }
        }
    }

    let development = PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/binaries/ffmpeg-x86_64-pc-windows-msvc.exe"
    ));
    if development.is_file() {
        Ok(development)
    } else {
        Err(
            "ffmpeg.exe not found. Place it in the same folder as the app or src-tauri/binaries/"
                .to_string(),
        )
    }
}

fn wait_for_child_timeout(
    process: &mut FfmpegChild,
    operation: &str,
) -> Result<ChildReport, String> {
    let deadline = Instant::now() + FFMPEG_WAIT_TIMEOUT;
    loop {
        let wait_result = {
            let mut child = match process.process.lock() {
                Ok(child) => child,
                Err(poisoned) => poisoned.into_inner(),
            };
            match child.child.try_wait() {
                Ok(Some(status)) => {
                    child.reaped = true;
                    Ok(Some(status))
                }
                result => result,
            }
        };
        match wait_result {
            Ok(Some(status)) => {
                return Ok(ChildReport {
                    status,
                    stderr: process.finish_stderr(),
                });
            }
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(25));
            }
            Ok(None) => {
                let (kill_error, wait_result, reaped) = {
                    let mut child = match process.process.lock() {
                        Ok(child) => child,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    let kill_error = child.child.kill().err();
                    let wait_result = child.child.wait();
                    if wait_result.is_ok() {
                        child.reaped = true;
                    }
                    (kill_error, wait_result, child.reaped)
                };
                let stderr = if reaped {
                    process.finish_stderr()
                } else {
                    process.stderr_snapshot()
                };
                return Err(match (kill_error, wait_result) {
                    (None, Ok(_)) => format!(
                        "The {operation} timed out, so ffmpeg was terminated: {}",
                        stderr_message(&stderr)
                    ),
                    (kill_error, wait_result) => format!(
                        "The {operation} timed out, and terminating ffmpeg also failed (kill: {kill_error:?}, wait: {wait_result:?}): {}",
                        stderr_message(&stderr)
                    ),
                });
            }
            Err(error) => {
                let reaped = {
                    let mut child = match process.process.lock() {
                        Ok(child) => child,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    let _ = child.child.kill();
                    let wait_result = child.child.wait();
                    child.reaped = wait_result.is_ok();
                    child.reaped
                };
                let stderr = if reaped {
                    process.finish_stderr()
                } else {
                    process.stderr_snapshot()
                };
                return Err(format!(
                    "Could not get the exit status of the {operation}: {error}: {}",
                    stderr_message(&stderr)
                ));
            }
        }
    }
}

fn wait_for_child_blocking(
    process: &mut FfmpegChild,
    operation: &str,
) -> Result<ChildReport, String> {
    let wait_result = {
        let mut child = match process.process.lock() {
            Ok(child) => child,
            Err(poisoned) => poisoned.into_inner(),
        };
        let wait_result = child.child.wait();
        if wait_result.is_ok() {
            child.reaped = true;
        }
        wait_result
    };
    match wait_result {
        Ok(status) => Ok(ChildReport {
            status,
            stderr: process.finish_stderr(),
        }),
        Err(error) => {
            let reaped = {
                let mut child = match process.process.lock() {
                    Ok(child) => child,
                    Err(poisoned) => poisoned.into_inner(),
                };
                let _ = child.child.kill();
                let wait_result = child.child.wait();
                child.reaped = wait_result.is_ok();
                child.reaped
            };
            let stderr = if reaped {
                process.finish_stderr()
            } else {
                process.stderr_snapshot()
            };
            Err(format!(
                "Could not get the exit status of the {operation}: {error}: {}",
                stderr_message(&stderr)
            ))
        }
    }
}

fn stderr_message(stderr: &str) -> String {
    let excerpt: String = stderr.trim().chars().take(STDERR_LIMIT).collect();
    if excerpt.is_empty() {
        "ffmpeg stderr is empty".to_string()
    } else {
        excerpt
    }
}

fn replace_claimed_file(source: &Path, destination: &Path) -> Result<(), String> {
    fs::rename(source, destination)
        .map_err(|error| format!("Could not move the finished recording to the output path: {error}"))
}

fn remove_temp_nonfatal(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => eprintln!(
            "Could not delete the temporary file ({}): {error}",
            path.display()
        ),
    }
}

fn hide_console(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
}
