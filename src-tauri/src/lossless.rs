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
use crate::recording::{pack_bgra_rows, read_back, readback_size, CaptureRegion, OutputClaim};
use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;

const FFMPEG_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const WRITER_JOIN_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_STOP_CATCH_UP_FRAMES: u32 = 300;
// If the writer lag at stop reaches this, the recording is still completed and the user is told.
const WRITER_LAG_NOTE_THRESHOLD: Duration = Duration::from_secs(2);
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
    // A writer problem that does not stop the recording. Unlike pipeline_error, the video is saved.
    writer_note: Mutex<Option<String>>,
    stop_capture: AtomicBool,
    writer_stop: AtomicBool,
    writer_stop_at: Mutex<Option<Instant>>,
    audio_stop: Arc<AtomicBool>,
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
    region: Option<CaptureRegion>,
}

pub struct LosslessHandler {
    shared: LosslessShared,
    region: Option<CaptureRegion>,
    // Dimensions of the first frame (the whole frame before cropping, even with a region).
    geometry: Option<(u32, u32)>,
    staging: Vec<u8>,
}

pub struct LosslessTail {
    shared: LosslessShared,
    writer_finished: Arc<AtomicBool>,
    writer_child: Arc<Mutex<Option<FfmpegChildHandle>>>,
    writer: Option<JoinHandle<()>>,
    paths: LosslessPaths,
    reservation: Option<fs::File>,
    with_audio: bool,
}

// A recording placed at the output path.
pub struct SavedOutput {
    pub path: String,
    // Audio may be absent or only partly muxed. Keep the recovery path in either case.
    pub unmuxed_audio: Option<UnmuxedAudio>,
}

enum WavPayload {
    Complete,
    Prefix,
}

pub enum UnmuxedAudio {
    Kept { error: String, wav_path: String },
    Unverified { wav_path: String },
}

// When the recording could not be placed at the output path and temporary files were kept. paths lists them.
pub struct KeptTemps {
    pub error: String,
    pub paths: String,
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
                writer_note: Mutex::new(None),
                stop_capture: AtomicBool::new(false),
                writer_stop: AtomicBool::new(false),
                writer_stop_at: Mutex::new(None),
                audio_stop: Arc::new(AtomicBool::new(false)),
            }),
        }
    }

    // region is set only when recording part of a monitor.
    pub(crate) fn flags(&self, region: Option<CaptureRegion>) -> LosslessFlags {
        LosslessFlags {
            shared: self.clone(),
            region,
        }
    }

    pub fn record_error(&self, error: String) {
        {
            let mut pipeline_error = match self.inner.pipeline_error.lock() {
                Ok(error) => error,
                Err(poisoned) => poisoned.into_inner(),
            };
            if pipeline_error.is_none() {
                *pipeline_error = Some(error);
            }
        }
        self.request_capture_stop();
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

    fn record_writer_note(&self, note: String) {
        let mut writer_note = match self.inner.writer_note.lock() {
            Ok(note) => note,
            Err(poisoned) => poisoned.into_inner(),
        };
        *writer_note = Some(note);
    }

    fn take_writer_note(&self) -> Option<String> {
        match self.inner.writer_note.lock() {
            Ok(mut note) => note.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        }
    }

    fn request_capture_stop(&self) {
        self.signal_downstream_stop();
        self.inner.stop_capture.store(true, Ordering::Release);
    }

    fn signal_downstream_stop(&self) {
        {
            let mut stop_at = match self.inner.writer_stop_at.lock() {
                Ok(stop_at) => stop_at,
                Err(poisoned) => poisoned.into_inner(),
            };
            stop_at.get_or_insert_with(Instant::now);
        }
        // Publish the stop time first. Keep the audio stop flag separate so that even when a manual
        // stop halts only the audio first, the video stop time is not lost.
        self.inner.writer_stop.store(true, Ordering::Release);
        self.inner.audio_stop.store(true, Ordering::Release);
    }

    fn writer_stop_instant(&self) -> Option<Instant> {
        let stop_at = match self.inner.writer_stop_at.lock() {
            Ok(stop_at) => stop_at,
            Err(poisoned) => poisoned.into_inner(),
        };
        *stop_at
    }

    pub fn audio_stop_handle(&self) -> Arc<AtomicBool> {
        self.inner.audio_stop.clone()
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

impl LosslessHandler {
    fn stop_for_geometry_change(&self, width: u32, height: u32) -> bool {
        if self.geometry.is_some_and(|geometry| geometry != (width, height)) {
            // The ffmpeg rawvideo pipe is fixed to the dimensions of the first frame.
            // When the dimensions change, stop normally and complete the recording made so far.
            self.shared.request_capture_stop();
            true
        } else {
            false
        }
    }
}

impl GraphicsCaptureApiHandler for LosslessHandler {
    type Flags = LosslessFlags;
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            shared: ctx.flags.shared,
            region: ctx.flags.region,
            geometry: None,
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
        if self.stop_for_geometry_change(width, height) {
            if self.shared.take_capture_stop_request() {
                capture_control.stop();
            }
            return Ok(());
        }

        // If the region does not fit the frame, stop without publishing even the first frame.
        let (output_width, output_height) = match readback_size(self.region, width, height) {
            Ok(size) => size,
            Err(error) => {
                self.shared.record_error(error);
                capture_control.stop();
                return Ok(());
            }
        };

        let first_frame_at = self.geometry.is_none().then(Instant::now);
        let mut frame_buffer = match read_back(frame, self.region) {
            Ok(buffer) => buffer,
            Err(error) => {
                self.shared
                    .record_error(format!("Could not read the frame back to the CPU: {error}"));
                capture_control.stop();
                return Ok(());
            }
        };
        let row_pitch = frame_buffer.row_pitch() as usize;
        if let Err(error) = pack_bgra_rows(
            frame_buffer.as_raw_buffer(), row_pitch, (output_width, output_height),
            (output_width, output_height), false, &mut self.staging,
        ) {
            self.shared.record_error(error);
            capture_control.stop();
            return Ok(());
        }
        {
            let mut latest = match self.shared.inner.latest.lock() {
                Ok(latest) => latest,
                Err(poisoned) => poisoned.into_inner(),
            };
            std::mem::swap(&mut latest.pixels, &mut self.staging);
            latest.width = output_width;
            latest.height = output_height;
            latest.sequence = latest.sequence.saturating_add(1);
        }

        if let Some(first_frame_at) = first_frame_at {
            self.geometry = Some((width, height));
            let _ = self.shared.first_frame().set(first_frame_at);
        }

        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.shared.signal_downstream_stop();
        Ok(())
    }
}

impl LosslessTail {
    pub fn start(
        shared: LosslessShared,
        halt_handle: Arc<AtomicBool>,
        claim: OutputClaim,
        with_audio: bool,
        fps: u32,
    ) -> Result<Self, String> {
        let paths = LosslessPaths::new(claim.path)?;
        let writer_finished = Arc::new(AtomicBool::new(false));
        let writer_child = Arc::new(Mutex::new(None));
        let thread_shared = shared.clone();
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
            writer_finished,
            writer_child,
            writer: Some(writer),
            paths,
            reservation: Some(claim.file),
            with_audio,
        })
    }

    pub fn audio_path(&self) -> &Path {
        &self.paths.audio_path
    }

    pub fn signal_writer_stop(&self) {
        self.shared.signal_downstream_stop();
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

    // The note for when writing did not keep up with the recording. Read it after stop_writer.
    pub fn take_writer_note(&self) -> Option<String> {
        self.shared.take_writer_note()
    }

    pub fn never_received(&self) -> bool {
        self.shared.never_received()
    }

    // Closing the handle only releases our own empty reservation. A new
    // destination created in the meantime must survive the move.
    fn publish(&mut self, muxed: bool) -> Result<(), KeptTemps> {
        self.reservation.take();
        let source = if muxed { &self.paths.finalizing_path } else { &self.paths.video_path };
        move_without_overwrite(source, &self.paths.final_path).map_err(|error| KeptTemps {
            error,
            paths: self.temp_paths(muxed),
        })
    }

    pub fn finalize_output(&mut self) -> Result<SavedOutput, KeptTemps> {
        if self.with_audio {
            return self.publish_with_audio(WavPayload::Complete);
        }
        self.publish(false)?;
        Ok(self.saved(None))
    }

    pub fn finalize_after_audio_error(&mut self) -> Result<SavedOutput, KeptTemps> {
        if let Some(payload) = self.muxable_audio() {
            return self.publish_with_audio(payload);
        }

        self.publish(false)?;
        let path = &self.paths.audio_path;
        Ok(self.saved(recover_wav(path, fs::metadata(path).map(|metadata| metadata.len()))))
    }

    fn publish_with_audio(&mut self, payload: WavPayload) -> Result<SavedOutput, KeptTemps> {
        if let Err(error) = self.mux_audio() {
            return self.save_video_keeping_wav(error);
        }
        self.publish(true)?;
        remove_temp_nonfatal(&self.paths.video_path);
        // FFmpeg can successfully mux just the length declared by a partially
        // written header. The WAV is still the only copy of the remaining PCM.
        if matches!(payload, WavPayload::Prefix) {
            return Ok(self.saved(Some(UnmuxedAudio::Kept {
                error: "Only part of the WAV audio was muxed".to_string(),
                wav_path: self.paths.audio_path.display().to_string(),
            })));
        }
        remove_temp_nonfatal(&self.paths.audio_path);
        Ok(self.saved(None))
    }

    // If the audio could not be muxed (e.g. free space ran out while writing the muxed copy),
    // delete the partially muxed file, move the finished video to the output path, keep the recorded WAV.
    // If the video cannot be moved either, delete the output reservation and keep the video and WAV temporary files.
    fn save_video_keeping_wav(&mut self, mux_error: String) -> Result<SavedOutput, KeptTemps> {
        remove_temp_nonfatal(&self.paths.finalizing_path);
        if let Err(mut kept) = self.publish(false) {
            kept.error = format!("{mux_error} / {}", kept.error);
            return Err(kept);
        }
        Ok(self.saved(Some(UnmuxedAudio::Kept {
            error: mux_error,
            wav_path: self.paths.audio_path.display().to_string(),
        })))
    }

    fn saved(&self, unmuxed_audio: Option<UnmuxedAudio>) -> SavedOutput {
        SavedOutput {
            path: self.paths.final_path.to_string_lossy().into_owned(),
            unmuxed_audio,
        }
    }

    // Muxing has not begun. In particular, a failed create_new must never
    // cause us to delete the WAV that prevented this recording from starting.
    pub fn cleanup_failed_start(&self, wav_created: bool) {
        if self.shared.first_frame().get().is_some() {
            remove_temp_nonfatal(&self.paths.video_path);
        }
        if wav_created {
            remove_temp_nonfatal(&self.paths.audio_path);
        }
    }

    pub fn temp_paths(&self, muxed: bool) -> String {
        if muxed {
            format!(
                "{} / {} / {}",
                self.paths.video_path.display(),
                self.paths.audio_path.display(),
                self.paths.finalizing_path.display()
            )
        } else if self.with_audio {
            format!("{} / {}", self.paths.video_path.display(), self.paths.audio_path.display())
        } else {
            self.paths.video_path.display().to_string()
        }
    }

    fn mux_audio(&self) -> Result<(), String> {
        let ffmpeg = ffmpeg_path()?;
        let mut command = Command::new(ffmpeg);
        command
            // Fix the input formats so that a temporary file is never read as another format
            // guessed from its content. Even if the temporary files are swapped out because the
            // output path is on a shared folder or the like, only Matroska and WAV are parsed.
            .args(["-hide_banner", "-loglevel", "error", "-f", "matroska", "-i"])
            .arg(&self.paths.video_path)
            .args(["-f", "wav", "-i"])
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

    fn muxable_audio(&self) -> Option<WavPayload> {
        let mut file = fs::File::open(&self.paths.audio_path).ok()?;
        let mut header = [0_u8; 44];
        file.read_exact(&mut header).ok()?;
        if header[0..4] != *b"RIFF"
            || header[8..12] != *b"WAVE"
            || header[12..16] != *b"fmt "
            || header[36..40] != *b"data"
        {
            return None;
        }
        // PcmWavFile writes a fixed header followed by PCM, with no trailing chunks.
        let available = file.metadata().ok()?.len().checked_sub(header.len() as u64)?;
        let declared = u32::from_le_bytes([header[40], header[41], header[42], header[43]]);
        match u64::from(declared) {
            0 => None,
            n if n == available => Some(WavPayload::Complete),
            n if n < available => Some(WavPayload::Prefix),
            _ => None,
        }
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
    halt_handle: Arc<AtomicBool>,
    video_path: PathBuf,
    writer_child: Arc<Mutex<Option<FfmpegChildHandle>>>,
    fps: u32,
) {
    let t0 = loop {
        if let Some(first_frame) = shared.first_frame().get() {
            break *first_frame;
        }
        if shared.inner.writer_stop.load(Ordering::Acquire) {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    };

    let mut sequence = 0;
    let mut frame = Vec::new();
    let (width, height) = loop {
        if let Some(geometry) = shared.copy_latest(&mut sequence, &mut frame) {
            break geometry;
        }
        if shared.inner.writer_stop.load(Ordering::Acquire) {
            return;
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
    // How far the next frame to write was behind the stop time when the stop was first seen.
    // Lag that was made up along the way, such as the lag from waiting for ffmpeg to start, is not included.
    let mut backlog_at_stop = None;
    // The length of the tail that could not be written when catching up at stop was cut off.
    let mut uncovered_tail = None;
    let mut write_error = None;
    loop {
        if stop_at.is_none() && shared.inner.writer_stop.load(Ordering::Acquire) {
            stop_at = shared.writer_stop_instant();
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
        if let Some(stop_at) = stop_at {
            if stop_catch_up_frames >= MAX_STOP_CATCH_UP_FRAMES {
                uncovered_tail = Some(stop_at.saturating_duration_since(deadline));
                break;
            }
        }
        if let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            thread::sleep(remaining);
        }
        if stop_at.is_none() && shared.inner.writer_stop.load(Ordering::Acquire) {
            stop_at = shared.writer_stop_instant();
            if stop_at.is_some_and(|stop_at| deadline > stop_at) {
                break;
            }
        }
        if let Some(stop_at) = stop_at {
            backlog_at_stop.get_or_insert_with(|| stop_at.saturating_duration_since(deadline));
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
    if let Some(note) = writer_lag_note(backlog_at_stop.unwrap_or_default(), uncovered_tail) {
        shared.record_writer_note(note);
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

// If the stop comes while ffmpeg is behind, late frames carry later screen content, and the tail
// not caught up at stop is not saved. Either way, finish the recording and report it as video/audio misalignment.
fn writer_lag_note(backlog_at_stop: Duration, uncovered_tail: Option<Duration>) -> Option<String> {
    if uncovered_tail.is_none() && backlog_at_stop < WRITER_LAG_NOTE_THRESHOLD {
        return None;
    }
    let tail = match uncovered_tail {
        Some(tail) => format!(", and the last {:.1} seconds were not saved", tail.as_secs_f64()),
        None => String::new(),
    };
    Some(format!(
        "Lossless encoding could not keep up with the recording ({:.1} seconds behind at stop{tail}). Video and audio may be out of sync",
        backlog_at_stop.as_secs_f64()
    ))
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

    // Only debug builds (development and tests) use the ffmpeg in the dev machine repository.
    // A release build that kept this path could launch another executable placed at that path on
    // the machines it ships to (standard users can also create folders directly under C:\).
    #[cfg(debug_assertions)]
    {
        let development = PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/binaries/ffmpeg-x86_64-pc-windows-msvc.exe"
        ));
        if development.is_file() {
            return Ok(development);
        }
    }
    let place = if cfg!(debug_assertions) {
        "the same folder as the app or src-tauri/binaries/"
    } else {
        "the same folder as the app"
    };
    Err(format!("ffmpeg.exe not found. Place it in {place}"))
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

fn move_without_overwrite(source: &Path, destination: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let source = wide(source);
    let destination = wide(destination);
    // SAFETY: Both paths were used to create files and are NUL-terminated
    // here. No MOVEFILE_REPLACE_EXISTING, unlike std::fs::rename on Windows.
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), 0) } == 0 {
        return Err(format!(
            "Could not move the finished recording to the output path: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

// An unfinished 44-byte header can still be followed by recoverable PCM.
// A failed size query (e.g. on a share) is never evidence that the WAV is empty.
fn recover_wav(path: &Path, size: std::io::Result<u64>) -> Option<UnmuxedAudio> {
    match size {
        Ok(0..=44) => {
            remove_temp_nonfatal(path);
            None
        }
        Ok(_) => Some(UnmuxedAudio::Kept {
            error: "Could not finalize the audio WAV, so the audio was not muxed".to_string(),
            wav_path: path.display().to_string(),
        }),
        Err(_) => Some(UnmuxedAudio::Unverified { wav_path: path.display().to_string() }),
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock should be after the Unix epoch")
                .as_nanos();
            let path = env::temp_dir().join(format!(
                "pxlspool-natural-stop-{}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("test directory should be created");
            Self(path)
        }

        fn output(&self) -> OutputClaim {
            crate::recording::claim_output_file(crate::settings::Codec::Lossless, &self.0.join("demo.mkv"))
                .expect("output claim should be created")
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn handler(shared: LosslessShared) -> LosslessHandler {
        LosslessHandler {
            shared,
            region: None,
            geometry: None,
            staging: Vec::new(),
        }
    }

    fn publish_test_frame(shared: &LosslessShared, started_at: Instant) -> Vec<u8> {
        let colors = [
            [0_u8, 0, 255, 255],
            [0, 255, 0, 255],
            [255, 0, 0, 255],
            [17, 93, 211, 255],
        ];
        let pixels: Vec<u8> = (0..16 * 16)
            .flat_map(|index| colors[index % colors.len()])
            .collect();
        let rgb = pixels
            .as_chunks::<4>().0.iter()
            .flat_map(|pixel| [pixel[2], pixel[1], pixel[0]])
            .collect();
        *shared.inner.latest.lock().unwrap() = LatestFrame {
            width: 16,
            height: 16,
            sequence: 1,
            pixels,
        };
        shared.inner.frame_received.store(true, Ordering::Release);
        shared.first_frame().set(started_at).unwrap();
        rgb
    }

    fn wait_for_writer(tail: &LosslessTail) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !tail.writer_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        tail.writer_finished()
    }

    fn decode_rgb_and_timestamps(path: &Path) -> (Vec<u8>, Vec<f64>) {
        let mut command = Command::new(ffmpeg_path().expect("bundled ffmpeg should exist"));
        command
            .args(["-hide_banner", "-i"])
            .arg(path)
            .args([
                "-map", "0:v:0", "-vf", "showinfo", "-fps_mode", "passthrough",
                "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1",
            ])
            .stdin(Stdio::null());
        hide_console(&mut command);
        let decoded = command.output().expect("test video should be decoded");
        let stderr = String::from_utf8_lossy(&decoded.stderr);
        assert!(decoded.status.success(), "{stderr}");
        let timestamps = stderr
            .lines()
            .filter_map(|line| line.split_once("pts_time:"))
            .map(|(_, value)| {
                value.split_whitespace().next().unwrap().parse().unwrap()
            })
            .collect();
        (decoded.stdout, timestamps)
    }

    #[test]
    fn a_failed_start_leaves_uncreated_temporary_paths_alone() {
        let directory = TestDirectory::new();
        let mut tail = LosslessTail::start(
            LosslessShared::new(Arc::new(OnceLock::new())),
            Arc::new(AtomicBool::new(false)),
            directory.output(),
            true,
            30,
        ).unwrap();
        tail.stop_writer();
        // Another writer created these after the initial reservation. No frame
        // was sent, the WAV could not be created and muxing never started.
        let paths = [&tail.paths.video_path, &tail.paths.audio_path, &tail.paths.finalizing_path];
        for path in paths {
            fs::write(path, b"unrelated").unwrap();
        }
        assert!(!tail.temp_paths(false).contains("finalizing"));
        tail.cleanup_failed_start(false);
        for path in paths {
            assert_eq!(fs::read(path).unwrap(), b"unrelated");
        }
        tail.cleanup_failed_start(true);
        assert!(!tail.paths.audio_path.exists());
        assert_eq!(fs::read(&tail.paths.finalizing_path).unwrap(), b"unrelated");
    }

    #[test]
    fn audio_error_keeps_the_original_wav_when_only_a_prefix_can_be_muxed() {
        use crate::audio::{AudioSinkResult, PcmWavFile};

        for declared in [1920_u32, 9600, 9604] {
            let directory = TestDirectory::new();
            let shared = LosslessShared::new(Arc::new(OnceLock::new()));
            publish_test_frame(&shared, Instant::now() - Duration::from_millis(150));
            handler(shared.clone()).on_closed().unwrap();
            let mut tail = LosslessTail::start(
                shared, Arc::new(AtomicBool::new(false)), directory.output(), true, 30,
            ).unwrap();
            tail.stop_writer();
            assert!(tail.take_error().is_none());
            let video = decode_rgb_and_timestamps(&tail.paths.video_path);
            let path = tail.paths.audio_path.clone();
            let (wav, sink) = PcmWavFile::create(&path, Arc::new(|_| {})).unwrap();
            assert!(sink(&[1; 9600]) == AudioSinkResult::Sent);
            drop(sink);
            wav.finalize().unwrap();
            let mut bytes = fs::read(&path).unwrap();
            bytes[40..44].copy_from_slice(&declared.to_le_bytes());
            fs::write(&path, &bytes).unwrap();

            let Ok(saved) = tail.finalize_after_audio_error() else { panic!("failed to publish video") };
            assert_eq!(decode_rgb_and_timestamps(&tail.paths.final_path), video);
            if declared == 9600 {
                assert!(saved.unmuxed_audio.is_none());
                assert!(!path.exists());
            } else {
                assert!(matches!(saved.unmuxed_audio,
                    Some(UnmuxedAudio::Kept { wav_path, .. }) if Path::new(&wav_path) == path
                ), "missing WAV recovery path for {declared} declared bytes");
                assert_eq!(fs::read(&path).unwrap(), bytes);
            }
            let audio = Command::new(ffmpeg_path().unwrap())
                .args(["-nostdin", "-v", "error", "-xerror", "-i"])
                .arg(&tail.paths.final_path)
                .args(["-map", "0:a:0", "-c:a", "pcm_s16le", "-f", "s16le", "pipe:1"])
                .output().unwrap();
            if declared <= 9600 {
                assert!(audio.status.success(), "{}", String::from_utf8_lossy(&audio.stderr));
                assert_eq!(audio.stdout, &bytes[44..44 + declared as usize]);
            } else {
                assert!(!audio.status.success());
            }
        }
    }

    #[test]
    fn wav_recovery_deletes_only_a_confirmed_empty_recording() {
        use std::io::ErrorKind;
        let directory = TestDirectory::new();
        let path = directory.0.join("audio.tmp.wav");
        for length in [0, 44, 45] {
            fs::write(&path, vec![1; length]).unwrap();
            let recovery = recover_wav(&path, Ok(length as u64));
            assert_eq!(matches!(recovery, Some(UnmuxedAudio::Kept { .. })), length > 44);
            assert_eq!(path.exists(), length > 44);
        }
        for kind in [ErrorKind::PermissionDenied, ErrorKind::Other, ErrorKind::NotFound] {
            let recovery = recover_wav(&path, Err(kind.into()));
            assert!(matches!(recovery, Some(UnmuxedAudio::Unverified { wav_path }) if Path::new(&wav_path) == path));
            assert_eq!(fs::read(&path).unwrap(), [1; 45]);
        }
    }

    #[test]
    fn lossless_publication_never_replaces_another_file() {
        for collision in [true, false] {
            let directory = TestDirectory::new();
            let mut tail = LosslessTail::start(
                LosslessShared::new(Arc::new(OnceLock::new())),
                Arc::new(AtomicBool::new(false)),
                directory.output(),
                false,
                30,
            ).unwrap();
            tail.stop_writer();
            let path = tail.paths.final_path.clone();
            let video = tail.paths.video_path.clone();
            fs::write(&video, b"recording").unwrap();
            if collision {
                // Simulate a new file appearing between reservation release and move.
                tail.reservation.take();
                fs::write(&path, b"unrelated").unwrap();
                let Err(kept) = tail.finalize_output() else { panic!("replaced another file") };
                assert!(kept.paths.contains("demo.mkv.video.tmp.mkv"));
                assert_eq!(fs::read(&video).unwrap(), b"recording");
                assert_eq!(fs::read(&path).unwrap(), b"unrelated");
            } else {
                assert!(tail.finalize_output().is_ok());
                assert!(!video.exists());
                assert_eq!(fs::read(&path).unwrap(), b"recording");
            }
        }
    }

    #[test]
    fn closed_before_first_frame_stops_writer_without_creating_video() {
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let mut tail = LosslessTail::start(
            shared.clone(),
            Arc::new(AtomicBool::new(false)),
            directory.output(),
            false,
            30,
        )
        .unwrap();
        handler(shared.clone()).on_closed().unwrap();
        let finished_naturally = wait_for_writer(&tail);
        // Cleanup happens after the verdict; it must not make natural-stop pass.
        tail.stop_writer();
        assert!(finished_naturally, "on_closed left the writer waiting for its first frame");
        assert!(tail.never_received());
        assert!(tail.take_error().is_none());
        assert!(!tail.paths.video_path.exists());
    }

    #[test]
    fn closed_after_frames_stops_writer_and_preserves_rgb_cadence() {
        const FPS: u32 = 30;
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let started_at = Instant::now() - Duration::from_millis(250);
        let expected_rgb = publish_test_frame(&shared, started_at);
        let mut tail = LosslessTail::start(
            shared.clone(),
            Arc::new(AtomicBool::new(false)),
            directory.output(),
            false,
            FPS,
        )
        .unwrap();
        let before_close = Instant::now();
        handler(shared).on_closed().unwrap();
        let after_close = Instant::now();
        let finished_naturally = wait_for_writer(&tail);
        tail.stop_writer();
        assert!(finished_naturally, "on_closed left the writer repeating frames");
        assert!(tail.take_error().is_none());
        let (decoded, timestamps) = decode_rgb_and_timestamps(&tail.paths.video_path);
        let minimum_frames = ((before_close - started_at).as_nanos() * u128::from(FPS)
            / 1_000_000_000 + 1) as usize;
        let maximum_frames = ((after_close - started_at).as_nanos() * u128::from(FPS)
            / 1_000_000_000 + 1) as usize;
        assert!((minimum_frames..=maximum_frames).contains(&timestamps.len()));
        assert!(timestamps.len() >= 8, "the writer should repeat the single published frame");
        assert_eq!(decoded.len(), expected_rgb.len() * timestamps.len());
        for frame in decoded.chunks_exact(expected_rgb.len()) {
            assert_eq!(frame, expected_rgb);
        }
        for (index, timestamp) in timestamps.into_iter().enumerate() {
            assert!((timestamp - index as f64 / f64::from(FPS)).abs() < 0.001);
        }
    }

    #[test]
    fn closed_immediately_after_first_frame_keeps_the_frame() {
        const FPS: u32 = 30;
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let started_at = Instant::now();
        let expected_rgb = publish_test_frame(&shared, started_at);
        let before_close = Instant::now();
        handler(shared.clone()).on_closed().unwrap();
        let after_close = Instant::now();
        // Closure can race ahead of writer startup in the real launch path.
        let mut tail = LosslessTail::start(
            shared,
            Arc::new(AtomicBool::new(false)),
            directory.output(),
            false,
            FPS,
        )
        .unwrap();
        let finished_naturally = wait_for_writer(&tail);
        tail.stop_writer();
        assert!(finished_naturally, "on_closed did not reach the writer started afterward");
        assert!(tail.take_error().is_none());
        let (decoded, timestamps) = decode_rgb_and_timestamps(&tail.paths.video_path);
        let minimum_frames = ((before_close - started_at).as_nanos() * u128::from(FPS)
            / 1_000_000_000 + 1) as usize;
        let maximum_frames = ((after_close - started_at).as_nanos() * u128::from(FPS)
            / 1_000_000_000 + 1) as usize;
        assert!((minimum_frames..=maximum_frames).contains(&timestamps.len()));
        assert!(!timestamps.is_empty(), "a first frame published before closure must be encoded");
        assert_eq!(decoded.len(), expected_rgb.len() * timestamps.len());
        for frame in decoded.chunks_exact(expected_rgb.len()) {
            assert_eq!(frame, expected_rgb);
        }
        for (index, timestamp) in timestamps.into_iter().enumerate() {
            assert!((timestamp - index as f64 / f64::from(FPS)).abs() < 0.001);
        }
    }

    #[test]
    fn natural_stop_preserves_the_first_boundary_and_reaches_audio() {
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let audio_stop = shared.audio_stop_handle();
        // stop_session signals audio before signaling the lossless writer.
        audio_stop.store(true, Ordering::Release);
        assert!(!shared.inner.writer_stop.load(Ordering::Acquire));
        assert!(shared.writer_stop_instant().is_none());
        audio_stop.store(false, Ordering::Release);

        let before_close = Instant::now();
        handler(shared.clone()).on_closed().unwrap();
        let after_close = Instant::now();
        assert!(shared.inner.writer_stop.load(Ordering::Acquire));
        assert!(audio_stop.load(Ordering::Acquire));
        let first_stop = shared.writer_stop_instant().unwrap();
        assert!((before_close..=after_close).contains(&first_stop));

        shared.request_capture_stop();
        handler(shared.clone()).on_closed().unwrap();
        assert_eq!(shared.writer_stop_instant(), Some(first_stop));
        assert!(shared.take_capture_stop_request());
    }

    #[test]
    fn geometry_change_stops_downstream_but_matching_geometry_does_not() {
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let mut capture = handler(shared.clone());
        assert!(!capture.stop_for_geometry_change(16, 16));
        capture.geometry = Some((16, 16));
        assert!(!capture.stop_for_geometry_change(16, 16));
        assert!(!shared.inner.writer_stop.load(Ordering::Acquire));
        assert!(!shared.audio_stop_handle().load(Ordering::Acquire));
        assert!(shared.writer_stop_instant().is_none());

        assert!(capture.stop_for_geometry_change(32, 16));
        assert!(shared.inner.writer_stop.load(Ordering::Acquire));
        assert!(shared.audio_stop_handle().load(Ordering::Acquire));
        assert!(shared.writer_stop_instant().is_some());
        assert!(shared.take_capture_stop_request());
        assert!(shared.take_error().is_none());
    }

    #[test]
    fn callback_pipeline_error_stops_downstream_and_retains_the_first_error() {
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        shared.record_error("first callback error".to_string());
        let first_stop = shared.writer_stop_instant().unwrap();
        shared.record_error("later callback error".to_string());
        assert_eq!(shared.take_error().as_deref(), Some("first callback error"));
        assert_eq!(shared.writer_stop_instant(), Some(first_stop));
        assert!(shared.inner.writer_stop.load(Ordering::Acquire));
        assert!(shared.audio_stop_handle().load(Ordering::Acquire));
        assert!(shared.take_capture_stop_request());
    }

    #[test]
    fn stop_catch_up_cap_is_reported_as_a_writer_note() {
        const FPS: u32 = 30;
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        // 20 s of frames are due at stop; only MAX_STOP_CATCH_UP_FRAMES (10 s) may be written.
        let started_at = Instant::now() - Duration::from_secs(20);
        publish_test_frame(&shared, started_at);
        handler(shared.clone()).on_closed().unwrap();
        let stop_at = shared.writer_stop_instant().unwrap();
        // Frame 0 is due at started_at; frame 300 is the first one the cap leaves out.
        let backlog = stop_at - started_at;
        let uncovered = stop_at - (started_at + Duration::from_secs(10));
        let mut tail = LosslessTail::start(
            shared,
            Arc::new(AtomicBool::new(false)),
            directory.output(),
            false,
            FPS,
        )
        .unwrap();
        let finished = wait_for_writer(&tail);
        tail.stop_writer();
        assert!(finished, "the writer did not stop at the catch-up cap");
        assert!(tail.take_error().is_none());
        assert!(backlog >= Duration::from_secs(20) && uncovered >= Duration::from_secs(10));
        assert_eq!(
            tail.take_writer_note(),
            Some(format!(
                "Lossless encoding could not keep up with the recording ({:.1} seconds behind at stop, and the last {:.1} seconds were not saved). Video and audio may be out of sync",
                backlog.as_secs_f64(),
                uncovered.as_secs_f64()
            ))
        );
        let (_, timestamps) = decode_rgb_and_timestamps(&tail.paths.video_path);
        assert_eq!(timestamps.len(), MAX_STOP_CATCH_UP_FRAMES as usize);
    }

    #[test]
    fn writer_lag_note_reports_a_cut_tail_or_a_long_backlog_at_stop_only() {
        assert_eq!(
            writer_lag_note(Duration::from_millis(500), Some(Duration::from_millis(3_500))).as_deref(),
            Some("Lossless encoding could not keep up with the recording (0.5 seconds behind at stop, and the last 3.5 seconds were not saved). Video and audio may be out of sync")
        );
        assert_eq!(
            writer_lag_note(WRITER_LAG_NOTE_THRESHOLD, None).as_deref(),
            Some("Lossless encoding could not keep up with the recording (2.0 seconds behind at stop). Video and audio may be out of sync")
        );
        let just_under = WRITER_LAG_NOTE_THRESHOLD - Duration::from_millis(1);
        assert_eq!(writer_lag_note(just_under, None), None);
        assert_eq!(writer_lag_note(Duration::ZERO, None), None);
    }

    #[test]
    fn writer_failure_stops_downstream_and_requests_capture_halt() {
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let halt = Arc::new(AtomicBool::new(false));
        report_writer_error(&shared, &halt, "encoder error".to_string());
        assert!(halt.load(Ordering::Acquire));
        assert!(shared.inner.writer_stop.load(Ordering::Acquire));
        assert!(shared.audio_stop_handle().load(Ordering::Acquire));
        assert!(shared.take_capture_stop_request());
        assert_eq!(shared.take_error().as_deref(), Some("encoder error"));
    }
}
