use std::env;
use std::fs;
use std::io::{self, PipeReader, Read, Write};
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio::{
    wav_data_bytes, wav_header, AudioErrorSink, AudioSink, AudioSinkResult, EndBoundary,
    FirstFrameSignal, PcmWavFile, DEVICE_TIMEOUT, WAV_HEADER_BYTES,
};
use crate::recording::{
    pack_bgra_rows, read_back, readback_size, remove_claim, CaptureCadence, CaptureRegion, FileIdentity, OutputClaim,
};
use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::frame::{Frame, Readback};
use windows_capture::graphics_capture_api::InternalCaptureControl;

// If the audio device hangs at stop, FFmpeg gets the end of the sound only after DEVICE_TIMEOUT.
const FFMPEG_WAIT_TIMEOUT: Duration = DEVICE_TIMEOUT.saturating_add(Duration::from_secs(10));
const MAX_STOP_CATCH_UP_FRAMES: u32 = 300;
// Longer than the system usually waits for a drive or a network share before it reports an error,
// so a destination that answers again in that time does not cost the rest of the recording.
const ENCODER_STALL_LIMIT: Duration = Duration::from_secs(90);
const ENCODER_STALLED: &str = "The video encoder stopped taking frames. The drive or the audio device may have stopped responding";
// If the writer lag at stop, or the lead of an image over its own time, reaches this,
// the recording is still completed and the user is told.
const WRITER_LAG_NOTE_THRESHOLD: Duration = Duration::from_secs(2);
const STDERR_LIMIT: usize = 500;
// Pin a normal FLAC block size. Inferring it from a recording shorter than
// 16 samples can fail encoder initialization and lose the video as well.
// Keep the live WAV packet size in spawn_video_encoder in sync with this.
const FLAC_OPTIONS: [&str; 4] = ["-c:a", "flac", "-frame_size:a", "4608"];

// How long a stop may take. Tests shorten the limits and slow FFmpeg down.
#[derive(Clone, Copy)]
struct Pace {
    // The writer adds missing frames until then. FFmpeg may need FFMPEG_WAIT_TIMEOUT more.
    catch_up: Duration,
    // Must also cover a write that is blocked when the stop arrives.
    join: Duration,
    input_options: &'static [&'static str],
}

const PACE: Pace = Pace {
    catch_up: Duration::from_secs(10),
    join: Duration::from_secs(40),
    input_options: &[],
};

// Both the FFmpeg process and the video writer signal their handles at
// exit. Wake then, keeping the old short poll if a handle is unavailable.
fn wait_for_exit(handle: Option<BorrowedHandle<'_>>, deadline: Instant) {
    use windows_sys::Win32::Foundation::WAIT_FAILED;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    let left = deadline.saturating_duration_since(Instant::now());
    if let Some(handle) = handle {
        let ms = left.as_nanos().div_ceil(1_000_000) as u32;
        // SAFETY: the borrowed thread or process handle stays open for
        // this wait. Both deadlines are at most 40 seconds away.
        let result = unsafe { WaitForSingleObject(handle.as_raw_handle(), ms) };
        if result != WAIT_FAILED {
            return;
        }
    }
    thread::sleep(left.min(Duration::from_millis(25)));
}

#[derive(Clone)]
pub struct LosslessShared {
    pub(crate) input_clock: Option<crate::input_log::Clock>,
    pub(crate) end: EndBoundary,
    pace: Pace,
    inner: Arc<LosslessSharedInner>,
}

struct LosslessSharedInner {
    first_frame: FirstFrameSignal,
    // Set after first publication or when capture can no longer publish one.
    writer_ready: OnceLock<()>,
    frame_received: AtomicBool,
    // FFmpeg has taken the first image.
    frame_written: AtomicBool,
    write_started: Mutex<Option<Instant>>,
    mailbox: Mutex<FrameMailbox>,
    // Held by a capture callback from its stop check until it has published.
    // Lock order: capture handler, then this, then the short leaf locks below and
    // the mailbox. The writer takes it alone, so it can never block a callback.
    publishing: Mutex<()>,
    pipeline_error: Mutex<Option<String>>,
    // pipeline_error keeps only the first error, which can come from capture.
    writer_failed: AtomicBool,
    audio_error: Mutex<Option<String>>,
    // A writer problem that does not stop the recording. Unlike pipeline_error, the video is saved.
    writer_note: Mutex<Option<String>>,
}

#[derive(Default)]
struct FrameMailbox {
    dimensions: (u32, u32),
    // Newest first. Sequence zero marks an unused buffer.
    frames: [CapturedFrame; 9],
    extra: usize,
    last_read: Option<u128>,
    // The fallback can consume a future image before last_read reaches its slot.
    taken_early: u64,
    // Oldest unread slot discarded since the writer last took an image.
    first_evicted: Option<u128>,
}

#[derive(Default)]
struct CapturedFrame {
    slot: u128,
    sequence: u64,
    pixels: Vec<u8>,
}

impl FrameMailbox {
    // Three images cover the two-frame delay. Keep up to six more until
    // stop if startup or a stall would otherwise evict an unread image.
    const BASE_DEPTH: usize = 3;

    fn can_grow(&self, frame_bytes: usize) -> bool {
        Self::BASE_DEPTH + self.extra < self.frames.len()
            && frame_bytes.saturating_mul(self.extra + 1) <= 64 * 1024 * 1024
    }

    fn publish(&mut self, slot: u128, dimensions: (u32, u32), staging: &mut Vec<u8>) {
        let newest = &self.frames[0];
        if slot < newest.slot {
            // A stale capture must not displace a newer image.
            return;
        }
        let sequence = newest.sequence.wrapping_add(1).max(1);
        if slot > newest.slot {
            let depth = Self::BASE_DEPTH + self.extra;
            let oldest = &self.frames[depth - 1];
            if oldest.sequence != 0 && self.last_read.is_none_or(|read| oldest.slot > read) {
                if self.can_grow(staging.len()) {
                    self.extra += 1;
                } else if oldest.sequence != self.taken_early {
                    self.first_evicted.get_or_insert(oldest.slot);
                }
            }
            self.frames[..Self::BASE_DEPTH + self.extra].rotate_right(1);
        }
        let frame = &mut self.frames[0];
        frame.slot = slot;
        frame.sequence = sequence;
        std::mem::swap(&mut frame.pixels, staging);
        self.dimensions = dimensions;
    }

    fn select(&mut self, slot: u128, last: bool) -> &mut CapturedFrame {
        self.last_read = Some(slot);
        let [newest, history @ ..] = &mut self.frames;
        let mut frame = newest;
        if last {
            // Keep a change just before stop even if its capture slot is past the end.
            return frame;
        }
        // If the writer fell behind the available images, use the oldest one left.
        for older in history {
            if frame.slot <= slot || older.sequence == 0 {
                break;
            }
            frame = older;
        }
        frame
    }
}

impl CapturedFrame {
    // A single writer advances monotonically, so it can never revisit an older
    // sequence. Repeats use the writer's pixels. The vacated slot holds its old
    // allocation until publish recycles it, even if the pipe blocks meanwhile.
    // Returns whether the image is new to the writer.
    fn take_for_writer(&mut self, sequence: &mut u64, destination: &mut Vec<u8>) -> bool {
        let new = self.sequence != *sequence;
        if new {
            std::mem::swap(destination, &mut self.pixels);
            *sequence = self.sequence;
        }
        new
    }
}

pub struct LosslessFlags {
    shared: LosslessShared,
    region: Option<CaptureRegion>,
    fps: u32,
}

pub struct LosslessHandler {
    shared: LosslessShared,
    region: Option<CaptureRegion>,
    fps: u32,
    first_capture_ts: Option<i64>,
    cadence: CaptureCadence,
    // Dimensions of the first frame (the whole frame before cropping, even with a region).
    geometry: Option<(u32, u32)>,
    readback: Readback,
    staging: Vec<u8>,
}

pub struct LosslessTail {
    shared: LosslessShared,
    writer_finished: Arc<AtomicBool>,
    writer_child: Arc<Mutex<Option<FfmpegChildHandle>>>,
    writer: Option<JoinHandle<Option<TempFile>>>,
    writer_panicked: bool,
    paths: LosslessPaths,
    reservation: Option<fs::File>,
    video: Option<TempFile>,
    wav: Option<TempFile>,
    audio_input: Option<mpsc::SyncSender<PipeReader>>,
    audio_pipe: Option<AudioPipe>,
    streamed_bytes: StreamedBytes,
}

type PcmSender = Mutex<Option<LiveAudioQueue>>;

struct LiveAudioQueue {
    sender: mpsc::SyncSender<Vec<u8>>,
    queued_bytes: Arc<AtomicUsize>,
}

impl LiveAudioQueue {
    // Keep the budget of 1,280 full 100 ms packets. Smaller packets (normally
    // 10 ms) can wait longer without forcing a second copy of the entire video.
    // Limit the packet count separately to bound the number of writes at stop.
    const MAX_BYTES: usize = 1_280 * 19_200;
    const MAX_PACKETS: usize = 2_560;

    fn new() -> (Self, impl Iterator<Item = Vec<u8>>) {
        let (sender, receiver) = mpsc::sync_channel::<Vec<u8>>(Self::MAX_PACKETS);
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let draining = queued_bytes.clone();
        let packets = receiver.into_iter().inspect(move |packet| {
            draining.fetch_sub(packet.len(), Ordering::Relaxed);
        });
        (Self { sender, queued_bytes }, packets)
    }

    fn try_send(&self, buffer: &[u8]) -> bool {
        // Reserve before publishing. The channel synchronizes the PCM itself.
        let before = self.queued_bytes.fetch_add(buffer.len(), Ordering::Relaxed);
        if before + buffer.len() <= Self::MAX_BYTES && self.sender.try_send(buffer.to_vec()).is_ok() {
            return true;
        }
        self.queued_bytes.fetch_sub(buffer.len(), Ordering::Relaxed);
        false
    }
}

struct AudioPipe {
    sender: std::sync::Weak<PcmSender>,
    writer: JoinHandle<StreamedBytes>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamedBytes {
    Exact(u64),
    AtMost(u64),
}

fn write_live_audio(mut pipe: impl Write, packets: impl IntoIterator<Item = Vec<u8>>) -> StreamedBytes {
    if pipe.write_all(&wav_header(u32::MAX)).is_err() {
        return StreamedBytes::AtMost(0);
    }
    let mut bytes = 0;
    for packet in packets {
        // write_all does not tell us how much of a failed packet reached FFmpeg.
        bytes += packet.len() as u64;
        if pipe.write_all(&packet).is_err() {
            return StreamedBytes::AtMost(bytes);
        }
    }
    StreamedBytes::Exact(bytes)
}

// Keep the WAV as a recovery copy, but normally write just one copy of the
// much larger video. A blocked pipe must never stall the capture thread.
fn stream_audio(
    input: mpsc::SyncSender<PipeReader>,
    wav: AudioSink,
) -> io::Result<(AudioSink, AudioPipe)> {
    let (reader, pipe) = io::pipe()?;
    let (sender, receiver) = LiveAudioQueue::new();
    let writer = thread::Builder::new()
        .name("lossless-ffmpeg-audio".to_string())
        .spawn(move || write_live_audio(pipe, receiver))?;
    // Only enable FFmpeg's audio input once both the WAV and pipe are ready.
    let _ = input.send(reader);
    // The audio capture thread owns the only sender. Its exit closes the
    // input even on an automatic stop or a device error.
    let sender = Arc::new(Mutex::new(Some(sender)));
    let pipe = AudioPipe { sender: Arc::downgrade(&sender), writer };
    let sink = Arc::new(move |buffer: &[u8]| {
        let result = wav(buffer);
        // A WAV write error is reported separately. Keep feeding the live
        // track as long as it can still accept every packet.
        if matches!(result, AudioSinkResult::Sent | AudioSinkResult::Failed) {
            let mut sender = sender.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(tx) = sender.as_ref() {
                if tx.try_send(buffer) {
                    return AudioSinkResult::Sent;
                }
                // Keep a contiguous prefix for recovery at stop.
                *sender = None;
            }
        }
        result
    });
    Ok((sink, pipe))
}

// A recording placed at the output path.
pub struct SavedOutput {
    pub path: String,
    // Audio may be absent or only partly muxed. Keep the recovery path in either case.
    pub unmuxed_audio: Option<UnmuxedAudio>,
}

#[derive(Debug, PartialEq, Eq)]
enum WavPayload {
    Complete,
    Prefix(u64),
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

// FFmpeg needs to reopen a seekable path. Hold the original handle without delete
// sharing until publication or cleanup so the name cannot be reused while it writes.
struct TempFile {
    path: PathBuf,
    file: fs::File,
    id: Option<FileIdentity>,
}

impl TempFile {
    fn create(path: &Path) -> io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(path)?;
        let id = FileIdentity::read(&file);
        Ok(Self { path: path.to_owned(), file, id })
    }

    fn open(&self) -> io::Result<(fs::File, u64)> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

        let file = fs::OpenOptions::new().read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(&self.path)?;
        let info = file.metadata()?;
        if !info.is_file() || (self.id.is_some() && FileIdentity::read(&file) != self.id) {
            return Err(io::Error::other("Could not verify the original file"));
        }
        Ok((file, info.len()))
    }

    // The reservation alone cannot count as a successful encode or mux.
    fn check_output(&self) -> io::Result<()> {
        if self.open()?.1 == 0 {
            return Err(io::Error::other("FFmpeg left an empty file"));
        }
        Ok(())
    }

    fn check_result(&self, report: ChildReport, operation: Operation) -> Result<(), String> {
        if report.status.success() {
            // Even with -xerror, do not discard both originals if the mux
            // logged an error but returned a playable, incomplete file.
            if matches!(operation, Operation::Mux) && !report.stderr.trim().is_empty() {
                let detail = stderr_message(&report.stderr);
                return Err(format!("The audio FLAC mux failed: {detail}"));
            }
            // The live encode can emit other diagnostics on success. A write
            // failure means the video and recovery WAV must stay available.
            if let Some(error) = crate::recording::ffmpeg_output_error(&report.stderr) {
                return Err(format!("The lossless video encode failed: {}", stderr_message(error)));
            }
            return self.check_output().map_err(|error| match operation {
                Operation::Video => format!("The lossless video encode failed: {error}"),
                Operation::Mux => format!("The audio FLAC mux failed: {error}"),
            });
        }
        let detail = stderr_message(&report.stderr);
        Err(match operation {
            Operation::Video => format!("The lossless video encode failed ({}): {}", report.status, detail),
            Operation::Mux => format!("The audio FLAC mux failed ({}): {}", report.status, detail),
        })
    }

    fn remove(self, max_bytes: Option<u64>) -> bool {
        drop(self.file);
        match remove_claim(&self.path, self.id, max_bytes) {
            Ok(removed) => removed,
            Err(error) => {
                log_error!("Could not delete the temporary file ({}): {error}", self.path.display());
                false
            }
        }
    }
}

enum Operation {
    Video,
    Mux,
}

struct ChildReport {
    status: ExitStatus,
    stderr: String,
}

struct FfmpegChild {
    process: Arc<Mutex<FfmpegProcess>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    stderr_reader: Option<JoinHandle<io::Result<()>>>,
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
        let Some(child_stderr) = child.stderr.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Could not open ffmpeg stderr".to_string());
        };
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let thread_stderr = stderr.clone();
        let stderr_reader = match thread::Builder::new()
            .name("lossless-ffmpeg-stderr".to_string())
            .spawn(move || read_ffmpeg_stderr(child_stderr, &thread_stderr))
        {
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
        let Some(reader) = self.stderr_reader.take() else { return self.stderr_snapshot() };
        let result = reader.join();
        stderr_or_reader_error(self.stderr_snapshot(), result)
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
            input_clock: None,
            end: EndBoundary::default(),
            pace: PACE,
            inner: Arc::new(LosslessSharedInner {
                first_frame,
                writer_ready: OnceLock::new(),
                frame_received: AtomicBool::new(false),
                frame_written: AtomicBool::new(false),
                write_started: Mutex::new(None),
                mailbox: Mutex::new(FrameMailbox::default()),
                publishing: Mutex::new(()),
                pipeline_error: Mutex::new(None),
                writer_failed: AtomicBool::new(false),
                audio_error: Mutex::new(None),
                writer_note: Mutex::new(None),
            }),
        }
    }

    // region is set only when recording part of a monitor.
    pub(crate) fn flags(&self, region: Option<CaptureRegion>, fps: u32) -> LosslessFlags {
        LosslessFlags {
            shared: self.clone(),
            region,
            fps,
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

    pub(crate) fn audio_error_sink(&self) -> AudioErrorSink {
        // The audio thread can outlive the recording and its image mailbox.
        let inner = Arc::downgrade(&self.inner);
        let record = move |error| {
            let Some(inner) = inner.upgrade() else { return };
            let mut audio_error = match inner.audio_error.lock() {
                Ok(error) => error,
                Err(poisoned) => poisoned.into_inner(),
            };
            if audio_error.is_none() {
                *audio_error = Some(error);
            }
        };
        Arc::new(record)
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
        let _ = self.inner.writer_ready.set(());
    }

    fn signal_downstream_stop(&self) {
        self.end.end(Instant::now(), None);
    }

    fn writer_stop_instant(&self) -> Option<Instant> {
        self.end.get().copied()
    }

    fn ended_early(&self, now: Instant, limit: Duration) -> bool {
        if self.end.observe(now).is_some() {
            return true;
        }
        // Keep the write current until the decision is latched.
        let write_started = self.write_started();
        if write_started.is_some_and(|started| {
            // Give the writer a fresh interval after a shared pause.
            let since = self.end.latest_pause().map_or(started, |(_, resume)| started.max(resume));
            now.saturating_duration_since(since) >= limit
        }) {
            self.end.end(now, Some(ENCODER_STALLED));
        }
        self.end.get().is_some()
    }

    fn write_frame(&self, started: Instant, write: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        *self.write_started() = Some(started);
        let result = write();
        *self.write_started() = None;
        result
    }

    fn write_started(&self) -> MutexGuard<'_, Option<Instant>> {
        self.inner.write_started.lock().unwrap_or_else(|e| e.into_inner())
    }

    // For a caller that must not keep the images of an ended recording in memory.
    pub(crate) fn dimensions(&self) -> impl Fn() -> Option<(u32, u32)> + Send + 'static {
        let inner = Arc::downgrade(&self.inner);
        move || inner.upgrade().map(|inner| inner.mailbox.lock().unwrap_or_else(|e| e.into_inner()).dimensions)
    }

    fn first_frame(&self) -> &FirstFrameSignal {
        &self.inner.first_frame
    }

    fn first_published(&self, at: Instant) {
        let _ = self.first_frame().set(at);
        let _ = self.inner.writer_ready.set(());
    }

    fn never_received(&self) -> bool {
        !self.inner.frame_received.load(Ordering::Acquire)
    }

    fn publishing(&self) -> MutexGuard<'_, ()> {
        match self.inner.publishing.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn mailbox(&self) -> MutexGuard<'_, FrameMailbox> {
        match self.inner.mailbox.lock() {
            Ok(mailbox) => mailbox,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

// WGC timestamps are in 100 ns ticks. A 1/8-frame bias tolerates slightly early captures
// and keeps slot edges between refreshes at integer ratios of 1 to 4 refreshes per frame.
fn capture_slot(timestamp: i64, first_capture_ts: i64, fps: u32) -> u128 {
    const TICKS_PER_SECOND: u128 = 10_000_000;
    let ticks = (i128::from(timestamp) - i128::from(first_capture_ts)).max(0) as u128;
    (ticks * u128::from(fps) + TICKS_PER_SECOND / 8) / TICKS_PER_SECOND
}

impl LosslessHandler {
    fn ended(&self, callback_at: Instant) -> bool {
        self.shared.end.observe(callback_at).is_some()
    }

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

    fn stop_on_resize(&self) -> bool {
        true
    }

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        crate::input_log::end_on_thread_exit(ctx.flags.shared.input_clock.clone());
        Ok(Self {
            shared: ctx.flags.shared,
            region: ctx.flags.region,
            fps: ctx.flags.fps,
            first_capture_ts: None,
            cadence: CaptureCadence::default(),
            geometry: None,
            readback: Readback::default(),
            staging: Vec::new(),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let callback_at = Instant::now();
        let first_frame_at = self.geometry.is_none().then_some(callback_at);
        let shared = self.shared.clone();
        let _publishing = shared.publishing();
        if self.ended(callback_at) {
            capture_control.stop();
            return Ok(());
        }
        if first_frame_at.is_some() {
            self.shared.inner.frame_received.store(true, Ordering::Release);
        }
        let width = frame.width();
        let height = frame.height();
        if self.stop_for_geometry_change(width, height) {
            capture_control.stop();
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

        let timestamp = match frame.timestamp() {
            Ok(timestamp) => timestamp.Duration,
            Err(error) => {
                self.shared
                    .record_error(format!("Could not get the frame capture time: {error}"));
                capture_control.stop();
                return Ok(());
            }
        };
        let mut frame_buffer = match read_back(
            &mut self.readback, frame, self.region, (output_width, output_height),
        ) {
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
        let origin = *self.first_capture_ts.get_or_insert(timestamp);
        let slot = capture_slot(timestamp, origin, self.fps);
        {
            let mut mailbox = self.shared.mailbox();
            let [newest, older, ..] = &mut mailbox.frames;
            let (slot, pending) = self.cadence.place(
                timestamp, self.fps, slot, Some(newest.slot),
                (older.sequence != 0).then_some(older.slot),
            );
            if let Some(pending) = pending {
                newest.slot = pending;
            }
            mailbox.publish(slot, (output_width, output_height), &mut self.staging);
        }

        if let Some(first_frame_at) = first_frame_at {
            self.geometry = Some((width, height));
            self.shared.first_published(first_frame_at);
        }

        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.shared.request_capture_stop();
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
        // Fail before creating a WAV even if no image has arrived yet.
        let ffmpeg = ffmpeg_path()?;
        let writer_finished = Arc::new(AtomicBool::new(false));
        let writer_child = Arc::new(Mutex::new(None));
        let thread_shared = shared.clone();
        let thread_finished = writer_finished.clone();
        let thread_child = writer_child.clone();
        let video_path = paths.video_path.clone();
        let (audio_input, audio_reader) = mpsc::sync_channel(1);
        let audio_input = with_audio.then_some(audio_input);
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
                    ffmpeg,
                    video_path,
                    thread_child,
                    audio_reader.recv().ok(),
                    fps,
                )
            })
            .map_err(|error| {
                format!("Could not start the lossless video writer thread: {error}")
            })?;

        Ok(Self {
            shared,
            writer_finished,
            writer_child,
            writer: Some(writer),
            writer_panicked: false,
            paths,
            reservation: Some(claim.file),
            video: None,
            wav: None,
            audio_input,
            audio_pipe: None,
            streamed_bytes: StreamedBytes::AtMost(0),
        })
    }

    pub fn create_wav(&mut self, errors: AudioErrorSink) -> Result<(PcmWavFile, AudioSink), String> {
        let claim = TempFile::create(&self.paths.audio_path)
            .map_err(|error| format!("Could not create the temporary WAV file: {error}"))?;
        match PcmWavFile::create(&claim.file, errors) {
            Ok(wav) => {
                self.wav = Some(claim);
                Ok(wav)
            }
            Err(error) => {
                claim.remove(Some(WAV_HEADER_BYTES as u64));
                Err(error)
            }
        }
    }

    pub fn audio_sink(&mut self, wav: AudioSink) -> AudioSink {
        // If the extra pipe is unavailable, the video writer starts without
        // it and the WAV is muxed after stop as before.
        let Some(input) = self.audio_input.take() else { return wav };
        match stream_audio(input, wav.clone()) {
            Ok((sink, pipe)) => {
                self.audio_pipe = Some(pipe);
                sink
            }
            Err(_) => wav,
        }
    }

    pub fn signal_writer_stop(&self) {
        self.shared.signal_downstream_stop();
    }

    pub fn end_boundary(&self) -> &EndBoundary {
        &self.shared.end
    }

    pub(crate) fn ended_early(&self) -> bool {
        self.shared.ended_early(Instant::now(), ENCODER_STALL_LIMIT)
    }

    // Whether FFmpeg has taken an image, or None while that is still open.
    pub fn encoder_works(&self) -> Option<bool> {
        if self.shared.inner.pipeline_error.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            return Some(false);
        }
        self.shared.inner.frame_written.load(Ordering::Acquire).then_some(true)
    }

    pub fn writer_finished(&self) -> bool {
        self.writer_finished.load(Ordering::Acquire)
    }

    pub fn stop_writer(&mut self) {
        self.signal_writer_stop();
        // Manual stop latches the end before joining capture. Only now is
        // it safe to give up on a first readback that was still in flight.
        let _ = self.shared.inner.writer_ready.set(());
        let Some(writer) = self.writer.take() else {
            return;
        };
        // Release the waiting writer even when WAV creation failed.
        self.audio_input.take();
        // Normally the audio thread has already exited. Close the pipe
        // explicitly if a sink is still alive during teardown.
        if let Some(sender) = self.audio_pipe.as_ref().and_then(|pipe| pipe.sender.upgrade()) {
            sender.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
        let deadline = Instant::now() + self.shared.pace.join;
        while !self.writer_finished.load(Ordering::Acquire) && Instant::now() < deadline {
            wait_for_exit(Some(writer.as_handle()), deadline);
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
                    log_error!("Could not terminate ffmpeg, which did not respond to the stop: {error}");
                }
            }
        }
        match writer.join() {
            Ok(video) => self.video = video,
            Err(_) => {
                self.writer_panicked = true;
                self.shared.record_error("The lossless video writer thread terminated abnormally".to_string());
            }
        }
        // Join after FFmpeg exits so its timeout also covers a blocked audio pipe.
        if let Some(pipe) = self.audio_pipe.take() {
            self.streamed_bytes = pipe.writer.join().unwrap_or(StreamedBytes::AtMost(u64::MAX));
        }
    }

    pub fn take_error(&self) -> Option<String> {
        self.shared.take_error()
    }

    pub fn take_audio_error(&self) -> Option<String> {
        self.shared.take_audio_error()
    }

    // Whether FFmpeg finished the video without an error. Read it after stop_writer.
    pub fn video_finished(&self) -> bool {
        self.video.is_some() && !self.shared.inner.writer_failed.load(Ordering::Acquire)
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
    fn publish(&mut self, mux: Option<TempFile>) -> Result<(), KeptTemps> {
        let muxed = mux.is_some();
        let source = mux.or_else(|| self.video.take());
        let result = source.ok_or_else(|| "Could not verify the original file".to_string()).and_then(|source| {
            source.check_output()
                .map_err(|error| format!("Could not move the finished recording to the output path: {error}"))?;
            self.reservation.take();
            drop(source.file);
            move_without_overwrite(&source.path, &self.paths.final_path)
        });
        result.map_err(|error| KeptTemps { error, paths: self.temp_paths(muxed) })
    }

    pub fn finalize_output(&mut self) -> Result<SavedOutput, KeptTemps> {
        // Capture may have started before a WAV could be created. Only use our own WAV.
        if self.wav.is_some() {
            return self.publish_with_audio(WavPayload::Complete, crate::disk::available);
        }
        self.publish(None)?;
        Ok(self.saved(None))
    }

    pub fn finalize_after_audio_error(&mut self) -> Result<SavedOutput, KeptTemps> {
        if let Some(payload) = self.muxable_audio() {
            return self.publish_with_audio(payload, crate::disk::available);
        }

        self.publish(None)?;
        let recovery = match self.wav.take() {
            Some(wav) => {
                let size = wav.open().map(|(_, size)| size);
                recover_wav(wav, size)
            }
            None => Some(UnmuxedAudio::Unverified { wav_path: self.paths.audio_path.display().to_string() }),
        };
        Ok(self.saved(recovery))
    }

    fn publish_with_audio(
        &mut self,
        payload: WavPayload,
        available: impl FnOnce(&Path) -> io::Result<u64>,
    ) -> Result<SavedOutput, KeptTemps> {
        let Some((_, size)) = self.wav.as_ref().and_then(|claim| claim.open().ok()) else {
            self.publish(None)?;
            return Ok(self.saved(Some(UnmuxedAudio::Unverified {
                wav_path: self.paths.audio_path.display().to_string(),
            })));
        };
        // FFmpeg has exited successfully. A failed WAV flush or header patch
        // can leave less usable PCM than is already in the video. Never
        // replace the live track with a shorter one, even on recovery.
        let muxable = match payload {
            WavPayload::Complete => size.checked_sub(WAV_HEADER_BYTES as u64),
            WavPayload::Prefix(declared) => Some(declared),
        };
        match self.streamed_bytes {
            StreamedBytes::Exact(streamed) if muxable.is_some_and(|bytes| bytes <= streamed) => {
                self.publish(None)?;
                if muxable == Some(streamed) && matches!(payload, WavPayload::Complete) {
                    self.remove_wav();
                    return Ok(self.saved(None));
                }
                return Ok(self.saved(Some(UnmuxedAudio::Kept {
                    error: "The WAV length was inconsistent, so the live audio was kept".to_string(),
                    wav_path: self.paths.audio_path.display().to_string(),
                })));
            }
            StreamedBytes::AtMost(limit) if muxable.unwrap_or(0) < limit => {
                return self.save_video_keeping_wav(
                    "Could not verify the live audio length. The WAV was kept to avoid replacing the audio with a shorter track".to_string(),
                );
            }
            // Equality with an upper bound still needs a mux: the pipe
            // may have stopped before the end of its last packet.
            _ => {}
        }
        // The mux copies the whole video before the original can go.
        if let Some((_, video)) = self.video.as_ref().and_then(|video| video.open().ok()) {
            let needed = video + size + crate::disk::RESERVE_BYTES;
            let folder = self.paths.final_path.parent().unwrap_or(Path::new(""));
            if available(folder).is_ok_and(|free| free < needed) {
                return self.save_video_keeping_wav(format!(
                    "Not enough free space to combine the video with the WAV (estimated need: {:.1} GB)",
                    needed as f64 / 1e9
                ));
            }
        }
        let mux = match self.prepare_mux() {
            Ok(mux) => mux,
            Err(error) => return self.save_video_keeping_wav(error),
        };
        let report = ffmpeg_path().and_then(|ffmpeg| self.run_mux(&ffmpeg, &mux));
        self.finish_mux(mux, report, payload)
    }

    fn finish_mux(
        &mut self,
        mux: TempFile,
        report: Result<ChildReport, String>,
        payload: WavPayload,
    ) -> Result<SavedOutput, KeptTemps> {
        if let Err(error) = report.and_then(|report| mux.check_result(report, Operation::Mux)) {
            mux.remove(None);
            return self.save_video_keeping_wav(error);
        }
        self.publish(Some(mux))?;
        if let Some(video) = self.video.take() {
            video.remove(None);
        }
        // FFmpeg can successfully mux just the length declared by a partially
        // written header. The WAV is still the only copy of the remaining PCM.
        if matches!(payload, WavPayload::Prefix(_)) {
            return Ok(self.saved(Some(UnmuxedAudio::Kept {
                error: "Only part of the WAV audio was muxed".to_string(),
                wav_path: self.paths.audio_path.display().to_string(),
            })));
        }
        self.remove_wav();
        Ok(self.saved(None))
    }

    // If muxing failed or could shorten the audio, keep both the finished video and the WAV.
    // If the video cannot be moved either, delete the output reservation and keep the video and WAV temporary files.
    fn save_video_keeping_wav(&mut self, error: String) -> Result<SavedOutput, KeptTemps> {
        if let Err(mut kept) = self.publish(None) {
            kept.error = format!("{error} / {}", kept.error);
            return Err(kept);
        }
        Ok(self.saved(Some(UnmuxedAudio::Kept {
            error,
            wav_path: self.paths.audio_path.display().to_string(),
        })))
    }

    fn saved(&self, unmuxed_audio: Option<UnmuxedAudio>) -> SavedOutput {
        SavedOutput {
            path: self.paths.final_path.to_string_lossy().into_owned(),
            unmuxed_audio,
        }
    }

    fn remove_wav(&mut self) {
        if let Some(wav) = self.wav.take() {
            wav.remove(None);
        }
    }

    // A failed recording may still have usable frames or PCM beyond the WAV header.
    // A panicked writer cannot return its claim. Suggest the path without touching it.
    pub fn cleanup_empty_temps(&mut self) -> Option<String> {
        let mut remaining = Vec::new();
        if self.video.take().is_some_and(|video| !video.remove(Some(0)))
            || (self.writer_panicked && !self.never_received())
        {
            remaining.push(self.paths.video_path.display().to_string());
        }
        if self.wav.take().is_some_and(|wav| !wav.remove(Some(WAV_HEADER_BYTES as u64))) {
            remaining.push(self.paths.audio_path.display().to_string());
        }
        (!remaining.is_empty()).then(|| remaining.join(" / "))
    }

    pub fn temp_paths(&self, muxed: bool) -> String {
        if muxed {
            format!(
                "{} / {} / {}",
                self.paths.video_path.display(),
                self.paths.audio_path.display(),
                self.paths.finalizing_path.display()
            )
        } else if self.wav.is_some() {
            format!("{} / {}", self.paths.video_path.display(), self.paths.audio_path.display())
        } else {
            self.paths.video_path.display().to_string()
        }
    }

    fn prepare_mux(&self) -> Result<TempFile, String> {
        let video = self.video.as_ref().ok_or("Could not verify the original file")?;
        video.check_output().map_err(|error| format!("The audio FLAC mux failed: {error}"))?;
        TempFile::create(&self.paths.finalizing_path)
            .map_err(|error| format!("Could not start the audio FLAC mux: {error}"))
    }

    fn run_mux(&self, ffmpeg: &Path, mux: &TempFile) -> Result<ChildReport, String> {
        let mut command = Command::new(ffmpeg);
        command
            // Fix the input formats so that a temporary file is never read as another format
            // guessed from its content. Even if the temporary files are swapped out because the
            // output path is on a shared folder or the like, only Matroska and WAV are parsed.
            .args(["-hide_banner", "-loglevel", "error", "-xerror", "-f", "matroska", "-i"])
            .arg(&self.paths.video_path)
            .args(["-f", "wav", "-i"])
            .arg(&self.paths.audio_path)
            .args(["-map", "0:v", "-map", "1:a", "-c:v", "copy"])
            .args(FLAC_OPTIONS)
            .arg("-y")
            .arg(&mux.path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        hide_console(&mut command);
        let child = command
            .spawn()
            .map_err(|error| format!("Could not start the audio FLAC mux: {error}"))?;
        let mut child = FfmpegChild::new(child)?;
        wait_for_child_blocking(&mut child, "audio FLAC mux")
    }

    fn muxable_audio(&self) -> Option<WavPayload> {
        let (mut file, size) = self.wav.as_ref()?.open().ok()?;
        let mut header = [0_u8; WAV_HEADER_BYTES];
        file.read_exact(&mut header).ok()?;
        let declared = wav_data_bytes(&header, size)?;
        Some(if declared + WAV_HEADER_BYTES as u64 == size {
            WavPayload::Complete
        } else {
            WavPayload::Prefix(declared)
        })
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

fn frame_deadline(t0: Instant, frame_index: u64, fps: u32) -> Instant {
    let elapsed_nanos = frame_index
        .saturating_mul(1_000_000_000)
        .checked_div(u64::from(fps))
        .unwrap_or(u64::MAX);
    t0.checked_add(Duration::from_nanos(elapsed_nanos))
        .unwrap_or_else(Instant::now)
}

struct WriterFrame {
    t0: Instant,
    fps: u32,
    sequence: u64,
    pixels: Vec<u8>,
    // Largest lead of a changed image at or above the reporting threshold.
    early_slots: u128,
    missed_before_pause: bool,
}

impl WriterFrame {
    fn new(t0: Instant, fps: u32) -> Self {
        Self {
            t0,
            fps,
            sequence: 0,
            pixels: Vec::new(),
            early_slots: 0,
            missed_before_pause: false,
        }
    }

    fn read(&mut self, shared: &LosslessShared, index: u64, deadline: Instant, last: bool) {
        let mut mailbox = shared.mailbox();
        let selected = mailbox.select(u128::from(index), last);
        let lead = selected.slot.saturating_sub(u128::from(index));
        // Read the clock under the mailbox lock so we see any resume that
        // capture observed before publishing the selected image.
        let hold = if !last && lead > 0 && !self.pixels.is_empty() {
            shared.end.latest_pause().filter(|&(_, resume)| deadline < resume)
        } else {
            None
        };
        if let Some((before, _)) = hold {
            // Repeat our image until the latest resume. An unread eviction
            // during catch-up may predate a second pause, so keep it until
            // we actually take a new image.
            if let Some(slot) = mailbox.first_evicted {
                let at = frame_deadline(self.t0, u64::try_from(slot).unwrap_or(u64::MAX), self.fps);
                self.missed_before_pause |= before.saturating_duration_since(at) >= WRITER_LAG_NOTE_THRESHOLD;
            }
            return;
        }
        if selected.take_for_writer(&mut self.sequence, &mut self.pixels) {
            if lead > 0 {
                // The swap left our previous image in the slot. An empty buffer
                // before the first image counts as a change.
                let reported_slots = u128::from(self.fps) * u128::from(WRITER_LAG_NOTE_THRESHOLD.as_secs());
                if !last && lead >= reported_slots && selected.pixels != self.pixels {
                    self.early_slots = self.early_slots.max(lead);
                }
                mailbox.taken_early = self.sequence;
            }
            mailbox.first_evicted = None;
        }
    }
}

fn run_writer(
    shared: LosslessShared,
    halt_handle: Arc<AtomicBool>,
    ffmpeg: PathBuf,
    video_path: PathBuf,
    writer_child: Arc<Mutex<Option<FfmpegChildHandle>>>,
    audio_reader: Option<PipeReader>,
    fps: u32,
) -> Option<TempFile> {
    shared.inner.writer_ready.wait();
    let &t0 = shared.first_frame().get()?;

    // The first-frame signal follows publication. Only the dimensions are needed to start ffmpeg.
    let (width, height) = shared.mailbox().dimensions;
    if width == 0 || height == 0 {
        report_writer_error(
            &shared,
            &halt_handle,
            format!("Invalid frame dimensions: {width}x{height}"),
        );
        return None;
    }

    // Return the claim through the join handle even on spawn failure. The caller
    // can then distinguish an empty file we created from a late name collision.
    let video = match TempFile::create(&video_path) {
        Ok(video) => video,
        Err(error) => {
            report_writer_error(&shared, &halt_handle, format!("Could not start ffmpeg for lossless video: {error}"));
            return None;
        }
    };
    let input_options = shared.pace.input_options;
    let mut child = match spawn_video_encoder(&ffmpeg, width, height, &video, audio_reader, fps, input_options) {
        Ok(child) => child,
        Err(error) => {
            report_writer_error(&shared, &halt_handle, error);
            return Some(video);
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
            return Some(video);
        }
    };

    let write_error = write_video_frames(&shared, &halt_handle, t0, fps, |pixels| stdin.write_all(pixels));

    drop(stdin);
    let process_error = wait_for_child_timeout(&mut child, "lossless video encode")
        .and_then(|report| video.check_result(report, Operation::Video))
        .err();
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
    Some(video)
}

fn write_video_frames(
    shared: &LosslessShared,
    halt_handle: &AtomicBool,
    t0: Instant,
    fps: u32,
    mut write_frame: impl FnMut(&[u8]) -> io::Result<()>,
) -> Option<String> {
    let mut frame = WriterFrame::new(t0, fps);
    let mut frame_index = 0_u64;
    let mut stop_at = shared.writer_stop_instant();
    let mut stop_catch_up_frames = 0_u32;
    let mut catch_up_limit = None;
    // How far the next frame to write was behind the stop time when the stop was first seen.
    // Lag that was made up along the way, such as the lag from waiting for ffmpeg to start, is not included.
    let mut backlog_at_stop = None;
    // The length of the tail that could not be written when catching up at stop was cut off.
    let mut uncovered_tail = None;
    let mut write_error = None;
    loop {
        let deadline = frame_deadline(t0, frame_index, fps);
        if stop_at.is_none() {
            // Allow two frames for readback and publication without moving the output deadline.
            let read_at = frame_deadline(t0, frame_index.saturating_add(2), fps);
            // On Windows, a timed condition variable wait can wake one timer tick late.
            // That delay can approach the two-frame margin, especially on faster panels.
            // thread::sleep uses a high-resolution timer.
            if let Some(remaining) = read_at.checked_duration_since(Instant::now()) {
                thread::sleep(remaining);
            }
            stop_at = shared.end.observe(Instant::now()).copied();
        }
        if let Some(stop_at) = stop_at {
            if deadline > stop_at {
                break;
            }
            // A slow encoder must leave time to close the file before the stop gives up on it.
            let now = Instant::now();
            let (max_frames, catch_up_until) = *catch_up_limit.get_or_insert_with(|| {
                let (frames, time) = if shared.end.reason() == Some(crate::disk::ALMOST_FULL) {
                    // Leave space for FFmpeg to finish the file.
                    (fps, Duration::from_secs(1))
                } else {
                    (MAX_STOP_CATCH_UP_FRAMES, shared.pace.catch_up)
                };
                (frames, now + time)
            });
            if stop_catch_up_frames >= max_frames || now >= catch_up_until {
                uncovered_tail = Some(stop_at.saturating_duration_since(deadline));
                break;
            }
            backlog_at_stop.get_or_insert_with(|| stop_at.saturating_duration_since(deadline));
        }

        let last = stop_at.is_some_and(|stop_at| {
            frame_deadline(t0, frame_index.saturating_add(1), fps) > stop_at
        });
        if last {
            // A callback that passed its stop check may still hold the newest
            // image. Later callbacks see the stop and publish nothing.
            drop(shared.publishing());
        }
        frame.read(shared, frame_index, deadline, last);
        if let Err(error) = shared.write_frame(Instant::now(), || write_frame(&frame.pixels)) {
            write_error = Some(format!(
                "Could not send rawvideo to ffmpeg: {error}"
            ));
            shared.request_capture_stop();
            halt_handle.store(true, Ordering::Release);
            break;
        }
        shared.inner.frame_written.store(true, Ordering::Release);
        frame_index = frame_index.saturating_add(1);
        if stop_at.is_some() {
            stop_catch_up_frames = stop_catch_up_frames.saturating_add(1);
        }
    }
    let early = Duration::from_secs_f64(frame.early_slots as f64 / f64::from(fps));
    let paused = shared.end.latest_pause().is_some();
    if let Some(note) = writer_lag_note(
        backlog_at_stop.unwrap_or_default(), early, uncovered_tail, paused, frame.missed_before_pause,
    ) {
        shared.record_writer_note(note);
    }

    write_error
}

// While ffmpeg is behind, late frames carry later screen content, even if the writer catches up before
// the stop, and the tail not caught up at stop is not saved. Either way, finish the recording and report
// it as video/audio misalignment.
fn writer_lag_note(
    backlog_at_stop: Duration,
    early: Duration,
    uncovered_tail: Option<Duration>,
    paused: bool,
    missed_before_pause: bool,
) -> Option<String> {
    let early_note = if early >= WRITER_LAG_NOTE_THRESHOLD {
        format!(", screen changes up to {:.1} seconds early", early.as_secs_f64())
    } else {
        String::new()
    };
    if uncovered_tail.is_none() && early_note.is_empty() && !missed_before_pause
        && backlog_at_stop < WRITER_LAG_NOTE_THRESHOLD
    {
        return None;
    }
    let pause = if paused { ", the app paused briefly" } else { "" };
    let missing = if missed_before_pause { ", some screen changes before the pause may be missing" } else { "" };
    let tail = match uncovered_tail {
        Some(tail) => {
            let seconds = format!("{:.1}", tail.as_secs_f64());
            if seconds == "0.0" {
                ", and less than 0.1 seconds of video was lost at the end".to_string()
            } else {
                format!(", and the last {seconds} seconds were not saved")
            }
        }
        None => String::new(),
    };
    Some(format!(
        "Lossless encoding could not keep up with the recording ({:.1} seconds behind at stop{early_note}{pause}{missing}{tail}). Video and audio may be out of sync",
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
    shared.inner.writer_failed.store(true, Ordering::Release);
    shared.record_error(error);
    halt_handle.store(true, Ordering::Release);
}

fn spawn_video_encoder(
    ffmpeg: &Path,
    width: u32,
    height: u32,
    output: &TempFile,
    audio_reader: Option<PipeReader>,
    fps: u32,
    input_options: &[&str],
) -> Result<FfmpegChild, String> {
    let mut command = Command::new(ffmpeg);
    command
        .args(["-hide_banner", "-loglevel", "error"])
        .args(input_options)
        .args([
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgra",
            "-video_size",
        ])
        .arg(format!("{width}x{height}"))
        .arg("-framerate")
        .arg(fps.to_string())
        .args(["-i", "pipe:0"])
        .stdin(Stdio::piped());
    if let Some(reader) = audio_reader {
        // The sidecar writes to a file. Use its otherwise unused descriptor 1
        // as a second inherited read handle, without creating a named pipe.
        // The PCM format is known. Probing would stall the first video frames.
        // Without the small probe size, the WAV demuxer still holds back 32 packets
        // (about 3 seconds) to look for DTS, and FFmpeg stops reading video meanwhile.
        // One packet must fill a FLAC block (4608 stereo PCM16 samples) so
        // FFmpeg can resume reading video after the first 96 ms of audio.
        command
            .stdout(reader)
            .args(["-f", "wav", "-nofind_stream_info", "-probesize", "32"])
            .args(["-ignore_length", "1", "-max_size", "18432", "-i", "pipe:1"])
            .args(["-map", "0:v:0", "-map", "1:a:0"])
            .args(FLAC_OPTIONS);
    } else {
        command.stdout(Stdio::null());
    }
    command
        .args(["-pix_fmt", "gbrp", "-c:v", "utvideo", "-pred:v", "median"])
        .args(crate::recording::ffmpeg_threads(crate::settings::Codec::Lossless, width, height))
        .arg("-y")
        .arg(&output.path)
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

    // Cargo also puts optimized test executables outside the app directory.
    // A shipped build that kept this path could launch another executable placed at that path on
    // the machines it ships to (standard users can also create folders directly under C:\).
    #[cfg(any(debug_assertions, test))]
    {
        let development = PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/binaries/ffmpeg-x86_64-pc-windows-msvc.exe"
        ));
        if development.is_file() {
            return Ok(development);
        }
    }
    let place = if cfg!(any(debug_assertions, test)) {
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
    // Release the process lock before waiting so the outer stop timeout
    // can still kill FFmpeg. The duplicate is only used for notification.
    let handle = process.process.lock().unwrap_or_else(|e| e.into_inner())
        .child.as_handle().try_clone_to_owned().ok();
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
                wait_for_exit(handle.as_ref().map(AsHandle::as_handle), deadline);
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

fn read_ffmpeg_stderr(mut reader: impl Read, stderr: &Mutex<Vec<u8>>) -> io::Result<()> {
    let mut chunk = [0_u8; 4096];
    let mut scan = Vec::new();
    let mut output_failed = false;
    loop {
        let bytes = match reader.read(&mut chunk) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Ok(0) => return Ok(()),
            Ok(count) => &chunk[..count],
            Err(error) => return Err(error),
        };
        // Drain the pipe even after the excerpt is full. Leading blank lines
        // must not hide an error that would invalidate the mux.
        let mut buffer = stderr.lock().unwrap_or_else(|e| e.into_inner());
        let bytes = if buffer.is_empty() { bytes.trim_ascii_start() } else { bytes };
        const LIMIT: usize = 4 * STDERR_LIMIT;
        let remaining = LIMIT.saturating_sub(buffer.len());
        buffer.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
        if !output_failed {
            // An earlier diagnostic can fill the excerpt before the trailer
            // is written. Keep enough overlap for a message split across reads.
            scan.extend_from_slice(bytes);
            let text = String::from_utf8_lossy(&scan);
            if let Some(error) = crate::recording::ffmpeg_output_error(&text) {
                output_failed = true;
                if buffer.len() == LIMIT {
                    // Preserve the delimiter too, or the next read can
                    // become part of the same line.
                    let start = text.find(error).expect("diagnostic is part of the excerpt");
                    let tail = &text.as_bytes()[start..];
                    buffer.clear();
                    buffer.extend_from_slice(&tail[..tail.len().min(LIMIT)]);
                }
            }
            scan.drain(..scan.len().saturating_sub(32));
        }
    }
}

fn stderr_or_reader_error(stderr: String, result: thread::Result<io::Result<()>>) -> String {
    // Prefer the original diagnostic, but never treat a failed read as clean EOF.
    if !stderr.trim().is_empty() {
        return stderr;
    }
    match result {
        Ok(Ok(())) => stderr,
        Ok(Err(error)) => format!("Could not read ffmpeg stderr: {error}"),
        Err(_) => "The ffmpeg stderr reader thread terminated abnormally".to_string(),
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

    // A path of more than 260 characters needs the verbatim form, which canonicalize returns.
    let wide = |path: &Path| {
        let folder = path.parent().and_then(|folder| fs::canonicalize(folder).ok());
        let path = folder.zip(path.file_name()).map_or(path.to_owned(), |(folder, name)| folder.join(name));
        path.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>()
    };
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

// An unfinished header can still be followed by recoverable PCM.
// A failed size query (e.g. on a share) is never evidence that the WAV is empty.
fn recover_wav(wav: TempFile, size: std::io::Result<u64>) -> Option<UnmuxedAudio> {
    match size {
        Ok(bytes) if bytes <= WAV_HEADER_BYTES as u64 => {
            wav.remove(Some(WAV_HEADER_BYTES as u64));
            None
        }
        Ok(_) => Some(UnmuxedAudio::Kept {
            error: "Could not finalize the audio WAV".to_string(),
            wav_path: wav.path.display().to_string(),
        }),
        Err(_) => Some(UnmuxedAudio::Unverified { wav_path: wav.path.display().to_string() }),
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
pub(crate) mod tests {
    use super::*;
    use crate::audio::disk_wav_header;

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
            crate::recording::tests::claim_output_file(crate::settings::Codec::Lossless, &self.0.join("demo.mkv"))
                .expect("output claim should be created")
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn handler(shared: LosslessShared) -> LosslessHandler {
        LosslessHandler {
            shared,
            region: None,
            fps: 30,
            first_capture_ts: None,
            cadence: CaptureCadence::default(),
            geometry: None,
            readback: Readback::default(),
            staging: Vec::new(),
        }
    }

    pub(crate) fn write_test_video(tail: &mut LosslessTail, bytes: &[u8]) {
        let mut video = TempFile::create(&tail.paths.video_path).unwrap();
        video.file.write_all(bytes).unwrap();
        tail.video = Some(video);
    }

    pub(crate) fn fail_writer(shared: &LosslessShared, error: &str) {
        report_writer_error(shared, &Arc::new(AtomicBool::new(false)), error.to_string());
    }

    #[test]
    fn capture_slots_clamp_before_the_origin_and_allow_an_eighth_frame_early() {
        let origin = 10_000_000;
        for fps in [30, 60] {
            assert_eq!(capture_slot(0, origin, fps), 0);
            assert_eq!(capture_slot(origin - 1, origin, fps), 0);
            assert_eq!(capture_slot(origin, origin, fps), 0);
            assert_eq!(capture_slot(origin + 10_000_000, origin, fps), u128::from(fps));
        }
        assert_eq!(capture_slot(origin + 145_833, origin, 60), 0);
        assert_eq!(capture_slot(origin + 145_834, origin, 60), 1);
        assert_eq!(capture_slot(origin + 312_499, origin, 60), 1);
        assert_eq!(capture_slot(origin + 312_500, origin, 60), 2);
        assert_eq!(capture_slot(origin + 291_666, origin, 30), 0);
        assert_eq!(capture_slot(origin + 291_667, origin, 30), 1);
        assert_eq!(capture_slot(origin + 624_999, origin, 30), 1);
        assert_eq!(capture_slot(origin + 625_000, origin, 30), 2);
    }

    #[test]
    fn mailbox_replaces_the_same_slot_and_returns_the_evicted_buffer() {
        let mut mailbox = FrameMailbox::default();
        let mut staging = Vec::new();
        for (slot, value) in [(0, 1_u8), (2, 2), (3, 3), (3, 4), (5, 5)] {
            staging.clear();
            staging.push(value);
            let pixels = staging.as_ptr();
            mailbox.publish(slot, (1, 1), &mut staging);
            let published = mailbox.select(slot, false);
            assert_eq!(published.pixels.as_ptr(), pixels);
            assert_eq!(published.sequence, u64::from(value));
            match value {
                4 => assert_eq!(staging, [3]),
                5 => assert_eq!(staging, [1]),
                _ => assert!(staging.is_empty()),
            }
        }
        // Slot 3 was replaced in place, so only slot 0 has been evicted.
        assert_eq!(mailbox.select(0, false).pixels, [2]);
        assert_eq!(mailbox.select(2, false).pixels, [2]);
        assert_eq!(mailbox.select(3, false).pixels, [4]);
        assert_eq!(mailbox.select(5, false).pixels, [5]);
    }

    #[test]
    fn mailbox_chooses_the_latest_eligible_slot_or_the_oldest_if_behind() {
        let mut mailbox = FrameMailbox::default();
        mailbox.publish(0, (1, 1), &mut vec![0]);
        assert_eq!(mailbox.select(0, false).slot, 0);
        for slot in [4, 7, 9] {
            mailbox.publish(slot, (1, 1), &mut vec![slot as u8]);
        }
        // A late callback for an older slot must not reorder the retained frames.
        mailbox.publish(6, (1, 1), &mut vec![6]);
        for (index, expected) in [(1, 4), (4, 4), (6, 4), (7, 7), (8, 7), (9, 9), (10, 9)] {
            assert_eq!(mailbox.select(index, false).slot, expected);
        }
        assert_eq!(mailbox.select(8, true).slot, 9);
    }

    #[test]
    fn slow_encoder_start_can_still_read_the_first_nine_images() {
        let mut mailbox = FrameMailbox::default();
        for slot in 0..9 {
            mailbox.publish(slot, (1, 1), &mut vec![slot as u8]);
            assert_eq!(mailbox.extra, (slot as usize).saturating_sub(2));
        }
        for slot in 0..9 {
            assert_eq!(mailbox.select(slot, false).pixels, [slot as u8]);
        }
        assert_eq!(mailbox.extra, 6);
    }

    #[test]
    fn mailbox_limits_extra_images_to_64_mib() {
        const MIB: usize = 1024 * 1024;
        for (frame_bytes, depth) in [
            (1920 * 1080 * 4, 9),
            (2560 * 1440 * 4, 7),
            (3840 * 2160 * 4, 5),
            (16 * MIB, 7),
            (16 * MIB + 1, 6),
            (64 * MIB, 4),
            (64 * MIB + 1, 3),
        ] {
            for extra in 0..=6 {
                let mailbox = FrameMailbox { extra, ..FrameMailbox::default() };
                assert_eq!(
                    mailbox.can_grow(frame_bytes), 3 + extra < depth,
                    "{frame_bytes} bytes, {extra} extra"
                );
            }
        }
    }

    #[test]
    fn mailbox_extends_only_for_unread_images_and_stays_bounded() {
        let mut mailbox = FrameMailbox::default();
        for slot in 0..60 {
            mailbox.publish(slot, (1, 1), &mut vec![slot as u8]);
            mailbox.select(slot, false);
        }
        assert_eq!(mailbox.extra, 0);
        // The pipe stalls for nine more captures. Keep all nine, then
        // discard the oldest unread image on any further overrun.
        for slot in 60..69 {
            mailbox.publish(slot, (1, 1), &mut vec![slot as u8]);
        }
        assert_eq!(mailbox.extra, 6);
        assert_eq!(mailbox.first_evicted, None, "growing the mailbox discarded nothing");
        assert_eq!(mailbox.select(60, false).pixels, [60]);
        for slot in 69..100 {
            mailbox.publish(slot, (1, 1), &mut vec![slot as u8]);
        }
        assert_eq!(mailbox.extra, 6);
        assert_eq!(mailbox.first_evicted, Some(61));
        assert_eq!(mailbox.select(61, false).pixels, [91]);
        assert_eq!(mailbox.select(96, false).pixels, [96]);
        assert_eq!(mailbox.select(97, true).pixels, [99]);
    }

    #[test]
    fn an_image_taken_early_does_not_hide_the_first_unread_eviction() {
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let t0 = Instant::now();
        let mut writer = WriterFrame::new(t0, 30);
        for slot in 10..=18 {
            shared.mailbox().publish(slot, (1, 1), &mut vec![slot as u8]);
        }
        writer.read(&shared, 1, frame_deadline(t0, 1, 30), false);
        assert_eq!(writer.pixels, [10]);
        shared.mailbox().publish(19, (1, 1), &mut vec![19]);
        assert_eq!(shared.mailbox().first_evicted, None);
        shared.mailbox().publish(20, (1, 1), &mut vec![20]);
        assert_eq!(shared.mailbox().first_evicted, Some(11));
        writer.read(&shared, 2, frame_deadline(t0, 2, 30), false);
        assert_eq!(writer.pixels, [12]);
        assert_eq!(shared.mailbox().first_evicted, None);
    }

    #[test]
    fn holding_an_image_keeps_unread_evictions_for_the_next_pause() {
        const FPS: u32 = 30;
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let t0 = Instant::now();
        let mut writer = WriterFrame::new(t0, FPS);
        let at = |slot| frame_deadline(t0, slot, FPS);
        let publish = |slot: u64| shared.mailbox().publish(u128::from(slot), (1, 1), &mut vec![slot as u8]);
        publish(0);
        writer.read(&shared, 0, at(0), false);
        // The app pauses from 1 to 3 seconds. While the writer repeats its
        // first image, capture fills and overruns the mailbox at 3–6 seconds.
        shared.end.observe(at(30));
        for slot in 90..=180 {
            shared.end.observe(at(slot));
            publish(slot);
        }
        for slot in [5, 30] {
            writer.read(&shared, slot, at(slot), false);
            assert_eq!(writer.pixels, [0]);
            assert!(!writer.missed_before_pause);
            assert_eq!(shared.mailbox().first_evicted, Some(90));
        }
        // A second pause lasts from 6 to 8 seconds. Only the earlier
        // evictions predate this pause by at least two seconds.
        shared.end.observe(at(240));
        for slot in 240..=249 {
            publish(slot);
        }
        writer.read(&shared, 60, at(60), false);
        assert_eq!(writer.pixels, [0]);
        assert!(writer.missed_before_pause);
        writer.read(&shared, 240, at(240), false);
        assert_eq!(writer.pixels, [241]);
        assert_eq!(shared.mailbox().first_evicted, None);
        assert!(writer.missed_before_pause);
        assert_eq!(writer.early_slots, 0);
    }

    #[test]
    fn writer_owns_selected_pixels_across_eviction_and_recycles_its_old_buffer() {
        let mut mailbox = FrameMailbox::default();
        let mut staging = vec![1];
        let published = staging.as_ptr();
        mailbox.publish(0, (1, 1), &mut staging);
        let mut sequence = 0;
        let mut frame = vec![0];
        let spare = frame.as_ptr();
        mailbox.select(0, false).take_for_writer(&mut sequence, &mut frame);
        assert_eq!(frame.as_ptr(), published);
        // Simulate a blocked write while three more captures arrive.
        for slot in 1..=3 {
            staging.push(slot as u8);
            mailbox.publish(slot, (1, 1), &mut staging);
        }
        assert_eq!(staging.as_ptr(), spare);
        staging[0] = 99;
        assert_eq!(frame, [1]);
        mailbox.select(1, false).take_for_writer(&mut sequence, &mut frame);
        assert_eq!(frame, [1]);
        mailbox.select(2, true).take_for_writer(&mut sequence, &mut frame);
        assert_eq!(frame, [3]);
    }

    #[test]
    fn static_screen_reuses_the_writer_buffer_until_the_image_is_replaced() {
        let mut mailbox = FrameMailbox::default();
        mailbox.publish(0, (1, 1), &mut vec![1]);
        let mut sequence = 0;
        let mut frame = Vec::new();
        mailbox.select(0, false).take_for_writer(&mut sequence, &mut frame);
        assert_eq!(frame, [1]);
        // Mark the writer's buffer so an unnecessary copy is visible.
        frame[0] = 99;
        for slot in [1, 60, 60_000] {
            mailbox.select(slot, false).take_for_writer(&mut sequence, &mut frame);
            assert_eq!(frame, [99]);
        }
        mailbox.publish(0, (1, 1), &mut vec![2]);
        mailbox.select(60_001, false).take_for_writer(&mut sequence, &mut frame);
        assert_eq!(frame, [2]);
    }

    pub(crate) fn publish_test_frame(shared: &LosslessShared, started_at: Instant) -> Vec<u8> {
        let colors = [
            [0_u8, 0, 255, 255],
            [0, 255, 0, 255],
            [255, 0, 0, 255],
            [17, 93, 211, 255],
        ];
        let mut pixels: Vec<u8> = (0..16 * 16)
            .flat_map(|index| colors[index % colors.len()])
            .collect();
        let rgb = pixels
            .as_chunks::<4>().0.iter()
            .flat_map(|pixel| [pixel[2], pixel[1], pixel[0]])
            .collect();
        shared.mailbox().publish(0, (16, 16), &mut pixels);
        shared.inner.frame_received.store(true, Ordering::Release);
        shared.first_published(started_at);
        rgb
    }

    fn wait_for_writer(tail: &LosslessTail) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !tail.writer_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        tail.writer_finished()
    }

    // Use the same sidecar as the recorder, including when the test binary
    // and ffmpeg.exe are copied together to a disposable desktop.
    pub(crate) fn ffmpeg() -> Command {
        let mut command = Command::new(ffmpeg_path().expect("bundled ffmpeg should exist"));
        hide_console(&mut command);
        command
    }

    pub(crate) fn decode_rgb_and_timestamps(path: &Path) -> (Vec<u8>, Vec<f64>) {
        let decoded = ffmpeg()
            .args(["-hide_banner", "-i"])
            .arg(path)
            .args([
                "-map", "0:v:0", "-vf", "showinfo", "-fps_mode", "passthrough",
                "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1",
            ])
            .stdin(Stdio::null())
            .output().expect("test video should be decoded");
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
        let paths = temp_paths_for(&tail.paths.final_path).unwrap();
        for path in &paths {
            fs::write(path, b"unrelated").unwrap();
        }
        assert!(tail.create_wav(Arc::new(|_| {})).is_err());
        assert_eq!(tail.temp_paths(false), paths[0].display().to_string());
        assert_eq!(tail.cleanup_empty_temps(), None);
        for path in paths {
            assert_eq!(fs::read(path).unwrap(), b"unrelated");
        }
    }

    #[test]
    fn a_late_video_collision_fails_the_writer_without_touching_the_existing_file() {
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let mut tail = LosslessTail::start(
            shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), false, 30,
        ).unwrap();
        assert!(!tail.paths.video_path.exists());
        fs::write(&tail.paths.video_path, b"other video").unwrap();
        publish_test_frame(&shared, Instant::now());
        tail.stop_writer();
        assert!(tail.take_error().unwrap().contains("Could not start ffmpeg for lossless video"));
        assert!(tail.video.is_none());
        assert_eq!(tail.cleanup_empty_temps(), None);
        assert_eq!(fs::read(&tail.paths.video_path).unwrap(), b"other video");
    }

    #[test]
    fn a_writer_panic_preserves_the_recovery_hint_without_deleting_an_unverified_file() {
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let mut tail = LosslessTail::start(
            shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), false, 30,
        ).unwrap();
        tail.stop_writer();
        publish_test_frame(&shared, Instant::now());
        let path = tail.paths.video_path.clone();
        tail.writer = Some(thread::spawn(move || {
            let mut video = TempFile::create(&path).unwrap();
            video.file.write_all(b"frames").unwrap();
            panic!("writer lost its claim");
        }));
        tail.stop_writer();
        assert!(tail.take_error().unwrap().contains("terminated abnormally"));
        assert_eq!(tail.cleanup_empty_temps(), Some(tail.paths.video_path.display().to_string()));
        assert_eq!(fs::read(&tail.paths.video_path).unwrap(), b"frames");
    }

    #[test]
    fn reading_ffmpeg_errors_retries_interrupts_and_never_confuses_failure_with_eof() {
        struct Reader(u8);
        impl Read for Reader {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                self.0 += 1;
                match self.0 {
                    1 => Err(io::ErrorKind::Interrupted.into()),
                    2 => {
                        buffer.fill(b'\n');
                        Ok(buffer.len())
                    }
                    3 => {
                        buffer.fill(b'x');
                        Ok(buffer.len())
                    }
                    _ => Err(io::Error::other("pipe failed")),
                }
            }
        }
        let output = Mutex::new(Vec::new());
        let result = read_ffmpeg_stderr(Reader(0), &output);
        assert!(result.is_err(), "stopped draining after filling the excerpt");
        let detail = String::from_utf8(output.into_inner().unwrap()).unwrap();
        assert_eq!(stderr_or_reader_error(detail, Ok(result)), "x".repeat(4 * STDERR_LIMIT));
        assert_eq!(
            stderr_or_reader_error("\r\n".into(), Ok(Err(io::Error::other("pipe failed")))),
            "Could not read ffmpeg stderr: pipe failed"
        );
        assert_eq!(
            stderr_or_reader_error(String::new(), Err(Box::new(()))),
            "The ffmpeg stderr reader thread terminated abnormally"
        );
        assert_eq!(stderr_or_reader_error(String::new(), Ok(Ok(()))), "");
    }

    #[test]
    fn a_split_output_error_survives_a_full_stderr_excerpt() {
        let mut input = vec![b'x'; 4096 - b"\nError clos".len()];
        input.extend_from_slice(b"\nError closing file: File too large\n");
        input.extend_from_slice(&[b'y'; 4096]);
        let output = Mutex::new(Vec::new());
        read_ffmpeg_stderr(input.as_slice(), &output).unwrap();
        let bytes = output.into_inner().unwrap();
        assert!(bytes.len() <= 4 * STDERR_LIMIT);
        let errors = String::from_utf8(bytes).unwrap();
        assert_eq!(crate::recording::ffmpeg_output_error(&errors), Some("Error closing file: File too large"));
    }

    fn successful_exit(stderr: &str) -> ChildReport {
        use std::os::windows::process::ExitStatusExt;
        ChildReport { status: ExitStatus::from_raw(0), stderr: stderr.to_string() }
    }

    #[test]
    fn the_mux_rejects_any_error_but_the_initial_encode_requires_an_output_error() {
        let directory = TestDirectory::new();
        let mut output = TempFile::create(&directory.0.join("result.mkv")).unwrap();
        output.file.write_all(b"nonempty").unwrap();
        let error = "Input/output error\r\n";
        assert_eq!(output.check_result(successful_exit(error), Operation::Video), Ok(()));
        for diagnostic in [
            "Error writing trailer: No space left on device",
            "Error closing file: File too large",
            "Error muxing a packet",
        ] {
            let stderr = format!("[out#0/matroska @ 0x123] {diagnostic}\r\n");
            assert_eq!(
                output.check_result(successful_exit(&stderr), Operation::Video),
                Err(format!("The lossless video encode failed: {diagnostic}"))
            );
        }
        assert_eq!(output.check_result(successful_exit("\r\n"), Operation::Mux), Ok(()));
        assert_eq!(
            output.check_result(successful_exit(error), Operation::Mux),
            Err("The audio FLAC mux failed: Input/output error".into())
        );
    }

    #[test]
    fn a_missing_video_encoder_returns_its_empty_claim_for_cleanup() {
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        publish_test_frame(&shared, Instant::now());
        let path = directory.0.join("video.tmp.mkv");
        let video = run_writer(
            shared.clone(), Arc::new(AtomicBool::new(false)), directory.0.join("missing.exe"),
            path.clone(), Arc::new(Mutex::new(None)), None, 30,
        ).expect("the writer created the file before trying to spawn FFmpeg");
        assert!(shared.take_error().unwrap().contains("Could not start ffmpeg for lossless video"));
        assert_eq!(
            video.check_result(successful_exit(""), Operation::Video),
            Err("The lossless video encode failed: FFmpeg left an empty file".to_string())
        );
        assert!(video.remove(Some(0)));
        assert!(!path.exists());
    }

    #[test]
    fn retained_lossless_audio_callbacks_release_the_writer_state() {
        let directory = TestDirectory::new();
        let file = fs::File::create_new(directory.0.join("audio.wav")).expect("test WAV should be created");
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        shared.mailbox().publish(0, (1, 1), &mut vec![0; 4]);
        let writer_state = Arc::downgrade(&shared.inner);
        let error_sink = shared.audio_error_sink();
        let (wav, sink) = PcmWavFile::create(&file, error_sink.clone()).expect("test WAV should open");
        let (input, reader) = mpsc::sync_channel(1);
        let (sink, pipe) = stream_audio(input, sink).expect("test audio pipe should open");
        let mut reader = reader.recv().expect("the reader end of the audio pipe should be sent");
        error_sink("device removed".to_string());
        assert_eq!(shared.take_audio_error().as_deref(), Some("device removed"));

        let (resume, paused) = mpsc::channel::<()>();
        let audio = thread::spawn(move || {
            paused.recv().expect("the test should release the audio thread after writer teardown");
            error_sink("late device error".to_string());
            sink(&[0; 4])
        });
        wav.finalize().expect("the test WAV should finalize before the writer is dropped");
        drop(shared);
        let remaining = writer_state.strong_count();
        resume.send(()).expect("the audio thread should still hold the callbacks");
        let result = audio.join().expect("late audio callbacks should return without panicking");
        let mut streamed = Vec::new();
        reader.read_to_end(&mut streamed).expect("the test audio pipe should close cleanly");
        let bytes = pipe.writer.join().expect("the pipe writer should exit successfully");
        assert_eq!(remaining, 0, "the writer state should be freed while audio still holds its callbacks");
        assert_eq!(result, AudioSinkResult::Done, "late audio should see a finished WAV");
        assert_eq!(bytes, StreamedBytes::Exact(0), "late audio should send no PCM to the pipe");
    }

    #[test]
    fn a_late_mux_collision_saves_the_video_and_preserves_the_wav_and_other_file() {
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let mut tail = LosslessTail::start(
            shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), true, 30,
        ).unwrap();
        let (wav, sink) = tail.create_wav(Arc::new(|e| panic!("{e}"))).unwrap();
        assert!(sink(&[7; 1920]) == AudioSinkResult::Sent);
        wav.finalize().unwrap();
        // No live pipe, so the completed WAV must be muxed at stop.
        let rgb = publish_test_frame(&shared, Instant::now());
        tail.stop_writer();
        assert_eq!(tail.take_error(), None);
        assert_eq!(tail.streamed_bytes, StreamedBytes::AtMost(0));
        let wav = fs::read(&tail.paths.audio_path).unwrap();
        fs::write(&tail.paths.finalizing_path, b"other mux").unwrap();
        let Ok(saved) = tail.finalize_output() else { panic!("video was not saved") };
        assert!(matches!(saved.unmuxed_audio, Some(UnmuxedAudio::Kept { error, .. })
            if error.contains("Could not start the audio FLAC mux")));
        assert_eq!(fs::read(&tail.paths.finalizing_path).unwrap(), b"other mux");
        assert_eq!(fs::read(&tail.paths.audio_path).unwrap(), wav);
        assert_eq!(decode_rgb_and_timestamps(&tail.paths.final_path).0[..rgb.len()], rgb);
    }

    #[test]
    fn a_mux_starts_only_with_room_for_a_second_copy() {
        const NEEDED: u64 = 14 + WAV_HEADER_BYTES as u64 + 4 + crate::disk::RESERVE_BYTES;
        let short = "Not enough free space to combine the video with the WAV (estimated need: 0.1 GB)";
        for (free, starts) in [
            (Ok(NEEDED - 1), false), (Ok(NEEDED), true), (Err(io::ErrorKind::PermissionDenied.into()), true),
        ] {
            let directory = TestDirectory::new();
            let mut tail = LosslessTail::start(
                LosslessShared::new(Arc::new(OnceLock::new())), Arc::new(AtomicBool::new(false)),
                directory.output(), true, 30,
            ).unwrap();
            tail.stop_writer();
            write_test_video(&mut tail, b"original video");
            let (wav, sink) = tail.create_wav(Arc::new(|e| panic!("{e}"))).unwrap();
            assert!(sink(&[1; 4]) == AudioSinkResult::Sent);
            wav.finalize().unwrap();
            let original = fs::read(&tail.paths.audio_path).unwrap();
            let result = tail.publish_with_audio(WavPayload::Complete, |folder| {
                assert_eq!(folder, directory.0.as_path());
                free
            });
            let Ok(saved) = result else { panic!("video was not saved") };
            let Some(UnmuxedAudio::Kept { error, wav_path }) = saved.unmuxed_audio else { panic!("WAV not reported") };
            // FFmpeg cannot read this video, so a mux that starts fails.
            if starts {
                assert!(error.contains("The audio FLAC mux failed"), "{error}");
            } else {
                assert_eq!(error, short);
            }
            assert_eq!(Path::new(&wav_path), tail.paths.audio_path);
            assert!(!tail.paths.finalizing_path.exists());
            assert_eq!(fs::read(&tail.paths.final_path).unwrap(), b"original video");
            assert_eq!(fs::read(&tail.paths.audio_path).unwrap(), original);
        }
    }

    #[test]
    fn a_failed_mux_saves_the_video_and_preserves_the_wav() {
        let missing = "Could not start the audio FLAC mux: missing";
        for (report, contents, expected) in [
            (Ok(successful_exit("")), "", "The audio FLAC mux failed: FFmpeg left an empty file"),
            (Err(missing.to_string()), "", missing),
            (Ok(successful_exit("Input/output error\r\n")), "partial mux", "The audio FLAC mux failed: Input/output error"),
        ] {
            let directory = TestDirectory::new();
            let mut tail = LosslessTail::start(
                LosslessShared::new(Arc::new(OnceLock::new())), Arc::new(AtomicBool::new(false)),
                directory.output(), true, 30,
            ).unwrap();
            tail.stop_writer();
            write_test_video(&mut tail, b"original video");
            let (wav, sink) = tail.create_wav(Arc::new(|e| panic!("{e}"))).unwrap();
            assert!(sink(&[1; 4]) == AudioSinkResult::Sent);
            wav.finalize().unwrap();
            let original = fs::read(&tail.paths.audio_path).unwrap();
            let mut mux = tail.prepare_mux().unwrap();
            mux.file.write_all(contents.as_bytes()).unwrap();
            let Ok(saved) = tail.finish_mux(mux, report, WavPayload::Complete) else {
                panic!("video was not saved")
            };
            assert_eq!(Path::new(&saved.path), tail.paths.final_path);
            assert!(matches!(saved.unmuxed_audio, Some(UnmuxedAudio::Kept { error, wav_path })
                if error == expected && Path::new(&wav_path) == tail.paths.audio_path));
            assert!(!tail.paths.finalizing_path.exists());
            assert_eq!(fs::read(&tail.paths.final_path).unwrap(), b"original video");
            assert_eq!(fs::read(&tail.paths.audio_path).unwrap(), original);
        }
    }

    #[test]
    fn a_failed_setup_releases_empty_video_and_a_wav_header_for_an_immediate_retry() {
        let directory = TestDirectory::new();
        let mut tail = LosslessTail::start(
            LosslessShared::new(Arc::new(OnceLock::new())), Arc::new(AtomicBool::new(false)),
            directory.output(), true, 30,
        ).unwrap();
        tail.stop_writer();
        write_test_video(&mut tail, b"");
        let (wav, _) = tail.create_wav(Arc::new(|e| panic!("{e}"))).unwrap();
        wav.finalize().unwrap();
        assert!(fs::remove_file(&tail.paths.video_path).is_err());
        assert!(fs::remove_file(&tail.paths.audio_path).is_err());
        assert_eq!(tail.cleanup_empty_temps(), None);
        drop(tail);
        drop(directory.output());
    }

    #[test]
    fn an_unverified_wav_is_neither_muxed_nor_removed() {
        let directory = TestDirectory::new();
        let mut tail = LosslessTail::start(
            LosslessShared::new(Arc::new(OnceLock::new())), Arc::new(AtomicBool::new(false)),
            directory.output(), true, 30,
        ).unwrap();
        tail.stop_writer();
        write_test_video(&mut tail, b"finished video");
        let (wav, _) = tail.create_wav(Arc::new(|e| panic!("{e}"))).unwrap();
        wav.finalize().unwrap();
        // Simulate a replacement on a share that did not enforce deny-delete.
        let claim = tail.wav.as_mut().unwrap();
        claim.id = tail.video.as_ref().unwrap().id;
        let Ok(saved) = tail.finalize_output() else { panic!("video was not saved") };
        assert!(matches!(saved.unmuxed_audio, Some(UnmuxedAudio::Unverified { .. })));
        assert_eq!(fs::read(&tail.paths.final_path).unwrap(), b"finished video");
        assert_eq!(tail.cleanup_empty_temps(), Some(tail.paths.audio_path.display().to_string()));
        assert_eq!(fs::read(&tail.paths.audio_path).unwrap(), disk_wav_header(0));
    }

    #[test]
    fn wav_batches_loopback_packets_and_flushes_the_tail_before_patching_sizes() {
        let directory = TestDirectory::new();
        let path = directory.0.join("test.wav");
        let claim = TempFile::create(&path).unwrap();
        let (wav, sink) = PcmWavFile::create(&claim.file, Arc::new(|error| panic!("{error}"))).unwrap();
        let mut expected = Vec::new();
        for i in 0..23 {
            let packet = [i; 1920]; // 10 ms of 48 kHz stereo PCM
            assert!(sink(&packet) == AudioSinkResult::Sent);
            expected.extend_from_slice(&packet);
            if i == 8 {
                assert_eq!(fs::metadata(&path).unwrap().len(), WAV_HEADER_BYTES as u64);
            }
        }
        wav.finalize().unwrap();
        assert!(sink(&[0; 4]) == AudioSinkResult::Done);
        let bytes = fs::read(path).unwrap();
        assert_eq!(bytes[..WAV_HEADER_BYTES], disk_wav_header(expected.len() as u64));
        assert_eq!(&bytes[WAV_HEADER_BYTES..], expected);
    }

    #[test]
    fn bundled_ffmpeg_decodes_a_complete_rf64_wav_without_changing_the_pcm() {
        let directory = TestDirectory::new();
        let path = directory.0.join("audio.tmp.wav");
        let pcm: Vec<_> = (-4_800_i16..4_800).flat_map(i16::to_le_bytes).collect();
        let bytes = pcm.len() as u64;
        // Keep the production RF64 layout, but size all three ds64 fields for 100 ms of PCM.
        let mut wav = disk_wav_header(4_294_967_304).to_vec();
        assert_eq!(&wav[..4], b"RF64");
        wav[20..28].copy_from_slice(&(bytes + WAV_HEADER_BYTES as u64 - 8).to_le_bytes());
        wav[28..36].copy_from_slice(&bytes.to_le_bytes());
        wav[36..44].copy_from_slice(&(bytes / 4).to_le_bytes());
        wav.extend_from_slice(&pcm);
        fs::write(&path, wav).unwrap();
        assert_eq!(decode_pcm(&path), pcm);
    }

    #[test]
    fn a_failed_live_write_includes_the_whole_failed_packet_in_the_upper_bound() {
        use StreamedBytes::{AtMost, Exact};
        let header = wav_header(u32::MAX).len();
        for (capacity, expected) in [
            (header - 1, AtMost(0)),
            (header, AtMost(8)),
            (header + 4, AtMost(8)),
            (header + 8, AtMost(20)),
            (header + 16, AtMost(20)),
            (header + 24, Exact(24)),
        ] {
            let mut output = vec![0; capacity];
            let packets = [vec![1; 8], vec![2; 12], vec![3; 4]];
            assert_eq!(write_live_audio(&mut output[..], packets), expected);
        }
        assert_eq!(write_live_audio(io::sink(), []), Exact(0));
    }

    #[test]
    fn a_panicked_audio_writer_preserves_both_the_live_video_and_the_wav() {
        let directory = TestDirectory::new();
        let mut tail = LosslessTail::start(
            LosslessShared::new(Arc::new(OnceLock::new())), Arc::new(AtomicBool::new(false)),
            directory.output(), true, 30,
        ).unwrap();
        tail.audio_pipe = Some(AudioPipe {
            sender: std::sync::Weak::new(),
            writer: thread::spawn(|| panic!("unknown amount written")),
        });
        tail.stop_writer();
        assert_eq!(tail.streamed_bytes, StreamedBytes::AtMost(u64::MAX));
        write_test_video(&mut tail, b"live video");
        let (wav, sink) = tail.create_wav(Arc::new(|e| panic!("{e}"))).unwrap();
        assert!(sink(&[7; 1920]) == AudioSinkResult::Sent);
        wav.finalize().unwrap();
        let original = fs::read(&tail.paths.audio_path).unwrap();
        let Ok(saved) = tail.finalize_output() else { panic!("video was not saved") };
        assert!(matches!(saved.unmuxed_audio, Some(UnmuxedAudio::Kept { error, .. })
            if error.contains("Could not verify the live audio length")));
        assert_eq!(fs::read(&tail.paths.final_path).unwrap(), b"live video");
        assert_eq!(fs::read(&tail.paths.audio_path).unwrap(), original);
    }

    #[test]
    fn live_flac_preserves_pcm_and_publishes_the_original_video_file() {
        for samples in [0, 1, 4_607, 4_608, 48_007] {
            let directory = TestDirectory::new();
            let shared = LosslessShared::new(Arc::new(OnceLock::new()));
            let mut tail = LosslessTail::start(
                shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), true, 60,
            ).unwrap();
            let (wav, sink) = tail.create_wav(Arc::new(|e| panic!("{e}"))).unwrap();
            let sink = tail.audio_sink(sink);
            let pcm: Vec<_> = (0..samples * 2).flat_map(|i| (i as i16).to_le_bytes()).collect();
            let rgb = publish_test_frame(&shared, Instant::now() - Duration::from_secs(1));
            for packet in pcm.chunks(1_920) {
                assert!(sink(packet) == AudioSinkResult::Sent);
            }
            handler(shared.clone()).on_closed().unwrap();
            drop(sink);
            wav.finalize().unwrap();
            let finished = wait_for_writer(&tail);
            tail.stop_writer();
            assert!(finished, "automatic stop left an input open");
            assert_eq!(tail.take_error(), None);
            assert_eq!(tail.streamed_bytes, StreamedBytes::Exact(pcm.len() as u64));
            let original = fs::read(&tail.paths.video_path).unwrap();
            let Ok(saved) = tail.finalize_output() else { panic!("could not publish the MKV") };
            assert!(saved.unmuxed_audio.is_none());
            assert_eq!(fs::read(&tail.paths.final_path).unwrap(), original);
            assert!(!tail.paths.video_path.exists());
            assert!(!tail.paths.audio_path.exists());
            assert!(!tail.paths.finalizing_path.exists());
            let (pixels, timestamps) = decode_rgb_and_timestamps(&tail.paths.final_path);
            assert!(timestamps.len() >= 60);
            assert_eq!(pixels, rgb.repeat(timestamps.len()));
            for (index, time) in timestamps.iter().enumerate() {
                assert!((time - index as f64 / 60.0).abs() < 0.001);
            }
            assert_eq!(decode_pcm(&tail.paths.final_path), pcm);
        }
    }

    fn decode_pcm(path: &Path) -> Vec<u8> {
        let audio = ffmpeg()
            .args(["-nostdin", "-v", "error", "-xerror", "-i"])
            .arg(path)
            .args(["-map", "0:a:0", "-c:a", "pcm_s16le", "-f", "s16le", "pipe:1"])
            .output().unwrap();
        assert!(audio.status.success(), "{}", String::from_utf8_lossy(&audio.stderr));
        audio.stdout
    }

    #[test]
    fn manual_stop_closes_a_retained_sink_and_preserves_live_audio_after_a_device_error() {
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let mut tail = LosslessTail::start(
            shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), true, 60,
        ).unwrap();
        let (wav, sink) = tail.create_wav(Arc::new(|e| panic!("{e}"))).unwrap();
        let sink = tail.audio_sink(sink);
        publish_test_frame(&shared, Instant::now());
        let pcm = [37; 1920];
        assert!(sink(&pcm) == AudioSinkResult::Sent);
        shared.audio_error_sink()("device removed".to_string());
        wav.finalize().unwrap();
        tail.stop_writer();
        assert_eq!(tail.take_error(), None);
        assert_eq!(tail.take_audio_error().as_deref(), Some("device removed"));
        assert!(sink(&pcm) == AudioSinkResult::Done);
        let original = fs::read(&tail.paths.video_path).unwrap();
        let Ok(saved) = tail.finalize_after_audio_error() else { panic!("could not publish MKV") };
        assert!(saved.unmuxed_audio.is_none());
        assert_eq!(fs::read(&tail.paths.final_path).unwrap(), original);
        assert_eq!(decode_pcm(&tail.paths.final_path), pcm);
    }

    #[test]
    fn a_failed_recovery_wav_does_not_cut_off_live_flac() {
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let mut tail = LosslessTail::start(
            shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), true, 60,
        ).unwrap();
        let report = shared.audio_error_sink();
        let (wav, write) = tail.create_wav(report.clone()).unwrap();
        // Only the first packet reaches the recovery file.
        let sink = tail.audio_sink(Arc::new(move |packet| {
            if packet[0] == 1 {
                write(packet)
            } else {
                report("WAV write failed".into());
                AudioSinkResult::Failed
            }
        }));
        publish_test_frame(&shared, Instant::now());
        let pcm = [[1; 1920], [2; 1920], [3; 1920]];
        for packet in &pcm {
            assert!(sink(packet) == AudioSinkResult::Sent);
        }
        drop(sink);
        wav.finalize().unwrap();
        tail.stop_writer();
        assert_eq!(tail.take_error(), None);
        assert_eq!(tail.take_audio_error().as_deref(), Some("WAV write failed"));
        let Ok(saved) = tail.finalize_after_audio_error() else { panic!("failed to publish MKV") };
        assert!(matches!(saved.unmuxed_audio, Some(UnmuxedAudio::Kept { .. })));
        assert_eq!(decode_pcm(&tail.paths.audio_path), pcm[0]);
        assert_eq!(decode_pcm(&tail.paths.final_path), pcm.concat());
    }

    #[test]
    fn a_short_wav_or_partially_patched_header_cannot_truncate_live_audio() {
        for (available, expected) in [
            (960, Some(WavPayload::Complete)),
            (1920, Some(WavPayload::Prefix(960))),
            (1920, None),
        ] {
            let directory = TestDirectory::new();
            let shared = LosslessShared::new(Arc::new(OnceLock::new()));
            let mut tail = LosslessTail::start(
                shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), true, 60,
            ).unwrap();
            let path = tail.paths.audio_path.clone();
            let (wav, sink) = tail.create_wav(Arc::new(|e| panic!("{e}"))).unwrap();
            let sink = tail.audio_sink(sink);
            publish_test_frame(&shared, Instant::now());
            let pcm = [42; 1920];
            assert!(sink(&pcm) == AudioSinkResult::Sent);
            drop(sink);
            wav.finalize().unwrap();
            tail.stop_writer();
            assert_eq!(tail.take_error(), None);
            let original = fs::read(&tail.paths.video_path).unwrap();
            let mut shortened = disk_wav_header(960).to_vec();
            if expected.is_none() {
                // The two length fields disagree after an interrupted rewrite.
                shortened[4..8].copy_from_slice(&disk_wav_header(1920)[4..8]);
            }
            shortened.extend_from_slice(&pcm[..available]);
            fs::write(&path, &shortened).unwrap();
            assert_eq!(tail.muxable_audio(), expected);
            let Ok(saved) = tail.finalize_after_audio_error() else { panic!("failed to publish MKV") };
            assert!(matches!(saved.unmuxed_audio,
                Some(UnmuxedAudio::Kept { wav_path, .. }) if Path::new(&wav_path) == path
            ));
            assert_eq!(fs::read(&path).unwrap(), shortened);
            assert_eq!(fs::read(&tail.paths.final_path).unwrap(), original);
            assert_eq!(decode_pcm(&tail.paths.final_path), pcm);
        }
    }

    #[test]
    fn a_failed_live_pipe_allows_a_mux_only_if_the_wav_cannot_shorten_the_audio() {
        // FFmpeg receives 1920 bytes. Only half of the second packet fits,
        // so the writer must allow for as many as 1924 when choosing a track.
        for (declared, available) in [(960, 960), (1920, 1928), (1924, 1924), (1924, 1928), (1928, 1928)] {
            let directory = TestDirectory::new();
            let shared = LosslessShared::new(Arc::new(OnceLock::new()));
            let mut tail = LosslessTail::start(
                shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), true, 30,
            ).unwrap();
            let (reader, mut pipe) = io::pipe().unwrap();
            tail.audio_input.take().unwrap().send(reader).unwrap();
            tail.audio_pipe = Some(AudioPipe {
                sender: std::sync::Weak::new(),
                writer: thread::spawn(move || {
                    let mut live = vec![0; wav_header(u32::MAX).len() + 1920];
                    let result = write_live_audio(&mut live[..], [vec![42; 1916], vec![42; 8]]);
                    pipe.write_all(&live).unwrap();
                    result
                }),
            });
            let (wav, sink) = tail.create_wav(Arc::new(|e| panic!("{e}"))).unwrap();
            assert!(sink(&vec![42; available]) == AudioSinkResult::Sent);
            wav.finalize().unwrap();
            let path = &tail.paths.audio_path;
            let mut bytes = fs::read(path).unwrap();
            bytes[..WAV_HEADER_BYTES].copy_from_slice(&disk_wav_header(declared as u64));
            fs::write(path, &bytes).unwrap();
            publish_test_frame(&shared, Instant::now());
            tail.stop_writer();
            assert_eq!(tail.take_error(), None);
            assert_eq!(tail.streamed_bytes, StreamedBytes::AtMost(1924));
            let original = fs::read(&tail.paths.video_path).unwrap();
            let Ok(saved) = tail.finalize_after_audio_error() else { panic!("failed to publish video") };
            let kept = match saved.unmuxed_audio {
                Some(UnmuxedAudio::Kept { error, wav_path }) => {
                    assert_eq!(Path::new(&wav_path), tail.paths.audio_path);
                    assert_eq!(fs::read(&tail.paths.audio_path).unwrap(), bytes);
                    Some(error)
                }
                Some(UnmuxedAudio::Unverified { .. }) => panic!("verified WAV lost"),
                None => {
                    assert!(!tail.paths.audio_path.exists());
                    None
                }
            };
            if declared < 1924 {
                assert!(kept.unwrap().contains("Could not verify the live audio length"));
                assert_eq!(fs::read(&tail.paths.final_path).unwrap(), original);
                assert_eq!(decode_pcm(&tail.paths.final_path), [42; 1920]);
            } else {
                let partial = "Only part of the WAV audio was muxed";
                assert_eq!(kept.as_deref(), (declared < available).then_some(partial));
                assert_eq!(decode_pcm(&tail.paths.final_path), vec![42; declared]);
            }
        }
    }

    #[test]
    fn the_first_100_ms_of_audio_are_enough_for_video_to_keep_flowing() {
        const FRAME_BYTES: usize = 256 * 256 * 4;
        let directory = TestDirectory::new();
        let (reader, mut audio) = io::pipe().unwrap();
        let output = TempFile::create(&directory.0.join("live.mkv")).unwrap();
        let mut child = spawn_video_encoder(&ffmpeg_path().unwrap(), 256, 256, &output, Some(reader), 60, &[]).unwrap();
        let mut video = child.take_stdin().unwrap();
        let (sender, accepted) = mpsc::channel();
        let writer = thread::spawn(move || {
            for _ in 0..15 {
                video.write_all(&[0; FRAME_BYTES]).unwrap();
            }
            sender.send(()).unwrap();
        });
        audio.write_all(&wav_header(u32::MAX)).unwrap();
        let pcm: Vec<_> = (0..9_600_i16).flat_map(i16::to_le_bytes).collect();
        audio.write_all(&pcm).unwrap();
        // The audio input stays open without more data, as in a live recording.
        let result = accepted.recv_timeout(Duration::from_secs(10));
        drop(audio);
        writer.join().unwrap();
        assert!(wait_for_child_timeout(&mut child, "test encode").unwrap().status.success());
        assert!(result.is_ok(), "FFmpeg held the video back until it had more audio");
        assert_eq!(decode_pcm(&output.path), pcm);
    }

    #[test]
    fn three_seconds_of_audio_wait_for_a_late_encoder() {
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let mut tail = LosslessTail::start(
            shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), true, 30,
        ).unwrap();
        let (wav, sink) = tail.create_wav(Arc::new(|e| panic!("{e}"))).unwrap();
        let sink = tail.audio_sink(sink);
        // Without a first frame there is no FFmpeg that reads the pipe.
        let pcm: Vec<_> = (0..300_u16).flat_map(|value| [value as u8; 1_920]).collect();
        for packet in pcm.chunks(1_920) {
            assert!(sink(packet) == AudioSinkResult::Sent);
        }
        publish_test_frame(&shared, Instant::now() - Duration::from_millis(100));
        drop(sink);
        wav.finalize().unwrap();
        tail.stop_writer();
        assert_eq!(tail.take_error(), None);
        assert_eq!(tail.streamed_bytes, StreamedBytes::Exact(pcm.len() as u64));
        assert_eq!(decode_pcm(&tail.paths.video_path), pcm);
    }

    #[test]
    fn live_audio_queue_limits_bytes_and_packet_count_and_releases_both_on_read() {
        let (queue, mut packets) = LiveAudioQueue::new();
        for _ in 0..1_279 {
            assert!(queue.try_send(&[1; 19_200]));
        }
        for _ in 0..10 {
            assert!(queue.try_send(&[2; 1_920]));
        }
        assert!(!queue.try_send(&[3; 4]));
        assert_eq!(packets.next().unwrap(), [1; 19_200]);
        assert!(queue.try_send(&[4; 19_200]));

        let (queue, mut packets) = LiveAudioQueue::new();
        for _ in 0..2_560 {
            assert!(queue.try_send(&[5; 4]));
        }
        assert!(!queue.try_send(&[6; 4]));
        assert_eq!(packets.next().unwrap(), [5; 4]);
        assert!(queue.try_send(&[7; 4]));
        drop(packets);
        assert!(!queue.try_send(&[8; 4]));
    }

    #[test]
    fn small_packets_survive_a_backlog_without_remuxing_the_video() {
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let mut tail = LosslessTail::start(
            shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), true, 30,
        ).unwrap();
        let (wav, sink) = tail.create_wav(Arc::new(|e| panic!("{e}"))).unwrap();
        let sink = tail.audio_sink(sink);
        // Delay the reader until all 1,500 ten-millisecond packets are waiting.
        let pcm: Vec<_> = (0..1_500_u16).flat_map(|value| [value as u8; 1_920]).collect();
        for packet in pcm.chunks(1_920) {
            assert!(sink(packet) == AudioSinkResult::Sent);
        }
        drop(sink);
        wav.finalize().unwrap();
        let end = shared.end.end(Instant::now(), None);
        let rgb = publish_test_frame(&shared, end - Duration::from_millis(100));
        tail.stop_writer();
        assert_eq!(tail.take_error(), None);
        let original = fs::read(&tail.paths.video_path).unwrap();
        let Ok(saved) = tail.finalize_output() else { panic!("could not publish the MKV") };
        assert!(saved.unmuxed_audio.is_none());
        assert_eq!(decode_pcm(&tail.paths.final_path), pcm);
        let (pixels, timestamps) = decode_rgb_and_timestamps(&tail.paths.final_path);
        assert_eq!(timestamps.len(), 4);
        assert_eq!(pixels, rgb.repeat(4));
        assert_eq!(tail.streamed_bytes, StreamedBytes::Exact(pcm.len() as u64));
        assert!(fs::read(&tail.paths.final_path).unwrap() == original, "the MKV was rewritten");
    }

    #[test]
    fn a_backed_up_audio_pipe_recovers_the_whole_wav_at_stop() {
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let mut tail = LosslessTail::start(
            shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), true, 30,
        ).unwrap();
        let (wav, sink) = tail.create_wav(Arc::new(|e| panic!("{e}"))).unwrap();
        let sink = tail.audio_sink(sink);
        // Hold back the first frame so FFmpeg cannot drain the pipe.
        let pcm: Vec<_> = (0..1_300_u16).flat_map(|value| [value as u8; 19_200]).collect();
        for packet in pcm.chunks(19_200) {
            assert!(sink(packet) == AudioSinkResult::Sent);
        }
        let rgb = publish_test_frame(&shared, Instant::now() - Duration::from_millis(100));
        drop(sink);
        wav.finalize().unwrap();
        tail.stop_writer();
        assert_eq!(tail.take_error(), None);
        let StreamedBytes::Exact(streamed) = tail.streamed_bytes else { panic!("pipe write failed") };
        let streamed = streamed as usize;
        assert!(streamed > 0 && streamed < pcm.len());
        assert_eq!(decode_pcm(&tail.paths.video_path), &pcm[..streamed]);
        let Ok(saved) = tail.finalize_output() else { panic!("could not publish the MKV") };
        assert!(saved.unmuxed_audio.is_none());
        assert_eq!(decode_pcm(&tail.paths.final_path), pcm);
        let (pixels, timestamps) = decode_rgb_and_timestamps(&tail.paths.final_path);
        assert!(timestamps.len() >= 3);
        assert_eq!(pixels, rgb.repeat(timestamps.len()));
        assert!(!tail.paths.audio_path.exists());
    }

    #[test]
    fn audio_error_keeps_the_original_wav_when_only_a_prefix_can_be_muxed() {
        for (declared, expected) in [
            (1920, Some(WavPayload::Prefix(1920))),
            (9600, Some(WavPayload::Complete)),
            (9604, None),
        ] {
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
            let (wav, sink) = tail.create_wav(Arc::new(|_| {})).unwrap();
            assert!(sink(&[1; 9600]) == AudioSinkResult::Sent);
            drop(sink);
            wav.finalize().unwrap();
            let mut bytes = fs::read(&path).unwrap();
            bytes[..WAV_HEADER_BYTES].copy_from_slice(&disk_wav_header(declared));
            fs::write(&path, &bytes).unwrap();
            assert_eq!(tail.muxable_audio(), expected);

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
            let audio = ffmpeg()
                .args(["-nostdin", "-v", "error", "-xerror", "-i"])
                .arg(&tail.paths.final_path)
                .args(["-map", "0:a:0", "-c:a", "pcm_s16le", "-f", "s16le", "pipe:1"])
                .output().unwrap();
            if declared <= 9600 {
                assert!(audio.status.success(), "{}", String::from_utf8_lossy(&audio.stderr));
                assert_eq!(audio.stdout, &bytes[WAV_HEADER_BYTES..WAV_HEADER_BYTES + declared as usize]);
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
        let header = WAV_HEADER_BYTES as u64;
        for length in [0, header, header + 1] {
            let wav = TempFile::create(&path).unwrap();
            wav.file.set_len(length).unwrap();
            let recovery = recover_wav(wav, Ok(length));
            assert_eq!(matches!(recovery, Some(UnmuxedAudio::Kept { .. })), length > header);
            assert_eq!(path.exists(), length > header);
        }
        for kind in [ErrorKind::PermissionDenied, ErrorKind::Other, ErrorKind::NotFound] {
            let path = directory.0.join(format!("{kind:?}.wav"));
            let mut wav = TempFile::create(&path).unwrap();
            wav.file.write_all(&[1; WAV_HEADER_BYTES + 1]).unwrap();
            let recovery = recover_wav(wav, Err(kind.into()));
            assert!(matches!(recovery, Some(UnmuxedAudio::Unverified { wav_path }) if Path::new(&wav_path) == path));
            assert_eq!(fs::read(&path).unwrap(), [1; WAV_HEADER_BYTES + 1]);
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
            write_test_video(&mut tail, b"recording");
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
    fn writer_waits_two_frames_for_late_slot_publication() {
        const FPS: u32 = 30;
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let mut tail = LosslessTail::start(
            shared.clone(),
            Arc::new(AtomicBool::new(false)),
            directory.output(),
            false,
            FPS,
        )
        .unwrap();
        let t0 = Instant::now();
        let first = publish_test_frame(&shared, t0);
        // Publish slot 1 at about 77 ms, after d(2) but before its read at d(3) (100 ms).
        let publish_at = frame_deadline(t0, 2, FPS) + Duration::from_millis(10);
        thread::sleep(publish_at.saturating_duration_since(Instant::now()));
        shared.mailbox().publish(1, (16, 16), &mut vec![255; 16 * 16 * 4]);

        // Keep slot 1 away from the special handling of the last eligible slot at stop.
        thread::sleep(frame_deadline(t0, 4, FPS).saturating_duration_since(Instant::now()));
        tail.signal_writer_stop();
        let finished = wait_for_writer(&tail);
        tail.stop_writer();
        assert!(finished);
        assert!(tail.take_error().is_none());
        let (decoded, timestamps) = decode_rgb_and_timestamps(&tail.paths.video_path);
        assert!(timestamps.len() >= 4);
        let mut frames = decoded.chunks_exact(first.len());
        assert_eq!(frames.next().unwrap(), first);
        assert_eq!(frames.next().unwrap(), vec![255; first.len()]);
    }

    #[test]
    fn stopped_writer_uses_the_newest_image_only_for_the_last_eligible_slot() {
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let stop_at = Instant::now();
        // At 60 fps slot 3 starts exactly at the stop, with slot 4 already published.
        let first = publish_test_frame(&shared, stop_at - Duration::from_millis(50));
        shared.mailbox().publish(2, (16, 16), &mut vec![255; 16 * 16 * 4]);
        shared.mailbox().publish(4, (16, 16), &mut vec![0; 16 * 16 * 4]);
        shared.end.end(stop_at, None);
        handler(shared.clone()).on_closed().unwrap();
        let mut tail = LosslessTail::start(
            shared, Arc::new(AtomicBool::new(false)), directory.output(), false, 60,
        ).unwrap();
        let finished = wait_for_writer(&tail);
        tail.stop_writer();
        assert!(finished);
        assert!(tail.take_error().is_none());
        let (decoded, timestamps) = decode_rgb_and_timestamps(&tail.paths.video_path);
        assert_eq!(timestamps.len(), 4);
        let white = vec![255; first.len()];
        let black = vec![0; first.len()];
        assert_eq!(decoded, [first.clone(), first, white, black].concat());
    }

    #[test]
    fn manual_stop_during_the_first_readback_waits_for_publication() {
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let at = Instant::now();
        shared.signal_downstream_stop();
        let mut tail = LosslessTail::start(
            shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), false, 60,
        ).unwrap();
        assert!(shared.inner.writer_ready.get().is_none());
        let first = publish_test_frame(&shared, at);
        tail.stop_writer();
        assert_eq!(tail.take_error(), None);
        let (pixels, times) = decode_rgb_and_timestamps(&tail.paths.video_path);
        assert!(!times.is_empty());
        assert_eq!(pixels, first.repeat(times.len()));
    }

    enum AudioSetup {
        Off,
        NoSamples,
        Failed,
    }

    fn check_first_frame_at_delayed_stop(audio: AudioSetup) {
        let with_audio = !matches!(audio, AudioSetup::Off);
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let mut tail = LosslessTail::start(
            shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), with_audio, 30,
        ).unwrap();
        let wav = with_audio.then(|| {
            let (wav, sink) = tail.create_wav(Arc::new(|e| panic!("{e}"))).unwrap();
            drop(tail.audio_sink(sink));
            wav
        });

        // Stop sampled its clock first, but the first callback passed its end
        // check before the stopping thread could latch that timestamp.
        let callback_at = Instant::now();
        let stop_at = callback_at - Duration::from_millis(1);
        let publishing = shared.publishing();
        assert!(!handler(shared.clone()).ended(callback_at));
        shared.inner.frame_received.store(true, Ordering::Release);
        shared.end.end(stop_at, None);
        let rgb = publish_test_frame(&shared, callback_at);
        drop(publishing);

        if let Some(wav) = wav {
            wav.finalize().unwrap();
        }
        tail.stop_writer();
        assert!(!tail.never_received());
        assert_eq!(tail.take_error(), None);
        let saved = if matches!(audio, AudioSetup::Failed) {
            tail.finalize_after_audio_error()
        } else {
            tail.finalize_output()
        };
        let saved = saved.unwrap_or_else(|kept| panic!("{}", kept.error));
        assert!(saved.unmuxed_audio.is_none());
        assert!(!tail.paths.audio_path.exists());
        let (decoded, times) = decode_rgb_and_timestamps(&tail.paths.final_path);
        assert_eq!(times, [0.0]);
        assert_eq!(decoded, rgb);
    }

    #[test]
    fn a_delayed_stop_keeps_the_first_accepted_frame() {
        check_first_frame_at_delayed_stop(AudioSetup::Off);
    }

    #[test]
    fn a_delayed_stop_keeps_the_first_accepted_frame_before_audio_samples_arrive() {
        check_first_frame_at_delayed_stop(AudioSetup::NoSamples);
    }

    #[test]
    fn a_delayed_stop_after_audio_setup_fails_keeps_the_first_accepted_frame() {
        check_first_frame_at_delayed_stop(AudioSetup::Failed);
    }

    #[test]
    fn the_last_image_waits_for_a_callback_that_was_already_running_at_stop() {
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let first = publish_test_frame(&shared, Instant::now());
        let callback = shared.publishing();
        let mut tail = LosslessTail::start(
            shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), false, 60,
        ).unwrap();
        thread::sleep(Duration::from_millis(100));
        // Neither ending may need the lock: both also run while a callback is reading back.
        tail.signal_writer_stop();
        handler(shared.clone()).on_closed().unwrap();
        thread::sleep(Duration::from_millis(300));
        assert!(!tail.writer_finished(), "the writer did not wait for the callback");
        shared.mailbox().publish(1_000, (16, 16), &mut vec![255; 16 * 16 * 4]);
        drop(callback);
        tail.stop_writer();
        assert_eq!(tail.take_error(), None);
        let (pixels, _) = decode_rgb_and_timestamps(&tail.paths.video_path);
        let frames: Vec<_> = pixels.chunks_exact(first.len()).collect();
        assert_eq!(*frames.last().unwrap(), vec![255; first.len()]);
        assert_eq!(frames[frames.len() - 2], first);
        assert_eq!(tail.take_writer_note(), None);
    }

    #[test]
    fn a_writer_behind_two_pauses_holds_its_image_until_the_latest_resume() {
        const FPS: u32 = 30;
        // The last observation before the second pause is at slot 180.
        for (stop_at_resume, extra_slot, missing) in [
            (true, None, false),
            (false, None, false),
            (false, Some(120), true),   // Unread image exactly 2 s before the pause.
            (false, Some(121), false),  // Less than 2 s before the pause.
            (false, Some(240), false),  // Only images from the resume were discarded.
        ] {
            let directory = TestDirectory::new();
            let shared = LosslessShared::new(Arc::new(OnceLock::new()));
            let mut tail = LosslessTail::start(
                shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), false, FPS,
            ).unwrap();
            let t0 = Instant::now();
            let first = publish_test_frame(&shared, t0);
            // Block the writer only after it owns the first image. Advance the
            // shared clock and evict that image before it can read again.
            let mut mailbox = loop {
                let mailbox = shared.mailbox();
                if mailbox.last_read.is_some() {
                    break mailbox;
                }
                drop(mailbox);
                assert!(t0.elapsed() < Duration::from_secs(5), "the first image was never read");
                thread::sleep(Duration::from_millis(5));
            };
            // Keep the clock active from the first resume through the
            // extra capture at slot 120 or 121, up to the second pause.
            for tick in 6..=12 {
                shared.end.observe(t0 + Duration::from_millis(tick * 500));
            }
            let resume = t0 + Duration::from_secs(8);
            let oldest = if stop_at_resume {
                // A retained image from before the pause remains eligible at slot 180.
                // The last slot begins just before the second resume.
                shared.end.end(resume + Duration::from_millis(10), None);
                180
            } else {
                shared.end.observe(resume);
                shared.end.end(frame_deadline(t0, 244, FPS), None);
                241
            };
            for slot in extra_slot.into_iter().chain([oldest]).chain(242..=249) {
                mailbox.publish(slot, (16, 16), &mut vec![slot as u8; 16 * 16 * 4]);
            }
            drop(mailbox);
            tail.stop_writer();
            assert_eq!(tail.take_error(), None);
            let note = tail.take_writer_note().unwrap();
            assert!(note.contains("the app paused briefly") && !note.contains("seconds early"), "{note}");
            assert_eq!(note.contains("screen changes before the pause may be missing"), missing, "{note}");
            let (pixels, times) = decode_rgb_and_timestamps(&tail.paths.video_path);
            assert_eq!(times.len(), if stop_at_resume { 241 } else { 245 });
            assert_eq!(pixels.len(), first.len() * times.len());
            let mut frames = pixels.chunks_exact(first.len());
            let held = if stop_at_resume { 180 } else { 240 };
            assert!(frames.by_ref().take(held).all(|frame| frame == first));
            if stop_at_resume {
                assert!(frames.by_ref().take(60).all(|frame| frame == [180; 16 * 16 * 3]));
            } else {
                // At the resume itself the usual oldest-available fallback applies.
                for gray in [241, 241, 242, 243] {
                    assert_eq!(frames.next().unwrap(), [gray; 16 * 16 * 3]);
                }
            }
            assert_eq!(frames.next().unwrap(), [249; 16 * 16 * 3]);
        }
    }

    #[test]
    fn a_pause_before_the_first_write_still_supplies_a_full_frame() {
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let t0 = Instant::now();
        publish_test_frame(&shared, t0);
        shared.end.observe(t0);
        // Even the first image was evicted. No previous pixels exist to repeat.
        for slot in 40..=48 {
            shared.mailbox().publish(slot, (16, 16), &mut vec![slot as u8; 16 * 16 * 4]);
        }
        shared.end.end(frame_deadline(t0, 35, 30), None);
        let mut tail = LosslessTail::start(
            shared, Arc::new(AtomicBool::new(false)), directory.output(), false, 30,
        ).unwrap();
        tail.stop_writer();
        assert_eq!((tail.take_error(), tail.take_writer_note()), (None, None));
        let (pixels, times) = decode_rgb_and_timestamps(&tail.paths.video_path);
        assert_eq!(times.len(), 36);
        let mut frames = pixels.chunks_exact(16 * 16 * 3);
        assert!(frames.by_ref().take(35).all(|frame| frame == [40; 16 * 16 * 3]));
        assert_eq!(frames.next().unwrap(), [48; 16 * 16 * 3]);
    }

    #[test]
    fn images_far_ahead_of_their_frames_are_reported_after_the_writer_catches_up() {
        const FPS: u32 = 30;
        for (last_slot, expected) in [
            // A stall that kept only the images of slots 82 to 90 for frame 0.
            (90, Some("seconds behind at stop, screen changes up to 2.7 seconds early). Video")),
            // The same stall over a still screen.
            (0, None),
        ] {
            let directory = TestDirectory::new();
            let shared = LosslessShared::new(Arc::new(OnceLock::new()));
            let started_at = Instant::now() - Duration::from_secs(3);
            publish_test_frame(&shared, started_at);
            for slot in (80..=last_slot).chain([last_slot]) {
                shared.mailbox().publish(slot, (16, 16), &mut vec![slot as u8; 16 * 16 * 4]);
            }
            let mut tail = LosslessTail::start(
                shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), false, FPS,
            ).unwrap();
            // Keep the clock active while the writer catches up to the current slot.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let last_read = shared.mailbox().last_read;
                let now = Instant::now();
                shared.end.observe(now);
                if last_read.is_some_and(|slot| {
                    now.saturating_duration_since(frame_deadline(started_at, slot as u64, FPS))
                        < Duration::from_millis(250)
                }) {
                    shared.end.end(now, None);
                    break;
                }
                assert!(now < deadline, "expected the writer to catch up within 250 ms, last read slot: {last_read:?}");
                thread::sleep(Duration::from_millis(5));
            }
            tail.stop_writer();
            assert_eq!(tail.take_error(), None, "expected the writer to finish without an error");
            let note = tail.take_writer_note();
            if let Some(expected) = expected {
                assert!(
                    note.as_deref().is_some_and(|note| note.contains(expected)),
                    "expected a writer note containing {expected:?}, got {note:?}"
                );
            } else {
                assert_eq!(note, None, "expected no writer note for a still screen");
            }
        }

        // New captures can also repeat the pixels, for example when only the screen outside a region changes.
        for changed_slot in [None, Some(204)] {
            let directory = TestDirectory::new();
            let shared = LosslessShared::new(Arc::new(OnceLock::new()));
            publish_test_frame(&shared, Instant::now());
            let still = shared.mailbox().frames[0].pixels.clone();
            let mut tail = LosslessTail::start(
                shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), false, FPS,
            ).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut mailbox = loop {
                let mailbox = shared.mailbox();
                if mailbox.last_read.is_some() {
                    break mailbox;
                }
                drop(mailbox);
                let now = Instant::now();
                shared.end.observe(now);
                assert!(now < deadline, "expected the writer to read the first image, got no slot");
                thread::sleep(Duration::from_millis(5));
            };
            let last_read = mailbox.last_read;
            // Evict the first image so the next read uses slot 204 long before its time.
            for slot in 200..=212 {
                let mut pixels = if changed_slot == Some(slot) { vec![255; still.len()] } else { still.clone() };
                mailbox.publish(slot, (16, 16), &mut pixels);
            }
            drop(mailbox);
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let current = shared.mailbox().last_read;
                let now = Instant::now();
                shared.end.observe(now);
                if current != last_read {
                    shared.end.end(now, None);
                    break;
                }
                assert!(now < deadline, "expected a read after slot {last_read:?}, last read slot: {current:?}");
                thread::sleep(Duration::from_millis(5));
            }
            tail.stop_writer();
            assert_eq!(tail.take_error(), None, "expected the writer to finish without an error");
            let note = tail.take_writer_note();
            assert_eq!(
                note.is_some(), changed_slot.is_some(),
                "expected a writer note only for changed pixels, changed slot: {changed_slot:?}, note: {note:?}"
            );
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
        let audio_stop = shared.end.clone();
        assert!(audio_stop.get().is_none());
        assert!(shared.writer_stop_instant().is_none());

        let before_close = Instant::now();
        handler(shared.clone()).on_closed().unwrap();
        let after_close = Instant::now();
        let first_stop = shared.writer_stop_instant().unwrap();
        assert_eq!(audio_stop.get(), Some(&first_stop));
        assert!((before_close..=after_close).contains(&first_stop));

        shared.request_capture_stop();
        handler(shared.clone()).on_closed().unwrap();
        assert_eq!(shared.writer_stop_instant(), Some(first_stop));
        assert!(shared.inner.writer_ready.get().is_some());
    }

    #[test]
    fn geometry_change_stops_downstream_but_matching_geometry_does_not() {
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let mut capture = handler(shared.clone());
        assert!(!capture.stop_for_geometry_change(16, 16));
        capture.geometry = Some((16, 16));
        assert!(!capture.stop_for_geometry_change(16, 16));
        assert!(shared.writer_stop_instant().is_none());

        assert!(capture.stop_for_geometry_change(32, 16));
        assert!(shared.writer_stop_instant().is_some());
        assert!(shared.inner.writer_ready.get().is_some());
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
        assert!(shared.inner.writer_ready.get().is_some());
    }

    #[test]
    fn a_blocked_frame_write_latches_one_encoder_stall() {
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let started_at = Instant::now() - Duration::from_millis(100);
        publish_test_frame(&shared, started_at);
        let limit = Duration::from_millis(10);
        thread::scope(|scope| {
            let (entered, arrival) = mpsc::channel();
            let (release, wait) = mpsc::channel();
            let writer_shared = &shared;
            let writer = scope.spawn(move || {
                let mut first = true;
                write_video_frames(writer_shared, &AtomicBool::new(false), started_at, 30, |_| {
                    if first {
                        first = false;
                        entered.send(()).map_err(io::Error::other)?;
                        wait.recv_timeout(Duration::from_secs(5)).map_err(io::Error::other)?;
                    }
                    Ok(())
                })
            });
            arrival.recv_timeout(Duration::from_secs(5))
                .expect("expected the writer to enter its first write");
            let started = shared.write_started().expect("expected an in-flight write, found none");
            let expired = started + limit + Duration::from_millis(1);
            assert!(shared.ended_early(expired, limit), "expected an encoder stall, found the recording still active");
            assert_eq!(shared.end.reason(), Some(ENCODER_STALLED), "expected the encoder stall reason");
            assert!(shared.ended_early(expired + limit, limit), "expected the stall to remain latched, found the recording active");
            assert_eq!(shared.end.get(), Some(&expired), "expected the first stall time to remain latched");
            assert_eq!(shared.end.reason(), Some(ENCODER_STALLED), "expected the first stall reason to remain latched");
            release.send(()).expect("expected a writer waiting to be released");
            assert_eq!(writer.join().expect("expected the writer to return"), None, "expected successful frame writes");
        });
    }

    #[test]
    fn a_frame_write_that_finishes_just_before_the_limit_does_not_stall() {
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let started = Instant::now();
        let limit = Duration::from_millis(10);
        let result = shared.write_frame(started, || {
            let before = started + limit - Duration::from_millis(1);
            assert!(!shared.ended_early(before, limit), "expected an active recording before the limit, found an early end");
            Ok(())
        });
        assert!(result.is_ok(), "expected the frame write to succeed, got {result:?}");
        shared.ended_early(started + limit, limit);
        assert_eq!(shared.end.get(), None, "expected no early end after the write completed");
    }

    #[test]
    fn slow_writes_that_keep_completing_do_not_stall() {
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let started = Instant::now();
        publish_test_frame(&shared, started);
        let limit = Duration::from_millis(10);
        let write_time = Duration::from_millis(9);
        for index in 0..3 {
            let at = started + write_time * index;
            let result = shared.write_frame(at, || {
                let ended = shared.ended_early(at + write_time, limit);
                assert!(!ended, "expected the recording to be active on write {index}, got {:?}", shared.end.reason());
                Ok(())
            });
            assert!(result.is_ok(), "expected frame write {index} to succeed, got {result:?}");
        }
    }

    #[test]
    fn an_encoder_stall_leaves_an_ordinary_stop_alone() {
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let started = Instant::now();
        let limit = Duration::from_millis(10);
        let result = shared.write_frame(started, || {
            let stop_at = shared.end.end(started, None);
            assert!(shared.ended_early(started + limit, limit), "expected the ordinary stop to be seen, found the recording active");
            assert_eq!(shared.end.get(), Some(&stop_at), "expected the ordinary stop time to remain latched");
            assert_eq!(shared.end.reason(), None, "expected the ordinary stop to have no failure reason");
            Ok(())
        });
        assert!(result.is_ok(), "expected the frame write to succeed, got {result:?}");
    }

    #[test]
    fn a_shared_pause_is_not_an_encoder_stall() {
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let started = Instant::now();
        shared.end.observe(started);
        let limit = Duration::from_millis(10);
        let result = shared.write_frame(started, || {
            let resumed = started + Duration::from_secs(1);
            let ended = shared.ended_early(resumed, limit);
            assert!(!ended, "expected the recording to resume after the pause, got {:?}", shared.end.reason());

            let woke = resumed + Duration::from_secs(30);
            assert!(shared.ended_early(woke, limit), "expected a suspend to end the recording, found it active");
            assert_eq!(shared.end.get(), Some(&resumed), "expected the end before the suspend");
            assert_eq!(shared.end.reason(), Some("The system or the app was suspended"), "expected the suspend reason");
            Ok(())
        });
        assert!(result.is_ok(), "expected the frame write to succeed, got {result:?}");
    }

    #[test]
    fn a_stall_that_goes_on_after_a_pause_is_still_latched() {
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let started = Instant::now();
        shared.end.observe(started);
        let limit = Duration::from_millis(10);
        let result = shared.write_frame(started, || {
            let resumed = started + Duration::from_secs(1);
            let before = resumed + limit - Duration::from_millis(1);
            for now in [resumed, before] {
                assert!(!shared.ended_early(now, limit), "expected a fresh interval after the pause, got {:?}", shared.end.reason());
            }
            assert!(shared.ended_early(resumed + limit, limit), "expected a stall one limit after the pause, found the recording active");
            assert_eq!(shared.end.reason(), Some(ENCODER_STALLED), "expected the encoder stall reason");
            Ok(())
        });
        assert!(result.is_ok(), "expected the frame write to succeed, got {result:?}");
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
    fn an_almost_full_stop_caps_catch_up_and_reports_the_unsaved_tail() {
        const FPS: u32 = 25;
        for (write_time, expected_catch_up) in [(Duration::ZERO, FPS), (Duration::from_secs(1), 1)] {
            let shared = LosslessShared::new(Arc::new(OnceLock::new()));
            let started_at = Instant::now() - Duration::from_secs(4);
            publish_test_frame(&shared, started_at);
            let mut written = 0;
            let error = write_video_frames(&shared, &AtomicBool::new(false), started_at, FPS, |_| {
                written += 1;
                if written == 1 {
                    // Request the stop while the first write is in flight.
                    let stop_at = shared.end.end(Instant::now(), Some(crate::disk::ALMOST_FULL));
                    shared.end.end(stop_at, None);
                } else if written == 2 && !write_time.is_zero() {
                    thread::sleep(write_time);
                }
                Ok(())
            });
            assert_eq!(error, None, "expected all attempted writes to finish");
            let stop_at = shared.writer_stop_instant().expect("expected the first write to latch the stop");
            assert_eq!(
                written - 1, expected_catch_up,
                "unexpected number of catch-up frames with a first catch-up write of {write_time:?}"
            );
            let skipped = stop_at - frame_deadline(started_at, u64::from(written), FPS);
            let expected = format!("the last {:.1} seconds were not saved", skipped.as_secs_f64());
            let note = shared.take_writer_note();
            assert!(
                note.as_deref().is_some_and(|note| note.contains(&expected)),
                "expected the writer note to contain {expected:?}, got {note:?}"
            );
        }
    }

    #[test]
    fn an_almost_full_stop_saves_a_small_backlog_without_a_note() {
        const FPS: u32 = 25;
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let stop_at = Instant::now();
        let rgb = publish_test_frame(&shared, stop_at - Duration::from_millis(80));
        shared.end.end(stop_at, Some(crate::disk::ALMOST_FULL));
        let mut tail = LosslessTail::start(
            shared, Arc::new(AtomicBool::new(false)), directory.output(), false, FPS,
        ).unwrap_or_else(|error| panic!("expected the writer to start, got {error}"));
        let finished = wait_for_writer(&tail);
        tail.stop_writer();
        assert!(finished, "expected the writer to finish, but it was still running");
        assert_eq!(tail.take_error(), None, "expected FFmpeg to save all due frames");
        assert_eq!(tail.take_writer_note(), None, "expected no writer note for a small backlog");
        let (pixels, timestamps) = decode_rgb_and_timestamps(&tail.paths.video_path);
        assert_eq!(timestamps.len(), 3, "expected all three due frames");
        assert_eq!(pixels, rgb.repeat(3), "expected the published picture in each frame");
    }

    #[test]
    fn an_ordinary_stop_keeps_its_catch_up_budget_when_space_runs_low_later() {
        const FPS: u32 = 25;
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let started_at = Instant::now() - Duration::from_secs(4);
        publish_test_frame(&shared, started_at);
        let mut written = 0;
        let error = write_video_frames(&shared, &AtomicBool::new(false), started_at, FPS, |_| {
            written += 1;
            if written == 1 {
                let stop_at = shared.end.end(Instant::now(), None);
                shared.end.end(stop_at, Some(crate::disk::ALMOST_FULL));
            }
            Ok(())
        });
        assert_eq!(error, None, "expected all attempted writes to finish");
        let stop_at = shared.writer_stop_instant().expect("expected the first write to latch the stop");
        let due = (stop_at - started_at).as_millis() / 40 + 1;
        assert_eq!(written, due, "expected every due frame when the ordinary stop came first");
    }

    #[test]
    fn a_recording_reaches_an_output_path_of_more_than_260_characters() {
        let directory = TestDirectory::new();
        let mut folder = directory.0.clone();
        while folder.as_os_str().len() < 260 {
            let missing = 270 - folder.as_os_str().len();
            folder.push("d".repeat(missing.min(100)));
        }
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("demo.mkv");
        assert!(path.as_os_str().len() > 260);
        let claim = crate::recording::tests::claim_output_file(crate::settings::Codec::Lossless, &path).unwrap();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let rgb = publish_test_frame(&shared, Instant::now());
        let mut tail =
            LosslessTail::start(shared, Arc::new(AtomicBool::new(false)), claim, false, 30).unwrap();
        while tail.encoder_works().is_none() {
            thread::sleep(Duration::from_millis(5));
        }
        tail.stop_writer();
        assert_eq!(tail.take_error(), None);
        assert!(tail.finalize_output().is_ok(), "the recording did not reach its output path");
        assert_eq!(decode_rgb_and_timestamps(&path).0[..rgb.len()], rgb);
    }

    #[test]
    fn the_encoder_works_once_ffmpeg_has_taken_an_image() {
        for (size, works) in [(16, true), (0, false)] {
            let directory = TestDirectory::new();
            let shared = LosslessShared::new(Arc::new(OnceLock::new()));
            let tail = LosslessTail::start(
                shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), false, 30,
            ).unwrap();
            thread::sleep(Duration::from_millis(50));
            assert_eq!(tail.encoder_works(), None);
            shared.mailbox().publish(0, (size, size), &mut vec![0; (size * size * 4) as usize]);
            shared.first_published(Instant::now());
            let deadline = Instant::now() + Duration::from_secs(5);
            while tail.encoder_works().is_none() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(tail.encoder_works(), Some(works));
        }
    }

    #[test]
    fn a_slow_encoder_at_stop_costs_only_the_tail() {
        let directory = TestDirectory::new();
        let mut shared = LosslessShared::new(Arc::new(OnceLock::new()));
        // FFmpeg takes 30 images per second and has 180 to go at stop: too many for either limit.
        shared.pace = Pace {
            catch_up: Duration::from_secs(1),
            join: Duration::from_secs(4),
            input_options: &["-re"],
        };
        let started_at = Instant::now() - Duration::from_secs(6);
        // Larger than the pipe, so that a write waits for FFmpeg.
        shared.mailbox().publish(0, (256, 256), &mut vec![37; 256 * 256 * 4]);
        shared.inner.frame_received.store(true, Ordering::Release);
        shared.first_published(started_at);
        let mut tail = LosslessTail::start(
            shared, Arc::new(AtomicBool::new(false)), directory.output(), false, 30,
        ).unwrap();
        while tail.encoder_works().is_none() {
            thread::sleep(Duration::from_millis(5));
        }
        tail.stop_writer();
        assert_eq!(tail.take_error(), None);
        let note = tail.take_writer_note().expect("the lag was not reported");
        assert!(note.starts_with("Lossless encoding could not keep up with the recording ("), "{note}");
        assert!(note.contains(" seconds were not saved)"), "{note}");
        assert!(tail.finalize_output().is_ok());
        let (_, timestamps) = decode_rgb_and_timestamps(&tail.paths.final_path);
        assert!((20..150).contains(&timestamps.len()), "{} frames", timestamps.len());
    }

    #[test]
    fn a_writer_or_callback_that_wakes_first_ends_the_video_before_the_gap() {
        let asleep = Instant::now() - Duration::from_secs(40);
        let directory = TestDirectory::new();
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let rgb = publish_test_frame(&shared, asleep - Duration::from_secs(1));
        shared.end.observe(asleep);
        let mut tail = LosslessTail::start(
            shared.clone(), Arc::new(AtomicBool::new(false)), directory.output(), false, 30,
        ).unwrap();
        let finished = wait_for_writer(&tail);
        assert_eq!(shared.writer_stop_instant(), Some(asleep));
        tail.stop_writer();
        assert!(finished, "the writer filled the gap");
        assert_eq!((tail.take_error(), tail.take_writer_note()), (None, None));
        let (pixels, timestamps) = decode_rgb_and_timestamps(&tail.paths.video_path);
        assert_eq!(timestamps.len(), 31);
        assert_eq!(pixels, rgb.repeat(31));

        // Before the first image, only the stop may release the writer.
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        shared.end.observe(asleep);
        assert!(handler(shared.clone()).ended(Instant::now()));
        assert_eq!(shared.writer_stop_instant(), Some(asleep));
        assert!(shared.inner.writer_ready.get().is_none());
        assert!(!handler(LosslessShared::new(Arc::new(OnceLock::new()))).ended(Instant::now()));
    }

    #[test]
    fn writer_lag_note_reports_a_cut_tail_a_long_backlog_or_mistimed_or_missing_images() {
        let tail = Some(Duration::from_millis(3_500));
        assert_eq!(
            writer_lag_note(Duration::from_millis(500), Duration::ZERO, tail, false, false).as_deref(),
            Some("Lossless encoding could not keep up with the recording (0.5 seconds behind at stop, and the last 3.5 seconds were not saved). Video and audio may be out of sync")
        );
        assert_eq!(
            writer_lag_note(WRITER_LAG_NOTE_THRESHOLD, Duration::ZERO, None, false, false).as_deref(),
            Some("Lossless encoding could not keep up with the recording (2.0 seconds behind at stop). Video and audio may be out of sync")
        );
        let just_under = WRITER_LAG_NOTE_THRESHOLD - Duration::from_millis(1);
        assert_eq!(writer_lag_note(just_under, just_under, None, true, false), None);
        assert_eq!(writer_lag_note(Duration::ZERO, Duration::ZERO, None, false, false), None);
        // Catching up before stop does not restore an evicted image.
        assert_eq!(
            writer_lag_note(Duration::ZERO, Duration::ZERO, None, true, true).as_deref(),
            Some("Lossless encoding could not keep up with the recording (0.0 seconds behind at stop, the app paused briefly, some screen changes before the pause may be missing). Video and audio may be out of sync")
        );
        assert_eq!(
            writer_lag_note(Duration::ZERO, WRITER_LAG_NOTE_THRESHOLD, tail, true, true).as_deref(),
            Some("Lossless encoding could not keep up with the recording (0.0 seconds behind at stop, screen changes up to 2.0 seconds early, the app paused briefly, some screen changes before the pause may be missing, and the last 3.5 seconds were not saved). Video and audio may be out of sync")
        );
        for ms in [0, 33, 49, 51, 100] {
            let tail = Some(Duration::from_millis(ms));
            let note = writer_lag_note(Duration::ZERO, Duration::ZERO, tail, false, false).unwrap();
            let expected = if ms < 50 {
                "less than 0.1 seconds of video was lost at the end"
            } else {
                "the last 0.1 seconds were not saved"
            };
            assert!(note.contains(expected), "{note}");
        }
    }

    #[test]
    fn writer_failure_stops_downstream_and_requests_capture_halt() {
        let shared = LosslessShared::new(Arc::new(OnceLock::new()));
        let halt = Arc::new(AtomicBool::new(false));
        report_writer_error(&shared, &halt, "encoder error".to_string());
        assert!(halt.load(Ordering::Acquire));
        assert!(shared.inner.writer_ready.get().is_some());
        assert_eq!(shared.take_error().as_deref(), Some("encoder error"));
    }
}
