#[cfg(windows)]
use std::ffi::OsStr;
use std::fs;
#[cfg(windows)]
use std::path::{Component, Prefix};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, TryLockError};
#[cfg(windows)]
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[cfg(windows)]
use crate::audio::{
    AudioCapture, AudioErrorSink, AudioSink, AudioSinkResult, EndBoundary, FirstFrameSignal, PcmWavFile,
};
#[cfg(windows)]
use crate::disk;
use crate::input_log::{self, InputLog};
use crate::ipc_protocol::CaptureTarget;
#[cfg(windows)]
use crate::lossless::{
    self, KeptTemps, LosslessFlags, LosslessHandler, LosslessShared, LosslessTail, SavedOutput,
    UnmuxedAudio,
};
use crate::region::RegionState;
use crate::settings::{
    Codec, RecordingOverrides, RecordingTargets, Settings as AppSettings, SettingsState,
};
use chrono::Local;
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use tauri::UserAttentionType;
use tauri::{ipc::Channel, AppHandle, Manager, State};
#[cfg(windows)]
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
#[cfg(windows)]
use windows_capture::encoder::{
    AudioSettingsBuilder, ContainerSettingsBuilder, VideoEncoder, VideoEncoderError, VideoSettingsBuilder,
    VideoSettingsSubType,
};
#[cfg(windows)]
use windows_capture::frame::{Frame, FrameBuffer, Readback};
#[cfg(windows)]
use windows_capture::graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl};
#[cfg(windows)]
use windows_capture::monitor::Monitor;
#[cfg(windows)]
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    GraphicsCaptureItemType, MinimumUpdateIntervalSettings, SecondaryWindowSettings,
    Settings as CaptureSettings,
};
#[cfg(windows)]
use windows_capture::window::Window;
#[cfg(windows)]
use windows_sys::Win32::Foundation::FALSE;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::kill_with_this_thread;
#[cfg(target_os = "linux")]
use linux::{stop_session, ActiveCapture};

// An output can be nonempty and playable even after FFmpeg failed to finish it.
pub(crate) fn ffmpeg_output_error(stderr: &str) -> Option<&str> {
    stderr.lines().find_map(|line| {
        ["Error writing trailer", "Error closing file", "Error muxing a packet"]
            .iter()
            .find_map(|error| line.find(error).map(|start| line[start..].trim()))
    })
}

// Keep FFmpeg's automatic choice on smaller machines.
pub(crate) fn ffmpeg_threads(codec: Codec, width: u32, height: u32) -> &'static [&'static str] {
    let cpus = std::thread::available_parallelism().map_or(0, usize::from);
    thread_options(codec, u64::from(width) * u64::from(height), cpus)
}

fn thread_options(codec: Codec, pixels: u64, cpus: usize) -> &'static [&'static str] {
    if cpus <= 8 {
        return &[];
    }
    match codec {
        // Each Ut Video worker retains full-resolution frames. The planar
        // RGB conversion runs alongside encoding and has its own workers.
        // Linux uses a single slice for correctness. At 4K a fifth worker
        // keeps more headroom for high-entropy X11 captures.
        #[cfg(target_os = "linux")]
        Codec::Lossless if pixels >= 3840 * 2160 => &["-threads:v", "5", "-filter_threads", "4"],
        Codec::Lossless => &["-threads:v", "4", "-filter_threads", "4"],
        // At 1080p and below, extra scaler workers compete with the software
        // encoder. At 4K they help it keep up with capture.
        Codec::H264 | Codec::Hevc if pixels <= 1920 * 1080 => &["-filter_threads", "4"],
        _ => &[],
    }
}

#[derive(Serialize)]
pub struct MonitorInfo {
    pub(crate) index: usize,
    pub(crate) name: String,
    pub(crate) primary: bool,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

#[cfg(windows)]
#[derive(Serialize)]
pub struct GuiMonitorInfo {
    #[serde(flatten)]
    info: MonitorInfo,
    #[serde(rename = "devicePath")]
    device_path: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExpectedMonitor {
    name: String,
    device_path: String,
}

#[derive(Serialize)]
pub struct WindowInfo {
    pub(crate) hwnd: usize,
    pub(crate) title: String,
    // For windows of elevated or protected processes, the name cannot be retrieved and is null.
    pub(crate) process: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
enum StartTarget {
    Selected(CaptureTarget, Option<ExpectedMonitor>),
    PrimaryMonitor,
}

impl StartTarget {
    fn selection(&self) -> Option<(&CaptureTarget, Option<&ExpectedMonitor>)> {
        match self {
            Self::Selected(target, expected) => Some((target, expected.as_ref())),
            Self::PrimaryMonitor => None,
        }
    }
}

// Recording region, in physical pixels with the top-left of the monitor as the origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct CaptureRegion {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl CaptureRegion {
    // Whether the whole region fits in a screen of width x height.
    fn fits(self, width: u32, height: u32) -> bool {
        self.x
            .checked_add(self.width)
            .is_some_and(|right| right <= width)
            && self
                .y
                .checked_add(self.height)
                .is_some_and(|bottom| bottom <= height)
    }

    // Check at recording start. Call it before creating the output file.
    // Odd dimensions are refused because it has not been verified that H.264/HEVC can handle them.
    pub(crate) fn check_on_monitor(self, monitor_width: u32, monitor_height: u32) -> Result<(), String> {
        let even = |length: u32| length >= 2 && length.is_multiple_of(2);
        if !even(self.width) || !even(self.height) {
            return Err("The region width and height must be even numbers of 2 or more".to_string());
        }
        if !self.fits(monitor_width, monitor_height) {
            return Err("The selected region is outside the screen. Select the region again".to_string());
        }
        Ok(())
    }
}

// Dimensions to read back from one frame. With a region, return the region dimensions only if the
// whole region fits in the frame (truncating it would change the output dimensions from the chosen region).
#[cfg(windows)]
pub(crate) fn readback_size(
    region: Option<CaptureRegion>,
    frame_width: u32,
    frame_height: u32,
) -> Result<(u32, u32), String> {
    match region {
        None => Ok((frame_width, frame_height)),
        Some(region) if region.fits(frame_width, frame_height) => {
            Ok((region.width, region.height))
        }
        Some(_) => Err(
            "The screen resolution changed and the region no longer fits on the screen, so the recording ended"
                .to_string(),
        ),
    }
}

// H.264 and HEVC use 4:2:0. Crop odd edges at the right and bottom when packing the rows.
#[cfg(windows)]
fn even_encoder_size((width, height): (u32, u32)) -> Result<(u32, u32), String> {
    let size = (width & !1, height & !1);
    if size.0 == 0 || size.1 == 0 {
        return Err("The frame width and height must each be at least 2 pixels".to_string());
    }
    Ok(size)
}

#[cfg(windows)]
pub(crate) fn read_back<'a>(
    readback: &'a mut Readback,
    frame: &'a mut Frame<'_>,
    region: Option<CaptureRegion>,
    size: (u32, u32),
) -> Result<FrameBuffer<'a>, windows_capture::frame::Error> {
    let (x, y) = region.map_or((0, 0), |region| (region.x, region.y));
    readback.read(frame, x, y, size.0, size.1)
}

// Pack the mapped BGRA rows straight into the owned buffer, with no intermediate copy to strip the
// RowPitch padding. When needed, flip vertically and crop or pad with black, anchored at the top-left, in the same pass.
#[cfg(windows)]
pub(crate) fn pack_bgra_rows(
    pixels: &[u8],
    row_pitch: usize,
    source_size: (u32, u32),
    target_size: (u32, u32),
    bottom_up: bool,
    output: &mut Vec<u8>,
) -> Result<(), String> {
    copy_bgra_rows(pixels, row_pitch, source_size, target_size, bottom_up, output, None)
}

#[cfg(windows)]
fn copy_bgra_rows(
    pixels: &[u8],
    row_pitch: usize,
    source_size: (u32, u32),
    target_size: (u32, u32),
    bottom_up: bool,
    output: &mut Vec<u8>,
    previous_size: Option<(u32, u32)>,
) -> Result<(), String> {
    let (width, height) = source_size;
    let (target_width, target_height) = target_size;
    if width == 0 || height == 0 || target_width == 0 || target_height == 0 {
        return Err("Invalid BGRA frame dimensions".to_string());
    }
    let too_large = || "The frame size is too large".to_string();
    let source_row_bytes = (width as usize).checked_mul(4).ok_or_else(too_large)?;
    let source_bytes = row_pitch.checked_mul(height as usize).ok_or_else(too_large)?;
    if row_pitch < source_row_bytes || pixels.len() < source_bytes {
        return Err("Invalid BGRA frame row pitch or buffer length".to_string());
    }
    let target_row_bytes = (target_width as usize).checked_mul(4).ok_or_else(too_large)?;
    let target_bytes = target_row_bytes
        .checked_mul(target_height as usize)
        .ok_or_else(too_large)?;

    // For a lossless recording with no row padding, copy the contiguous area in one go, as before.
    if !bottom_up && source_size == target_size && row_pitch == source_row_bytes {
        output.clear();
        output.extend_from_slice(&pixels[..target_bytes]);
        return Ok(());
    }
    // Only the previous image can leave nonblack pixels in newly exposed margins.
    // With no layout history, assume the whole destination needs overwriting.
    let (old_width, old_height) = previous_size
        .filter(|_| output.len() == target_bytes)
        .unwrap_or(target_size);
    let old_row_bytes = old_width.min(target_width) as usize * 4;
    let old_rows = old_height.min(target_height) as usize;
    if output.len() != target_bytes {
        output.resize(target_bytes, 0);
    }
    let copy_rows = height.min(target_height) as usize;
    let copy_bytes = source_row_bytes.min(target_row_bytes);
    if copy_rows < old_rows {
        let first = if bottom_up { target_height as usize - old_rows } else { copy_rows };
        let start = first * target_row_bytes;
        let rows = &mut output[start..start + (old_rows - copy_rows) * target_row_bytes];
        if old_row_bytes == target_row_bytes {
            rows.fill(0);
        } else {
            for row in rows.chunks_exact_mut(target_row_bytes) {
                row[..old_row_bytes].fill(0);
            }
        }
    }
    for y in 0..copy_rows {
        let source_start = y * row_pitch;
        let target_y = if bottom_up { target_height as usize - 1 - y } else { y };
        let target_start = target_y * target_row_bytes;
        output[target_start..target_start + copy_bytes]
            .copy_from_slice(&pixels[source_start..source_start + copy_bytes]);
        if copy_bytes < old_row_bytes && y < old_rows {
            output[target_start + copy_bytes..target_start + old_row_bytes].fill(0);
        }
    }
    Ok(())
}

const CLI_DISCONNECTED: &str = "The CLI disconnected before recording could start";

#[derive(Clone, Copy)]
enum StartOrigin<'a> {
    // GUI and hotkey: minimize as the settings say, and restore it and bring it to the front at stop.
    Interactive,
    // CLI: to keep the focus where it is, minimize without activating another window,
    // and do not restore it at stop either.
    Cli {
        max_duration_secs: u64,
        output: Option<&'a Path>,
        disconnected: &'a dyn Fn() -> bool,
    },
}

impl StartOrigin<'_> {
    fn check_connection(self) -> Result<(), String> {
        match self {
            Self::Cli { disconnected, .. } if disconnected() => Err(CLI_DISCONNECTED.to_string()),
            _ => Ok(()),
        }
    }
}

// Whether the end of a recording may bring the main window to the front. An end that the CLI causes
// or notices leaves the window as it is.
#[derive(Clone, Copy)]
pub(crate) enum WindowRestore {
    Allowed,
    Skipped,
}

impl WindowRestore {
    // A stop brings back only a window that the start minimized. A recording that ended by itself
    // also brings back one that was minimized before, because nothing else would show the end.
    fn should_restore(self, minimized_on_start: bool, ended_unseen: bool) -> bool {
        matches!(self, Self::Allowed) && (minimized_on_start || ended_unseen)
    }
}

#[cfg(windows)]
struct RecordingFlags {
    input_clock: Option<input_log::Clock>,
    output: OutputClaim,
    region: Option<CaptureRegion>,
    first_frame: FirstFrameSignal,
    end_boundary: EndBoundary,
    with_audio: bool,
    audio_bitrate: u32,
    codec: Codec,
    fps: u32,
    bitrate: u32,
}

// WGC delivers frames only when the screen changes. The fix in the vendored
// windows-capture (src-tauri/vendor/windows-capture) gives each video sample a one-frame length,
// so a later sample is never hidden inside the range of an earlier sample and dropped.
// Even so, if no new sample arrives while the screen is still, Media Foundation, when the next sample
// arrives, encodes the whole gap in one batch, memory grows temporarily in proportion to the still
// period, and a stop made while still is delayed too (measured on an AMD encoder). So if nothing is
// sent for 250 ms (checked every 100 ms), re-send the previous frame to keep the encoder from lagging.
#[cfg(windows)]
const KEEP_ALIVE_POLL_INTERVAL: Duration = Duration::from_millis(100);
#[cfg(windows)]
const KEEP_ALIVE_AFTER: Duration = Duration::from_millis(250);
// One 30 Hz or two 60 Hz refreshes, allowing for clock rounding.
#[cfg(windows)]
const OPENING_GRACE: Duration = Duration::from_millis(34);
// Number of VideoEncoder time units (100 ns) per second.
#[cfg(windows)]
const TICKS_PER_SECOND: u128 = 10_000_000;

// WGC sometimes timestamps consecutive refreshes a few microseconds apart
// and leaves a gap of two periods before or after them. At the recording
// rate these can be distinct images. At higher rates keep sampling the
// latest image per slot as usual.
#[cfg(windows)]
#[derive(Clone, Copy, Default)]
pub(crate) struct CaptureCadence {
    previous: Option<i64>,
    phase: CapturePhase,
}

#[cfg(windows)]
#[derive(Clone, Copy, Default)]
enum CapturePhase {
    #[default]
    Unknown,
    Regular,
    Gap,
    OneAhead,
}

#[cfg(windows)]
impl CaptureCadence {
    pub(crate) fn place(
        &mut self,
        timestamp: i64,
        fps: u32,
        slot: u128,
        pending: Option<u128>,
        preceding: Option<u128>,
    ) -> (u128, Option<u128>) {
        use CapturePhase::*;
        let Some(previous) = self.previous.replace(timestamp) else {
            return (slot, pending);
        };
        let delta = (i128::from(timestamp) - i128::from(previous)) * i128::from(fps);
        let period = TICKS_PER_SECOND as i128;
        // Much shorter than the requested WGC interval of 1/5 frame.
        let tied = (0..=period / 64).contains(&delta);
        let regular = (delta - period).abs() <= period / 8;
        let gap = (delta - 2 * period).abs() <= period / 8;
        if matches!(self.phase, Gap) && tied && pending == Some(slot)
            && preceding.is_some_and(|old| old.checked_add(2) == Some(slot))
        {
            // Both images are still available. Fill only an actual vacancy.
            self.phase = Regular;
            return (slot, Some(slot - 1));
        }
        self.phase = match self.phase {
            Regular if tied => OneAhead,
            OneAhead if regular || tied => OneAhead,
            OneAhead if gap => Regular,
            Regular if gap => Gap,
            _ if regular => Regular,
            _ => Unknown,
        };
        // The offset cannot accumulate. A pause or rate change resets it.
        let slot = slot + u128::from(matches!(self.phase, OneAhead));
        // A faster refresh may end the correction before the grid catches up.
        // Let that newer image replace the pending one even if no more arrive.
        let slot = if delta >= 0 { slot.max(pending.unwrap_or(0)) } else { slot };
        (slot, pending)
    }
}

// Both clocks start at the last whole frame boundary at or before encoder readiness.
// send_buffer holds either the pending image or the last image submitted.
#[cfg(windows)]
#[derive(Clone, Copy)]
struct LossyTimeline {
    origin_ts: i128,
    cadence: CaptureCadence,
    ready_at: Instant,
    opening_fallback: bool,
    fps: u32,
    pending: Option<u128>,
    last_submitted: Option<(u128, Instant)>,
}

#[cfg(windows)]
#[derive(Debug, PartialEq, Eq)]
struct FramePlan {
    // Submit this slot before overwriting send_buffer with the new image.
    submit: Option<u128>,
    slot: u128,
}

#[cfg(windows)]
impl LossyTimeline {
    fn start(
        first_capture_ts: i64,
        first_callback_at: Instant,
        encoder_ready_at: Instant,
        fps: u32,
    ) -> Self {
        // Skip whole periods so encoder startup cannot change the phase of the capture grid.
        let startup_ns = encoder_ready_at.duration_since(first_callback_at).as_nanos();
        let rate = u128::from(fps);
        let startup_frames = startup_ns * rate / 1_000_000_000;
        let offset = |units_per_second: u128| {
            (startup_frames * units_per_second).checked_div(rate).unwrap_or(0)
        };
        Self {
            origin_ts: i128::from(first_capture_ts) + offset(TICKS_PER_SECOND) as i128,
            cadence: CaptureCadence::default(),
            ready_at: first_callback_at + Duration::from_nanos(offset(1_000_000_000) as u64),
            opening_fallback: startup_frames > 0,
            fps,
            pending: Some(0),
            last_submitted: None,
        }
    }

    // Derive every timestamp from the slot index so fractions of a tick do not accumulate.
    fn timestamp(&self, slot: u128) -> Option<i64> {
        let ticks = slot
            .checked_mul(TICKS_PER_SECOND)?
            .checked_div(u128::from(self.fps))?;
        let timestamp = self.origin_ts.checked_add(i128::try_from(ticks).ok()?)?;
        i64::try_from(timestamp).ok()
    }

    fn capture_slot(&self, timestamp: i64) -> u128 {
        // A 1/8-frame bias tolerates slightly early captures and keeps slot edges
        // between refreshes at integer ratios of 1 to 4 refreshes per frame.
        let ticks = (i128::from(timestamp) - self.origin_ts).max(0) as u128;
        (ticks * u128::from(self.fps) + TICKS_PER_SECOND / 8) / TICKS_PER_SECOND
    }

    fn wall_slot(&self, now: Instant) -> u128 {
        now.saturating_duration_since(self.ready_at).as_nanos() * u128::from(self.fps)
            / 1_000_000_000
    }

    // Whether the empty slots before `next` last longer than the keep-alive leaves them empty.
    fn long_gap(&self, last: u128, next: u128) -> bool {
        next.saturating_sub(last) > u128::from(self.fps) * KEEP_ALIVE_AFTER.as_millis() / 1_000
    }

    // The last slot starting strictly before the end. Always retain the first image.
    fn final_slot(&self, end: Instant) -> u128 {
        let elapsed = end.saturating_duration_since(self.ready_at).as_nanos();
        (elapsed * u128::from(self.fps))
            .div_ceil(1_000_000_000)
            .saturating_sub(1)
    }

    fn plan_frame(&mut self, timestamp: i64, end: Option<Instant>) -> Option<FramePlan> {
        let limit = end.map_or(u128::MAX, |end| self.final_slot(end));
        let (slot, pending) = self.cadence.place(
            timestamp, self.fps, self.capture_slot(timestamp), self.pending,
            self.last_submitted.map(|(slot, _)| slot),
        );
        // The first capture and queued WGC frames may predate the recording
        // by hundreds of milliseconds. Keep them for a still screen, but
        // prefer a fresh opening image very close to the clock origin.
        if self.opening_fallback {
            let ticks = i128::from(timestamp) - self.origin_ts;
            self.opening_fallback = ticks * i128::from(self.fps) < -(TICKS_PER_SECOND as i128 / 8);
            if !self.opening_fallback && ticks * 100 <= OPENING_GRACE.as_nanos() as i128 {
                return Some(FramePlan { submit: None, slot: 0 });
            }
        }
        // A late capture can still replace an unsent image, including one moved past a repeat.
        let mut slot = slot.max(pending.unwrap_or(0)).min(limit);
        if let Some((last, _)) = self.last_submitted {
            slot = slot.max(last + 1);
        }
        (slot <= limit).then_some(FramePlan {
            submit: pending.filter(|&pending| pending < slot),
            slot,
        })
    }

    fn record_submission(&mut self, slot: u128, submitted_at: Instant) {
        self.opening_fallback = false;
        self.pending = None;
        self.last_submitted = Some((slot, submitted_at));
    }
}

// A copy of the handler state that decides whether the retained frame may be sent.
#[cfg(windows)]
#[derive(Clone, Copy)]
struct RepeatState {
    encoder_active: bool,
    encoder_failed: bool,
    timeline: Option<LossyTimeline>,
}

#[cfg(windows)]
impl RepeatState {
    fn timeline(self) -> Option<LossyTimeline> {
        if self.encoder_active && !self.encoder_failed {
            self.timeline
        } else {
            None
        }
    }

    // Media Foundation fills a gap with the next image, so a change after a still
    // period would appear early. End the gap with the old image. Leave the short
    // gaps of 24 and 30 fps content alone: repeating there would double the load.
    // A long gap needs no consumer credit. Repeats before it are rare, and while the encoder
    // fills an earlier gap there is no credit, but the change would appear seconds early.
    fn repeat_before(self, next: u128, take_progress: impl FnOnce() -> bool) -> Option<u128> {
        let timeline = self.timeline()?;
        let retained = timeline
            .pending
            .or_else(|| timeline.last_submitted.map(|(slot, _)| slot))?;
        // Anchor the opening image for a second slot if the next capture
        // starts at slot 2 or 3. Otherwise Media Foundation displays the
        // second image as early as slot 1 and may hold it for three frames.
        // This can enqueue just one extra reference, only at the start.
        if retained == 0 && matches!(next, 2 | 3) {
            return Some(1);
        }
        let repeat = next.checked_sub(1)?;
        (repeat.saturating_sub(retained) > 2 && (take_progress() || timeline.long_gap(retained, next)))
            .then_some(repeat)
    }

    fn keep_alive_slot(
        self,
        end: Option<Instant>,
        now: Instant,
        take_progress: impl FnOnce() -> bool,
    ) -> Option<u128> {
        let timeline = self.timeline()?;
        if end.is_some() {
            return None;
        }
        let current = timeline.wall_slot(now);
        if let Some(pending) = timeline.pending {
            if timeline.opening_fallback && now.saturating_duration_since(timeline.ready_at) <= OPENING_GRACE {
                return None;
            }
            return (pending < current).then_some(pending);
        }
        // Only synthetic repeats consume credit, so a stalled consumer cannot queue more copies.
        let (last, submitted_at) = timeline.last_submitted?;
        // Leave the open slot for a real update, even if stop follows it immediately.
        let repeat = current.checked_sub(1)?;
        if repeat <= last || now.saturating_duration_since(submitted_at) < KEEP_ALIVE_AFTER || !take_progress() {
            return None;
        }
        Some(repeat)
    }

    // Flush the pending image first, then pad only if the end is in a later slot.
    fn final_slots(self, end: Instant) -> [Option<u128>; 2] {
        let Some(timeline) = self.timeline() else {
            return [None, None];
        };
        let last = timeline.final_slot(end);
        if timeline.last_submitted.is_some_and(|(slot, _)| slot >= last) {
            return [None, None];
        }
        let pending = timeline.pending.map(|slot| slot.min(last));
        [pending, (pending != Some(last)).then_some(last)]
    }
}

// Keep-alive thread of an H.264/HEVC recording. It also latches the video end when the stop begins.
#[cfg(windows)]
struct KeepAlive {
    end_boundary: EndBoundary,
    stop: mpsc::Sender<()>,
    worker: JoinHandle<()>,
}

#[cfg(windows)]
impl KeepAlive {
    fn spawn(
        end_boundary: EndBoundary,
        mut tick: impl FnMut() -> bool + Send + 'static,
    ) -> std::io::Result<Self> {
        let (stop, stop_signal) = mpsc::channel::<()>();
        let worker = std::thread::Builder::new()
            .name("pxlspool-lossy-keep-alive".to_string())
            .spawn(move || {
                // On a stop signal (or when the sender is dropped), stop waiting and exit at once.
                while let Err(RecvTimeoutError::Timeout) =
                    stop_signal.recv_timeout(KEEP_ALIVE_POLL_INTERVAL)
                {
                    if !tick() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            end_boundary,
            stop,
            worker,
        })
    }

    // Call first in the stop, before waiting on anything. If the target closed earlier, keep that time.
    fn begin_stop(&self) {
        self.end_boundary.end(Instant::now(), None);
        let _ = self.stop.send(());
    }

    // The keep-alive thread takes the handler lock, so call this without holding the lock.
    fn join(self) -> Option<String> {
        let Self { stop, worker, .. } = self;
        drop(stop);
        worker
            .join()
            .err()
            .map(|_| "The video keep-alive thread terminated abnormally".to_string())
    }
}

#[cfg(windows)]
enum EncoderSlot {
    Pending,
    Active(VideoEncoder),
    Done,
}

#[cfg(windows)]
#[derive(Default)]
struct VideoBuffer {
    pixels: Arc<Vec<u8>>,
    // Each buffer can return from the encoder with a different image size.
    layout: Option<((u32, u32), (u32, u32))>,
}

#[cfg(windows)]
#[derive(Default)]
struct VideoBuffers {
    current: VideoBuffer,
    previous: Vec<VideoBuffer>,
    // The last image sent, once a newer one waits in `current`. Nothing changes its pixels
    // until that one is sent as well.
    last_sent: Option<usize>,
}

#[cfg(windows)]
impl VideoBuffers {
    // Allow a burst of encoder requests without growing by a whole BGRA image
    // every frame if the consumer stalls. Allocate lazily, including at 4K.
    const MAX_PREVIOUS: usize = 8;

    fn has_spare(&self) -> bool {
        // A long gap can put last_sent back in flight alongside the pending image.
        // At the limit, defer submission until another buffer is free.
        self.previous.len() < Self::MAX_PREVIOUS
            || self.previous.iter().enumerate().any(|(index, frame)| {
                Some(index) != self.last_sent && Arc::strong_count(&frame.pixels) == 1
            })
    }

    fn writable_buffer(&mut self) -> &mut VideoBuffer {
        // Only the handler creates new references. The consumer releases its
        // reference after copying the sample into a WinRT buffer.
        if Arc::get_mut(&mut self.current.pixels).is_none() {
            if let Some(spare) = self.previous.iter().position(|frame| Arc::strong_count(&frame.pixels) == 1) {
                std::mem::swap(&mut self.previous[spare], &mut self.current);
                self.last_sent = Some(spare);
            } else {
                debug_assert!(self.previous.len() < Self::MAX_PREVIOUS);
                self.previous.push(std::mem::take(&mut self.current));
                self.last_sent = Some(self.previous.len() - 1);
            }
        }
        &mut self.current
    }

    fn pack(&mut self, pixels: &[u8], pitch: usize, valid: (u32, u32), target: (u32, u32)) -> Result<(), String> {
        let buffer = self.writable_buffer();
        let output = Arc::get_mut(&mut buffer.pixels).expect("exclusive frame for packing");
        let previous = buffer.layout.filter(|&(_, size)| size == target).map(|(size, _)| size);
        copy_bgra_rows(pixels, pitch, valid, target, true, output, previous)?;
        buffer.layout = Some((valid, target));
        Ok(())
    }

    #[cfg(test)]
    fn writable(&mut self) -> &mut Vec<u8> {
        let buffer = self.writable_buffer();
        buffer.layout = None;
        Arc::get_mut(&mut buffer.pixels).unwrap()
    }
}

#[cfg(windows)]
struct RecordingHandler {
    encoder: EncoderSlot,
    encoder_size: Option<(u32, u32)>,
    output: Option<OutputClaim>,
    region: Option<CaptureRegion>,
    first_frame: FirstFrameSignal,
    with_audio: bool,
    audio_bitrate: u32,
    codec: Codec,
    fps: u32,
    bitrate: u32,
    readback: Readback,
    send_buffer: VideoBuffers,
    pipeline_error: Option<String>,
    // Failure to capture system audio. Missing audio is filled with silence, and video writing continues.
    audio_error: Option<String>,
    encoder_failed: bool,
    end_boundary: EndBoundary,
    timeline: Option<LossyTimeline>,
}

#[cfg(windows)]
impl RecordingHandler {
    fn record_pipeline_error(&mut self, reason: String) {
        self.end_boundary.end(Instant::now(), None);
        if self.pipeline_error.is_none() {
            self.pipeline_error = Some(reason);
        }
    }

    fn record_audio_error(&mut self, reason: String) {
        if self.audio_error.is_none() {
            self.audio_error = Some(reason);
        }
    }

    // Whether the encoder has taken an image, or None while that is still open. Sending one
    // proves nothing: a missing encoder can fail only after that.
    fn encoder_works(&self) -> Option<bool> {
        if self.pipeline_error.is_some() {
            return Some(false);
        }
        let EncoderSlot::Active(encoder) = &self.encoder else { return None };
        encoder.video_sample_status()
    }

    fn ended(&self, callback_at: Instant) -> bool {
        self.end_boundary.observe(callback_at).is_some()
            || self.encoder_failed
            || matches!(&self.encoder, EncoderSlot::Done)
    }

    fn repeat_state(&self) -> RepeatState {
        RepeatState {
            encoder_active: matches!(&self.encoder, EncoderSlot::Active(_)),
            encoder_failed: self.encoder_failed,
            timeline: self.timeline,
        }
    }

    // The images to send so that the current one appears at `slot`. While the encoder is saturated,
    // the pending image moves on, away from the repeat before it. End a long gap there as well.
    fn images_for(&self, slot: u128) -> impl Iterator<Item = (u128, Arc<Vec<u8>>)> {
        let moved = self.timeline.is_some_and(|timeline| {
            timeline.last_submitted.is_some_and(|(last, _)| timeline.long_gap(last, slot))
        });
        let old = self.send_buffer.last_sent
            .filter(|_| moved)
            .map(|index| (slot - 1, self.send_buffer.previous[index].pixels.clone()));
        old.into_iter().chain([(slot, self.send_buffer.current.pixels.clone())])
    }

    // Send send_buffer and record the slot only on success, for real and synthetic frames alike.
    fn submit_buffer(&mut self, slot: u128) -> Result<(), String> {
        let images = self.images_for(slot);
        let EncoderSlot::Active(encoder) = &mut self.encoder else {
            return Err(
                "Failed to encode the frame: The encoder is not running".to_string(),
            );
        };
        let timeline = self.timeline.as_mut().expect("an active encoder has a timeline");
        for (slot, image) in images {
            let timestamp = timeline
                .timestamp(slot)
                .ok_or_else(|| "The video timestamp is out of range".to_string())?;
            encoder
                .send_shared_frame_buffer(image, timestamp)
                .map_err(|error| format!("Failed to encode the frame: {error}"))?;
        }
        self.send_buffer.last_sent = None;
        timeline.record_submission(slot, Instant::now());
        Ok(())
    }

    // If the encoder ends while the screen is still, detect the failure without awaiting the next real frame.
    fn send_keep_alive(&mut self) {
        // Read the wall clock before checking for a concurrent stop.
        let now = Instant::now();
        if self.encoder_failed || self.end_boundary.observe(now).is_some() {
            return;
        }
        let repeat = self.repeat_state();
        let EncoderSlot::Active(encoder) = &mut self.encoder else {
            return;
        };
        if let Err(error) = encoder.check_transcode() {
            self.encoder_failed = true;
            self.record_pipeline_error(format!("Failed to encode the video: {error}"));
            return;
        }
        // Leave the pending buffer writable when all other images are in flight.
        if !self.send_buffer.has_spare() {
            return;
        }
        let Some(slot) = repeat.keep_alive_slot(self.end_boundary.get().copied(), now, || {
            encoder.take_video_progress()
        }) else {
            return;
        };
        if let Err(error) = self.submit_buffer(slot) {
            self.encoder_failed = true;
            self.record_pipeline_error(error);
        }
    }

    // Flush before taking the encoder out, including when the handler is dropped without a stop.
    fn send_final_frame(&mut self) {
        let end = self.end_boundary.end(Instant::now(), None);
        for slot in self.repeat_state().final_slots(end).into_iter().flatten() {
            if let Err(error) = self.submit_buffer(slot) {
                self.encoder_failed = true;
                self.record_pipeline_error(error);
                break;
            }
        }
    }

    fn start_encoder(
        &mut self,
        (width, height): (u32, u32),
        first_capture_ts: i64,
        first_callback_at: Instant,
    ) -> Result<(), String> {
        let sub_type = match self.codec {
            Codec::H264 => VideoSettingsSubType::H264,
            Codec::Hevc => VideoSettingsSubType::HEVC,
            Codec::Lossless => unreachable!(),
        };
        let video_settings = VideoSettingsBuilder::new(width, height)
            .sub_type(sub_type)
            .frame_rate(self.fps)
            .bitrate(self.bitrate);
        let output = self.output.take().expect("pending encoder has an output claim");
        // Media Foundation needs exclusive access on the first frame.
        drop(output.file);
        let encoder = VideoEncoder::new(
            video_settings,
            AudioSettingsBuilder::new()
                .bitrate(self.audio_bitrate)
                .disabled(!self.with_audio),
            ContainerSettingsBuilder::new(),
            &output.path,
        )
        .map_err(|error| match error {
            VideoEncoderError::IoError(ref cause) if cause.kind() == std::io::ErrorKind::AlreadyExists => {
                output_exists_error(&output.path)
            }
            _ => format!(
                "Failed to initialize the encoder. Try another codec. If the width or height is very small, try a larger area or Lossless: {width}x{height}: {error}"
            ),
        })?;
        let timeline = LossyTimeline::start(
            first_capture_ts, first_callback_at, Instant::now(), self.fps,
        );
        let _ = self.first_frame.set(timeline.ready_at);
        self.encoder = EncoderSlot::Active(encoder);
        self.encoder_size = Some((width, height));
        self.timeline = Some(timeline);
        Ok(())
    }

    fn advance_frame(&mut self, plan: FramePlan) -> Result<(), String> {
        // When saturated, keep replacing the pending image at its latest
        // capture slot. Never block audio (which shares the callback lock)
        // or lose the final change if the screen goes still.
        if self.send_buffer.has_spare() {
            if let Some(slot) = plan.submit {
                self.submit_buffer(slot)?;
            }
            if let Some(slot) = self.repeat_state().repeat_before(plan.slot, || {
                matches!(&self.encoder, EncoderSlot::Active(encoder) if encoder.take_video_progress())
            }) {
                self.submit_buffer(slot)?;
            }
        }
        let timeline = self.timeline.as_mut().expect("an active encoder has a timeline");
        timeline.pending = Some(plan.slot);
        Ok(())
    }

    fn queue_frame(&mut self, frame: &mut Frame, callback_at: Instant) -> Result<(), String> {
        // Validate the region even if this frame has no eligible slot left.
        let (width, height) = frame.valid_size();
        let source_size = readback_size(self.region, width, height)?;
        let timestamp = frame
            .timestamp()
            .map_err(|error| format!("Could not get the frame capture time: {error}"))?
            .Duration;
        let target_size = if let Some(timeline) = &mut self.timeline {
            let Some(plan) = timeline.plan_frame(timestamp, self.end_boundary.get().copied()) else {
                return Ok(());
            };
            self.advance_frame(plan)?;
            self.encoder_size.ok_or("The encoder dimensions are not set")?
        } else {
            even_encoder_size(source_size)?
        };

        // The frame pool can reuse the texture after this callback returns.
        // Keep an owned CPU copy so asynchronous encoding cannot tear the image.
        // Keep the staging texture fixed as the window shrinks. Only pack the valid
        // top-left rectangle since WGC leaves the rest of the surface undefined.
        let size = (frame.width().min(target_size.0), frame.height().min(target_size.1));
        let valid = (source_size.0.min(size.0), source_size.1.min(size.1));
        let mut frame_buffer = read_back(&mut self.readback, frame, self.region, size)
            .map_err(|error| format!("Could not read the frame back to the CPU: {error}"))?;
        let row_pitch = frame_buffer.row_pitch() as usize;
        // The BGRA bytes of this VideoEncoder are bottom-up. Margins left after a dimension change are black.
        self.send_buffer.pack(frame_buffer.as_raw_buffer(), row_pitch, valid, target_size)?;
        drop(frame_buffer);
        // Include first-time staging allocation and readback in startup.
        if self.timeline.is_none() {
            self.start_encoder(target_size, timestamp, callback_at)?;
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for RecordingHandler {
    fn drop(&mut self) {
        if matches!(&self.encoder, EncoderSlot::Done) {
            return;
        }

        self.send_final_frame();
        if let EncoderSlot::Active(encoder) =
            std::mem::replace(&mut self.encoder, EncoderSlot::Done)
        {
            if let Err(error) = encoder.finish() {
                log_error!("Failed to finalize the MP4: {error}");
            }
        }
    }
}

#[cfg(windows)]
impl GraphicsCaptureApiHandler for RecordingHandler {
    type Flags = RecordingFlags;
    type Error = String;

    fn fixed_window_pool(&self) -> bool {
        self.region.is_none()
    }

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        input_log::end_on_thread_exit(ctx.flags.input_clock);
        Ok(Self {
            encoder: EncoderSlot::Pending,
            encoder_size: None,
            output: Some(ctx.flags.output),
            region: ctx.flags.region,
            first_frame: ctx.flags.first_frame,
            with_audio: ctx.flags.with_audio,
            audio_bitrate: ctx.flags.audio_bitrate,
            codec: ctx.flags.codec,
            fps: ctx.flags.fps,
            bitrate: ctx.flags.bitrate,
            readback: Readback::default(),
            send_buffer: VideoBuffers::default(),
            pipeline_error: None,
            audio_error: None,
            encoder_failed: false,
            end_boundary: ctx.flags.end_boundary,
            timeline: None,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let callback_at = Instant::now();
        if self.ended(callback_at) {
            capture_control.stop();
            return Ok(());
        }
        if let Err(error) = self.queue_frame(frame, callback_at) {
            self.encoder_failed = true;
            self.record_pipeline_error(error);
            if matches!(&self.encoder, EncoderSlot::Pending) {
                self.encoder = EncoderSlot::Done;
            }
            capture_control.stop();
        }
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        // The video runs up to the time of the close. The time of a later stop does not overwrite it.
        self.end_boundary.end(Instant::now(), None);
        Ok(())
    }
}

#[cfg(windows)]
struct HandlerOutcome {
    mp4_id: Option<FileIdentity>,
    pipeline_error: Option<String>,
    audio_error: Option<String>,
    finish_error: Option<String>,
    never_started: bool,
    // The transcoder ended without an error, even if the recording did not.
    mp4_closed: bool,
}

#[cfg(windows)]
type CallbackFinalizer = Box<dyn FnOnce() -> HandlerOutcome + Send>;

#[cfg(windows)]
enum ActiveCapture {
    Lossy {
        control: CaptureControl<RecordingHandler, String>,
        keep_alive: KeepAlive,
        callback_finalizer: CallbackFinalizer,
    },
    Lossless {
        control: CaptureControl<LosslessHandler, String>,
        tail: Box<LosslessTail>,
    },
}

#[cfg(windows)]
impl ActiveCapture {
    fn is_finished(&self) -> bool {
        match self {
            Self::Lossy { control, keep_alive, .. } => {
                control.is_finished() || keep_alive.worker.is_finished()
            }
            Self::Lossless { control, tail } => control.is_finished() || tail.writer_finished(),
        }
    }

    fn end_boundary(&self) -> &EndBoundary {
        match self {
            Self::Lossy { keep_alive, .. } => &keep_alive.end_boundary,
            Self::Lossless { tail, .. } => tail.end_boundary(),
        }
    }

    // Whether the recording ended before anyone asked it to. Looks at the clock first.
    fn ended_early(&self) -> bool {
        match self {
            Self::Lossy { .. } => self.end_boundary().observe(Instant::now()).is_some(),
            Self::Lossless { tail, .. } => tail.ended_early(),
        }
    }

    // The first MP4 frame holds the lock while the encoder is set up.
    fn encoder_in_setup(&self) -> bool {
        match self {
            Self::Lossy { control, .. } => control.callback().try_lock().is_none(),
            Self::Lossless { .. } => false,
        }
    }

    // Whether the encoder has taken an image, or None while that is still open.
    fn encoder_works(&self) -> Option<bool> {
        match self {
            Self::Lossy { control, .. } => {
                let handler = control.callback();
                let handler = handler.try_lock()?;
                // A short capture can end with an image still waiting for the encoder.
                if control.is_finished() && handler.timeline.is_none() {
                    return Some(false);
                }
                handler.encoder_works()
            }
            Self::Lossless { control, tail } if control.is_finished() && tail.never_received() => Some(false),
            Self::Lossless { tail, .. } => tail.encoder_works(),
        }
    }

    // The recording ended after the encoder setup but before the first image was sent. Only the
    // stop sends that image, so there is no result to wait for.
    fn ended_before_first_submission(&self) -> bool {
        match self {
            Self::Lossy { control, .. } => control.callback().try_lock().is_some_and(|handler| {
                handler.end_boundary.get().is_some()
                    && handler.timeline.is_some_and(|timeline| timeline.last_submitted.is_none())
                    && handler.encoder_works().is_none()
            }),
            Self::Lossless { .. } => false,
        }
    }
}

struct ActiveSession {
    input_log: Option<InputLog>,
    capture: ActiveCapture,
    #[cfg(windows)]
    audio: Option<AudioCapture>,
    #[cfg(windows)]
    wav: Option<PcmWavFile>,
    #[cfg(windows)]
    output_path: PathBuf,
    // On Windows, hotkey presses compare against session installation.
    started_at: Instant,
    #[cfg(windows)]
    early_first_frame_at: Option<Instant>,
    // Set on the main thread once the start has minimized a window that was open.
    minimized_on_start: Arc<AtomicBool>,
    // Held only while the session exists; released when stop_session consumes it.
    #[cfg(windows)]
    awake: Option<SystemAwake>,
    // Dropping the sender ends the time limit worker on early stop.
    time_limit: Option<mpsc::Sender<(u64, Instant)>>,
}

impl ActiveSession {
    fn recording_started_at(&self) -> Instant {
        #[cfg(windows)]
        if let Some(first_frame) = self.early_first_frame_at {
            return first_frame;
        }
        self.started_at
    }

    #[cfg(windows)]
    fn account_for_first_frame(&mut self, first_frame: &FirstFrameSignal) {
        self.early_first_frame_at = first_frame.get().copied().filter(|&at| at < self.started_at);
    }

    // An early capture can finish readback while we check the encoder or estimate
    // the file size. Sample the first frame once more just before arming the CLI timer.
    #[cfg(windows)]
    fn finish_cli_setup(&mut self) {
        if let Some(first) = self.capture.end_boundary().finish_setup(Instant::now()) {
            self.account_for_first_frame(&first);
        }
    }

    fn arm_time_limit(&mut self, serial: u64, timer: mpsc::Sender<(u64, Instant)>) -> Result<(), &'static str> {
        timer.send((serial, self.recording_started_at()))
            .map_err(|_| "Could not arm the recording time limit")?;
        self.time_limit = Some(timer);
        Ok(())
    }

    // A CLI limit reached during setup also wins when a status poll, hotkey
    // or exit finalizes the recording before the timer runs.
    fn stop_options(&self, cause: StopCause, restore: WindowRestore) -> (StopCause, WindowRestore) {
        #[cfg(windows)]
        if self.time_limit.is_some() && self.capture.end_boundary().setup_timed_out() {
            return (StopCause::TimeLimit, WindowRestore::Skipped);
        }
        (cause, restore)
    }
}

// Ask the OS to keep the system from idle sleep while recording. The display turning off is not prevented
// (system-required request only, no display-required request). Drop cancels the request and releases it.
#[cfg(windows)]
struct SystemAwake {
    request: std::os::windows::io::OwnedHandle,
}

#[cfg(windows)]
impl SystemAwake {
    fn acquire() -> Option<Self> {
        match Self::new() {
            Ok(awake) => Some(awake),
            Err(error) => {
                log_error!("Could not request sleep prevention (recording continues): {error}");
                None
            }
        }
    }

    fn new() -> Result<Self, String> {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Power::{
            PowerCreateRequest, PowerRequestSystemRequired,
        };
        use windows_sys::Win32::System::Threading::{
            POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
        };

        // Value of POWER_REQUEST_CONTEXT_VERSION (the constant is in Win32_System_SystemServices, which is not enabled).
        const POWER_REQUEST_CONTEXT_VERSION: u32 = 0;
        // The reason string only needs to stay valid during the PowerCreateRequest call.
        let mut reason: Vec<u16> = "Recording with pxlspool".encode_utf16().collect();
        reason.push(0);
        let context = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 { SimpleReasonString: reason.as_mut_ptr() },
        };
        // SAFETY: context is valid during the call, and SimpleReasonString points to a NUL-terminated
        // UTF-16 buffer (reason).
        let handle = unsafe { PowerCreateRequest(&context) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(format!(
                "PowerCreateRequest failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: handle is a valid handle returned by PowerCreateRequest, and ownership moves here
        // to OwnedHandle. On every later path, Drop closes it with CloseHandle.
        let request = unsafe { OwnedHandle::from_raw_handle(handle) };
        Self::set(&request, PowerRequestSystemRequired)?;
        Ok(Self { request })
    }

    fn set(
        request: &std::os::windows::io::OwnedHandle,
        kind: windows_sys::Win32::System::Power::POWER_REQUEST_TYPE,
    ) -> Result<(), String> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Power::PowerSetRequest;
        // SAFETY: request is a valid handle, and OwnedHandle holds it during the call.
        if unsafe { PowerSetRequest(request.as_raw_handle(), kind) } == FALSE {
            return Err(format!(
                "PowerSetRequest failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for SystemAwake {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Power::{PowerClearRequest, PowerRequestSystemRequired};
        // SAFETY: request is a valid handle, and self holds it during the call.
        // After the cancel, the OwnedHandle field closes it with CloseHandle.
        unsafe {
            PowerClearRequest(self.request.as_raw_handle(), PowerRequestSystemRequired);
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum RecordingOutcome {
    #[default]
    None,
    StartFailed,
    Completed,
}

#[derive(Clone, Default, Serialize)]
pub struct RecordingStatus {
    pub(crate) recording: bool,
    settings: Option<RecordingTargets>,
    saved_path: Option<String>,
    error: Option<String>,
    saved_by_hotkey: bool,
    stopped_by_time_limit: bool,
    warning: Option<String>,
    #[serde(skip)]
    outcome: RecordingOutcome,
}

// What ended the recording. Held with the latest result and used to show the status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopCause {
    // The stop command, the GUI button, finalizing a recording that ended naturally, and so on.
    Manual,
    Hotkey,
    TimeLimit,
}

#[derive(Default)]
struct RecordingLifecycle {
    guide: Option<crate::region::Guide>,
    session: Option<ActiveSession>,
    session_settings: Option<RecordingTargets>,
    status: RecordingStatus,
    // Matched by GUI and time-limit stops so they cannot stop a later recording.
    session_serial: u64,
    // Identical hotkey failures can recur between two GUI polls.
    failure_serial: u64,
    acknowledged_failure_serial: u64,
    // A failed confirmation belongs to a press, even when a previous start left a partial file.
    confirmation_error: Option<(u32, &'static str)>,
    from_cli: bool,
    // Shared with RecordingState so hotkey presses and closing can read it without waiting for the lock.
    completions: Arc<AtomicU64>,
}

impl RecordingLifecycle {
    fn revision(&self) -> RecordingRevision {
        RecordingRevision {
            session_serial: self.session_serial,
            failure_serial: self.failure_serial,
            failed_confirmation: self.confirmation_error.map(|(request, _)| request),
        }
    }

    fn snapshot(&self) -> StatusSnapshot {
        StatusSnapshot {
            status: self.status.clone(),
            elapsed_ms: self.session.as_ref().map_or(0, |s| s.recording_started_at().elapsed().as_millis() as u64),
            revision: self.revision(),
            confirmation_error: self.confirmation_error.map(|(_, message)| message),
            from_cli: self.from_cli,
        }
    }

    fn start_if_current(
        &mut self,
        expected: Option<RecordingRevision>,
        start: impl FnOnce(&mut Self) -> Result<(), String>,
    ) -> Result<StatusSnapshot, String> {
        if expected.is_none_or(|expected| expected == self.revision()) {
            let failure_serial = self.failure_serial;
            if let Err(error) = start(self) {
                // Retained failures travel with their identity and recovery details.
                if self.failure_serial == failure_serial {
                    return Err(error);
                }
            }
        }
        Ok(self.snapshot())
    }

    fn stop_if_current(
        &mut self,
        session_serial: u64,
        stop: impl FnOnce(&mut Self),
    ) -> StatusSnapshot {
        // A stale request only reads the new session, even if its capture has already ended.
        if session_serial == self.session_serial {
            stop(self);
        }
        self.snapshot()
    }

    fn reset_for_start(&mut self, state: &RecordingState) -> Result<(), String> {
        // Check this while the caller holds the lock, so that a start that waited for the lock behind the exit
        // processing, or finalized an ended session meanwhile, does not begin recording after the finalization.
        state.refuse_start_while_closing()?;
        self.status = RecordingStatus::default();
        self.confirmation_error = None;
        self.session_settings = None;
        Ok(())
    }

    #[cfg(windows)]
    fn record_launch_error(&mut self, failure: LaunchError) -> String {
        match failure {
            LaunchError::Setup(error) => {
                self.record_start_error(error.clone());
                error
            }
            LaunchError::Stopped(error) => {
                self.retain_completion(&Err(error.clone()), StopCause::Manual);
                error
            }
        }
    }

    #[cfg(windows)]
    fn confirm_encoder(&mut self, limit: Option<Duration>) -> Result<(), String> {
        // A failed start here has already stopped the session. A close requested
        // during encoder setup must report that failure and any recovery paths.
        accept_encoder_start(&mut self.session, limit, FIRST_IMAGE_WAIT, ENCODER_SETUP_WAIT)
            .inspect_err(|error| self.retain_completion(&Err(error.clone()), StopCause::Manual))
    }

    fn mark_started(&mut self, settings: &AppSettings) -> RecordingTargets {
        let targets = settings.recording_targets();
        self.status.recording = true;
        self.status.settings = Some(targets);
        self.session_settings = Some(targets);
        targets
    }

    fn record_confirmation_error(&mut self, request: u32, message: &'static str) {
        if self.status.outcome != RecordingOutcome::None {
            // Keep the CLI result and its acknowledgement intact until the next start.
            self.confirmation_error = Some((request, message));
        } else {
            self.record_error(message.into(), RecordingOutcome::None);
        }
    }

    fn record_start_error(&mut self, error: String) {
        self.record_error(error, RecordingOutcome::StartFailed);
    }

    fn record_error(&mut self, error: String, outcome: RecordingOutcome) {
        self.confirmation_error = None;
        self.failure_serial += 1;
        // Keep the failure in the status so the main window shows it. The held settings stay: a hotkey
        // without a target can fail while an ended session still waits to be finalized.
        self.status = RecordingStatus {
            error: Some(error),
            outcome,
            ..RecordingStatus::default()
        };
    }

    fn retain_completion(&mut self, result: &Result<String, String>, cause: StopCause) {
        self.confirmation_error = None;
        self.completions.fetch_add(1, Ordering::SeqCst);
        if result.is_err() {
            self.failure_serial += 1;
        }
        self.status = RecordingStatus {
            recording: false,
            settings: self.session_settings.take(),
            saved_path: result.as_ref().ok().cloned(),
            error: result.as_ref().err().cloned(),
            saved_by_hotkey: cause == StopCause::Hotkey,
            stopped_by_time_limit: cause == StopCause::TimeLimit,
            warning: None,
            outcome: RecordingOutcome::Completed,
        };
    }

    fn time_limit_applies(&self, armed_serial: u64) -> bool {
        time_limit_applies(self.session.is_some(), self.session_serial, armed_serial)
    }

    fn completed_result(&self) -> Result<String, String> {
        if let Some(error) = &self.status.error {
            Err(error.clone())
        } else if let Some(path) = &self.status.saved_path {
            Ok(path.clone())
        } else {
            Err("Not recording".to_string())
        }
    }
}

struct Closing {
    completions: u64,
    from_window: bool,
}

pub struct RecordingState {
    lifecycle: Mutex<RecordingLifecycle>,
    gui_status: Mutex<RecordingStatusReply>,
    hotkey_target: Mutex<HotkeyTarget>,
    hotkey_busy: AtomicBool,
    // Number of times a recording result has been retained, shared with RecordingLifecycle.
    completions: Arc<AtomicU64>,
    // Set by the first close. Checked before setup and again before capture.
    closing_since: OnceLock<Closing>,
}

impl Default for RecordingState {
    fn default() -> Self {
        let lifecycle = RecordingLifecycle::default();
        Self {
            completions: Arc::clone(&lifecycle.completions),
            lifecycle: Mutex::new(lifecycle),
            gui_status: Mutex::default(),
            hotkey_target: Mutex::default(),
            hotkey_busy: AtomicBool::new(false),
            closing_since: OnceLock::new(),
        }
    }
}

impl RecordingState {
    // Begin closing the app. Only the first call returns the completions value at that moment.
    // The UI thread also calls this, so it does not wait for the lock held by a stop.
    pub fn begin_closing(&self) -> Option<u64> {
        self.begin_closing_with_source(false)
    }

    pub(crate) fn begin_closing_from_window(&self) -> Option<u64> {
        self.begin_closing_with_source(true)
    }

    fn begin_closing_with_source(&self, from_window: bool) -> Option<u64> {
        let mut began = false;
        let closing = self.closing_since.get_or_init(|| {
            began = true;
            Closing { completions: self.completions.load(Ordering::SeqCst), from_window }
        });
        began.then_some(closing.completions)
    }

    // Hold the lock through begin_closing so a start cannot slip in after the idle check.
    pub(crate) fn begin_closing_if_idle(&self) -> Result<bool, String> {
        // An existing exit may hold the lock while finalizing the recording.
        if self.is_closing() {
            return Ok(false);
        }
        self.begin_closing_if_idle_locked(self.lifecycle())
    }

    fn begin_closing_if_idle_locked(
        &self,
        lifecycle: MutexGuard<'_, RecordingLifecycle>,
    ) -> Result<bool, String> {
        // An ended capture still needs stop unless the app began closing while we waited.
        if lifecycle.session.is_some() && !self.is_closing() {
            return Err("A recording is still open. Run stop first, then quit".to_string());
        }
        Ok(self.begin_closing().is_some())
    }

    // A start or a stop in progress holds the lock and counts as a recording.
    pub(crate) fn is_idle(&self) -> bool {
        self.try_lifecycle().is_some_and(|lifecycle| lifecycle.session.is_none())
    }

    fn try_lifecycle(&self) -> Option<MutexGuard<'_, RecordingLifecycle>> {
        match self.lifecycle.try_lock() {
            Ok(lifecycle) => Some(lifecycle),
            Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    fn try_poll_recording(&self, collect: impl FnOnce(&mut RecordingLifecycle)) -> bool {
        // A start or a stop holding the lock is active for the idle timeout.
        self.try_lifecycle().is_none_or(|mut lifecycle| {
            collect(&mut lifecycle);
            lifecycle.status.recording
        })
    }

    // The UI can begin closing without the recording lock, including during setup.
    pub(crate) fn is_closing(&self) -> bool {
        self.closing_since.get().is_some()
    }

    fn acknowledge_failure(&self, failure_serial: u64) {
        let mut lifecycle = self.lifecycle();
        if !self.is_closing() {
            lifecycle.acknowledged_failure_serial = lifecycle.acknowledged_failure_serial.max(failure_serial);
        }
    }

    fn refuse_start_while_closing(&self) -> Result<(), String> {
        if self.is_closing() {
            return Err("Cannot start recording because the app is closing".to_string());
        }
        Ok(())
    }

    // Resolving the target or checking the drive can outlast a close request.
    fn prepare_capture(&self, minimize: impl FnOnce()) -> Result<(), String> {
        self.refuse_start_while_closing()?;
        minimize();
        Ok(())
    }

    fn lifecycle(&self) -> MutexGuard<'_, RecordingLifecycle> {
        match self.lifecycle.lock() {
            Ok(lifecycle) => lifecycle,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn gui_status(&self) -> MutexGuard<'_, RecordingStatusReply> {
        self.gui_status.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn poll_gui_status(&self, collect: impl FnOnce(&mut RecordingLifecycle)) -> RecordingStatusReply {
        let mut lifecycle = loop {
            let status = self.gui_status();
            if status.finalizing {
                return status.clone();
            }
            drop(status);
            if let Some(lifecycle) = self.try_lifecycle() {
                break lifecycle;
            }
            // The holder of the lock may begin to finalize a recording while we wait.
            std::thread::sleep(GUI_STATUS_RETRY);
        };
        collect(&mut lifecycle);
        let reply = RecordingStatusReply { snapshot: lifecycle.snapshot(), finalizing: false };
        *self.gui_status() = reply.clone();
        // Recovery runs on the Linux capture worker. Keep the cached flag clear
        // for the next poll to collect the result once the worker exits.
        #[cfg(target_os = "linux")]
        if lifecycle.session.as_ref().is_some_and(|s| s.capture.supervision_ended()) {
            return RecordingStatusReply { finalizing: true, ..reply };
        }
        reply
    }

    fn finalize_recording(
        &self,
        lifecycle: &mut RecordingLifecycle,
        cause: StopCause,
        stop: impl FnOnce() -> Result<String, String>,
    ) -> Result<String, String> {
        self.gui_status().finalizing = true;
        let _finalizing = Finalizing(self);
        let result = stop();
        lifecycle.retain_completion(&result, cause);
        result
    }

    fn lifecycle_for_cli_start(
        &self,
        origin: StartOrigin<'_>,
    ) -> Result<MutexGuard<'_, RecordingLifecycle>, String> {
        let lifecycle = self.lifecycle();
        // Another recording operation may have held the lock while the client disconnected.
        origin.check_connection()?;
        Ok(lifecycle)
    }

    fn lifecycle_for_cli_stop(&self) -> MutexGuard<'_, RecordingLifecycle> {
        let lifecycle = self.lifecycle();
        // Stop also cancels an earlier press still waiting for the GUI, even while idle.
        self.hotkey_target().invalidate();
        lifecycle
    }

    fn hotkey_target(&self) -> MutexGuard<'_, HotkeyTarget> {
        self.hotkey_target.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // Keep all changes to native guide windows under the same lock as
    // recording setup. A late GUI update can only change the next target.
    fn restore_region_guide(&self, lifecycle: &mut RecordingLifecycle, region: &RegionState) {
        if lifecycle.session.is_some() {
            return;
        }
        let target = if region.is_selecting() || self.is_closing() {
            None
        } else {
            self.hotkey_target().selection.clone()
        };
        crate::region::Guide::update_idle(&mut lifecycle.guide, target.as_ref().and_then(StartTarget::selection));
    }

    pub(crate) fn begin_region_selection(
        &self,
        region: &RegionState,
    ) -> Result<crate::region::Selection, String> {
        // The window may not know about a hotkey start yet. Publish the
        // picker under the same lock that the hotkey checks before starting.
        let mut lifecycle = self.lifecycle();
        if lifecycle.session.is_some() {
            return Err("Already recording".into());
        }
        self.refuse_start_while_closing()?;
        let selection = region.begin()?;
        self.hotkey_target().invalidate();
        // Give the compositor time to repaint before taking the snapshot.
        lifecycle.guide = None;
        Ok(selection)
    }

    pub(crate) fn refresh_region_guide(&self, region: &RegionState) {
        self.restore_region_guide(&mut self.lifecycle(), region);
    }

    // Windows can move the windows of an outline without a change of its target, so draw a new one.
    #[cfg(windows)]
    pub(crate) fn redraw_region_guide(&self, region: &RegionState) {
        let mut lifecycle = self.lifecycle();
        region.begin_redraw();
        if lifecycle.session.is_none() {
            lifecycle.guide = None;
        }
        self.restore_region_guide(&mut lifecycle, region);
    }

    pub(crate) fn prepare_region_snapshot(&self, capture: impl FnOnce()) {
        let lifecycle = self.lifecycle();
        if lifecycle.session.is_none() && !self.is_closing() {
            capture();
        }
    }

    pub(crate) fn set_hotkey_target(
        &self,
        target: Option<CaptureTarget>,
        expected_monitor: Option<ExpectedMonitor>,
        on_start: Option<Channel<u32>>,
    ) {
        self.publish_hotkey_target(target, expected_monitor, on_start, None, false);
    }

    fn publish_hotkey_target(
        &self,
        target: Option<CaptureTarget>,
        expected_monitor: Option<ExpectedMonitor>,
        on_start: Option<Channel<u32>>,
        expected_revision: Option<u32>,
        refresh: bool,
    ) -> HotkeyTargetReply {
        let mut stored = self.hotkey_target();
        // A timed-out write may still arrive after its replacement. Only the
        // current page selection may retry against the revision we return.
        if expected_revision.is_some_and(|revision| revision != stored.revision) {
            return HotkeyTargetReply { revision: stored.revision, applied: false };
        }
        let selection = target.map(|target| StartTarget::Selected(target, expected_monitor));
        if !refresh || stored.selection != selection {
            stored.invalidate();
        }
        stored.selection = selection;
        stored.revision = stored.revision.wrapping_add(1);
        let revision = stored.revision;
        // Dropping a channel calls back into the webview.
        let previous = std::mem::replace(&mut stored.on_start, on_start);
        drop(stored);
        drop(previous);
        HotkeyTargetReply { revision, applied: true }
    }
}

// How often a status poll of the window looks again while the life-cycle lock is busy.
const GUI_STATUS_RETRY: Duration = Duration::from_millis(20);

struct Finalizing<'a>(&'a RecordingState);

impl Drop for Finalizing<'_> {
    fn drop(&mut self) {
        self.0.gui_status().finalizing = false;
    }
}

struct HotkeyBusyGuard<'a>(&'a AtomicBool);

impl Drop for HotkeyBusyGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[cfg(target_os = "linux")]
#[tauri::command(async)]
pub fn list_monitors() -> Result<Vec<MonitorInfo>, String> {
    crate::x11::monitors()
}

#[cfg(target_os = "linux")]
pub(crate) use self::list_monitors as list_monitors_for_cli;

#[cfg(target_os = "linux")]
#[tauri::command(async)]
pub fn list_windows(_app: AppHandle) -> Result<Vec<WindowInfo>, String> {
    crate::x11::windows()
}

#[cfg(windows)]
#[tauri::command(async)]
pub fn list_monitors() -> Result<Vec<GuiMonitorInfo>, String> {
    let primary = Monitor::primary().ok();
    Monitor::enumerate()
        .map_err(|error| format!("Could not get the monitor list: {error}"))?
        .into_iter()
        .map(|monitor| {
            let index = monitor
                .index()
                .map_err(|error| format!("Could not get the monitor index: {error}"))?;
            let (name, device_path) = monitor_identity(monitor)
                .map_err(|error| format!("Could not get the monitor name: {error}"))?;
            let width = monitor
                .width()
                .map_err(|error| format!("Could not get the monitor width: {error}"))?;
            let height = monitor
                .height()
                .map_err(|error| format!("Could not get the monitor height: {error}"))?;

            Ok(GuiMonitorInfo {
                info: MonitorInfo {
                    index,
                    name,
                    primary: Some(monitor) == primary,
                    width,
                    height,
                },
                device_path,
            })
        })
        .collect()
}

#[cfg(windows)]
pub(crate) fn list_monitors_for_cli() -> Result<Vec<MonitorInfo>, String> {
    list_monitors().map(|monitors| monitors.into_iter().map(|monitor| monitor.info).collect())
}

// Windows keeps the hidden frames of suspended apps and of its own input panel. They have a title,
// but a recording of one shows nothing. An ordinary window is hidden in the same way while its
// virtual desktop is not in use, so the class decides as well.
#[cfg(windows)]
fn is_empty_shell_window(window: *mut std::ffi::c_void) -> bool {
    use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows_sys::Win32::UI::WindowsAndMessaging::GetClassNameW;

    let mut cloaked = 0_u32;
    let mut class = [0; 64];
    // SAFETY: both outputs are valid for the given sizes. A window that is gone only fails the calls.
    let length = unsafe {
        DwmGetWindowAttribute(window, DWMWA_CLOAKED as u32, (&raw mut cloaked).cast(), size_of::<u32>() as u32);
        GetClassNameW(window, class.as_mut_ptr(), class.len() as i32)
    };
    let class = String::from_utf16_lossy(&class[..length.max(0) as usize]);
    cloaked != 0 && matches!(class.as_str(), "ApplicationFrameWindow" | "Windows.UI.Core.CoreWindow")
}

#[cfg(windows)]
#[tauri::command(async)]
pub fn list_windows(_app: AppHandle) -> Result<Vec<WindowInfo>, String> {
    // Exclude our windows without a round trip to the main thread.
    let own_pid = std::process::id();
    let windows = Window::enumerate()
        .map_err(|error| format!("Could not get the window list: {error}"))?;

    Ok(windows
        .into_iter()
        .filter(|window| window.process_id().ok() != Some(own_pid))
        .filter(|window| !is_empty_shell_window(window.as_raw_hwnd()))
        .filter_map(|window| {
            let title = window.title().ok()?;
            if title.is_empty() {
                return None;
            }

            Some(WindowInfo {
                hwnd: window.as_raw_hwnd() as usize,
                title,
                process: window.process_name().ok(),
            })
        })
        .collect())
}

#[tauri::command(async)]
pub fn start_recording(
    target: CaptureTarget,
    expected: Option<RecordingRevision>,
    expected_monitor: Option<ExpectedMonitor>,
    app: AppHandle,
    state: State<'_, RecordingState>,
    settings: State<'_, SettingsState>,
) -> Result<StatusSnapshot, String> {
    let settings = settings.get();
    let mut lifecycle = state.lifecycle();
    lifecycle.start_if_current(expected, |lifecycle| {
        start_recording_internal(
            StartTarget::Selected(target, expected_monitor),
            &settings,
            StartOrigin::Interactive,
            lifecycle,
            &app,
        )
        .map(|_| ())
    })
}

fn start_recording_internal(
    target: StartTarget,
    settings: &AppSettings,
    origin: StartOrigin<'_>,
    lifecycle: &mut RecordingLifecycle,
    app: &AppHandle,
) -> Result<RecordingTargets, String> {
    let state = app.state::<RecordingState>();
    // A hotkey press during this start does nothing.
    let _busy_guard = state
        .hotkey_busy
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
        .then(|| HotkeyBusyGuard(&state.hotkey_busy));
    // The window can be minimized or in the tray. Bring it back to show why the start failed.
    let show_failure = || {
        if matches!(origin, StartOrigin::Interactive) {
            crate::restore_main_window(app);
        }
    };
    if let Some(existing) = lifecycle.session.as_ref() {
        // While closing, neither refuse as already recording nor finalize the ended session here.
        state.refuse_start_while_closing()?;
        if !existing.capture.is_finished() {
            // Do not write to the status of the ongoing recording. Return the refusal only to the caller.
            return Err("Already recording".to_string());
        }
        // Do not hide the failure of an ended recording behind a new recording. A start from the CLI
        // also does not restore the window that the ended recording minimized.
        let restore = match origin {
            StartOrigin::Interactive => WindowRestore::Allowed,
            StartOrigin::Cli { .. } => WindowRestore::Skipped,
        };
        stop_recording_internal(lifecycle, app, StopCause::Manual, restore)
            .inspect_err(|_| show_failure())?;
    }
    lifecycle.reset_for_start(&state)?;
    // A CLI start brings its own worker, which also has a time limit.
    #[cfg(windows)]
    let watch = match origin {
        StartOrigin::Interactive => Some(
            prepare_time_limit(app, u64::MAX).inspect_err(|error| {
                lifecycle.record_start_error(error.clone());
                show_failure();
            })?,
        ),
        StartOrigin::Cli { .. } => None,
    };
    let limit = match origin {
        StartOrigin::Interactive => None,
        StartOrigin::Cli { max_duration_secs, .. } => Some(Duration::from_secs(max_duration_secs)),
    };
    // Remove every idle stroke (including those along the inside of a
    // screen edge) before launching any capture, including CLI captures.
    lifecycle.guide = None;
    let region = app.state::<RegionState>();
    if matches!(origin, StartOrigin::Interactive) {
        let _ = region.clear_loupe(app);
    }
    let mut recording_guide = None;
    let minimized_on_start = Arc::new(AtomicBool::new(false));
    let request_minimize = {
        let app = app.clone();
        let minimized = minimized_on_start.clone();
        let enabled = settings.minimize_on_start;
        let interactive = matches!(origin, StartOrigin::Interactive);
        move || queue_minimize_for_recording(&app, enabled, interactive, &minimized)
    };
    #[cfg(target_os = "linux")]
    let result = {
        let app = app.clone();
        let selected = target.selection().map(|(target, _)| target);
        crate::x11::resolve(selected).and_then(|source| {
            if matches!(origin, StartOrigin::Interactive)
                && matches!(selected, Some(CaptureTarget::Region { .. }))
            {
                recording_guide = source.monitor_area().map(|area| (area, CaptureRegion {
                    x: source.x - area.x,
                    y: source.y - area.y,
                    width: source.width,
                    height: source.height,
                }));
            }
            linux::launch(source, settings, origin, limit, move || {
                app.state::<RecordingState>().prepare_capture(request_minimize)
            })
        })
        .map(|session| lifecycle.session = Some(session))
    };
    // Minimizing a window can change or stop its WGC capture. Keep the old ordering for window targets.
    #[cfg(windows)]
    let minimize_before_capture =
        !matches!(&target, StartTarget::Selected(CaptureTarget::Window { .. }, _));
    #[cfg(windows)]
    let before_capture = || state.prepare_capture(|| {
        if minimize_before_capture {
            request_minimize();
        }
    });
    // Query WinRT here even for lossless, before the short-lived capture
    // and audio threads enter COM. windows-core caches the factory across
    // recordings. See the Windows test instructions in docs/development.md.
    #[cfg(windows)]
    let result = check_mp4_support(
        settings.codec,
        GraphicsCaptureApi::is_minimum_update_interval_supported().unwrap_or(true),
    )
    .map_err(LaunchError::Setup)
    .and_then(|()| match target {
        StartTarget::Selected(CaptureTarget::Monitor { monitor_index }, expected_monitor) => {
            let monitor = find_selected_monitor(monitor_index, expected_monitor.as_ref())?;
            launch_for_item(
                monitor,
                input_log::Target::Monitor(monitor.as_raw_hmonitor() as usize, None),
                None,
                settings,
                origin,
                &mut lifecycle.session,
                before_capture,
            )
        }
        StartTarget::Selected(CaptureTarget::Window { hwnd }, _) => {
            let window = Window::from_raw_hwnd(hwnd as *mut std::ffi::c_void);
            if !window.is_valid() {
                return Err(
                    "The selected window has already been closed. Refresh the window list and select again"
                        .to_string().into(),
                );
            }
            launch_for_item(
                window,
                input_log::Target::Window(hwnd),
                None,
                settings,
                origin,
                &mut lifecycle.session,
                before_capture,
            )
        }
        StartTarget::Selected(
            CaptureTarget::Region { monitor_index, x, y, width, height },
            expected_monitor,
        ) => {
            let region = CaptureRegion {
                x,
                y,
                width,
                height,
            };
            let monitor = find_selected_monitor(monitor_index, expected_monitor.as_ref())?;
            let monitor_width = monitor
                .width()
                .map_err(|error| format!("Could not get the monitor width: {error}"))?;
            let monitor_height = monitor
                .height()
                .map_err(|error| format!("Could not get the monitor height: {error}"))?;
            region.check_on_monitor(monitor_width, monitor_height)?;
            if matches!(origin, StartOrigin::Interactive) {
                recording_guide = Some((monitor, region));
            }
            launch_for_item(
                monitor,
                input_log::Target::Monitor(monitor.as_raw_hmonitor() as usize, Some(region)),
                Some(region),
                settings,
                origin,
                &mut lifecycle.session,
                before_capture,
            )
        }
        StartTarget::PrimaryMonitor => {
            let monitor = Monitor::primary()
                .map_err(|error| format!("Could not get the primary monitor: {error}"))?;
            launch_for_item(
                monitor,
                input_log::Target::Monitor(monitor.as_raw_hmonitor() as usize, None),
                None,
                settings,
                origin,
                &mut lifecycle.session,
                before_capture,
            )
        }
    });
    if let Err(error) = result {
        #[cfg(windows)]
        let error = lifecycle.record_launch_error(error);
        #[cfg(target_os = "linux")]
        lifecycle.record_start_error(error.clone());
        state.restore_region_guide(lifecycle, &region);
        show_failure();
        return Err(error);
    }
    lifecycle.session_serial += 1;
    if let Some(session) = lifecycle.session.as_mut() {
        session.minimized_on_start = minimized_on_start;
        #[cfg(windows)]
        {
            if let Some(watch) = watch {
                if let Err(error) = session.arm_time_limit(lifecycle.session_serial, watch) {
                    log_error!("{error}");
                }
            }
            if !minimize_before_capture {
                request_minimize();
            }
        }
    }
    #[cfg(windows)]
    lifecycle.confirm_encoder(limit).inspect_err(|_| {
        state.restore_region_guide(lifecycle, &region);
        show_failure();
    })?;
    lifecycle.guide = recording_guide.and_then(|(monitor, rect)| crate::region::Guide::recording(monitor, rect));
    lifecycle.from_cli = matches!(origin, StartOrigin::Cli { .. });
    Ok(lifecycle.mark_started(settings))
}

// MP4 recordings need the capture rate limit. Capture itself reports a failed support check better.
#[cfg(windows)]
fn check_mp4_support(codec: Codec, update_interval_supported: bool) -> Result<(), String> {
    if codec != Codec::Lossless && !update_interval_supported {
        return Err(
            "H.264 and HEVC recording needs Windows 11 24H2 or later. Choose Lossless instead"
                .to_string(),
        );
    }
    Ok(())
}

#[cfg(windows)]
const FIRST_IMAGE_WAIT: Duration = Duration::from_secs(2);
// An encoder that refuses its settings is set up again, up to three times in all. Each time takes
// more than half a second on a fast PC, and longer under load.
#[cfg(windows)]
const ENCODER_SETUP_WAIT: Duration = Duration::from_secs(10);

#[cfg(windows)]
fn encoder_wait_limit(wait: Duration, max_duration: Option<Duration>, elapsed: Duration) -> Duration {
    max_duration.map_or(wait, |duration| wait.min(duration.saturating_sub(elapsed)))
}

// Both formats start the encoder only with the first image. Report its failure as the failed
// start that it is. A target without images, such as a minimized window, says nothing in time.
#[cfg(windows)]
fn accept_encoder_start(
    session_slot: &mut Option<ActiveSession>,
    max_duration: Option<Duration>,
    image_limit: Duration,
    setup_limit: Duration,
) -> Result<(), String> {
    let mut session = session_slot.take().ok_or("Recording ended during startup")?;
    let started = Instant::now();
    let elapsed = started.saturating_duration_since(session.recording_started_at());
    let mut limit = encoder_wait_limit(image_limit, max_duration, elapsed);
    let setup_limit = encoder_wait_limit(setup_limit, max_duration, elapsed);
    loop {
        // Keep the longer limit after the setup: the encoder can still refuse the first image.
        if session.capture.encoder_in_setup() {
            limit = setup_limit;
        }
        match session.capture.encoder_works() {
            Some(true) => break,
            Some(false) => return Err(match stop_session(session) {
                Ok(path) => format!("Recording failed: Recording ended during startup / Video saved: {path}"),
                Err(error) => error,
            }),
            None => {
                let wait = limit.saturating_sub(started.elapsed());
                if wait.is_zero() || session.capture.ended_before_first_submission() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10).min(wait));
            }
        }
    }
    if let Some(log) = session.input_log.as_mut() {
        log.activate(&session.output_path);
    }
    *session_slot = Some(session);
    Ok(())
}

#[cfg(any(windows, test))]
const MONITOR_NOT_FOUND: &str =
    "Could not get the selected monitor: Monitor not found. It may have been disconnected. Refresh the monitor list and select the monitor again";

#[cfg(windows)]
fn find_monitor(monitor_index: usize) -> Result<Monitor, String> {
    Monitor::enumerate()
        .map_err(|error| format!("Could not get the selected monitor: {error}"))?
        .into_iter()
        .find(|monitor| monitor.index().ok() == Some(monitor_index))
        .ok_or_else(|| MONITOR_NOT_FOUND.to_string())
}

// A remote session or a virtual display can have no name and path.
#[cfg(windows)]
fn monitor_identity(monitor: Monitor) -> Result<(String, String), windows_capture::monitor::Error> {
    identity_or_device_name(monitor.name_and_path(), || monitor.device_name())
}

// The device name, such as \\.\DISPLAY1, keeps two monitors without a name apart.
#[cfg(any(windows, test))]
fn identity_or_device_name<E>(
    identity: Result<(String, String), E>,
    device_name: impl FnOnce() -> Result<String, E>,
) -> Result<(String, String), E> {
    identity.or_else(|_| Ok((String::new(), device_name()?)))
}

#[cfg(windows)]
pub(crate) fn find_selected_monitor(
    monitor_index: usize,
    expected_monitor: Option<&ExpectedMonitor>,
) -> Result<Monitor, String> {
    let monitor = find_monitor(monitor_index)?;
    check_monitor_identity(expected_monitor, || monitor_identity(monitor).ok())?;
    Ok(monitor)
}

#[cfg(any(windows, test))]
fn check_monitor_identity(
    expected: Option<&ExpectedMonitor>,
    identify: impl FnOnce() -> Option<(String, String)>,
) -> Result<(), String> {
    let Some(expected) = expected else { return Ok(()) };
    if identify().is_some_and(|(name, device_path)| {
        expected.name == name && expected.device_path == device_path
    }) {
        Ok(())
    } else {
        Err(MONITOR_NOT_FOUND.to_string())
    }
}

#[cfg(windows)]
fn capture_update_interval(fps: u32) -> MinimumUpdateIntervalSettings {
    // Keep the WGC throttle below one refresh period even at 4x the recording rate.
    MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f64(1.0 / (5.0 * f64::from(fps))))
}

#[cfg(windows)]
#[derive(Debug)]
enum LaunchError {
    Setup(String),
    // Video capture ran before setup failed. Report its result even during app exit.
    Stopped(String),
}

#[cfg(windows)]
impl From<String> for LaunchError {
    fn from(error: String) -> Self {
        Self::Setup(error)
    }
}

#[cfg(windows)]
const NO_FRAMES: &str = "Failed to record: Could not receive any frames";

#[cfg(windows)]
fn failed_setup(cause: String, result: Result<String, String>) -> LaunchError {
    LaunchError::Stopped(match result {
        Ok(path) => format!("Recording failed: {cause} / Video saved: {path}"),
        Err(error) if error == NO_FRAMES => cause,
        Err(error) => {
            let detail = error.strip_prefix("Recording failed: ").unwrap_or(&error);
            if detail == cause {
                error
            } else {
                let detail = detail
                    .strip_prefix(NO_FRAMES)
                    .or_else(|| detail.strip_prefix(cause.as_str()))
                    .and_then(|rest| rest.strip_prefix(" / "))
                    .unwrap_or(detail);
                format!("Recording failed: {cause} / {detail}")
            }
        }
    })
}

// region is given only when recording a monitor.
#[cfg(windows)]
fn launch_for_item<T>(
    item: T,
    target: input_log::Target,
    region: Option<CaptureRegion>,
    recording_settings: &AppSettings,
    origin: StartOrigin<'_>,
    session_slot: &mut Option<ActiveSession>,
    before_capture: impl FnOnce() -> Result<(), String>,
) -> Result<(), LaunchError>
where
    T: TryInto<GraphicsCaptureItemType> + Send + 'static,
{
    let input_log = recording_settings.with_input_log
        .then(|| InputLog::start(target, recording_settings.fps))
        .transpose()?;
    let clock = input_log.as_ref().map(|log| log.clock.clone());
    let claim = claim_windows_output(recording_settings, origin, disk::available)?;
    let mp4_id = match recording_settings.codec {
        Codec::H264 | Codec::Hevc => FileIdentity::read(&claim.file),
        Codec::Lossless => None,
    };
    if let Err(error) = before_capture() {
        // A lossless reservation is deleted on close. Release an MP4 only if still ours and empty.
        drop(claim.file);
        if let Some(id) = mp4_id {
            let _ = remove_empty_mp4_claim(&claim.path, id);
        }
        return Err(error.into());
    }
    let cursor_capture = if recording_settings.with_cursor {
        CursorCaptureSettings::WithCursor
    } else {
        CursorCaptureSettings::WithoutCursor
    };
    let first_frame = clock.as_ref().map(|c| c.origin.clone()).unwrap_or_default();
    let end_boundary = clock.as_ref().map(|c| c.end.clone()).unwrap_or_default();
    if let StartOrigin::Cli { max_duration_secs, .. } = origin {
        end_boundary.limit_setup(&first_frame, Duration::from_secs(max_duration_secs));
    }
    let mut dimensions: Box<dyn Fn() -> Option<(u32, u32)> + Send> = Box::new(|| None);
    match recording_settings.codec {
        Codec::H264 | Codec::Hevc => {
            let output_path = claim.path.clone();
            let settings = CaptureSettings::new(
                item,
                cursor_capture,
                DrawBorderSettings::Default,
                SecondaryWindowSettings::Default,
                capture_update_interval(recording_settings.fps),
                DirtyRegionSettings::Default,
                ColorFormat::Bgra8,
                RecordingFlags {
                    input_clock: clock,
                    output: claim,
                    region,
                    first_frame: first_frame.clone(),
                    end_boundary: end_boundary.clone(),
                    with_audio: recording_settings.with_audio,
                    audio_bitrate: recording_settings.audio_bitrate(),
                    codec: recording_settings.codec,
                    fps: recording_settings.fps,
                    bitrate: recording_settings.video_bitrate(),
                },
            );
            launch_lossy_session(
                settings,
                output_path,
                mp4_id,
                first_frame.clone(),
                end_boundary.clone(),
                recording_settings.with_audio,
                session_slot,
            )
        }
        Codec::Lossless => {
            let mut shared = LosslessShared::new(first_frame.clone());
            shared.end = end_boundary.clone();
            shared.input_clock = clock;
            dimensions = Box::new(shared.dimensions());
            // Keep lossless capture available on builds without MinUpdateInterval.
            let interval = match GraphicsCaptureApi::is_minimum_update_interval_supported() {
                Ok(true) => capture_update_interval(recording_settings.fps),
                _ => MinimumUpdateIntervalSettings::Default,
            };
            let settings = CaptureSettings::new(
                item,
                cursor_capture,
                DrawBorderSettings::Default,
                SecondaryWindowSettings::Default,
                interval,
                DirtyRegionSettings::Default,
                ColorFormat::Bgra8,
                shared.flags(region, recording_settings.fps),
            );
            launch_lossless_session(
                settings,
                claim,
                first_frame.clone(),
                shared,
                recording_settings.with_audio,
                recording_settings.fps,
                session_slot,
            )
        }
    }?;
    let session = session_slot.as_mut().expect("successful start installed a session");
    session.input_log = input_log;
    let folder = session.output_path.parent().unwrap_or(Path::new("")).to_owned();
    let settings = recording_settings.clone();
    let end = end_boundary.clone();
    disk::watch(
        move || end.get().is_none().then(|| disk::available(&folder)),
        move || write_rate(&settings, dimensions()),
        move || {
            end_boundary.end(Instant::now(), Some(disk::ALMOST_FULL));
        },
    );
    // Include video captured during audio setup in the encoder wait budget.
    session.account_for_first_frame(&first_frame);
    Ok(())
}

#[cfg(windows)]
fn mp4_audio_callbacks(control: &CaptureControl<RecordingHandler, String>) -> (AudioSink, AudioErrorSink) {
    let callback = control.callback();
    // A device call can outlive the recording and its video buffers.
    let sink_callback = Arc::downgrade(&callback);
    let error_callback = sink_callback.clone();
    let sink: AudioSink = Arc::new(move |buffer| {
        let Some(callback) = sink_callback.upgrade() else {
            return AudioSinkResult::Done;
        };
        let mut handler = callback.lock();
        if handler.encoder_failed {
            return AudioSinkResult::Failed;
        }
        let send_result = match &mut handler.encoder {
            EncoderSlot::Active(encoder) => {
                crate::audio::send_mp4_audio(buffer, |chunk| encoder.send_audio_buffer(chunk, 0))
            }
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
    let error_sink: AudioErrorSink = Arc::new(move |error| {
        if let Some(callback) = error_callback.upgrade() {
            callback.lock().record_audio_error(error);
        }
    });
    (sink, error_sink)
}

#[cfg(windows)]
fn launch_lossy_session<T>(
    settings: CaptureSettings<RecordingFlags, T>,
    output_path: PathBuf,
    mp4_id: Option<FileIdentity>,
    first_frame: FirstFrameSignal,
    end_boundary: EndBoundary,
    with_audio: bool,
    session_slot: &mut Option<ActiveSession>,
) -> Result<(), LaunchError>
where
    T: TryInto<GraphicsCaptureItemType> + Send + 'static,
{
    let control = match RecordingHandler::start_free_threaded(settings) {
        Ok(control) => control,
        Err(error) => {
            if let Some(id) = mp4_id {
                let _ = remove_empty_mp4_claim(&output_path, id);
            }
            return Err(format!("Could not start recording: {error}").into());
        }
    };
    let callback = control.callback();
    let finalizer_callback = callback.clone();
    let callback_finalizer = Box::new(move || {
        // Sending the last frame and taking the encoder out happen inside the lock;
        // finish, which waits for the writing to complete, is called outside the lock.
        let (pipeline_error, audio_error, encoder) = {
            let mut handler = finalizer_callback.lock();
            handler.send_final_frame();
            handler.output.take();
            let encoder = std::mem::replace(&mut handler.encoder, EncoderSlot::Done);
            (handler.pipeline_error.take(), handler.audio_error.take(), encoder)
        };
        let (finish_error, never_started, mp4_closed) = match encoder {
            EncoderSlot::Active(encoder) => {
                let (finished, closed) = encoder.finish_with_closed();
                let finish_error = finished.err().and_then(|error| {
                    new_finish_error(pipeline_error.as_deref(), &error.to_string())
                });
                (finish_error, false, closed)
            }
            EncoderSlot::Pending | EncoderSlot::Done => (None, true, false),
        };

        HandlerOutcome {
            mp4_id,
            pipeline_error,
            audio_error,
            finish_error,
            never_started,
            mp4_closed,
        }
    });
    let keep_alive_callback = callback;
    let keep_alive = match KeepAlive::spawn(end_boundary.clone(), move || {
        let mut handler = keep_alive_callback.lock();
        handler.send_keep_alive();
        !handler.encoder_failed
    }) {
        Ok(keep_alive) => keep_alive,
        Err(error) => {
            end_boundary.end(Instant::now(), None);
            let stop_error = stop_lossy_capture(control);
            let early_end = end_boundary.reason().map(str::to_string);
            return Err(failed_setup(
                format!("Could not start recording: Could not start the video keep-alive thread: {error}"),
                lossy_output_result(&output_path, callback_finalizer(), [early_end, stop_error], None),
            ));
        }
    };

    let audio = if with_audio {
        let (sink, error_sink) = mp4_audio_callbacks(&control);
        match AudioCapture::start(sink, error_sink, first_frame, end_boundary) {
            Ok(audio) => Some(audio),
            Err(audio_error) => return Err(failed_setup(
                format!("Could not start recording: {audio_error}"),
                stop_lossy_session(control, keep_alive, None, callback_finalizer, output_path),
            )),
        }
    } else {
        None
    };

    *session_slot = Some(ActiveSession {
        input_log: None,
        capture: ActiveCapture::Lossy {
            control,
            keep_alive,
            callback_finalizer,
        },
        audio,
        wav: None,
        output_path,
        started_at: Instant::now(),
        early_first_frame_at: None,
        minimized_on_start: Arc::default(),
        awake: SystemAwake::acquire(),
        time_limit: None,
    });

    Ok(())
}

#[cfg(windows)]
fn launch_lossless_session<T>(
    settings: CaptureSettings<LosslessFlags, T>,
    claim: OutputClaim,
    first_frame: FirstFrameSignal,
    shared: LosslessShared,
    with_audio: bool,
    fps: u32,
    session_slot: &mut Option<ActiveSession>,
) -> Result<(), LaunchError>
where
    T: TryInto<GraphicsCaptureItemType> + Send + 'static,
{
    let output_path = claim.path.clone();
    let control = LosslessHandler::start_free_threaded(settings)
        .map_err(|error| format!("Could not start recording: {error}"))?;
    let halt_handle = control.halt_handle();
    let mut tail = match LosslessTail::start(
        shared.clone(),
        halt_handle,
        claim,
        with_audio,
        fps,
    ) {
        Ok(tail) => tail,
        Err(error) => {
            if control.is_finished() {
                let _ = control.wait();
            } else {
                let _ = control.stop();
            }
            return Err(format!("Could not start recording: {error}").into());
        }
    };

    let (audio, wav) = if with_audio {
        let error_sink = shared.audio_error_sink();
        let (wav, sink) = match tail.create_wav(error_sink.clone()) {
            Ok(wav) => wav,
            Err(error) => return Err(failed_setup(
                format!("Could not start recording: {error}"),
                stop_lossless_session(control, None, None, tail),
            )),
        };
        let sink = tail.audio_sink(sink);
        match AudioCapture::start(sink, error_sink, first_frame, shared.end.clone()) {
            Ok(audio) => (Some(audio), Some(wav)),
            Err(error) => return Err(failed_setup(
                format!("Could not start recording: {error}"),
                stop_lossless_session(control, None, Some(wav), tail),
            )),
        }
    } else {
        (None, None)
    };

    *session_slot = Some(ActiveSession {
        input_log: None,
        capture: ActiveCapture::Lossless { control, tail: Box::new(tail) },
        audio,
        wav,
        output_path,
        started_at: Instant::now(),
        early_first_frame_at: None,
        minimized_on_start: Arc::default(),
        awake: SystemAwake::acquire(),
        time_limit: None,
    });

    Ok(())
}

#[tauri::command(async)]
pub fn stop_recording(
    session_serial: u64,
    app: AppHandle,
    state: State<'_, RecordingState>,
) -> StatusSnapshot {
    let mut lifecycle = state.lifecycle();
    lifecycle.stop_if_current(session_serial, |lifecycle| {
        let _ = stop_recording_internal(
            lifecycle,
            &app,
            StopCause::Manual,
            WindowRestore::Allowed,
        );
    })
}

fn stop_recording_internal(
    lifecycle: &mut RecordingLifecycle,
    app: &AppHandle,
    cause: StopCause,
    window_restore: WindowRestore,
) -> Result<String, String> {
    let Some(session) = lifecycle.session.take() else {
        // Keep the result of the same stop so that a later stop does not lose the original error.
        return lifecycle.completed_result();
    };
    let (cause, window_restore) = session.stop_options(cause, window_restore);
    let minimized_on_start = session.minimized_on_start.clone();
    // Only a recording started in the GUI or by the hotkey restores the window on an unexpected end.
    let ended_by_itself = !lifecycle.from_cli && (session.capture.is_finished() || session.capture.ended_early());
    let state = app.state::<RecordingState>();
    let result = state.finalize_recording(lifecycle, cause, || stop_session(session));
    // A recording guide may have retired after a display change. Always
    // recreate the idle guide, even when the target coordinates still match.
    lifecycle.guide = None;
    state.restore_region_guide(lifecycle, &app.state::<RegionState>());
    // Queue this inside the lock as well: behind the minimize of this recording, which decides
    // whether there is anything to restore, and before the minimize of the next one.
    let handle = app.clone();
    if let Err(error) = app.run_on_main_thread(move || {
        let minimized = || {
            handle
                .get_webview_window(crate::MAIN_WINDOW_LABEL)
                .is_some_and(|window| window.is_minimized().unwrap_or(false))
        };
        if window_restore
            .should_restore(minimized_on_start.load(Ordering::Acquire), ended_by_itself && minimized())
        {
            crate::restore_main_window(&handle);
        }
    }) {
        log_error!("Could not restore the main window: {error}");
    }
    result
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct RecordingRevision {
    session_serial: u64,
    failure_serial: u64,
    failed_confirmation: Option<u32>,
}

// GUI commands exchange the status and its revision under the same lock.
// The CLI continues to serialize only RecordingStatus.
#[derive(Clone, Default, Serialize)]
pub struct StatusSnapshot {
    #[serde(flatten)]
    pub(crate) status: RecordingStatus,
    elapsed_ms: u64,
    #[serde(flatten)]
    revision: RecordingRevision,
    confirmation_error: Option<&'static str>,
    // The CLI can record another target than the one selected in the GUI.
    from_cli: bool,
}

#[derive(Clone, Default, Serialize)]
pub struct RecordingStatusReply {
    #[serde(flatten)]
    snapshot: StatusSnapshot,
    finalizing: bool,
}

#[tauri::command(async)]
pub fn recording_status(app: AppHandle, state: State<'_, RecordingState>) -> RecordingStatusReply {
    state.poll_gui_status(|lifecycle| {
        finalize_finished_recording(lifecycle, &app, WindowRestore::Allowed);
    })
}

#[tauri::command(async)]
pub fn acknowledge_recording_failure(state: State<'_, RecordingState>, failure_serial: u64) {
    state.acknowledge_failure(failure_serial);
}

// When an ended recording is finalized here, the caller decides whether the window may be restored.
pub(crate) fn status_snapshot(
    app: &AppHandle,
    state: &RecordingState,
    window_restore: WindowRestore,
) -> StatusSnapshot {
    let mut lifecycle = state.lifecycle();
    finalize_finished_recording(&mut lifecycle, app, window_restore);
    lifecycle.snapshot()
}

pub(crate) fn poll_headless_recording(app: &AppHandle, state: &RecordingState) -> bool {
    state.try_poll_recording(|lifecycle| {
        finalize_finished_recording(lifecycle, app, WindowRestore::Skipped);
    })
}

fn finalize_finished_recording(
    lifecycle: &mut RecordingLifecycle,
    app: &AppHandle,
    window_restore: WindowRestore,
) {
    if lifecycle.session.as_ref().is_some_and(|session| session.capture.is_finished()) {
        let _ = stop_recording_internal(lifecycle, app, StopCause::Manual, window_restore);
    }
}

// Returns the saved path and whether that recording stopped at the time limit. The latter is read in
// the same lock as the stop, so it is not lost even if a GUI or hotkey start comes in between.
pub(crate) fn stop_for_cli(app: &AppHandle) -> Result<(String, bool), String> {
    let state = app.state::<RecordingState>();
    let mut lifecycle = state.lifecycle_for_cli_stop();
    let saved_path = stop_recording_internal(
        &mut lifecycle,
        app,
        StopCause::Manual,
        WindowRestore::Skipped,
    )?;
    Ok((saved_path, lifecycle.status.stopped_by_time_limit))
}

// Start from the CLI. Also returns the file it writes. Stops automatically at the time limit, and
// if the estimated size exceeds the limit, starts recording and then returns a warning (also shown
// in the GUI, and the taskbar flashes).
// The overrides apply only to this recording; the saved settings are not changed.
pub(crate) fn start_for_cli(
    app: &AppHandle,
    target: Option<CaptureTarget>,
    max_duration_secs: u64,
    overrides: &RecordingOverrides,
    output: Option<&Path>,
    disconnected: &dyn Fn() -> bool,
) -> Result<(PathBuf, RecordingTargets, Option<String>), String> {
    let state = app.state::<RecordingState>();
    let settings = app
        .state::<SettingsState>()
        .get()
        .with_overrides(overrides)?;
    let origin = StartOrigin::Cli { max_duration_secs, output, disconnected };
    let (output, targets, warning) = {
        // A lens can contain pixels outside the CLI crop. Wait for its
        // removal without the recording lock, then recheck for a new picker.
        let region = app.state::<RegionState>();
        let mut lifecycle = loop {
            let lifecycle = state.lifecycle_for_cli_start(origin)?;
            let Some(label) = region.clear_loupe(app) else { break lifecycle };
            drop(lifecycle);
            region.wait_for_loupe(&label, Duration::from_secs(2))?;
        };
        let start_target = target
            .clone()
            .map_or(StartTarget::PrimaryMonitor, |target| StartTarget::Selected(target, None));
        // A successful CLI start must never leave an unbounded recording.
        let timer = prepare_time_limit(app, max_duration_secs)?;
        let targets = start_recording_internal(
            start_target,
            &settings,
            origin,
            &mut lifecycle,
            app,
        )?;
        let serial = lifecycle.session_serial;
        let session = lifecycle.session.as_mut().expect("successful start installed a session");
        #[cfg(windows)]
        let output = session.output_path.clone();
        #[cfg(target_os = "linux")]
        let output = session.capture.output.path.clone();
        #[cfg(windows)]
        let dimensions = || target_dimensions(target.as_ref());
        #[cfg(target_os = "linux")]
        let dimensions = || Some(session.capture.dimensions);
        let warning = size_warning(&settings, dimensions, max_duration_secs);
        #[cfg(windows)]
        session.finish_cli_setup();
        if let Err(error) = session.arm_time_limit(serial, timer) {
            return Err(match stop_recording_internal(
                &mut lifecycle, app, StopCause::Manual, WindowRestore::Skipped,
            ) {
                Ok(path) => format!("{error} / Video saved: {path}"),
                Err(reason) => format!("{error} / {reason}"),
            });
        }
        lifecycle.status.warning = warning.clone();
        (output, targets, warning)
    };
    // Window operations may wait for the main thread, so do them after the lock is released.
    if warning.is_some() && app.get_webview_window(crate::MAIN_WINDOW_LABEL).is_some() {
        #[cfg(windows)]
        crate::tray::request_attention(app);
        #[cfg(target_os = "linux")]
        request_attention(app);
    }
    Ok((output, targets, warning))
}

// On Windows this worker also looks at the clock of the recording, whatever the other
// threads wait for. Timed waits are inexact there, so this leaves room below 100 ms.
#[cfg(windows)]
const TIME_LIMIT_POLL: Duration = Duration::from_millis(50);
// Even u64::MAX seconds must fit the platform's timed wait.
#[cfg(target_os = "linux")]
const TIME_LIMIT_POLL: Duration = Duration::from_secs(3600);

// Returns the serial of a recording to stop: its limit is over, or it `ended_early`.
fn wait_for_time_limit(
    receiver: mpsc::Receiver<(u64, Instant)>,
    limit: Duration,
    mut ended_early: impl FnMut(u64) -> bool,
) -> Option<u64> {
    let (serial, started_at) = receiver.recv().ok()?;
    loop {
        let remaining = limit.saturating_sub(started_at.elapsed());
        if ended_early(serial) || remaining.is_zero() {
            return Some(serial);
        }
        match receiver.recv_timeout(remaining.min(TIME_LIMIT_POLL)) {
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) | Ok(_) => return None,
        }
    }
}

fn prepare_time_limit(
    app: &AppHandle,
    max_duration_secs: u64,
) -> Result<mpsc::Sender<(u64, Instant)>, String> {
    let (timer, receiver) = mpsc::channel();
    let app = app.clone();
    std::thread::Builder::new()
        .name("pxlspool-time-limit".to_string())
        .spawn(move || {
            let state = app.state::<RecordingState>();
            let ended_early = |serial| {
                let lifecycle = state.lifecycle();
                lifecycle.time_limit_applies(serial)
                    && lifecycle.session.as_ref().is_some_and(|session| session.capture.ended_early())
            };
            let limit = Duration::from_secs(max_duration_secs);
            let Some(serial) = wait_for_time_limit(receiver, limit, ended_early) else {
                return;
            };
            let mut lifecycle = state.lifecycle();
            if !lifecycle.time_limit_applies(serial) {
                return;
            }
            let Some(session) = &lifecycle.session else { return };
            let (cause, restore) = time_limit_stop(&session.capture);
            if let Err(error) = stop_recording_internal(&mut lifecycle, &app, cause, restore) {
                log_error!("The recording that stopped by itself reported: {error}");
            }
        })
        .map_err(|error| format!("Could not start the recording time limit timer: {error}"))?;
    Ok(timer)
}

#[cfg(target_os = "linux")]
fn request_attention(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        log_error!("Could not find the main window to notify of the size warning");
        return;
    };
    if let Err(error) = window.request_user_attention(Some(UserAttentionType::Critical)) {
        log_error!("Could not flash the taskbar for the size warning: {error}");
    }
}

// The time limit is used to stop only while the recording that set it continues.
fn time_limit_applies(session_active: bool, current_serial: u64, armed_serial: u64) -> bool {
    session_active && current_serial == armed_serial
}

// A recording that had already ended naturally when the limit was reached (the target window closed, and so on)
// is not treated as stopped by the time limit.
fn time_limit_stop_cause(capture_finished: bool) -> StopCause {
    if capture_finished {
        StopCause::Manual
    } else {
        StopCause::TimeLimit
    }
}

// A gap can also end a recording before a limit that expired inside it. The window then
// comes back as it does when the GUI notices the end.
fn time_limit_stop(capture: &ActiveCapture) -> (StopCause, WindowRestore) {
    if capture.ended_early() {
        (StopCause::Manual, WindowRestore::Allowed)
    } else {
        let finished = capture.is_finished();
        #[cfg(target_os = "linux")]
        let finished = finished || capture.supervision_ended();
        (time_limit_stop_cause(finished), WindowRestore::Skipped)
    }
}

// Lossless-format audio (equivalent to PCM at 48 kHz / 16 bit / 2 ch).
const LOSSLESS_AUDIO_BYTES_PER_SECOND: u128 = 192_000;
// Approximate bytes per pixel per frame in the lossless format (0.46), from about 57 MB/s measured at 1080p60.
// A rough guide for the warning; it can grow several times over depending on the screen content.
const LOSSLESS_BYTES_PER_PIXEL_PERCENT: u128 = 46;
const SIZE_WARNING_BYTES: u128 = 4 * 1024 * 1024 * 1024;

// See the Ut Video packet alignment workaround in recording/linux.rs.
fn lossless_opaque_plane(width: u32, height: u32) -> bool {
    cfg!(target_os = "linux") && !(u64::from(width) * u64::from(height)).is_multiple_of(4)
}

fn size_warning(
    settings: &AppSettings,
    target_dimensions: impl FnOnce() -> Option<(u32, u32)>,
    max_duration_secs: u64,
) -> Option<String> {
    let dimensions = match settings.codec {
        Codec::Lossless => target_dimensions(),
        Codec::H264 | Codec::Hevc => None,
    };
    let bytes = estimated_size_bytes(settings, dimensions, max_duration_secs)?;
    if !exceeds_size_warning(bytes) {
        return None;
    }
    let gibibytes = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    Some(format!(
        "The recording is expected to exceed 4 GiB (about {gibibytes:.1} GiB at the limit of {max_duration_secs} seconds). Review --max-duration"
    ))
}

// The bytes per second to expect. Without an estimate, the drive itself shows the real rate.
fn write_rate(settings: &AppSettings, dimensions: Option<(u32, u32)>) -> u64 {
    estimated_size_bytes(settings, dimensions, 1).map_or(0, |bytes| bytes as u64)
}

// For the lossless format, no estimate is made when the dimensions cannot be got (and no warning is given).
fn estimated_size_bytes(
    settings: &AppSettings,
    dimensions: Option<(u32, u32)>,
    max_duration_secs: u64,
) -> Option<u128> {
    let secs = u128::from(max_duration_secs);
    match settings.codec {
        Codec::H264 | Codec::Hevc => {
            let audio = if settings.with_audio {
                u128::from(settings.audio_bitrate())
            } else {
                0
            };
            let video = u128::from(settings.video_bitrate());
            Some((video + audio) * secs / 8)
        }
        Codec::Lossless => {
            let (width, height) = dimensions?;
            let pixels = u128::from(width) * u128::from(height) * u128::from(settings.fps) * secs;
            let mut video = pixels * LOSSLESS_BYTES_PER_PIXEL_PERCENT / 100;
            if lossless_opaque_plane(width, height) {
                // With median prediction the constant plane costs about one bit per pixel.
                video += pixels / 8;
            }
            let audio = if settings.with_audio {
                LOSSLESS_AUDIO_BYTES_PER_SECOND * secs
            } else {
                0
            };
            Some(video + audio)
        }
    }
}

fn exceeds_size_warning(bytes: u128) -> bool {
    bytes > SIZE_WARNING_BYTES
}

#[cfg(windows)]
fn target_dimensions(target: Option<&CaptureTarget>) -> Option<(u32, u32)> {
    let monitor = match target {
        None => Monitor::primary().ok()?,
        Some(CaptureTarget::Monitor { monitor_index }) => find_monitor(*monitor_index).ok()?,
        Some(CaptureTarget::Region { width, height, .. }) => return Some((*width, *height)),
        Some(CaptureTarget::Window { hwnd }) => {
            let window = Window::from_raw_hwnd(*hwnd as *mut std::ffi::c_void);
            let width = u32::try_from(window.width().ok()?).unwrap_or(0);
            let height = u32::try_from(window.height().ok()?).unwrap_or(0);
            return Some((width, height));
        }
    };
    Some((monitor.width().ok()?, monitor.height().ok()?))
}

#[derive(Serialize)]
pub struct HotkeyTargetReply {
    revision: u32,
    applied: bool,
}

// null means "there is no target to record" and makes the hotkey refuse to start a recording.
#[tauri::command]
pub fn set_hotkey_target(
    app: AppHandle,
    target: Option<CaptureTarget>,
    expected_monitor: Option<ExpectedMonitor>,
    on_start: Channel<u32>,
    revision: u32,
    refresh: bool,
    state: State<'_, RecordingState>,
) -> HotkeyTargetReply {
    let reply = state.publish_hotkey_target(target, expected_monitor, Some(on_start), Some(revision), refresh);
    if !reply.applied {
        return reply;
    }
    // Re-read the current target on the worker so earlier requests can
    // never reinstall an old outline after a more recent change.
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<RecordingState>().refresh_region_guide(&app.state::<RegionState>());
    });
    reply
}

#[tauri::command(async)]
pub fn reveal_in_folder(path: String) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("No saved path to open was specified".to_string());
    }
    tauri_plugin_opener::reveal_item_in_dir(path)
        .map_err(|error| format!("Could not open the save folder: {error}"))
}

// The GUI can change selection before its next update reaches us. Ask the
// channel for this exact publication before starting. Never queue a late start.
#[derive(Default)]
struct HotkeyTarget {
    selection: Option<StartTarget>,
    on_start: Option<Channel<u32>>,
    // Every write advances revision. A refresh preserves the current press.
    revision: u32,
    serial: u32,
    pending: Option<(HotkeyPress, mpsc::Sender<bool>)>,
}

impl HotkeyTarget {
    fn invalidate(&mut self) {
        self.serial = self.serial.wrapping_add(1);
        self.pending = None;
    }

    fn start_target(&self) -> Result<StartTarget, &'static str> {
        self.selection.clone().ok_or("Select a recording target before using the hotkey")
    }

    fn check_target(
        &self,
        press: &HotkeyPress,
        registration: &crate::hotkey::Registration,
        lifecycle: &mut RecordingLifecycle,
    ) -> Result<bool, String> {
        if press.request != self.serial || registration.upgrade().is_none() {
            return Ok(false);
        }
        if let Err(error) = press.target {
            lifecycle.record_confirmation_error(press.request, error);
            return Err(error.into());
        }
        Ok(true)
    }

    fn request_start(&mut self, press: HotkeyPress) -> Option<(Channel<u32>, mpsc::Receiver<bool>)> {
        if press.request != self.serial {
            return None;
        }
        let channel = self.on_start.clone()?;
        let (send, receive) = mpsc::channel();
        self.pending = Some((press, send));
        Some((channel, receive))
    }

    fn answer_start(&self, request: u32, accepted: bool) {
        if request == self.serial {
            if let Some((_, reply)) = &self.pending {
                let _ = reply.send(accepted);
            }
        }
    }

    fn take_start(
        &mut self,
        request: u32,
        session_started_at: Option<Instant>,
        completions: u64,
    ) -> Option<StartTarget> {
        if request != self.serial {
            return None;
        }
        let (press, _) = self.pending.take()?;
        // A reply to Start must never stop another recording or restart one that ended.
        if press.action(session_started_at, completions) != HotkeyAction::Start {
            return None;
        }
        press.target.ok()
    }
}

// The recording can change before the press gets the lock.
struct HotkeyPress {
    request: u32,
    at: Instant,
    completions: u64,
    selecting_region: bool,
    target: Result<StartTarget, &'static str>,
}

#[derive(Debug, PartialEq, Eq)]
enum HotkeyAction {
    Start,
    Stop,
    Ignore,
}

impl HotkeyPress {
    fn now(state: &RecordingState, selecting_region: bool) -> Self {
        let mut target = state.hotkey_target();
        target.invalidate();
        Self {
            request: target.serial,
            at: Instant::now(),
            completions: state.completions.load(Ordering::SeqCst),
            selecting_region,
            target: target.start_target(),
        }
    }

    fn action_for_session(&self, session: Option<&ActiveSession>, completions: u64) -> HotkeyAction {
        self.action(session.map(|session| session.started_at), completions)
    }

    fn action(&self, session_started_at: Option<Instant>, completions: u64) -> HotkeyAction {
        // The recording ended while or after the key was pressed.
        if completions != self.completions {
            return HotkeyAction::Ignore;
        }
        match session_started_at {
            Some(started_at) if started_at > self.at => HotkeyAction::Ignore,
            // Also a recording that ended by itself and still waits to be finalized.
            Some(_) => HotkeyAction::Stop,
            None if self.selecting_region => HotkeyAction::Ignore,
            None => HotkeyAction::Start,
        }
    }
}

// Returns at once. The caller is on the event thread, and a start or stop can take long.
pub fn toggle_from_hotkey(app: &AppHandle, registration: crate::hotkey::Registration) {
    let state = app.state::<RecordingState>();
    if state
        .hotkey_busy
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let press = HotkeyPress::now(&state, app.state::<RegionState>().is_selecting());
    let handle = app.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("pxlspool-hotkey-toggle".to_string())
        .spawn(move || {
            let state = handle.state::<RecordingState>();
            let busy = HotkeyBusyGuard(&state.hotkey_busy);
            if let Err(error) = toggle_after_press(&handle, &state, press, busy, registration) {
                log_error!("Failed to run the hotkey action: {error}");
            }
        })
    {
        state.hotkey_busy.store(false, Ordering::Release);
        log_error!("Could not start the hotkey handling thread: {error}");
    }
}

fn toggle_after_press(
    app: &AppHandle,
    state: &RecordingState,
    press: HotkeyPress,
    busy: HotkeyBusyGuard<'_>,
    registration: crate::hotkey::Registration,
) -> Result<(), String> {
    let mut lifecycle = state.lifecycle();
    match press.action_for_session(lifecycle.session.as_ref(), state.completions.load(Ordering::SeqCst)) {
        HotkeyAction::Ignore => Ok(()),
        HotkeyAction::Stop => stop_recording_internal(
            &mut lifecycle,
            app,
            StopCause::Hotkey,
            WindowRestore::Allowed,
        )
        .map(|_| ()),
        // The picker can open after the press, while this waits for the lock.
        HotkeyAction::Start if app.state::<RegionState>().is_selecting() => Ok(()),
        HotkeyAction::Start => {
            // While closing, do not overwrite the recording result with a failure such as no target selected.
            state.refuse_start_while_closing()?;
            let checked = state.hotkey_target().check_target(&press, &registration, &mut lifecycle);
            if !checked.inspect_err(|_| crate::restore_main_window(app))? {
                return Ok(());
            }
            let request = press.request;
            let at = press.at;
            let revision = lifecycle.revision();
            let confirmation = state.hotkey_target().request_start(press);
            // Never hold up Stop, a CLI start, or target changes while the GUI responds.
            drop(busy);
            drop(lifecycle);
            let Some((channel, reply)) = confirmation else { return Ok(()) };
            // Keep the settings from before the UI wait, even if the user saves a change.
            let settings = app.state::<SettingsState>().get();
            let answer = channel.send(request)
                .map(|()| reply.recv_timeout(HOTKEY_CONFIRM_TIMEOUT.saturating_sub(at.elapsed())));
            drop(channel);
            let mut lifecycle = state.lifecycle();
            let started = lifecycle.session.as_ref().map(|session| session.started_at);
            let completions = state.completions.load(Ordering::SeqCst);
            let Some(target) = state.hotkey_target().take_start(request, started, completions) else {
                return Ok(());
            };
            if registration.upgrade().is_none() || !settings.hotkey_enabled || state.is_closing()
                || revision != lifecycle.revision() || app.state::<RegionState>().is_selecting()
            {
                return Ok(());
            }
            let answer = answer.map_err(|_| "Could not confirm the hotkey target. Refresh the list and try again")
                .and_then(|reply| check_hotkey_reply(at, reply));
            match answer {
                Ok(true) => start_recording_internal(
                    target, &settings, StartOrigin::Interactive, &mut lifecycle, app,
                ).map(|_| ()),
                Ok(false) => Ok(()),
                Err(message) => {
                    lifecycle.record_confirmation_error(request, message);
                    crate::restore_main_window(app);
                    Err(message.into())
                }
            }
        }
    }
}

const HOTKEY_CONFIRM_TIMEOUT: Duration = Duration::from_secs(2);
const HOTKEY_CONFIRM_EXPIRED: &str =
    "Recording did not start because the app did not respond in time. Press the hotkey again";

// Recheck the deadline after acquiring the recording lock, even for an on-time reply.
fn check_hotkey_reply(at: Instant, reply: Result<bool, RecvTimeoutError>) -> Result<bool, &'static str> {
    match reply {
        // Changing the target or pressing again drops the previous sender.
        Ok(false) | Err(RecvTimeoutError::Disconnected) => Ok(false),
        Ok(true) if at.elapsed() < HOTKEY_CONFIRM_TIMEOUT => Ok(true),
        Ok(true) | Err(RecvTimeoutError::Timeout) => Err(HOTKEY_CONFIRM_EXPIRED),
    }
}

#[tauri::command]
pub fn confirm_hotkey_start(state: State<'_, RecordingState>, request: u32, accepted: bool) {
    state.hotkey_target().answer_start(request, accepted);
}

// Finalize the recording when the app exits. Only the first call stops the recording.
pub fn finalize_on_exit(state: &RecordingState) -> Result<(), String> {
    // Taking the lock waits for an ongoing stop_recording to complete finalize before
    // the exit check (so the process does not end during finalize and corrupt the recording).
    let mut lifecycle = state.lifecycle();
    lifecycle.guide = None;
    if let Some(session) = lifecycle.session.take() {
        let (cause, _) = session.stop_options(StopCause::Manual, WindowRestore::Skipped);
        let result = state.finalize_recording(&mut lifecycle, cause, || stop_session(session));
        return result.map(|_| ());
    }
    // The close button and tray Exit can hide the window before it shows a failure.
    // Report that failure unless the window acknowledged it. Other closes report only
    // failures from recordings that completed after closing began.
    let Some(closing) = state.closing_since.get() else {
        return Ok(());
    };
    let report_failure = if closing.from_window {
        lifecycle.failure_serial > lifecycle.acknowledged_failure_serial
    } else {
        lifecycle.completions.load(Ordering::SeqCst) != closing.completions
    };
    if lifecycle.status.outcome != RecordingOutcome::Completed || !report_failure {
        return Ok(());
    }
    match &lifecycle.status.error {
        Some(error) => Err(error.clone()),
        None => Ok(()),
    }
}

fn finish_recording(video: Result<String, String>, log: Option<InputLog>) -> Result<String, String> {
    let log = log.map_or(Ok(()), |log| {
        let origin = log.clock.origin.clone();
        log.finish()?;
        // Without an origin there is no log. A failed video already says why.
        if video.is_ok() && origin.get().is_none() {
            return Err("The recording has no start time".to_string());
        }
        Ok(())
    });
    merge_log_result(video, log)
}

fn merge_log_result(video: Result<String, String>, log: Result<(), String>) -> Result<String, String> {
    let Err(detail) = log else { return video };
    let cause = format!("Could not save the input log: {detail}");
    match video {
        Ok(path) => Err(format!("Recording failed: {cause} / Video saved: {path}")),
        Err(error) => {
            // Recovery paths must remain at the end, including paths containing " / ".
            let error = error.strip_prefix("Recording failed: ").unwrap_or(&error);
            Err(format!("Recording failed: {cause} / {error}"))
        }
    }
}

fn log_exists(video: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(input_log::path(video)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("Could not create the output file: {error}")),
    }
}

fn claim_output(settings: &AppSettings, origin: StartOrigin<'_>) -> Result<OutputClaim, String> {
    // Target resolution, input-log setup, or finalizing an ended recording can take time.
    origin.check_connection()?;
    match origin {
        StartOrigin::Cli { output: Some(output), .. } => {
            claim_explicit_output(settings.codec, output, settings.with_input_log)
        }
        _ => create_output_path(settings.codec, &settings.save_dir, settings.with_input_log),
    }
}

#[cfg(windows)]
fn claim_windows_output(
    settings: &AppSettings,
    origin: StartOrigin<'_>,
    available: impl FnOnce(&Path) -> std::io::Result<u64>,
) -> Result<OutputClaim, String> {
    let claim = claim_output(settings, origin)?;
    if settings.codec == Codec::Lossless {
        // The folder now exists and dropping the reservation releases the name.
        // The running monitor adds the write rate once the first image arrives.
        let folder = claim.path.parent().unwrap_or(Path::new(""));
        if available(folder).is_ok_and(|free| free < disk::RESERVE_BYTES) {
            return Err(
                "Cannot start lossless recording because the destination drive has less than 64 MB free".to_string(),
            );
        }
    }
    Ok(claim)
}

#[derive(Debug)]
pub(crate) struct OutputClaim {
    pub path: PathBuf,
    pub file: fs::File,
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum FileIdentity {
    Full { volume: u64, file: [u8; 16] },
    Index { volume: u32, file: u64 },
}

#[cfg(windows)]
impl FileIdentity {
    pub(crate) fn read(file: &fs::File) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
        };
        let mut info = FILE_ID_INFO::default();
        // SAFETY: file is valid, and the type and size of the output buffer match FileIdInfo.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                std::ptr::from_mut(&mut info).cast(),
                std::mem::size_of_val(&info) as u32,
            )
        };
        if ok != 0 && info.FileId.Identifier != [0; 16] {
            return Some(Self::Full { volume: info.VolumeSerialNumber, file: info.FileId.Identifier });
        }
        // WSL shares can supply a file index even when FileIdInfo is unavailable.
        Self::index(file)
    }

    fn index(file: &fs::File) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};

        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: file is open and info is a writable output buffer of the required type.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return None;
        }
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        (index != 0).then_some(Self::Index { volume: info.dwVolumeSerialNumber, file: index })
    }
}

#[cfg(target_os = "linux")]
fn reserve_output(_codec: Codec, path: &Path) -> std::io::Result<OutputClaim> {
    let file = fs::File::create_new(path)?;
    Ok(OutputClaim { path: path.to_owned(), file })
}

// Keep the destination reserved until the encoder opens it (MP4) or we
// move the finished file into place (MKV). A failed MKV start needs no
// path-based deletion, even when the capture thread never started.
#[cfg(windows)]
fn reserve_output(codec: Codec, path: &Path) -> std::io::Result<OutputClaim> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true).share_mode(0);
    if codec == Codec::Lossless {
        options.custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
    }
    let file = options.open(path)?;
    Ok(OutputClaim { path: path.to_owned(), file })
}

#[cfg(windows)]
fn retained_temp(codec: Codec, output: &Path) -> Result<Option<PathBuf>, String> {
    if codec == Codec::Lossless {
        for path in lossless::temp_paths_for(output)? {
            match fs::symlink_metadata(&path) {
                Ok(_) => return Ok(Some(path)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("Could not create the output file: {error}")),
            }
        }
    }
    Ok(None)
}

fn create_output_path(codec: Codec, save_dir: &str, with_input_log: bool) -> Result<OutputClaim, String> {
    let output_directory = PathBuf::from(save_dir);
    if !output_directory.is_absolute() {
        return Err(
            "Could not create the save folder: Specify an absolute path".to_string(),
        );
    }
    #[cfg(windows)]
    check_output_location(codec, &output_directory)?;
    fs::create_dir_all(&output_directory)
        .map_err(|error| format!("Could not create the save folder: {error}"))?;
    let timestamp = Local::now().format("%Y%m%d_%H%M%S").to_string();
    reserve_automatic_output(codec, &output_directory, &timestamp, with_input_log)
}

fn reserve_automatic_output(
    codec: Codec,
    output_directory: &Path,
    timestamp: &str,
    with_input_log: bool,
) -> Result<OutputClaim, String> {
    let extension = output_extension(codec);
    let mut counter = 1;
    loop {
        let filename = if counter == 1 {
            format!("pxlspool_{timestamp}.{extension}")
        } else {
            format!("pxlspool_{timestamp}_{counter}.{extension}")
        };
        let path = output_directory.join(filename);
        if with_input_log && log_exists(&path)? {
            counter += 1;
            continue;
        }
        #[cfg(windows)]
        if retained_temp(codec, &path)?.is_some() {
            counter += 1;
            continue;
        }
        match reserve_output(codec, &path) {
            Ok(claim) => return Ok(claim),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => counter += 1,
            Err(error) => {
                return Err(format!("Could not create the output file: {error}"));
            }
        }
    }
}

fn output_extension(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 | Codec::Hevc => "mp4",
        Codec::Lossless => "mkv",
    }
}

fn check_output_extension(codec: Codec, output: &Path) -> Result<(), String> {
    let expected = output_extension(codec);
    let matches = output
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case(expected));
    if matches {
        Ok(())
    } else {
        Err(format!("The output file extension must be .{expected}"))
    }
}

fn output_exists_error(path: &Path) -> String {
    format!("The output file already exists: {}", path.display())
}

#[cfg(windows)]
fn unc_server(path: &Path) -> Option<&OsStr> {
    let mut components = path.components();
    let Component::Prefix(prefix) = components.next()? else {
        return None;
    };
    match prefix.kind() {
        Prefix::UNC(server, _) | Prefix::VerbatimUNC(server, _) => Some(server),
        // Windows accepts case-insensitive UNC, but std parses only the uppercase
        // verbatim spelling as VerbatimUNC. Preserve the lowercase WSL forms too.
        Prefix::Verbatim(name) if name.eq_ignore_ascii_case("UNC") => {
            components.find_map(|component| match component {
                Component::Normal(server) => Some(server),
                _ => None,
            })
        }
        _ => None,
    }
}

#[cfg(windows)]
fn is_wsl_share(path: &Path) -> bool {
    unc_server(path).is_some_and(|server| {
        server.eq_ignore_ascii_case("wsl.localhost") || server.eq_ignore_ascii_case("wsl$")
    })
}

#[cfg(windows)]
fn check_output_location(codec: Codec, output: &Path) -> Result<(), String> {
    if !matches!(codec, Codec::H264 | Codec::Hevc) {
        return Ok(());
    }
    if is_wsl_share(output) {
        return Err(
            r"H.264/HEVC cannot save directly to the WSL side (\\wsl.localhost). Specify a path on a Windows drive or choose Lossless (--codec lossless)"
                .to_string(),
        );
    }
    // windows-capture 2.0.1 strips the first four characters from canonical
    // paths. Canonical UNC becomes relative UNC\server\share, so reject it
    // before creating directories or claiming an output file.
    if unc_server(output).is_some() {
        return Err(
            r"The current H.264/HEVC encoder cannot save directly to a UNC path. Specify a path on a Windows drive or choose Lossless (--codec lossless)"
                .to_string(),
        );
    }
    // A mapped network drive letter, or a symbolic link pointing to a UNC path, cannot be recognized as
    // UNC from the written path. Canonicalize the nearest existing ancestor and check that.
    // If it cannot be canonicalized, do not reject it, as before.
    let nearest_existing = output
        .ancestors()
        .map(|ancestor| {
            if ancestor.as_os_str().is_empty() {
                Path::new(".")
            } else {
                ancestor
            }
        })
        .find(|ancestor| ancestor.exists());
    let network_path = nearest_existing
        .and_then(|ancestor| fs::canonicalize(ancestor).ok())
        .and_then(|canonical| canonical_unc_display(&canonical));
    if let Some(network_path) = network_path {
        return Err(format!(
            r"The current H.264/HEVC encoder cannot save directly to a network save location ({network_path}). Specify a path on a local drive or choose Lossless (--codec lossless)"
        ));
    }
    Ok(())
}

// If the canonicalized path is in \\?\UNC\ form, return \\server\share\... without the prefix.
#[cfg(windows)]
fn canonical_unc_display(canonical: &Path) -> Option<String> {
    unc_server(canonical)?;
    let text = canonical.to_string_lossy();
    let verbatim_unc = r"\\?\UNC\";
    match text.get(..verbatim_unc.len()) {
        Some(head) if head.eq_ignore_ascii_case(verbatim_unc) => {
            Some(format!(r"\\{}", &text[verbatim_unc.len()..]))
        }
        _ => Some(text.into_owned()),
    }
}

// Claim the given output file with create_new. An existing file is never opened (never overwritten).
fn claim_explicit_output(
    codec: Codec,
    output: &Path,
    with_input_log: bool,
) -> Result<OutputClaim, String> {
    check_output_extension(codec, output)?;
    #[cfg(windows)]
    check_output_location(codec, output)?;
    #[cfg(windows)]
    if let Some(path) = retained_temp(codec, output)? {
        return Err(output_exists_error(&path));
    }
    if with_input_log && log_exists(output)? {
        return Err(output_exists_error(&input_log::path(output)));
    }
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create the save folder: {error}"))?;
    }
    match reserve_output(codec, output) {
        Ok(claim) => Ok(claim),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(output_exists_error(output))
        }
        Err(error) => Err(format!("Could not create the output file: {error}")),
    }
}

// The caller holds the recording lock, so this only queues the work and never waits for the main thread.
fn queue_minimize_for_recording(
    app: &AppHandle,
    enabled: bool,
    interactive: bool,
    minimized_on_start: &Arc<AtomicBool>,
) {
    if !enabled || app.get_webview_window(crate::MAIN_WINDOW_LABEL).is_none() {
        return;
    }
    #[cfg(windows)]
    if !interactive {
        crate::tray::minimize_quietly(app);
        return;
    }
    let handle = app.clone();
    let minimized_on_start = Arc::clone(minimized_on_start);
    if let Err(error) = app.run_on_main_thread(move || {
        if handle.state::<RecordingState>().is_closing() {
            return;
        }
        let Some(window) = handle.get_webview_window(crate::MAIN_WINDOW_LABEL) else {
            return;
        };
        // An interactive stop restores a window only if this recording minimized it.
        let restore_on_stop = interactive && !window.is_minimized().unwrap_or(false);
        match window.minimize() {
            Ok(()) => minimized_on_start.store(restore_on_stop, Ordering::Release),
            Err(error) => log_error!("Could not minimize the window for recording: {error}"),
        }
    }) {
        log_error!("Could not minimize the window for recording: {error}");
    }
}

#[cfg(windows)]
fn stop_session(session: ActiveSession) -> Result<String, String> {
    let ActiveSession {
        input_log,
        capture,
        audio,
        wav,
        output_path,
        awake: _awake,
        time_limit,
        ..
    } = session;
    drop(time_limit);

    // Each format shares the video end with audio before joining capture.
    let video = match capture {
        ActiveCapture::Lossy {
            control,
            keep_alive,
            callback_finalizer,
        } => stop_lossy_session(control, keep_alive, audio, callback_finalizer, output_path),
        ActiveCapture::Lossless { control, tail } => {
            stop_lossless_session(control, audio, wav, *tail)
        }
    };
    finish_recording(video, input_log)
}

#[cfg(windows)]
fn stop_lossy_capture(control: CaptureControl<RecordingHandler, String>) -> Option<String> {
    if control.is_finished() {
        // A finished thread's ID may be reused. Join it without sending WM_QUIT.
        control.wait().err().map(|error| format!("The capture thread exited with an error: {error}"))
    } else {
        control.stop().err().map(|error| format!("Failed to stop the capture: {error}"))
    }
}

#[cfg(windows)]
fn stop_lossy_session(
    control: CaptureControl<RecordingHandler, String>,
    keep_alive: KeepAlive,
    audio: Option<AudioCapture>,
    callback_finalizer: CallbackFinalizer,
    output_path: PathBuf,
) -> Result<String, String> {
    keep_alive.begin_stop();
    let stop_error = stop_lossy_capture(control);
    let early_end = keep_alive.end_boundary.reason().map(str::to_string);
    // Wait for the keep-alive thread after the real frames have stopped; from then on neither sends.
    let keep_alive_error = keep_alive.join();
    let audio_stop_error = audio.and_then(|audio| {
        audio
            .stop()
            .err()
            .map(|error| format!("Failed to stop the audio capture: {error}"))
    });
    // Send the last frame up to the end, then close the MP4.
    let outcome = callback_finalizer();
    lossy_output_result(
        &output_path,
        outcome,
        [early_end, stop_error, keep_alive_error],
        audio_stop_error,
    )
}

// The encoder reports a failed sample to the running recording and again when it closes.
#[cfg(windows)]
fn new_finish_error(pipeline_error: Option<&str>, cause: &str) -> Option<String> {
    (!pipeline_error.is_some_and(|reported| reported.ends_with(cause)))
        .then(|| format!("Failed to finalize the MP4: {cause}"))
}

// A failed recording can still leave a complete MP4: the audio alone failed, or the video ended early
// and the transcoder closed the file. In that case, report the saved path along with the failure.
#[cfg(windows)]
fn lossy_output_result(
    output_path: &Path,
    outcome: HandlerOutcome,
    worker_errors: impl IntoIterator<Item = Option<String>>,
    audio_stop_error: Option<String>,
) -> Result<String, String> {
    let mut errors: Vec<_> = outcome
        .pipeline_error
        .into_iter()
        .chain(worker_errors.into_iter().flatten())
        .chain(outcome.finish_error)
        .collect();
    let audio_errors: Vec<_> = outcome
        .audio_error
        .into_iter()
        .chain(audio_stop_error)
        .collect();

    // The asynchronous transcoder can fail after initialization but before
    // writing the first byte. Release only our own still-empty reservation.
    let mut saved = true;
    let mut partial = false;
    if outcome.never_started || !errors.is_empty() {
        if let Some(id) = outcome.mp4_id {
            partial = match remove_empty_mp4_claim(output_path, id) {
                Ok(removed) => !removed && !outcome.mp4_closed,
                Err(_) => !outcome.mp4_closed && nonempty_mp4_claim(output_path, id),
            };
        }
        if errors.is_empty() && audio_errors.is_empty() {
            if !partial {
                return Err(NO_FRAMES.to_string());
            }
            errors.push(NO_FRAMES.to_string());
        }
        saved = outcome.mp4_closed && fs::metadata(output_path).is_ok_and(|file| file.len() > 0);
    }
    let errors: Vec<_> = errors.into_iter().chain(audio_errors).collect();
    let saved_path = output_path.to_string_lossy().into_owned();
    match (errors.is_empty(), saved) {
        (true, _) => Ok(saved_path),
        (false, true) => Err(format!("Recording failed: {} / Video saved: {saved_path}", errors.join(" / "))),
        (false, false) if partial => Err(format!(
            "Recording failed: {} / Output reserved. Check the file and retry with another name: {saved_path}",
            errors.join(" / ")
        )),
        (false, false) => Err(format!("Recording failed: {}", errors.join(" / "))),
    }
}

#[cfg(windows)]
fn remove_empty_mp4_claim(path: &Path, id: FileIdentity) -> std::io::Result<bool> {
    remove_claim(path, Some(id), Some(0))
}

// A writer can still hold the MP4. Check its identity and size without requesting
// data or delete access. This shared handle is only for reporting the path.
#[cfg(windows)]
fn nonempty_mp4_claim(path: &Path, id: FileIdentity) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let Ok(file) = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    else {
        return false;
    };
    file.metadata().is_ok_and(|info| info.is_file() && info.len() > 0)
        && FileIdentity::read(&file) == Some(id)
}

#[cfg(windows)]
pub(crate) fn remove_claim(path: &Path, id: Option<FileIdentity>, max_bytes: Option<u64>) -> std::io::Result<bool> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FileDispositionInfo, SetFileInformationByHandle, DELETE, FILE_DISPOSITION_INFO,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let id = id.ok_or_else(|| std::io::Error::other("Could not identify the original file"))?;
    // A length-based decision needs exclusive access until the delete is committed.
    let share = if max_bytes.is_some() { 0 } else { FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE };
    let file = fs::OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(share)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let info = file.metadata()?;
    if !info.is_file() || FileIdentity::read(&file) != Some(id) {
        return Err(std::io::Error::other("Could not verify the original file"));
    }
    if max_bytes.is_some_and(|limit| info.len() > limit) {
        return Ok(false);
    }
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: file and disposition are valid during the call, and the struct type and size match.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            std::ptr::from_ref(&disposition).cast(),
            std::mem::size_of_val(&disposition) as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(true)
}

#[cfg(windows)]
fn stop_lossless_session(
    control: CaptureControl<LosslessHandler, String>,
    audio: Option<AudioCapture>,
    wav: Option<PcmWavFile>,
    mut tail: LosslessTail,
) -> Result<String, String> {
    // Latch the stop time first so that, during the capture and audio join, copied frames
    // do not extend past the user's stop operation.
    tail.signal_writer_stop();
    let stop_error = if control.is_finished() {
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
    // A failed audio start can leave a header without samples. Never mux that as a full track.
    let audio_start_failed = audio.is_none() && wav.is_some();
    let audio_stop_error = audio.and_then(|audio| {
        audio
            .stop()
            .err()
            .map(|error| format!("Failed to stop the audio capture: {error}"))
    });
    let wav_errors = wav.and_then(|wav| wav.finalize().err());
    tail.stop_writer();

    // An early end is no failure of the pipeline, which can keep the video from its output path.
    let early_end = tail.end_boundary().reason().map(str::to_string);
    let never_received = tail.never_received();
    let mut pipeline_errors = Vec::new();
    if let Some(error) = tail.take_error() {
        pipeline_errors.push(error);
    }
    if let Some(error) = stop_error {
        pipeline_errors.push(error);
    }

    let mut audio_errors = Vec::new();
    if let Some(error) = tail.take_audio_error() {
        push_unique_error(&mut audio_errors, error);
    }
    if let Some(error) = audio_stop_error {
        push_unique_error(&mut audio_errors, error);
    }
    if let Some(errors) = wav_errors {
        append_wav_errors(&mut audio_errors, errors);
    }

    // After a capture error alone, FFmpeg has still finished a playable file. Publish it.
    if never_received || (!pipeline_errors.is_empty() && !tail.video_finished()) {
        let remaining = tail.cleanup_empty_temps();
        let mut errors: Vec<_> = early_end.into_iter().chain(pipeline_errors).collect();
        if !never_received {
            errors.extend(audio_errors);
        }
        if errors.is_empty() {
            let error = NO_FRAMES.to_string();
            if remaining.is_none() {
                return Err(error);
            }
            errors.push(error);
        }
        return Err(match remaining {
            Some(paths) => format!("Recording failed: {} / Check for temporary files: {}", errors.join(" / "), paths),
            None => format!("Recording failed: {}", errors.join(" / ")),
        });
    }
    let finalized = if !audio_start_failed && audio_errors.is_empty() {
        tail.finalize_output()
    } else {
        tail.finalize_after_audio_error()
    };
    let notes = early_end
        .into_iter()
        .chain(pipeline_errors)
        .chain(tail.take_writer_note())
        .chain(audio_errors)
        .collect();
    lossless_output_result(notes, finalized)
}

// notes are problems that did not cost the finished video. A recording placed at its output path has that path reported even with problems.
#[cfg(windows)]
fn lossless_output_result(
    mut notes: Vec<String>,
    finalized: Result<SavedOutput, KeptTemps>,
) -> Result<String, String> {
    match finalized {
        Ok(SavedOutput {
            path,
            unmuxed_audio,
        }) => {
            let wav_note = match unmuxed_audio {
                Some(UnmuxedAudio::Kept { error, wav_path }) => {
                    push_unique_error(&mut notes, error);
                    format!(" / Audio left as WAV: {wav_path}")
                }
                Some(UnmuxedAudio::Unverified { wav_path }) => {
                    push_unique_error(
                        &mut notes,
                        "Could not verify the temporary WAV file. Some or all of the audio may be missing from the video".to_string(),
                    );
                    format!(" / Check for a WAV file: {wav_path}")
                }
                None => String::new(),
            };
            if notes.is_empty() {
                Ok(path)
            } else {
                Err(format!(
                    "Recording failed: {} / Video saved: {path}{wav_note}",
                    notes.join(" / ")
                ))
            }
        }
        Err(KeptTemps { error, paths }) => {
            push_unique_error(&mut notes, error);
            Err(format!(
                "Recording failed: {} / Temporary files kept: {paths}",
                notes.join(" / ")
            ))
        }
    }
}

#[cfg(windows)]
fn append_wav_errors(errors: &mut Vec<String>, mut causes: Vec<String>) {
    // A write failure reaches both the audio sink and the WAV finalizer.
    causes.retain(|cause| !errors.contains(cause));
    if !causes.is_empty() {
        let error = causes.join(" / ");
        push_unique_error(errors, format!("Failed to finalize the PCM audio file: {error}"));
    }
}

#[cfg(windows)]
fn push_unique_error(errors: &mut Vec<String>, error: String) {
    if !errors.contains(&error) {
        errors.push(error);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[cfg(windows)]
    use crate::audio::WAV_HEADER_BYTES;
    use crate::settings::{Audio, Preset, Quality};

    pub(crate) fn claim_output_file(codec: Codec, output: &Path) -> Result<OutputClaim, String> {
        claim_explicit_output(codec, output, false)
    }

    pub(crate) fn with_lifecycle_locked(state: &RecordingState, run: impl FnOnce()) {
        let _lifecycle = state.lifecycle();
        run();
    }

    #[test]
    fn gui_status_returns_the_previous_poll_while_finalizing_then_the_result() {
        let state = Arc::new(RecordingState::default());
        let wait = Duration::from_secs(2);
        {
            let mut lifecycle = state.lifecycle();
            lifecycle.mark_started(&AppSettings::default());
            lifecycle.session_serial = 7;
            lifecycle.from_cli = true;
        }
        let mut previous = serde_json::to_value(state.poll_gui_status(|_| {})).unwrap();
        assert_eq!(previous["finalizing"], false);

        let mut lifecycle = state.lifecycle();
        lifecycle.record_start_error("Could not resolve the target".into());
        previous["finalizing"] = serde_json::json!(true);
        let result = state.finalize_recording(&mut lifecycle, StopCause::Hotkey, || {
            let (send, receive) = mpsc::channel();
            let poll_state = Arc::clone(&state);
            let poll = std::thread::spawn(move || {
                let status = poll_state.poll_gui_status(|_| {});
                let _ = send.send(serde_json::to_value(status).unwrap());
            });
            assert_eq!(receive.recv_timeout(wait).unwrap(), previous);
            poll.join().unwrap();
            Ok("saved.mp4".to_string())
        });
        assert_eq!(result.as_deref(), Ok("saved.mp4"));
        drop(lifecycle);

        let status = state.poll_gui_status(|_| {});
        assert!(!status.finalizing);
        assert!(!status.snapshot.status.recording);
        assert!(status.snapshot.status.saved_by_hotkey);
        assert_eq!(status.snapshot.status.saved_path.as_deref(), Some("saved.mp4"));
    }

    #[test]
    fn gui_status_waiting_for_the_lock_answers_when_a_finalization_begins() {
        let state = Arc::new(RecordingState::default());
        let mut lifecycle = state.lifecycle();
        let (started, polling) = mpsc::channel();
        let (send, receive) = mpsc::channel();
        let poll_state = Arc::clone(&state);
        let poll = std::thread::spawn(move || {
            started.send(()).unwrap();
            let _ = send.send(poll_state.poll_gui_status(|_| {}).finalizing);
        });
        polling.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            receive.recv_timeout(Duration::from_millis(100)), Err(RecvTimeoutError::Timeout),
            "expected the poll to wait while the lock is busy without a finalization"
        );
        let result = state.finalize_recording(&mut lifecycle, StopCause::Hotkey, || {
            // Keep the finalization open until the waiting poll has answered.
            let finalizing = receive.recv_timeout(Duration::from_secs(2));
            assert_eq!(finalizing, Ok(true), "expected the waiting poll to answer during the finalization");
            Ok("saved.mp4".to_string())
        });
        assert_eq!(result.as_deref(), Ok("saved.mp4"));
        drop(lifecycle);
        poll.join().unwrap();
    }

    #[test]
    fn gui_status_waits_for_the_lifecycle_lock_without_finalization() {
        let state = Arc::new(RecordingState::default());
        let wait = Duration::from_secs(2);
        let mut lifecycle = state.lifecycle();
        let (started, polling) = mpsc::channel();
        let (send, receive) = mpsc::channel();
        let poll_state = Arc::clone(&state);
        let poll = std::thread::spawn(move || {
            started.send(()).unwrap();
            let status = poll_state.poll_gui_status(|_| {});
            let _ = send.send(status);
        });
        polling.recv_timeout(wait).unwrap();
        assert!(matches!(receive.recv_timeout(Duration::from_millis(100)), Err(RecvTimeoutError::Timeout)));

        lifecycle.session_serial = 7;
        drop(lifecycle);
        let status = receive.recv_timeout(wait).unwrap();
        poll.join().unwrap();
        assert!(!status.finalizing);
        assert_eq!(status.snapshot.revision.session_serial, 7);
    }

    #[test]
    fn gui_status_clears_finalizing_after_an_error() {
        let state = RecordingState::default();
        let mut lifecycle = state.lifecycle();
        let result = state.finalize_recording(&mut lifecycle, StopCause::Manual, || {
            assert!(state.gui_status().finalizing);
            Err("Could not save the recording".into())
        });
        assert_eq!(result, Err("Could not save the recording".into()));
        drop(lifecycle);

        let status = state.poll_gui_status(|_| {});
        assert!(!status.finalizing);
        assert_eq!(status.snapshot.status.error.as_deref(), Some("Could not save the recording"));
    }

    #[test]
    fn gui_status_clears_finalizing_after_a_panic() {
        let state = RecordingState::default();
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut lifecycle = state.lifecycle();
            state.finalize_recording(&mut lifecycle, StopCause::Manual, || panic!("Could not save the recording"))
        }));
        assert!(panic.is_err());
        assert!(!state.poll_gui_status(|_| {}).finalizing);
    }

    #[cfg(windows)]
    #[test]
    fn system_awake_guard_can_be_created_and_dropped() {
        use std::os::windows::io::AsRawHandle;
        let awake = SystemAwake::new().expect("system-required request should be accepted");
        assert!(!awake.request.as_raw_handle().is_null());
        drop(awake);
    }

    fn assert_status_settings(lifecycle: &RecordingLifecycle, expected: Option<RecordingTargets>) {
        let status = serde_json::to_value(&lifecycle.status).unwrap();
        assert_eq!(status.get("settings"), Some(&serde_json::json!(expected)));
    }

    #[test]
    fn settings_stay_with_each_recording_through_completion() {
        let state = RecordingState::default();
        let mut lifecycle = state.lifecycle();
        let mut settings = AppSettings::default();
        for (cause, result) in [
            (StopCause::Manual, Ok("manual.mp4".to_string())),
            (StopCause::Hotkey, Ok("hotkey.mp4".to_string())),
            (StopCause::TimeLimit, Ok("limit.mp4".to_string())),
            (StopCause::Manual, Err("Failed to finalize".to_string())),
        ] {
            lifecycle.reset_for_start(&state).unwrap();
            let expected = settings.recording_targets();
            assert_eq!(lifecycle.mark_started(&settings), expected);
            assert!(lifecycle.status.recording);
            assert_eq!(lifecycle.session_settings, Some(expected));
            assert_status_settings(&lifecycle, Some(expected));

            lifecycle.retain_completion(&result, cause);
            assert!(!lifecycle.status.recording);
            assert_eq!(lifecycle.status.saved_path.as_ref(), result.as_ref().ok());
            assert_eq!(lifecycle.status.error.as_ref(), result.as_ref().err());
            assert_eq!(lifecycle.session_settings, None);
            assert_status_settings(&lifecycle, Some(expected));

            settings.with_cursor = !settings.with_cursor;
            assert_ne!(settings.recording_targets(), expected);
            assert_status_settings(&lifecycle, Some(expected));
        }
    }

    #[test]
    fn a_missing_hotkey_target_hides_settings_until_the_ended_session_is_finalized() {
        let state = RecordingState::default();
        let mut lifecycle = state.lifecycle();
        lifecycle.reset_for_start(&state).unwrap();
        let targets = lifecycle.mark_started(&AppSettings::default());
        let error = state.hotkey_target().start_target().err().unwrap();
        lifecycle.record_start_error(error.into());
        assert_eq!(lifecycle.status.error.as_deref(), Some(error));
        assert_status_settings(&lifecycle, None);
        assert_eq!(lifecycle.session_settings, Some(targets));

        let saved = Ok("ended.mp4".to_string());
        lifecycle.retain_completion(&saved, StopCause::Manual);
        assert_eq!(lifecycle.completed_result(), saved);
        assert_status_settings(&lifecycle, Some(targets));
        assert_eq!(lifecycle.session_settings, None);
    }

    #[test]
    fn a_reset_refused_while_closing_clears_neither_the_status_nor_the_held_settings() {
        let state = RecordingState::default();
        let mut lifecycle = state.lifecycle();
        lifecycle.reset_for_start(&state).unwrap();
        let targets = lifecycle.mark_started(&AppSettings::default());
        let before = serde_json::to_value(&lifecycle.status).unwrap();

        state.begin_closing();
        assert!(lifecycle.reset_for_start(&state).is_err());
        assert_eq!(serde_json::to_value(&lifecycle.status).unwrap(), before);
        assert_eq!(lifecycle.session_settings, Some(targets));
    }

    #[test]
    fn settings_are_null_before_recording_and_after_a_failed_launch() {
        let state = RecordingState::default();
        let mut lifecycle = state.lifecycle();
        assert_status_settings(&lifecycle, None);
        lifecycle.reset_for_start(&state).unwrap();
        let targets = lifecycle.mark_started(&AppSettings::default());
        lifecycle.retain_completion(&Ok("first.mp4".to_string()), StopCause::Manual);
        assert_status_settings(&lifecycle, Some(targets));

        lifecycle.reset_for_start(&state).unwrap();
        assert_status_settings(&lifecycle, None);
        lifecycle.record_start_error("Failed to launch".to_string());
        assert_eq!(lifecycle.status.error.as_deref(), Some("Failed to launch"));
        assert_status_settings(&lifecycle, None);
        assert_eq!(lifecycle.session_settings, None);
    }

    #[test]
    fn failed_completion_survives_repeated_status_reads_and_duplicate_stops() {
        let mut lifecycle = RecordingLifecycle::default();
        let original =
            Err("Recording failed: Failed to mux the audio / Temporary files kept".to_string());
        lifecycle.record_start_error("Start failed".into());
        lifecycle.record_start_error("Start failed".into());
        assert_eq!(lifecycle.failure_serial, 2);
        lifecycle.retain_completion(&original, StopCause::Hotkey);

        for _ in 0..3 {
            let snapshot = lifecycle.status.clone();
            assert!(!snapshot.recording);
            assert!(snapshot.saved_path.is_none());
            assert_eq!(snapshot.error.as_ref(), original.as_ref().err());
            assert!(snapshot.saved_by_hotkey);
            assert_eq!(lifecycle.completed_result(), original);
            assert_eq!(lifecycle.failure_serial, 3);
        }
    }

    #[test]
    fn completion_origin_and_result_replace_previous_failure() {
        let mut lifecycle = RecordingLifecycle::default();
        lifecycle.retain_completion(&Err("Failed to start".to_string()), StopCause::Hotkey);
        for (cause, by_hotkey) in [
            (StopCause::Manual, false),
            (StopCause::Hotkey, true),
            (StopCause::Manual, false),
        ] {
            let saved = Ok("C:\\Recordings\\pxlspool.mkv".to_string());
            lifecycle.retain_completion(&saved, cause);
            assert_eq!(lifecycle.completed_result(), saved);
            assert!(lifecycle.status.error.is_none());
            assert_eq!(lifecycle.status.saved_by_hotkey, by_hotkey);
        }
    }

    #[test]
    fn a_stale_gui_stop_returns_the_successor_without_stopping_it() {
        let mut lifecycle = RecordingLifecycle { session_serial: 2, ..Default::default() };
        lifecycle.mark_started(&AppSettings::default());
        let snapshot = lifecycle.stop_if_current(1, |_| panic!("The stale stop ran"));
        assert!(snapshot.status.recording);
        assert!(snapshot.status.saved_path.is_none());
        assert_eq!(snapshot.revision.session_serial, 2);

        let saved = "/recordings/successor.mp4";
        let snapshot = lifecycle.stop_if_current(2, |lifecycle| {
            lifecycle.retain_completion(&Ok(saved.to_string()), StopCause::Manual);
        });
        assert!(!snapshot.status.recording);
        assert_eq!(snapshot.status.saved_path.as_deref(), Some(saved));
    }

    #[test]
    fn delayed_gui_start_respects_new_recordings_and_failures() {
        let mut lifecycle = RecordingLifecycle::default();
        let before_recording = lifecycle.revision();
        let saved = "/recordings/other.mp4";
        lifecycle.session_serial += 1;
        lifecycle.retain_completion(&Ok(saved.to_string()), StopCause::TimeLimit);
        let snapshot = lifecycle
            .start_if_current(Some(before_recording), |_| panic!("The stale start ran"))
            .unwrap();
        assert_eq!(snapshot.status.saved_path.as_deref(), Some(saved));
        assert!(snapshot.status.stopped_by_time_limit);

        let before_failure = lifecycle.revision();
        lifecycle.record_start_error("Capture failed".to_string());
        let snapshot = lifecycle
            .start_if_current(Some(before_failure), |_| panic!("The stale start ran"))
            .unwrap();
        assert_eq!(snapshot.status.error.as_deref(), Some("Capture failed"));

        let snapshot = lifecycle
            .start_if_current(Some(snapshot.revision), |lifecycle| {
                lifecycle.mark_started(&AppSettings::default());
                Ok(())
            })
            .unwrap();
        assert!(snapshot.status.recording);
    }

    #[test]
    fn gui_start_returns_recorded_failures_with_their_snapshot() {
        let mut lifecycle = RecordingLifecycle::default();
        let error = "Same start failure";
        for serial in [1, 2] {
            let snapshot = lifecycle
                .start_if_current(None, |lifecycle| {
                    lifecycle.record_start_error(error.into());
                    Err(error.into())
                })
                .unwrap();
            assert_eq!(snapshot.revision.failure_serial, serial);
            assert_eq!(snapshot.status.error.as_deref(), Some(error));
        }

        let targets = lifecycle.mark_started(&AppSettings::default());
        let error = "Could not finalize";
        let snapshot = lifecycle
            .start_if_current(None, |lifecycle| {
                lifecycle.retain_completion(&Err(error.into()), StopCause::Manual);
                Err(error.into())
            })
            .unwrap();
        assert_eq!(snapshot.revision.failure_serial, 3);
        assert_eq!(snapshot.status.settings, Some(targets));
        assert_eq!(snapshot.status.error.as_deref(), Some(error));
        assert!(!snapshot.status.recording);

        let refusal = lifecycle.start_if_current(None, |_| Err("App is closing".into()));
        assert!(matches!(refusal, Err(error) if error == "App is closing"));
        assert_eq!(lifecycle.failure_serial, 3);
    }

    #[test]
    fn stop_cause_sets_only_its_own_flag() {
        let mut lifecycle = RecordingLifecycle::default();
        let saved = Ok("C:\\Recordings\\pxlspool.mp4".to_string());
        for (cause, by_hotkey, by_time_limit) in [
            (StopCause::TimeLimit, false, true),
            (StopCause::Hotkey, true, false),
            (StopCause::Manual, false, false),
        ] {
            lifecycle.retain_completion(&saved, cause);
            assert_eq!(lifecycle.status.saved_by_hotkey, by_hotkey, "{cause:?}");
            assert_eq!(lifecycle.status.stopped_by_time_limit, by_time_limit, "{cause:?}");
        }
    }

    fn retain_completion_in(
        state: &RecordingState,
        result: &Result<String, String>,
        cause: StopCause,
    ) {
        state.lifecycle().retain_completion(result, cause);
    }

    #[test]
    fn a_start_or_stop_in_progress_is_not_idle() {
        let state = RecordingState::default();
        assert!(state.is_idle());
        let lifecycle = state.lifecycle();
        assert!(!state.is_idle());
        drop(lifecycle);
        assert!(state.is_idle());
    }

    #[test]
    fn headless_poll_treats_a_locked_lifecycle_as_recording_and_checks_again_after_release() {
        let state = RecordingState::default();
        let lifecycle = state.lifecycle();
        std::thread::scope(|scope| {
            let (send, receive) = mpsc::channel();
            let state = &state;
            let poll = scope.spawn(move || {
                let recording = state.try_poll_recording(|_| panic!("the lock is held"));
                send.send(recording).unwrap();
            });
            let busy = receive.recv_timeout(Duration::from_secs(5));
            drop(lifecycle);
            poll.join().unwrap();
            assert_eq!(busy, Ok(true));
        });

        let mut collected = false;
        assert!(!state.try_poll_recording(|_| collected = true));
        assert!(collected);
    }

    #[test]
    fn a_cli_start_checks_for_disconnect_after_waiting_for_the_recording_lock() {
        let state = RecordingState::default();
        let mut lifecycle = state.lifecycle();
        lifecycle.retain_completion(&Ok("previous.mp4".to_string()), StopCause::Manual);
        let before = serde_json::to_value(lifecycle.snapshot()).unwrap();
        let disconnected = AtomicBool::new(false);

        std::thread::scope(|scope| {
            let (starting, started) = mpsc::channel();
            let state = &state;
            let disconnected = &disconnected;
            let request = scope.spawn(move || {
                starting.send(()).unwrap();
                let check = || disconnected.load(Ordering::Acquire);
                let origin = StartOrigin::Cli {
                    max_duration_secs: 5,
                    output: None,
                    disconnected: &check,
                };
                state.lifecycle_for_cli_start(origin).map(drop)
            });
            started.recv().unwrap();
            disconnected.store(true, Ordering::Release);
            drop(lifecycle);
            assert_eq!(request.join().unwrap(), Err(CLI_DISCONNECTED.to_string()));
        });

        assert_eq!(serde_json::to_value(state.lifecycle().snapshot()).unwrap(), before);
    }

    #[test]
    fn closing_begins_once_with_the_completion_count_at_that_time() {
        let state = RecordingState::default();
        let saved = Ok("C:\\Recordings\\pxlspool.mp4".to_string());
        retain_completion_in(&state, &saved, StopCause::Manual);
        retain_completion_in(&state, &saved, StopCause::Hotkey);
        assert_eq!(state.begin_closing(), Some(2));

        retain_completion_in(&state, &saved, StopCause::Manual);
        assert_eq!(state.begin_closing(), None);
        assert_eq!(state.begin_closing(), None);
    }

    #[test]
    fn idle_quit_begins_closing_once_and_refuses_later_starts() {
        let state = RecordingState::default();
        assert_eq!(state.begin_closing_if_idle(), Ok(true));
        assert!(state.is_closing());
        assert_eq!(state.begin_closing_if_idle(), Ok(false));
        assert!(state.refuse_start_while_closing().is_err());
    }

    #[cfg(windows)]
    #[test]
    fn quit_leaves_a_running_or_unfinalized_session_for_stop() {
        let state = RecordingState::default();
        let boundary = EndBoundary::default();
        // Stand in for the capture thread until the test ends the capture.
        let (finish, wait) = mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            let _ = wait.recv();
            Ok(())
        });
        let capture = ActiveCapture::Lossy {
            control: CaptureControl::new(
                worker,
                Arc::new(AtomicBool::new(false)),
                Arc::new(idle_handler(boundary.clone()).into()),
            ),
            keep_alive: KeepAlive::spawn(boundary, || true).unwrap(),
            callback_finalizer: Box::new(|| panic!("quit finalized the recording")),
        };
        state.lifecycle().session = Some(ActiveSession {
            input_log: None,
            capture,
            audio: None,
            wav: None,
            output_path: PathBuf::new(),
            started_at: Instant::now(),
            early_first_frame_at: None,
            minimized_on_start: Arc::default(),
            awake: None,
            time_limit: None,
        });
        let refused = || {
            let error = state.begin_closing_if_idle().unwrap_err();
            assert!(error.contains("stop first, then quit"));
            assert!(!state.is_closing());
            assert!(!state.is_idle());
        };
        refused();
        finish.send(()).unwrap();
        {
            let lifecycle = state.lifecycle();
            let capture = &lifecycle.session.as_ref().unwrap().capture;
            let deadline = Instant::now() + Duration::from_secs(5);
            while !capture.is_finished() {
                assert!(Instant::now() < deadline, "capture did not end");
                std::thread::yield_now();
            }
        }
        refused();
        assert_eq!(state.begin_closing(), Some(0));
        assert_eq!(state.begin_closing_if_idle(), Ok(false));
        let session = state.lifecycle().session.take().unwrap();
        let ActiveCapture::Lossy {
            control, keep_alive, ..
        } = session.capture
        else {
            unreachable!()
        };
        control.wait().unwrap();
        assert_eq!(keep_alive.join(), None);
    }

    #[cfg(windows)]
    #[test]
    fn quit_joins_an_exit_without_finalizing_its_active_session() {
        let state = RecordingState::default();
        let handler = idle_handler(EndBoundary::default());
        let session = stand_in_session(handler, Path::new("demo.mp4"), false);
        assert!(!session.capture.is_finished());
        let mut lifecycle = state.lifecycle();
        lifecycle.session = Some(session);

        // Quit saw an open app, then the GUI began closing while a start held the lock.
        assert!(!state.is_closing());
        assert_eq!(state.begin_closing_from_window(), Some(0));
        assert_eq!(state.begin_closing_if_idle_locked(lifecycle), Ok(false));
        assert_eq!(state.begin_closing_if_idle(), Ok(false));
        assert!(state.lifecycle().session.is_some());
        assert_eq!(state.completions.load(Ordering::SeqCst), 0);

        for _ in 0..2 {
            let error = "Failed to record: Could not receive any frames";
            assert_eq!(finalize_on_exit(&state), Err(error.to_string()));
            assert!(state.lifecycle().session.is_none());
            assert_eq!(state.completions.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn start_is_refused_while_closing_without_touching_the_status() {
        let state = RecordingState::default();
        let failure = Err("Recording failed: Failed to mux the audio".to_string());
        retain_completion_in(&state, &failure, StopCause::Hotkey);
        assert_eq!(state.refuse_start_while_closing(), Ok(()));

        state.begin_closing();
        for _ in 0..2 {
            assert_eq!(
                state.refuse_start_while_closing(),
                Err("Cannot start recording because the app is closing".to_string())
            );
        }
        let lifecycle = state.lifecycle();
        assert!(!lifecycle.status.recording);
        assert!(lifecycle.status.saved_by_hotkey);
        assert_eq!(lifecycle.completed_result(), failure);
    }

    #[test]
    fn exit_without_a_window_close_reports_only_failures_completed_after_closing_began() {
        for acknowledged in [false, true] {
            let state = RecordingState::default();
            let earlier = Err("Failure before closing".to_string());
            retain_completion_in(&state, &earlier, StopCause::Manual);
            if acknowledged {
                let failure_serial = state.lifecycle().failure_serial;
                state.acknowledge_failure(failure_serial);
            }
            assert_eq!(state.begin_closing(), Some(1));
            assert_eq!(state.begin_closing_from_window(), None);
            for _ in 0..2 {
                assert_eq!(finalize_on_exit(&state), Ok(()));
            }

            let later = Err("Failure after closing began".to_string());
            retain_completion_in(&state, &later, StopCause::TimeLimit);
            for _ in 0..2 {
                assert_eq!(finalize_on_exit(&state), later.clone().map(|_| ()));
            }
        }
    }

    #[test]
    fn exit_reports_unacknowledged_failures_before_and_after_closing_began() {
        let state = RecordingState::default();
        let earlier = Err("Failure before closing".to_string());
        retain_completion_in(&state, &earlier, StopCause::Hotkey);
        assert_eq!(state.begin_closing_from_window(), Some(1));
        assert_eq!(state.begin_closing(), None);
        assert_eq!(finalize_on_exit(&state), earlier.map(|_| ()));

        let failure = "Recording failed: Failed to mux the audio / Temporary files kept";
        let stopped = Err(failure.to_string());
        retain_completion_in(&state, &stopped, StopCause::TimeLimit);
        for _ in 0..2 {
            assert_eq!(finalize_on_exit(&state), Err(failure.to_string()));
        }

        let saved = Ok("C:\\Recordings\\pxlspool.mkv".to_string());
        retain_completion_in(&state, &saved, StopCause::Hotkey);
        assert_eq!(finalize_on_exit(&state), Ok(()));
    }

    #[test]
    fn exit_ignores_a_failure_acknowledged_before_closing() {
        let state = RecordingState::default();
        let failure = Err("Recording failed".to_string());
        retain_completion_in(&state, &failure, StopCause::Manual);
        let earlier_serial = state.lifecycle().failure_serial;
        retain_completion_in(&state, &failure, StopCause::Hotkey);
        let latest_serial = state.lifecycle().failure_serial;
        state.acknowledge_failure(latest_serial);
        state.acknowledge_failure(earlier_serial);
        state.begin_closing_from_window();
        assert_eq!(finalize_on_exit(&state), Ok(()));
    }

    #[test]
    fn exit_reports_a_failure_even_if_acknowledged_after_closing_began() {
        let state = RecordingState::default();
        let failure = Err("Recording failed".to_string());
        retain_completion_in(&state, &failure, StopCause::TimeLimit);
        let failure_serial = state.lifecycle().failure_serial;
        state.begin_closing_from_window();
        state.acknowledge_failure(failure_serial);
        assert_eq!(finalize_on_exit(&state), failure.map(|_| ()));
    }

    #[test]
    fn exit_ignores_a_start_error_without_a_stopped_session() {
        let state = RecordingState::default();
        assert_eq!(state.begin_closing_from_window(), Some(0));
        state.lifecycle().record_start_error("Could not resolve the target".into());
        assert_eq!(finalize_on_exit(&state), Ok(()));
    }

    #[test]
    fn exit_ignores_a_recording_failure_replaced_by_a_start_error() {
        let state = RecordingState::default();
        retain_completion_in(&state, &Err("Recording failed".into()), StopCause::Hotkey);
        state.lifecycle().record_start_error("Could not resolve the target".into());
        state.begin_closing_from_window();
        assert_eq!(finalize_on_exit(&state), Ok(()));
    }

    #[test]
    fn time_limit_flags_only_a_recording_that_was_still_capturing() {
        assert_eq!(time_limit_stop_cause(false), StopCause::TimeLimit);
        assert_eq!(time_limit_stop_cause(true), StopCause::Manual);
    }

    #[test]
    fn window_is_restored_after_its_own_minimize_or_an_unseen_end() {
        for (minimized_on_start, ended_unseen) in [(true, false), (false, true), (true, true)] {
            assert!(WindowRestore::Allowed.should_restore(minimized_on_start, ended_unseen));
            assert!(!WindowRestore::Skipped.should_restore(minimized_on_start, ended_unseen));
        }
        assert!(!WindowRestore::Allowed.should_restore(false, false));
    }

    #[test]
    fn output_extension_must_match_the_codec_ignoring_case() {
        for (codec, accepted, rejected, message) in [
            (
                Codec::H264,
                ["a.mp4", "a.MP4"],
                ["a.mkv", "a"],
                "The output file extension must be .mp4",
            ),
            (
                Codec::Hevc,
                ["a.mp4", "a.Mp4"],
                ["a.mkv", "a.mp4.tmp"],
                "The output file extension must be .mp4",
            ),
            (
                Codec::Lossless,
                ["a.mkv", "a.MKV"],
                ["a.mp4", "a"],
                "The output file extension must be .mkv",
            ),
        ] {
            for name in accepted {
                assert_eq!(check_output_extension(codec, Path::new(name)), Ok(()), "{name}");
            }
            for name in rejected {
                assert_eq!(
                    check_output_extension(codec, Path::new(name)),
                    Err(message.to_string()),
                    "{name}"
                );
            }
        }
    }

    pub(crate) fn temporary_directory(label: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock should be after the Unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "pxlspool-{label}-{}-{unique}",
            std::process::id()
        ))
    }

    #[cfg(windows)]
    #[test]
    fn wav_header_failure_releases_only_our_header_and_keeps_possible_samples() {
        let directory = temporary_directory("failed-wav");
        fs::create_dir(&directory).unwrap();
        let path = directory.join("audio.wav");
        let header = WAV_HEADER_BYTES as u64;
        for size in [0, 17, header, header + 1] {
            let file = fs::File::create_new(&path).unwrap();
            file.set_len(size).unwrap();
            let id = FileIdentity::read(&file);
            drop(file);
            assert_eq!(remove_claim(&path, id, Some(header)).unwrap(), size <= header);
            assert_eq!(path.exists(), size > header);
        }
        let replacement = directory.join("replacement.wav");
        fs::write(&replacement, b"unrelated").unwrap();
        let original = fs::File::open(&path).unwrap();
        let id = FileIdentity::read(&original);
        assert!(remove_claim(&replacement, id, Some(header)).is_err());
        assert!(remove_claim(&replacement, id, None).is_err());
        assert!(remove_claim(&replacement, None, None).is_err());
        assert_eq!(fs::read(&replacement).unwrap(), b"unrelated");
        let index = FileIdentity::index(&original).unwrap();
        assert_eq!(FileIdentity::index(&fs::File::open(&path).unwrap()), Some(index));
        assert_ne!(FileIdentity::index(&fs::File::open(&replacement).unwrap()), Some(index));
        drop(original);
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn mp4_start_failure_releases_an_empty_claim_and_keeps_partial_output() {
        use std::os::windows::fs::OpenOptionsExt;

        let directory = temporary_directory("failed-mp4");
        let output = directory.join("region.mp4");
        let reserve = || {
            let claim = claim_output_file(Codec::H264, &output).expect("same-path retry should work");
            assert!(fs::remove_file(&output).is_err());
            FileIdentity::read(&claim.file)
        };
        let fail = |mp4_id| {
            let outcome = HandlerOutcome {
                mp4_id,
                pipeline_error: Some("The region is off screen".into()),
                audio_error: None,
                finish_error: None,
                never_started: true,
                mp4_closed: false,
            };
            lossy_output_result(&output, outcome, [None, None], None)
        };
        assert_eq!(fail(reserve()), Err("Recording failed: The region is off screen".into()));
        let late_failure = HandlerOutcome {
            mp4_id: reserve(),
            pipeline_error: None,
            audio_error: None,
            finish_error: Some("Failed to finalize the MP4".into()),
            never_started: false,
            // Even then an empty file is not a saved video.
            mp4_closed: true,
        };
        assert_eq!(
            lossy_output_result(&output, late_failure, [None, None], None),
            Err("Recording failed: Failed to finalize the MP4".into())
        );
        let claim = reserve();
        fs::rename(&output, directory.join("original.mp4")).unwrap();
        let replacement = reserve();
        let no_path = Err("Recording failed: The region is off screen".to_string());
        assert_eq!(fail(claim), no_path);
        assert!(output.exists(), "the output reservation of another recording was deleted");
        let mut writer = fs::OpenOptions::new().write(true).open(&output).unwrap();
        assert_eq!(fail(replacement), no_path);
        assert!(output.exists(), "a file that another writer has open was deleted");
        std::io::Write::write_all(&mut writer, b"partial MP4").unwrap();
        let hint = format!("Output reserved. Check the file and retry with another name: {}", output.display());
        let partial = Err(format!("Recording failed: The region is off screen / {hint}"));
        assert_eq!(fail(replacement), partial);
        drop(writer);

        let writer = fs::OpenOptions::new().write(true).share_mode(0).open(&output).unwrap();
        assert_eq!(fail(replacement), partial);
        assert_eq!(fail(claim), no_path);
        assert_eq!(fail(None), no_path);
        drop(writer);
        assert_eq!(fail(claim), no_path);
        assert_eq!(fail(None), no_path);
        assert_eq!(fail(replacement), partial);

        let cause = "Could not start recording: audio unavailable";
        for (finish, extra) in [
            (None, ""),
            (Some("Failed to finalize the MP4"), " / Failed to finalize the MP4"),
            (Some(cause), ""),
        ] {
            let outcome = HandlerOutcome {
                mp4_id: replacement,
                pipeline_error: None,
                audio_error: None,
                finish_error: finish.map(str::to_string),
                never_started: finish.is_none(),
                mp4_closed: false,
            };
            let result = lossy_output_result(&output, outcome, [None, None], None);
            let detail = finish.unwrap_or(NO_FRAMES);
            assert_eq!(result, Err(format!("Recording failed: {detail} / {hint}")));
            let LaunchError::Stopped(error) = failed_setup(cause.into(), result) else { unreachable!() };
            assert_eq!(error, format!("Recording failed: {cause}{extra} / {hint}"));
        }
        assert_eq!(fs::read(&output).unwrap(), b"partial MP4");
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn mp4_encoder_refuses_a_nonempty_file_after_the_reservation_is_released() {
        use windows_capture::encoder::FAILING_PREPARATIONS;

        wasapi::initialize_mta().ok().unwrap();
        let directory = temporary_directory("mp4-encoder-collision");
        let output = directory.join("demo.mp4");
        drop(claim_output_file(Codec::H264, &output).unwrap());
        let original = directory.join("original.mp4");
        fs::rename(&output, &original).unwrap();
        fs::write(&output, b"another recording").unwrap();

        // Model the instant after the reservation closes, before WinRT opens the path.
        let mut handler = idle_handler(EndBoundary::default());
        handler.output = Some(OutputClaim { path: output.clone(), file: fs::File::open(original).unwrap() });
        FAILING_PREPARATIONS.set(3);
        let result = handler.start_encoder((320, 240), 0, Instant::now());
        assert_eq!(fs::read(&output).unwrap(), b"another recording");
        assert_eq!(FAILING_PREPARATIONS.replace(0), 3, "preparation ran before the collision check");
        assert_eq!(result, Err(output_exists_error(&output)));
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_failed_recording_names_the_mp4_only_when_it_was_closed() {
        let directory = temporary_directory("closed-mp4");
        fs::create_dir_all(&directory).unwrap();
        let output = &directory.join("pxlspool.mp4");
        fs::write(output, b"MP4").unwrap();
        let wasapi_error = "Failed to capture system audio: The device was removed";
        let audio_stop_error = "Failed to stop the audio capture: Terminated abnormally";
        let outcome = |pipeline_error: Option<&str>, finish_error: Option<&str>| HandlerOutcome {
            mp4_id: None,
            pipeline_error: pipeline_error.map(str::to_string),
            audio_error: Some(wasapi_error.to_string()),
            finish_error: finish_error.map(str::to_string),
            never_started: false,
            mp4_closed: true,
        };

        let audio_only =
            lossy_output_result(output, outcome(None, None), [None, None], Some(audio_stop_error.into()));
        assert_eq!(
            audio_only,
            Err(format!(
                "Recording failed: {wasapi_error} / {audio_stop_error} / Video saved: {}",
                output.display()
            ))
        );

        let video_error = "Failed to encode the video: Stopped";
        for (outcome, worker_errors) in [
            (outcome(Some(video_error), None), [None, None]),
            (outcome(None, Some(video_error)), [None, None]),
            (outcome(None, None), [Some(video_error.to_string()), None]),
            (outcome(None, None), [None, Some(video_error.to_string())]),
        ] {
            for (mp4_closed, audio_error) in [(true, false), (true, true), (false, true)] {
                let audio_error = audio_error.then(|| wasapi_error.to_string());
                let audio = audio_error.as_ref().map_or(String::new(), |error| format!(" / {error}"));
                let saved = if mp4_closed { format!(" / Video saved: {}", output.display()) } else { String::new() };
                let outcome = HandlerOutcome {
                    mp4_id: None,
                    pipeline_error: outcome.pipeline_error.clone(),
                    audio_error,
                    finish_error: outcome.finish_error.clone(),
                    never_started: false,
                    mp4_closed,
                };
                assert_eq!(
                    lossy_output_result(output, outcome, worker_errors.clone(), None),
                    Err(format!("Recording failed: {video_error}{audio}{saved}"))
                );
            }
        }

        let clean = HandlerOutcome { audio_error: None, ..outcome(None, None) };
        assert_eq!(
            lossy_output_result(output, clean, [None, None], None),
            Ok(output.to_string_lossy().into_owned())
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn failed_audio_mux_saves_the_video_and_keeps_the_wav() {
        type Finalize = fn(&mut LosslessTail) -> Result<SavedOutput, KeptTemps>;
        let wasapi_error = "Failed to capture system audio: The device was removed";
        for (finalize, notes) in [
            (LosslessTail::finalize_output as Finalize, Vec::new()),
            (LosslessTail::finalize_after_audio_error, vec![wasapi_error.to_string()]),
        ] {
            let directory = temporary_directory("failed-mux");
            let output = directory.join("demo.mkv");
            fs::create_dir_all(&directory).unwrap();
            let [video_path, wav_path, finalizing_path] = lossless::temp_paths_for(&output).unwrap();
            let mut tail = LosslessTail::start(
                LosslessShared::new(Arc::new(OnceLock::new())),
                Arc::new(AtomicBool::new(false)),
                claim_output_file(Codec::Lossless, &output).unwrap(),
                true,
                30,
            )
            .unwrap();
            tail.stop_writer();
            // ffmpeg cannot read this video, so the mux fails without modifying ffmpeg itself.
            let video = b"finished video that ffmpeg cannot read".to_vec();
            lossless::tests::write_test_video(&mut tail, &video);
            let (wav, sink) = tail.create_wav(Arc::new(|_: String| {})).unwrap();
            assert!(sink(&[1_u8; 4 * 480][..]) == AudioSinkResult::Sent);
            wav.finalize().unwrap();
            let wav_bytes = fs::read(&wav_path).unwrap();

            let message = lossless_output_result(notes, finalize(&mut tail)).unwrap_err();
            assert_eq!(fs::read(&output).unwrap(), video);
            assert_eq!(fs::read(&wav_path).unwrap(), wav_bytes);
            assert!(!video_path.exists(), "video temporary file not moved to the output path");
            assert!(!finalizing_path.exists(), "the partially muxed file remains");
            assert!(message.contains("The audio FLAC mux failed"), "{message}");
            assert!(
                message.contains(&format!("Video saved: {}", output.display())),
                "{message}"
            );
            assert!(
                message.ends_with(&format!("Audio left as WAV: {}", wav_path.display())),
                "{message}"
            );
            assert!(!message.contains("Temporary files kept"), "{message}");
            drop(tail);
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn wav_finalization_reports_only_errors_not_already_reported_by_the_sink() {
        let write = "Could not write PCM audio to the WAV file: Device I/O error";
        let header = "Could not finalize the WAV header size: Device I/O error";
        let mut errors = vec![write.to_string()];
        append_wav_errors(&mut errors, vec![write.into()]);
        assert_eq!(errors, [write]);
        append_wav_errors(&mut errors, vec![write.into(), header.into()]);
        assert_eq!(errors, [write.to_string(), format!("Failed to finalize the PCM audio file: {header}")]);

        let mut errors = vec!["device removed".to_string()];
        append_wav_errors(&mut errors, vec![write.into(), header.into()]);
        assert_eq!(errors, [
            "device removed".to_string(),
            format!("Failed to finalize the PCM audio file: {write} / {header}"),
        ]);
    }

    #[cfg(windows)]
    #[test]
    fn audio_error_keeps_a_wav_whose_header_was_not_finalized() {
        let wav_error = "Could not finalize the WAV header size: Device I/O error";
        for with_payload in [true, false] {
            let directory = temporary_directory("unfinalized-wav");
            let output = directory.join("demo.mkv");
            fs::create_dir_all(&directory).unwrap();
            let [_, wav_path, _] = lossless::temp_paths_for(&output).unwrap();
            let mut tail = LosslessTail::start(
                LosslessShared::new(Arc::new(OnceLock::new())),
                Arc::new(AtomicBool::new(false)),
                claim_output_file(Codec::Lossless, &output).unwrap(),
                true,
                30,
            )
            .unwrap();
            tail.stop_writer();
            let video = b"finished video".to_vec();
            lossless::tests::write_test_video(&mut tail, &video);
            // A WAV whose header size fields could not be rewritten. The data length stays 0, and the PCM follows.
            let (wav, sink) = tail.create_wav(Arc::new(|_: String| {})).unwrap();
            if with_payload {
                assert!(sink(&[1_u8; 4 * 480][..]) == AudioSinkResult::Sent);
            }
            drop(sink);
            drop(wav);

            let message = lossless_output_result(
                vec![wav_error.to_string()],
                tail.finalize_after_audio_error(),
            )
            .unwrap_err();
            assert_eq!(fs::read(&output).unwrap(), video);
            assert!(
                message.contains(&format!("Video saved: {}", output.display())),
                "{message}"
            );
            if with_payload {
                assert!(wav_path.exists(), "the WAV that still holds PCM was deleted");
                assert!(
                    message.ends_with(&format!(
                        "Audio left as WAV: {}",
                        wav_path.display()
                    )),
                    "{message}"
                );
            } else {
                assert!(!wav_path.exists(), "the header-only WAV remains");
                assert!(!message.contains("left as WAV"), "{message}");
            }
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn lossless_result_names_the_saved_video_only_when_it_was_saved() {
        let path = r"C:\Recordings\demo.mkv";
        let saved = || Ok(SavedOutput { path: path.to_string(), unmuxed_audio: None });
        let wav_path = format!("{path}.audio.tmp.wav");
        let unverified = || Ok(SavedOutput {
            path: path.to_string(),
            unmuxed_audio: Some(UnmuxedAudio::Unverified { wav_path: wav_path.clone() }),
        });
        let warning = "Could not verify the temporary WAV file. Some or all of the audio may be missing from the video";
        let details = format!("{warning} / Video saved: {path} / Check for a WAV file: {wav_path}");
        for notes in [Vec::new(), vec![warning.to_string()]] {
            assert_eq!(
                lossless_output_result(notes, unverified()),
                Err(format!("Recording failed: {details}"))
            );
        }
        for cause in ["I/O error", disk::ALMOST_FULL] {
            assert_eq!(
                lossless_output_result(vec![cause.into()], unverified()),
                Err(format!("Recording failed: {cause} / {details}"))
            );
        }
        let lag = "Lossless encoding could not keep up with the recording (2.5 seconds behind at stop). Video and audio may be out of sync";
        let wasapi_error = "Failed to capture system audio: The device was removed";

        assert_eq!(lossless_output_result(Vec::new(), saved()), Ok(path.to_string()));
        assert_eq!(
            lossless_output_result(vec![lag.into(), wasapi_error.into()], saved()),
            Err(format!("Recording failed: {lag} / {wasapi_error} / Video saved: {path}"))
        );
        let kept = KeptTemps {
            error: "Could not move the finished recording to the output path: Denied".into(),
            paths: r"C:\Recordings\demo.mkv.video.tmp.mkv".into(),
        };
        assert_eq!(
            lossless_output_result(vec![lag.into()], Err(kept)),
            Err(format!(
                "Recording failed: {lag} / Could not move the finished recording to the output path: Denied / Temporary files kept: C:\\Recordings\\demo.mkv.video.tmp.mkv"
            ))
        );
    }

    #[test]
    fn input_log_collisions_affect_only_recordings_with_logging_enabled() {
        let directory = temporary_directory("input-collision");
        fs::create_dir_all(&directory).unwrap();
        let video = directory.join("pxlspool_stamp.mp4");
        let log = directory.join("pxlspool_stamp.mp4.input.jsonl");
        fs::write(&log, b"existing").unwrap();
        let mut settings = AppSettings { codec: Codec::H264, with_input_log: true, ..AppSettings::default() };
        let origin = StartOrigin::Cli {
            max_duration_secs: 5,
            output: Some(&video),
            disconnected: &|| false,
        };
        assert_eq!(claim_output(&settings, origin).unwrap_err(), output_exists_error(&log));
        assert!(!video.exists());
        let claim = reserve_automatic_output(Codec::H264, &directory, "stamp", true).unwrap();
        assert_eq!(claim.path, directory.join("pxlspool_stamp_2.mp4"));
        drop(claim);
        settings.with_input_log = false;
        assert_eq!(claim_output(&settings, origin).unwrap().path, video);
        assert_eq!(fs::read(log).unwrap(), b"existing");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_cli_that_disconnects_after_the_first_check_reserves_no_output_or_log() {
        use std::cell::Cell;

        let directory = temporary_directory("disconnected-cli");
        let output = directory.join("recording.mp4");
        let settings = AppSettings { codec: Codec::H264, with_input_log: true, ..AppSettings::default() };
        let state = RecordingState::default();
        let disconnected = Cell::new(false);
        let check = || {
            assert!(!state.is_idle(), "the start check must hold the recording lock");
            disconnected.get()
        };
        let origin = StartOrigin::Cli {
            max_duration_secs: 5,
            output: Some(&output),
            disconnected: &check,
        };
        let _lifecycle = state.lifecycle_for_cli_start(origin).unwrap();

        disconnected.set(true);
        assert_eq!(claim_output(&settings, origin).unwrap_err(), CLI_DISCONNECTED);
        assert!(!output.exists());
        assert!(!input_log::path(&output).exists());
        assert!(!directory.exists());
    }

    #[test]
    fn input_log_errors_preserve_saved_and_recovery_paths() {
        let failure = || Err("full".to_string());
        assert_eq!(merge_log_result(Ok("/video.mp4".into()), failure()).unwrap_err(),
            "Recording failed: Could not save the input log: full / Video saved: /video.mp4");
        for recovery in ["Temporary files kept: a / b", "Video saved: a / Audio left as WAV: b"] {
            let video = Err(format!("Recording failed: mux / {recovery}"));
            assert_eq!(merge_log_result(video, failure()).unwrap_err(),
                format!("Recording failed: Could not save the input log: full / mux / {recovery}"));
        }
    }

    #[test]
    fn a_saved_video_without_its_input_log_is_not_a_success() {
        let finish = |video| {
            let mut log = input_log::tests::test_log();
            log.activate(Path::new("never-written.mp4"));
            finish_recording(video, Some(log)).unwrap_err()
        };
        assert_eq!(
            finish(Ok("/video.mp4".into())),
            "Recording failed: Could not save the input log: The recording has no start time / Video saved: /video.mp4"
        );
        assert_eq!(finish(Err("Failed to record: no frames".into())), "Failed to record: no frames");
    }

    #[test]
    fn claiming_an_output_creates_missing_folders_and_never_reuses_an_existing_file() {
        let directory = temporary_directory("claim-output");
        let output = directory.join("nested").join("demo.mp4");

        assert_eq!(claim_output_file(Codec::H264, &output).unwrap().path, output);
        assert!(output.is_file());

        fs::write(&output, b"earlier recording").expect("test output should be written");
        let modified = fs::metadata(&output).unwrap().modified().unwrap();
        assert_eq!(
            claim_output_file(Codec::H264, &output).map(drop),
            Err(format!(
                "The output file already exists: {}",
                output.display()
            ))
        );
        assert_eq!(fs::read(&output).unwrap(), b"earlier recording");
        assert_eq!(fs::metadata(&output).unwrap().modified().unwrap(), modified);

        fs::remove_dir_all(directory).expect("test directory should be removed");
    }

    #[cfg(windows)]
    #[test]
    fn closing_after_reservation_refuses_capture_and_releases_the_name() {
        let directory = temporary_directory("closing-before-capture");
        for codec in [Codec::Lossless, Codec::H264, Codec::Hevc] {
            let output = directory.join(format!("retry.{}", output_extension(codec)));
            let settings = AppSettings { codec, with_input_log: false, ..AppSettings::default() };
            let state = RecordingState::default();
            let mut lifecycle = state.lifecycle();
            // A placeholder window must never reach WGC.
            let failure = launch_for_item(
                Window::from_raw_hwnd(std::ptr::null_mut()),
                input_log::Target::Window(0),
                None,
                &settings,
                StartOrigin::Cli { max_duration_secs: 5, output: Some(&output), disconnected: &|| false },
                &mut lifecycle.session,
                || {
                    assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
                    assert_eq!(state.begin_closing(), Some(0));
                    state.prepare_capture(|| panic!("must not minimize while closing"))
                },
            ).unwrap_err();
            assert!(lifecycle.session.is_none());
            let error = lifecycle.record_launch_error(failure);
            assert_eq!(error, "Cannot start recording because the app is closing");
            drop(lifecycle);
            assert_eq!(state.completions.load(Ordering::SeqCst), 0);
            assert_eq!(finalize_on_exit(&state), Ok(()));
            assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
            drop(claim_output_file(codec, &output).expect("immediate retry"));
            if codec != Codec::Lossless {
                fs::remove_file(&output).unwrap();
            }
        }
        fs::remove_dir(directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn refusing_a_full_drive_releases_the_lossless_name_for_an_immediate_retry() {
        let directory = temporary_directory("lossless-free-space");
        let output = directory.join("retry.mkv");
        let mut settings = AppSettings {
            codec: Codec::Lossless,
            save_dir: directory.to_string_lossy().into_owned(),
            with_input_log: true,
            ..AppSettings::default()
        };
        let explicit = StartOrigin::Cli {
            max_duration_secs: 5,
            output: Some(&output),
            disconnected: &|| false,
        };
        for origin in [StartOrigin::Interactive, explicit] {
            let refused = claim_windows_output(&settings, origin, |folder| {
                assert_eq!(folder, directory.as_path());
                assert_eq!(fs::read_dir(folder).unwrap().count(), 1, "only the reservation");
                Ok(63_999_999)
            });
            assert_eq!(
                refused.unwrap_err(),
                "Cannot start lossless recording because the destination drive has less than 64 MB free"
            );
            assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
        }
        for free in [Ok(64_000_000), Err(std::io::ErrorKind::PermissionDenied.into())] {
            let claim = claim_windows_output(&settings, explicit, |_| free).unwrap();
            assert_eq!(claim.path, output);
        }
        for codec in [Codec::H264, Codec::Hevc] {
            settings.codec = codec;
            drop(claim_windows_output(&settings, StartOrigin::Interactive, |_| {
                panic!("MP4 should not query the drive at startup")
            }).unwrap());
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn lossless_claim_refuses_to_reuse_any_retained_temporary_file() {
        for name in [
            "demo.mkv.video.tmp.mkv",
            "demo.mkv.audio.tmp.wav",
            "demo.mkv.finalizing.tmp.mkv",
        ] {
            let directory = temporary_directory("claim-lossless");
            fs::create_dir_all(&directory).expect("test directory should be created");
            let output = directory.join("demo.mkv");
            let retained = directory.join(name);
            fs::write(&retained, b"only copy").expect("retained file should be written");

            assert_eq!(
                claim_output_file(Codec::Lossless, &output).map(drop),
                Err(format!(
                    "The output file already exists: {}",
                    retained.display()
                )),
                "{name}"
            );
            assert_eq!(fs::read(&retained).unwrap(), b"only copy", "{name}");
            assert!(!output.exists(), "{name}");

            fs::remove_dir_all(directory).expect("test directory should be removed");
        }
    }

    #[cfg(windows)]
    #[test]
    fn wsl_share_prefixes_are_detected_ignoring_case() {
        for path in [
            r"\\wsl.localhost\d\a.mp4",
            r"\\WSL$\d\a.mp4",
            r"\\?\UNC\Wsl.LocalHost\d\a.mp4",
            r"\\?\unc\wsl$\d\a.mp4",
        ] {
            assert!(is_wsl_share(Path::new(path)), "{path}");
        }
        for path in [r"C:\x\y.mp4", r"\\server\share\y.mp4", "y.mp4"] {
            assert!(!is_wsl_share(Path::new(path)), "{path}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn hardware_codecs_are_rejected_for_a_wsl_share_before_touching_the_disk() {
        for codec in [Codec::H264, Codec::Hevc] {
            let result = claim_output_file(codec, Path::new(r"\\wsl.localhost\d\a.mp4"));
            assert!(
                result.as_ref().is_err_and(|message| message.contains("WSL")),
                "{result:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn automatic_hardware_output_rejects_unc_before_filesystem_access() {
        for codec in [Codec::H264, Codec::Hevc] {
            for (directory, expected) in [
                (r"\\wsl.localhost\d\pxlspool-preflight", "WSL"),
                (r"\\WSL$\d\pxlspool-preflight", "WSL"),
                (r"\\?\UNC\Wsl.LocalHost\d\pxlspool-preflight", "WSL"),
                (r"\\?\UNC\wsl$\d\pxlspool-preflight", "WSL"),
                (r"\\pxlspool.invalid\share\pxlspool-preflight", "UNC"),
                (r"\\?\UNC\pxlspool.invalid\share\pxlspool-preflight", "UNC"),
            ] {
                // The NUL makes even the unfixed filesystem path fail before a Win32
                // call. Valid path acceptance is covered separately by pure preflight tests.
                let directory = format!("{directory}\\\0");
                let result = create_output_path(codec, &directory, false);
                assert!(
                    result.as_ref().is_err_and(|message| message.contains(expected)),
                    "{codec:?} {directory:?}: {result:?}"
                );
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn explicit_hardware_output_rejects_unc_before_filesystem_access() {
        for codec in [Codec::H264, Codec::Hevc] {
            for (directory, expected) in [
                (r"\\wsl.localhost\d\pxlspool-preflight", "WSL"),
                (r"\\WSL$\d\pxlspool-preflight", "WSL"),
                (r"\\?\UNC\Wsl.LocalHost\d\pxlspool-preflight", "WSL"),
                (r"\\?\UNC\wsl$\d\pxlspool-preflight", "WSL"),
                (r"\\pxlspool.invalid\share\pxlspool-preflight", "UNC"),
                (r"\\?\UNC\pxlspool.invalid\share\pxlspool-preflight", "UNC"),
            ] {
                let output = PathBuf::from(format!("{directory}\\\0\\demo.mp4"));
                let result = claim_output_file(codec, &output);
                assert!(
                    result.as_ref().is_err_and(|message| message.contains(expected)),
                    "{codec:?} {output:?}: {result:?}"
                );
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn output_location_preflight_distinguishes_unc_wsl_and_local_prefixes() {
        for (path, expected) in [
            (r"\\server\share\demo.mp4", "UNC"),
            (r"\\?\UNC\server\share\demo.mp4", "UNC"),
            (r"\\?\unc\server\share\demo.mp4", "UNC"),
            (r"\\wsl.localhost\d\demo.mp4", "WSL"),
            (r"\\WSL$\d\demo.mp4", "WSL"),
            (r"\\?\UNC\WsL.LoCaLhOsT\d\demo.mp4", "WSL"),
            (r"\\?\unc\wsl$\d\demo.mp4", "WSL"),
            (r"\\wsl.localhost.example\share\demo.mp4", "UNC"),
        ] {
            for codec in [Codec::H264, Codec::Hevc] {
                let error = check_output_location(codec, Path::new(path)).unwrap_err();
                assert!(error.contains(expected), "{codec:?} {path}: {error}");
                assert!(error.ends_with(" or choose Lossless (--codec lossless)"), "{error}");
                if expected == "UNC" {
                    assert!(!error.contains("WSL"), "{path}: {error}");
                }
            }
            // Pure preflight proves lossless accepts valid network paths without IO.
            assert_eq!(check_output_location(Codec::Lossless, Path::new(path)), Ok(()));
        }
        for path in [
            r"C:\Recordings\demo.mp4",
            r"\\?\C:\Recordings\demo.mp4",
            r"C:demo.mp4",
            r"\Recordings\demo.mp4",
            "demo.mp4",
        ] {
            for codec in [Codec::H264, Codec::Hevc, Codec::Lossless] {
                assert_eq!(check_output_location(codec, Path::new(path)), Ok(()), "{path}");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn canonical_unc_is_detected_and_shown_without_the_verbatim_prefix() {
        assert_eq!(
            canonical_unc_display(Path::new(r"\\?\UNC\server\share\x")).as_deref(),
            Some(r"\\server\share\x")
        );
        assert_eq!(
            canonical_unc_display(Path::new(r"\\?\unc\server\share")).as_deref(),
            Some(r"\\server\share")
        );
        assert_eq!(canonical_unc_display(Path::new(r"\\?\C:\x")), None);
    }

    #[cfg(windows)]
    #[test]
    fn local_directories_pass_the_network_location_check_for_mp4() {
        let directory = temporary_directory("local-location");
        fs::create_dir_all(&directory).unwrap();
        for codec in [Codec::H264, Codec::Hevc] {
            assert_eq!(check_output_location(codec, &directory), Ok(()));
            let missing = directory.join("not-yet").join("deeper").join("demo.mp4");
            assert_eq!(check_output_location(codec, &missing), Ok(()));
        }
        fs::remove_dir_all(&directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn automatic_lossless_output_skips_each_kind_of_recovery_file() {
        let directory = temporary_directory("retained-auto");
        fs::create_dir_all(&directory).unwrap();
        let stamp = "20261212_123456";
        let first = directory.join("pxlspool_20261212_123456.mkv");
        for retained in lossless::temp_paths_for(&first).unwrap() {
            fs::write(&retained, b"only copy").unwrap();
            let claim = reserve_automatic_output(Codec::Lossless, &directory, stamp, false).unwrap();
            assert_eq!(claim.path, directory.join("pxlspool_20261212_123456_2.mkv"));
            assert!(!first.exists());
            assert!(fs::remove_file(&claim.path).is_err());
            let path = claim.path;
            drop(claim.file);
            assert!(!path.exists());
            assert_eq!(fs::read(&retained).unwrap(), b"only copy");
            fs::remove_file(retained).unwrap();
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn automatic_output_reserves_distinct_local_files_for_every_codec() {
        let directory = temporary_directory("automatic-output");
        let save_dir = directory.to_str().unwrap();
        for codec in [Codec::H264, Codec::Hevc, Codec::Lossless] {
            let first = create_output_path(codec, save_dir, false).unwrap().path;
            fs::write(&first, b"earlier recording").unwrap();
            let second = create_output_path(codec, save_dir, false).unwrap();
            assert_ne!(first, second.path);
            assert_eq!(fs::read(&first).unwrap(), b"earlier recording");
            assert_eq!(second.file.metadata().unwrap().len(), 0);
            assert_eq!(first.extension().unwrap(), output_extension(codec));
        }
        fs::remove_dir_all(directory).expect("test directory should be removed");
    }

    fn recording_settings(codec: Codec, with_audio: bool) -> AppSettings {
        AppSettings {
            codec,
            preset: Preset::Standard,
            fps: 60,
            with_audio,
            ..AppSettings::default()
        }
    }

    #[test]
    fn ffmpeg_limits_frame_storage_and_preserves_large_frame_scaling_parallelism() {
        let hd = 1920 * 1080;
        for codec in [Codec::Lossless, Codec::H264, Codec::Hevc] {
            assert!(thread_options(codec, hd, 8).is_empty());
            assert!(thread_options(codec, hd * 4, 0).is_empty());
        }
        for codec in [Codec::H264, Codec::Hevc] {
            assert_eq!(thread_options(codec, hd, 16), ["-filter_threads", "4"]);
            assert!(thread_options(codec, hd * 4, 16).is_empty());
        }
        assert_eq!(thread_options(Codec::Lossless, hd, 16),
            ["-threads:v", "4", "-filter_threads", "4"]);
        let workers = if cfg!(target_os = "linux") { "5" } else { "4" };
        assert_eq!(thread_options(Codec::Lossless, hd * 4, 16),
            ["-threads:v", workers, "-filter_threads", "4"]);
    }

    #[test]
    fn hardware_codec_estimate_warns_for_an_hour_but_not_a_minute() {
        let settings = recording_settings(Codec::H264, true);
        let hour = estimated_size_bytes(&settings, None, 3600).unwrap();
        let minute = estimated_size_bytes(&settings, None, 60).unwrap();
        assert!(exceeds_size_warning(hour));
        assert!(!exceeds_size_warning(minute));
        assert!(size_warning(&settings, || None, 3600).is_some());
        assert!(size_warning(&settings, || None, 60).is_none());
    }

    #[test]
    fn lossless_1080p60_estimate_crosses_the_limit_between_70_and_80_seconds() {
        let settings = recording_settings(Codec::Lossless, true);
        let full_hd = Some((1920, 1080));
        let below = estimated_size_bytes(&settings, full_hd, 70).unwrap();
        let above = estimated_size_bytes(&settings, full_hd, 80).unwrap();
        assert!(!exceeds_size_warning(below));
        assert!(exceeds_size_warning(above));
        assert_eq!(estimated_size_bytes(&settings, None, 3600), None);
    }

    #[test]
    fn lossless_size_warning_counts_the_opaque_plane_only_when_encoded() {
        let settings = recording_settings(Codec::Lossless, false);
        for (width, height) in [(641, 360), (642, 362), (641, 361)] {
            let pixels = u128::from(width) * u128::from(height) * 60;
            let extra = if cfg!(target_os = "linux") && height == 361 { pixels / 8 } else { 0 };
            assert_eq!(
                estimated_size_bytes(&settings, Some((width, height)), 1),
                Some(pixels * 46 / 100 + extra)
            );
        }
    }

    #[test]
    fn disabling_audio_removes_exactly_the_audio_term() {
        let with_audio = recording_settings(Codec::H264, true);
        let without_audio = recording_settings(Codec::H264, false);
        assert_eq!(
            estimated_size_bytes(&with_audio, None, 3600).unwrap()
                - estimated_size_bytes(&without_audio, None, 3600).unwrap(),
            86_400_000
        );

        let with_audio = recording_settings(Codec::Lossless, true);
        let without_audio = recording_settings(Codec::Lossless, false);
        let full_hd = Some((1920, 1080));
        assert_eq!(
            estimated_size_bytes(&with_audio, full_hd, 80).unwrap()
                - estimated_size_bytes(&without_audio, full_hd, 80).unwrap(),
            15_360_000
        );
    }

    #[test]
    fn h264_estimate_includes_the_selected_audio_bitrate() {
        let saved = recording_settings(Codec::H264, true);
        for (with_audio, bytes) in [
            (Some(Audio::Enabled(false)), 6_750_000_000),
            (Some(Audio::Bitrate { audio_bitrate_kbps: 96 }), 6_793_200_000),
            (Some(Audio::Enabled(true)), 6_836_400_000),
            (None, 6_836_400_000),
        ] {
            let settings = saved
                .with_overrides(&RecordingOverrides {
                    with_audio,
                    ..RecordingOverrides::default()
                })
                .unwrap();
            assert_eq!(estimated_size_bytes(&settings, None, 3600), Some(bytes), "{with_audio:?}");
        }
    }

    #[test]
    fn h264_and_hevc_estimate_uses_an_explicit_bitrate_instead_of_the_preset() {
        for codec in [Codec::H264, Codec::Hevc] {
            let saved = AppSettings {
                preset: Preset::High,
                ..recording_settings(codec, true)
            };
            let custom = AppSettings {
                video_bitrate_kbps: Some(12_000),
                ..saved.clone()
            };
            assert_eq!(estimated_size_bytes(&custom, None, 200), Some(304_800_000));
            let explicit = |video_bitrate_kbps| {
                saved
                    .with_overrides(&RecordingOverrides {
                        preset: Some(Quality::VideoBitrate { video_bitrate_kbps }),
                        ..RecordingOverrides::default()
                    })
                    .unwrap()
            };
            let highest = explicit(200_000);
            assert_eq!(estimated_size_bytes(&highest, None, 200), Some(5_004_800_000));
            assert!(size_warning(&highest, || None, 200).is_some());
            let lowest = explicit(500);
            assert_eq!(estimated_size_bytes(&lowest, None, 200), Some(17_300_000));
            assert!(size_warning(&lowest, || None, 200).is_none());
        }
    }

    #[test]
    fn the_drive_reserve_uses_the_target_rates_of_the_size_estimate() {
        let settings = AppSettings { codec: Codec::H264, with_audio: true, ..AppSettings::default() };
        assert_eq!(write_rate(&settings, None), (15_000_000 + 192_000) / 8);
        let lossless = AppSettings { codec: Codec::Lossless, with_audio: false, ..settings };
        assert_eq!(write_rate(&lossless, Some((1920, 1080))), 57_231_360);
        assert_eq!(write_rate(&lossless, None), 0);
    }

    #[test]
    fn size_warning_starts_one_byte_above_four_gibibytes() {
        assert_eq!(SIZE_WARNING_BYTES, 4 * 1024 * 1024 * 1024);
        assert!(!exceeds_size_warning(SIZE_WARNING_BYTES));
        assert!(exceeds_size_warning(SIZE_WARNING_BYTES + 1));
    }

    #[test]
    fn time_limit_expires_from_session_start_and_cancels_on_drop() {
        let (sender, receiver) = mpsc::channel();
        sender.send((7, Instant::now() - Duration::from_secs(2))).unwrap();
        assert_eq!(wait_for_time_limit(receiver, Duration::from_secs(1), |_| false), Some(7));

        for started in [false, true] {
            let (sender, receiver) = mpsc::channel();
            let (done, result) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                done.send(wait_for_time_limit(receiver, Duration::from_secs(u64::MAX), |_| false)).unwrap();
            });
            if started {
                sender.send((8, Instant::now())).unwrap();
            }
            drop(sender);
            assert_eq!(result.recv_timeout(Duration::from_secs(2)), Ok(None));
            worker.join().unwrap();
        }
    }

    // A session of a handler without a real encoder. Its capture goes on until it is stopped.
    #[cfg(windows)]
    fn stand_in_session(handler: RecordingHandler, output: &Path, saved: bool) -> ActiveSession {
        let halt = Arc::new(AtomicBool::new(false));
        let stopped = halt.clone();
        let worker = std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        });
        let end_boundary = handler.end_boundary.clone();
        let control = CaptureControl::new(worker, halt, Arc::new(handler.into()));
        let callback = control.callback();
        let capture = ActiveCapture::Lossy {
            control,
            keep_alive: KeepAlive::spawn(end_boundary, || true).unwrap(),
            callback_finalizer: Box::new(move || HandlerOutcome {
                mp4_id: None,
                pipeline_error: callback.lock().pipeline_error.take(),
                audio_error: None,
                finish_error: None,
                never_started: !saved,
                mp4_closed: saved,
            }),
        };
        test_session(capture, output)
    }

    #[cfg(windows)]
    fn test_session(capture: ActiveCapture, output: &Path) -> ActiveSession {
        ActiveSession {
            input_log: None,
            capture,
            audio: None,
            wav: None,
            output_path: output.to_owned(),
            started_at: Instant::now(),
            early_first_frame_at: None,
            minimized_on_start: Arc::default(),
            awake: None,
            time_limit: None,
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_limit_reached_during_setup_wins_even_if_another_stop_beats_the_timer() {
        let first = FirstFrameSignal::default();
        let installed = Instant::now();
        first.set(installed - Duration::from_secs(2)).unwrap();
        let end = EndBoundary::default();
        end.limit_setup(&first, Duration::from_secs(1));
        let mut session = stand_in_session(idle_handler(end), Path::new("demo.mp4"), true);
        session.account_for_first_frame(&first);
        session.finish_cli_setup();

        // If arming fails the start itself failed, even with an early video.
        let (timer, receiver) = mpsc::channel();
        drop(receiver);
        assert!(session.arm_time_limit(1, timer).is_err());
        assert_eq!(session.stop_options(StopCause::Manual, WindowRestore::Skipped).0, StopCause::Manual);

        let (timer, _receiver) = mpsc::channel();
        session.arm_time_limit(1, timer).unwrap();
        finish_stand_in_capture(&session);
        for (cause, restore) in [
            time_limit_stop(&session.capture),
            (StopCause::Manual, WindowRestore::Allowed),
            (StopCause::Manual, WindowRestore::Skipped),
            (StopCause::Hotkey, WindowRestore::Allowed),
        ] {
            let (actual, restore) = session.stop_options(cause, restore);
            assert_eq!(actual, StopCause::TimeLimit);
            assert!(!restore.should_restore(true, true));
        }

        let state = RecordingState::default();
        state.lifecycle().session = Some(session);
        state.begin_closing();
        assert_eq!(finalize_on_exit(&state), Ok(()));
        let lifecycle = state.lifecycle();
        assert_eq!(lifecycle.status.saved_path.as_deref(), Some("demo.mp4"));
        assert!(lifecycle.status.stopped_by_time_limit);
        assert!(!lifecycle.status.saved_by_hotkey);
    }

    #[cfg(windows)]
    #[test]
    fn a_closed_target_wins_over_the_time_limit_while_capture_is_exiting() {
        let mut handler = idle_handler(EndBoundary::default());
        handler.on_closed().unwrap();
        let session = stand_in_session(handler, Path::new("demo.mp4"), true);
        assert!(!session.capture.is_finished());
        assert_eq!(session.capture.end_boundary().reason(), None);
        assert_eq!(time_limit_stop(&session.capture).0, StopCause::Manual);
        assert_eq!(stop_session(session), Ok("demo.mp4".to_string()));
    }

    #[cfg(windows)]
    #[test]
    fn a_gap_wins_over_a_time_limit_that_expired_inside_it() {
        let asleep = Instant::now() - Duration::from_secs(40);
        for (last_look, reported, cause) in [
            (asleep, Err("Recording failed: The system or the app was suspended".to_string()), StopCause::Manual),
            (Instant::now(), Err("Failed to record: Could not receive any frames".to_string()), StopCause::TimeLimit),
        ] {
            let end = EndBoundary::default();
            end.observe(last_look);
            let session = stand_in_session(idle_handler(end), Path::new("demo.mp4"), false);
            let (sender, receiver) = mpsc::channel();
            sender.send((7, asleep - Duration::from_secs(5))).unwrap();
            let ended_early = |_| session.capture.ended_early();
            assert_eq!(wait_for_time_limit(receiver, Duration::from_secs(20), ended_early), Some(7));
            let (stop_cause, restore) = time_limit_stop(&session.capture);
            assert_eq!(stop_cause, cause);
            assert_eq!(restore.should_restore(true, false), cause == StopCause::Manual);
            // Nothing was recorded before the gap, so no path is named.
            assert_eq!(stop_session(session), reported);
        }
    }

    #[cfg(windows)]
    #[test]
    fn an_early_end_stops_a_recording_long_before_its_limit() {
        let (sender, receiver) = mpsc::channel();
        sender.send((7, Instant::now())).unwrap();
        let mut looks = Vec::new();
        let ended_early = |serial| {
            assert_eq!(serial, 7);
            looks.push(Instant::now());
            looks.len() == 11
        };
        assert_eq!(wait_for_time_limit(receiver, Duration::from_secs(20), ended_early), Some(7));
        assert_eq!(looks.len(), 11);
        // On average, so that a busy test machine does not matter.
        let looked = looks[10] - looks[0];
        assert!(looked < Duration::from_secs(1), "{looked:?} for 10 looks at the clock");
    }

    #[cfg(windows)]
    #[test]
    fn whoever_runs_first_after_a_gap_ends_the_video_before_it() {
        let asleep = Instant::now() - Duration::from_secs(40);
        type First = fn(&mut RecordingHandler);
        let first: [(&str, First); 6] = [
            ("stop", |handler| {
                let keep_alive = KeepAlive::spawn(handler.end_boundary.clone(), || true).unwrap();
                keep_alive.begin_stop();
                keep_alive.join();
            }),
            ("callback", |handler| assert!(handler.ended(Instant::now()))),
            ("keep-alive", |handler| handler.send_keep_alive()),
            ("closed target", |handler| handler.on_closed().unwrap()),
            ("encoder error", |handler| handler.record_pipeline_error("lost".into())),
            ("last frame", |handler| handler.send_final_frame()),
        ];
        for (name, first) in first {
            let mut handler = idle_handler(EndBoundary::default());
            handler.end_boundary.observe(asleep);
            first(&mut handler);
            assert_eq!(handler.end_boundary.get(), Some(&asleep), "{name}");
            assert_eq!(handler.end_boundary.reason(), Some("The system or the app was suspended"), "{name}");
        }
        assert!(!idle_handler(EndBoundary::default()).ended(Instant::now()));
    }

    #[cfg(windows)]
    #[test]
    fn an_early_end_keeps_the_mp4_and_says_why() {
        let directory = temporary_directory("early-end");
        fs::create_dir_all(&directory).unwrap();
        let output = directory.join("demo.mp4");
        fs::write(&output, b"MP4").unwrap();
        for reason in ["The system or the app was suspended", "The drive for the recording is almost full"] {
            let end = EndBoundary::default();
            if reason == disk::ALMOST_FULL {
                end.end(Instant::now(), Some(disk::ALMOST_FULL));
            } else {
                end.observe(Instant::now() - Duration::from_secs(40));
            }
            let session = stand_in_session(idle_handler(end), &output, true);
            assert_eq!(
                stop_session(session),
                Err(format!("Recording failed: {reason} / Video saved: {}", output.display()))
            );
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn an_early_end_publishes_the_lossless_video_and_says_why() {
        let suspended = "The system or the app was suspended";
        let asleep = Instant::now() - Duration::from_secs(40);
        // With and without a frame before the gap, and with a failed encoder after it.
        for (name, frame, encoder_error) in [("saved", true, None), ("empty", false, None), ("failed", true, Some("lost"))] {
            let directory = temporary_directory("lossless-early-end");
            let output = directory.join("demo.mkv");
            let claim = claim_output_file(Codec::Lossless, &output).unwrap();
            let shared = LosslessShared::new(Arc::new(OnceLock::new()));
            shared.end.observe(asleep);
            if frame {
                crate::lossless::tests::publish_test_frame(&shared, asleep - Duration::from_secs(1));
            }
            let halt = Arc::new(AtomicBool::new(false));
            let tail = LosslessTail::start(shared.clone(), halt.clone(), claim, false, 30).unwrap();
            if let Some(error) = encoder_error {
                crate::lossless::tests::fail_writer(&shared, error);
            }
            shared.audio_error_sink()("no sound".to_string());
            let capture = std::thread::spawn(|| Ok(()));
            let handler = crate::lossless::tests::handler(shared);
            let control = CaptureControl::new(capture, halt, Arc::new(handler.into()));
            let expected = match name {
                "saved" => format!(
                    "Recording failed: {suspended} / no sound / Could not verify the temporary WAV file. Some or all of the audio may be missing from the video / Video saved: {0} / Check for a WAV file: {0}.audio.tmp.wav",
                    output.display()
                ),
                "empty" => format!("Recording failed: {suspended}"),
                _ => format!(
                    "Recording failed: {suspended} / lost / no sound / Check for temporary files: {}",
                    tail.temp_paths(false)
                ),
            };
            while !control.is_finished() {
                std::thread::yield_now();
            }
            let capture = ActiveCapture::Lossless { control, tail: Box::new(tail) };
            let mut session = Some(test_session(capture, &output));
            let result = accept_encoder_start(&mut session, None, Duration::ZERO, Duration::ZERO);
            if name == "saved" {
                assert_eq!(result, Ok(()));
                assert_eq!(stop_session(session.unwrap()), Err(expected));
            } else {
                assert_eq!(result, Err(expected));
                assert!(session.is_none());
            }
            assert_eq!(output.exists(), name == "saved");
            if name == "failed" {
                let [video, _, _] = lossless::temp_paths_for(&output).unwrap();
                assert!(fs::metadata(video).unwrap().len() > 0);
            }
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn lossless_pipeline_failure_names_and_preserves_only_recoverable_files() {
        for (video, pcm) in [(false, false), (true, false), (false, true), (true, true)] {
            let directory = temporary_directory("lossless-recovery");
            let output = directory.join("demo.mkv");
            let [video_path, wav_path, _] = lossless::temp_paths_for(&output).unwrap();
            let shared = LosslessShared::new(Arc::new(OnceLock::new()));
            let halt = Arc::new(AtomicBool::new(false));
            let claim = claim_output_file(Codec::Lossless, &output).unwrap();
            let mut tail = LosslessTail::start(shared.clone(), halt.clone(), claim, true, 30).unwrap();
            // Stand in for a writer that failed after receiving its first image.
            tail.stop_writer();
            lossless::tests::publish_test_frame(&shared, Instant::now());
            lossless::tests::write_test_video(&mut tail, if video { b"partial video" } else { b"" });
            let (wav, sink) = tail.create_wav(Arc::new(|e| panic!("{e}"))).unwrap();
            if pcm {
                assert!(sink(&[7; 4]) == AudioSinkResult::Sent);
            }
            lossless::tests::fail_writer(&shared, "lost");
            let capture = std::thread::spawn(|| Ok(()));
            let handler = lossless::tests::handler(shared);
            let control = CaptureControl::new(capture, halt, Arc::new(handler.into()));
            while !control.is_finished() {
                std::thread::yield_now();
            }
            let result = stop_lossless_session(control, None, Some(wav), tail);
            assert!(!output.exists());
            assert_eq!(video_path.exists(), video);
            assert_eq!(wav_path.exists(), pcm);
            let mut paths = Vec::new();
            if video {
                assert_eq!(fs::read(&video_path).unwrap(), b"partial video");
                paths.push(video_path.display().to_string());
            }
            if pcm {
                assert_eq!(fs::read(&wav_path).unwrap()[WAV_HEADER_BYTES..], [7; 4]);
                paths.push(wav_path.display().to_string());
            }
            if paths.is_empty() {
                assert_eq!(result, Err("Recording failed: lost".to_string()));
                drop(claim_output_file(Codec::Lossless, &output).expect("immediate retry"));
            } else {
                let detail = format!("lost / Check for temporary files: {}", paths.join(" / "));
                assert_eq!(result, Err(format!("Recording failed: {detail}")));
                let cause = "Could not start recording: audio unavailable";
                let LaunchError::Stopped(error) = failed_setup(cause.into(), result) else { unreachable!() };
                assert_eq!(error, format!("Recording failed: {cause} / {detail}"));
            }
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_capture_error_saves_the_lossless_video_only_if_the_writer_finished_cleanly() {
        use windows_capture::capture::GraphicsCaptureApiError;
        for writer_failed in [false, true] {
            let directory = temporary_directory("lossless-capture-error");
            let output = directory.join("demo.mkv");
            let [video, audio, mux] = lossless::temp_paths_for(&output).unwrap();
            let claim = claim_output_file(Codec::Lossless, &output).unwrap();
            let shared = LosslessShared::new(Arc::new(OnceLock::new()));
            let halt = Arc::new(AtomicBool::new(false));
            let mut tail = LosslessTail::start(shared.clone(), halt.clone(), claim, true, 30).unwrap();
            let (wav, sink) = tail.create_wav(Arc::new(|e| panic!("{e}"))).unwrap();
            let sink = tail.audio_sink(sink);
            assert!(sink(&[7; 1_920]) == AudioSinkResult::Sent);
            drop(sink);
            let rgb = lossless::tests::publish_test_frame(&shared, Instant::now() - Duration::from_millis(400));
            shared.record_error("lost".to_string());
            if writer_failed {
                lossless::tests::fail_writer(&shared, "encoder");
            }
            let handler = lossless::tests::handler(shared);
            let capture = std::thread::spawn(|| Err(GraphicsCaptureApiError::FailedToRunMessageLoop));
            let control = CaptureControl::new(capture, halt, Arc::new(handler.into()));
            while !control.is_finished() {
                std::thread::yield_now();
            }
            let saved = if writer_failed {
                format!("Check for temporary files: {} / {}", video.display(), audio.display())
            } else {
                format!("Video saved: {}", output.display())
            };
            assert_eq!(
                stop_lossless_session(control, None, Some(wav), tail),
                Err(format!(
                    "Recording failed: lost / The capture thread exited with an error: Windows capture error: Failed to run the capture thread message loop / {saved}"
                ))
            );
            assert_eq!([output.exists(), video.exists(), audio.exists(), mux.exists()], [
                !writer_failed, writer_failed, writer_failed, false,
            ]);
            let (frames, timestamps) =
                lossless::tests::decode_rgb_and_timestamps(if writer_failed { &video } else { &output });
            assert!(frames.starts_with(&rgb) && timestamps.len() >= 10);
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_failed_audio_start_saves_early_video_without_claiming_another_wav() {
        for collision in [false, true] {
            let directory = temporary_directory("lossless-setup");
            let output = directory.join("demo.mkv");
            let [video, audio, mux] = lossless::temp_paths_for(&output).unwrap();
            let claim = claim_output_file(Codec::Lossless, &output).unwrap();
            let shared = LosslessShared::new(Arc::new(OnceLock::new()));
            let halt = Arc::new(AtomicBool::new(false));
            let mut tail = LosslessTail::start(shared.clone(), halt.clone(), claim, true, 30).unwrap();
            let rgb = lossless::tests::publish_test_frame(&shared, Instant::now() - Duration::from_millis(400));
            if collision {
                fs::write(&audio, b"other").unwrap();
            }
            let (cause, wav) = match tail.create_wav(Arc::new(|e| panic!("{e}"))) {
                Ok((wav, sink)) => {
                    assert!(!collision);
                    drop(tail.audio_sink(sink));
                    ("audio unavailable".to_string(), Some(wav))
                }
                Err(error) => {
                    assert!(collision);
                    (error, None)
                }
            };
            let handler = lossless::tests::handler(shared);
            let capture = std::thread::spawn(|| Ok(()));
            let control = CaptureControl::new(capture, halt, Arc::new(handler.into()));
            while !control.is_finished() {
                std::thread::yield_now();
            }
            let report = failed_setup(
                format!("Could not start recording: {cause}"),
                stop_lossless_session(control, None, wav, tail),
            );
            let LaunchError::Stopped(error) = report else { panic!("missing recording result") };
            assert_eq!(
                error,
                format!("Recording failed: Could not start recording: {cause} / Video saved: {}", output.display())
            );
            let (frames, timestamps) = lossless::tests::decode_rgb_and_timestamps(&output);
            assert!(frames.starts_with(&rgb) && timestamps.len() >= 10);
            assert!(!video.exists() && !mux.exists());
            if collision {
                assert_eq!(fs::read(audio).unwrap(), b"other");
            } else {
                assert!(!audio.exists());
            }
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[cfg(windows)]
    fn finish_stand_in_capture(session: &ActiveSession) {
        let ActiveCapture::Lossy { control, .. } = &session.capture else { unreachable!() };
        control.halt_handle().store(true, Ordering::Relaxed);
        while !control.is_finished() {
            std::thread::yield_now();
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_finished_capture_without_an_image_cannot_start_even_if_stop_returns_a_path() {
        for (saved, error) in [
            (false, "Failed to record: Could not receive any frames"),
            (true, "Recording failed: Recording ended during startup / Video saved: demo.mp4"),
        ] {
            let session = stand_in_session(idle_handler(EndBoundary::default()), Path::new("demo.mp4"), saved);
            finish_stand_in_capture(&session);
            let mut session = Some(session);
            assert_eq!(
                accept_encoder_start(&mut session, None, Duration::ZERO, Duration::ZERO),
                Err(error.to_string())
            );
            assert!(session.is_none());
        }
    }

    #[cfg(windows)]
    #[test]
    fn setup_failure_after_capture_reports_the_video_once_during_exit() {
        let cause = "Could not start recording: audio unavailable";
        // The same text before capture is not a completion.
        let state = RecordingState::default();
        state.begin_closing();
        assert_eq!(state.lifecycle().record_launch_error(LaunchError::Setup(cause.into())), cause);
        assert_eq!(finalize_on_exit(&state), Ok(()));
        assert_eq!(state.completions.load(Ordering::SeqCst), 0);

        for saved in [false, true] {
            let state = RecordingState::default();
            let session = stand_in_session(idle_handler(EndBoundary::default()), Path::new("demo.mp4"), saved);
            finish_stand_in_capture(&session);
            assert_eq!(state.begin_closing(), Some(0));
            let failure = failed_setup(cause.into(), stop_session(session));
            let expected = if saved {
                format!("Recording failed: {cause} / Video saved: demo.mp4")
            } else {
                cause.to_string()
            };
            assert_eq!(state.lifecycle().record_launch_error(failure), expected);
            assert!(state.lifecycle().status.settings.is_none());
            assert_eq!(finalize_on_exit(&state), Err(expected));
            assert_eq!(state.completions.load(Ordering::SeqCst), 1);
        }
    }

    #[cfg(windows)]
    #[test]
    fn failed_encoder_start_counts_as_a_completion_for_exit_and_hotkey() {
        let error = "Recording failed: encoder rejected startup";
        let mut start_failure = RecordingLifecycle { session_serial: 1, ..Default::default() };
        start_failure.record_start_error(error.into());
        let expected_status = serde_json::to_value(start_failure.snapshot()).unwrap();

        for (from_window, closing_first) in [(false, true), (false, false), (true, false)] {
            let state = RecordingState::default();
            let begin_closing = || {
                if from_window { state.begin_closing_from_window() } else { state.begin_closing() }
            };
            let mut handler = idle_handler(EndBoundary::default());
            handler.record_pipeline_error("encoder rejected startup".into());
            let session = stand_in_session(handler, Path::new("encoder-start-close.mp4"), false);
            finish_stand_in_capture(&session);

            let mut lifecycle = state.lifecycle();
            lifecycle.session_serial = 1;
            lifecycle.session = Some(session);
            let before = HotkeyPress::now(&state, false);
            if closing_first {
                assert_eq!(begin_closing(), Some(0));
            }
            assert_eq!(lifecycle.confirm_encoder(None), Err(error.to_string()));
            assert!(lifecycle.session.is_none());
            let completions = state.completions.load(Ordering::SeqCst);
            assert_eq!(completions, 1);
            assert_eq!(before.action_for_session(None, completions), HotkeyAction::Ignore);
            let after = HotkeyPress::now(&state, false);
            assert_eq!(after.action_for_session(None, completions), HotkeyAction::Start);
            assert_eq!(serde_json::to_value(lifecycle.snapshot()).unwrap(), expected_status);
            drop(lifecycle);

            if !closing_first {
                assert_eq!(begin_closing(), Some(1));
            }
            let exit_result = if closing_first || from_window { Err(error.to_string()) } else { Ok(()) };
            for _ in 0..2 {
                assert_eq!(finalize_on_exit(&state), exit_result);
                assert_eq!(state.completions.load(Ordering::SeqCst), 1);
                assert_eq!(serde_json::to_value(state.lifecycle().snapshot()).unwrap(), expected_status);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn only_an_accepted_start_writes_the_input_log_even_if_an_image_arrived() {
        let directory = temporary_directory("encoder-start-log");
        fs::create_dir_all(&directory).unwrap();
        let output = directory.join("demo.mp4");
        for failed in [true, false] {
            let log = input_log::tests::test_log();
            let mut handler = idle_handler(log.clock.end.clone());
            let origin = Instant::now();
            handler.first_frame = log.clock.origin.clone();
            handler.first_frame.set(origin).unwrap();
            handler.timeline = Some(timeline_from(origin, 0));
            if failed {
                handler.record_pipeline_error("encoder rejected the image".into());
            }
            let mut session = stand_in_session(handler, &output, !failed);
            session.input_log = Some(log);
            finish_stand_in_capture(&session);
            let mut session = Some(session);
            let result = accept_encoder_start(&mut session, None, Duration::ZERO, Duration::ZERO);
            if failed {
                assert_eq!(result, Err("Recording failed: encoder rejected the image".into()));
                assert!(session.is_none());
                assert!(!input_log::path(&output).exists());
            } else {
                // The capture ended while the first image was still pending. Timeout accepts it.
                assert_eq!(result, Ok(()));
                stop_session(session.unwrap()).unwrap();
                assert!(input_log::path(&output).is_file());
            }
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_display_change_redraws_only_an_idle_outline() {
        let state = RecordingState::default();
        let region = RegionState::default();
        let session = stand_in_session(idle_handler(EndBoundary::default()), Path::new("demo.mp4"), true);
        {
            let mut lifecycle = state.lifecycle();
            lifecycle.guide = Some(crate::region::tests::guide_without_lines());
            lifecycle.session = Some(session);
        }
        state.redraw_region_guide(&region);
        assert!(state.lifecycle().guide.is_some(), "the outline of a recording was removed");
        stop_session(state.lifecycle().session.take().unwrap()).unwrap();
        // Nothing is selected, so no new outline follows.
        state.redraw_region_guide(&region);
        assert!(state.lifecycle().guide.is_none(), "the old idle outline stayed");
    }

    #[cfg(windows)]
    #[test]
    fn display_changes_share_one_waiting_redraw_and_none_is_lost() {
        let state = RecordingState::default();
        let region = RegionState::default();
        let requests = |count| {
            let mut started = 0;
            for _ in 0..count {
                region.request_redraw(|| started += 1);
            }
            started
        };
        std::thread::scope(|scope| {
            // A long start or stop holds the lock.
            let lifecycle = state.lifecycle();
            assert_eq!(requests(3), 1, "each change started a worker");
            let worker = scope.spawn(|| state.redraw_region_guide(&region));
            assert_eq!(requests(3), 0, "a second worker waits for the lock");
            drop(lifecycle);
            worker.join().unwrap();
        });
        assert_eq!(requests(3), 1, "a change after the redraw was lost");
    }

    #[cfg(windows)]
    #[test]
    fn a_start_that_ended_during_setup_waits_only_for_an_image_that_was_sent() {
        const LONG: Duration = Duration::from_secs(10);
        const SHORT: Duration = Duration::from_millis(200);
        for (sent, limit) in [(false, LONG), (true, SHORT)] {
            let end = EndBoundary::default();
            let mut handler = idle_handler(end.clone());
            let ready = Instant::now();
            let mut timeline = timeline_from(ready, 0);
            if sent {
                timeline.record_submission(0, ready);
            }
            handler.timeline = Some(timeline);
            end.end(ready, None);
            let mut session = Some(stand_in_session(handler, Path::new("demo.mp4"), true));
            let asked = Instant::now();
            assert_eq!(accept_encoder_start(&mut session, None, limit, limit), Ok(()));
            let waited = asked.elapsed();
            if sent {
                assert!(waited >= SHORT, "did not wait for the image that was sent");
            } else {
                assert!(waited < Duration::from_secs(1), "waited {waited:?} for an image that cannot come");
            }
            assert_eq!(stop_session(session.unwrap()), Ok("demo.mp4".into()));
        }
    }

    #[cfg(windows)]
    #[test]
    fn an_early_frame_sets_elapsed_and_duration_without_changing_the_hotkey_boundary() {
        let mut session = stand_in_session(idle_handler(EndBoundary::default()), Path::new("demo.mp4"), false);
        let installed = session.started_at;
        let first = installed - Duration::from_secs(4);
        let first_frame = FirstFrameSignal::default();
        first_frame.set(first).unwrap();
        session.account_for_first_frame(&first_frame);
        assert_eq!(session.started_at, installed);
        assert_eq!(session.recording_started_at(), first);

        let press = HotkeyPress {
            request: 0,
            at: installed - Duration::from_secs(1),
            completions: 0,
            selecting_region: false,
            target: Err(""),
        };
        assert_eq!(press.action_for_session(Some(&session), 0), HotkeyAction::Ignore);

        // A limit that elapsed during setup stops immediately, even if the sender has gone away.
        let (timer, receiver) = mpsc::channel();
        session.arm_time_limit(7, timer).unwrap();
        session.time_limit.take();
        assert_eq!(wait_for_time_limit(receiver, Duration::from_secs(3), |_| false), Some(7));

        let mut lifecycle = RecordingLifecycle { session: Some(session), ..Default::default() };
        let before = first.elapsed().as_millis() as u64;
        let elapsed = lifecycle.snapshot().elapsed_ms;
        assert!((before..=first.elapsed().as_millis() as u64).contains(&elapsed));
        assert!(stop_session(lifecycle.session.take().unwrap()).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn a_setup_timeout_during_encoder_wait_accepts_a_pending_image_but_not_an_error() {
        let limit = Duration::from_secs(1);
        for failed in [false, true] {
            let end = EndBoundary::default();
            let handler = idle_handler(end.clone());
            let first = handler.first_frame.clone();
            end.limit_setup(&first, limit);
            let mut session = stand_in_session(handler, Path::new("demo.mp4"), !failed);
            session.started_at = Instant::now() - Duration::from_secs(2);
            session.account_for_first_frame(&first);
            assert_eq!(session.recording_started_at(), session.started_at);

            // The first image was captured before installation but published during the wait.
            let early = session.started_at - Duration::from_millis(600);
            let ActiveCapture::Lossy { control, .. } = &session.capture else { unreachable!() };
            {
                let callback = control.callback();
                let mut handler = callback.lock();
                first.set(early).unwrap();
                handler.timeline = Some(timeline_from(early, 0));
                assert_eq!(end.observe(Instant::now()), Some(&(early + limit)));
                if failed {
                    handler.record_pipeline_error("encoder rejected startup".into());
                }
            }
            finish_stand_in_capture(&session);
            let mut lifecycle = RecordingLifecycle { session: Some(session), ..Default::default() };
            let result = lifecycle.confirm_encoder(Some(limit));
            if failed {
                assert_eq!(result, Err("Recording failed: encoder rejected startup".into()));
                assert!(lifecycle.session.is_none());
                assert!(!lifecycle.status.stopped_by_time_limit);
                continue;
            }
            result.unwrap();
            let mut session = lifecycle.session.take().unwrap();
            session.finish_cli_setup();
            let (timer, receiver) = mpsc::channel();
            session.arm_time_limit(7, timer).unwrap();
            assert_eq!(receiver.try_recv(), Ok((7, early)));
            let (cause, _) = session.stop_options(StopCause::Manual, WindowRestore::Allowed);
            assert_eq!(cause, StopCause::TimeLimit);
            assert_eq!(stop_session(session), Ok("demo.mp4".into()));
        }
    }

    #[cfg(windows)]
    #[test]
    fn an_absent_or_late_first_frame_keeps_the_installation_clock() {
        for frame_already_published in [false, true] {
            let mut session = stand_in_session(idle_handler(EndBoundary::default()), Path::new("demo.mp4"), false);
            let installed = session.started_at;
            let later = installed + Duration::from_millis(100);
            let first_frame = FirstFrameSignal::default();
            session.capture.end_boundary().limit_setup(&first_frame, Duration::from_secs(5));
            if frame_already_published {
                first_frame.set(later).unwrap();
            }
            session.account_for_first_frame(&first_frame);
            assert_eq!(session.recording_started_at(), installed);
            session.finish_cli_setup();
            let (timer, receiver) = mpsc::channel();
            session.arm_time_limit(7, timer).unwrap();
            if !frame_already_published {
                // Publication after handoff cannot change the clock, even for an earlier frame.
                first_frame.set(installed - Duration::from_millis(100)).unwrap();
            }
            assert_eq!(receiver.try_recv(), Ok((7, installed)));
            assert_eq!(session.recording_started_at(), installed);
            assert!(stop_session(session).is_err());
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_cli_startup_wait_uses_only_the_time_left_since_session_start() {
        let limit = Some(Duration::from_secs(3));
        assert_eq!(encoder_wait_limit(FIRST_IMAGE_WAIT, limit, Duration::ZERO), FIRST_IMAGE_WAIT);
        let elapsed = Duration::from_millis(2_500);
        for wait in [FIRST_IMAGE_WAIT, ENCODER_SETUP_WAIT] {
            assert_eq!(encoder_wait_limit(wait, None, elapsed), wait);
            assert_eq!(encoder_wait_limit(wait, limit, elapsed), Duration::from_millis(500));
            assert_eq!(encoder_wait_limit(wait, limit, Duration::from_secs(4)), Duration::ZERO);
        }
        for (use_first_frame, in_setup) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut current = stand_in_session(idle_handler(EndBoundary::default()), Path::new("demo.mp4"), false);
            if use_first_frame {
                let first_frame = FirstFrameSignal::default();
                first_frame.set(current.started_at - Duration::from_secs(4)).unwrap();
                current.account_for_first_frame(&first_frame);
            } else {
                current.started_at = Instant::now() - Duration::from_secs(4);
            }
            let ActiveCapture::Lossy { control, .. } = &current.capture else { unreachable!() };
            let callback = control.callback();
            let mut session = Some(current);
            let setup = in_setup.then(|| callback.lock());
            let asked = Instant::now();
            assert_eq!(accept_encoder_start(&mut session, limit, FIRST_IMAGE_WAIT, ENCODER_SETUP_WAIT), Ok(()));
            drop(setup);
            assert!(asked.elapsed() < Duration::from_secs(1),
                "waited past the limit, used first frame: {use_first_frame}, in setup: {in_setup}");
            assert!(stop_session(session.unwrap()).is_err());
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_failed_encoder_fails_the_start_and_a_silent_one_does_not_hold_it_up() {
        const LONG: Duration = Duration::from_secs(10);
        const SHORT: Duration = Duration::from_millis(50);
        let output = Path::new("demo.mp4");
        // The encoder fails while the start waits: before its setup, or shortly after a setup that
        // takes longer than the wait for an image.
        for (in_setup, image_limit) in [(false, LONG), (true, SHORT)] {
            let mut session = Some(stand_in_session(idle_handler(EndBoundary::default()), output, false));
            let ActiveCapture::Lossy { control, .. } = &session.as_ref().unwrap().capture else { unreachable!() };
            let callback = control.callback();
            let (locked, wait) = mpsc::channel();
            std::thread::spawn(move || {
                let lock = in_setup.then(|| callback.lock());
                locked.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(300));
                drop(lock);
                std::thread::sleep(Duration::from_millis(100));
                callback.lock().record_pipeline_error("Failed to initialize the encoder: none".to_string());
            });
            wait.recv().unwrap();
            let asked = Instant::now();
            assert_eq!(
                accept_encoder_start(&mut session, None, image_limit, LONG),
                Err("Recording failed: Failed to initialize the encoder: none".to_string()),
                "in setup: {in_setup}"
            );
            assert!(session.is_none());
            assert!(asked.elapsed() < Duration::from_secs(5));
        }

        // An encoder that hangs in its setup holds the lock, and a minimized window sends no image.
        for (in_setup, setup_limit) in [(true, SHORT), (false, LONG)] {
            let mut session = Some(stand_in_session(idle_handler(EndBoundary::default()), output, false));
            let ActiveCapture::Lossy { control, .. } = &session.as_ref().unwrap().capture else { unreachable!() };
            let callback = control.callback();
            let (locked, wait) = mpsc::channel();
            let encoder = std::thread::spawn(move || {
                let lock = in_setup.then(|| callback.lock());
                locked.send(()).unwrap();
                std::thread::sleep(Duration::from_secs(2));
                drop(lock);
            });
            wait.recv().unwrap();
            let asked = Instant::now();
            assert_eq!(accept_encoder_start(&mut session, None, SHORT, setup_limit), Ok(()));
            assert!(asked.elapsed() < Duration::from_secs(1), "the start waited, in setup: {in_setup}");
            encoder.join().unwrap();
            assert!(stop_session(session.expect("the recording goes on")).is_err());
        }
    }

    #[cfg(windows)]
    #[test]
    fn releasing_a_frame_alone_does_not_confirm_encoder_startup() {
        let mut handler = idle_handler(EndBoundary::default());
        assert_eq!(handler.encoder_works(), None);
        let mut timeline = timeline_from(Instant::now(), 0);
        handler.send_buffer.writable().push(1);
        handler.timeline = Some(timeline);
        assert_eq!(handler.encoder_works(), None, "nothing was sent");
        let sent = handler.send_buffer.current.pixels.clone();
        timeline.record_submission(0, Instant::now());
        handler.timeline = Some(timeline);
        assert_eq!(handler.encoder_works(), None, "the encoder has not read the image");
        // A newer image waits in its own buffer.
        handler.send_buffer.writable().push(2);
        handler.timeline.as_mut().unwrap().pending = Some(1);
        assert_eq!(handler.encoder_works(), None, "only an unsent image is free");
        drop(sent);
        assert_eq!(handler.encoder_works(), None, "a released buffer does not prove sample delivery");
        handler.record_pipeline_error("lost".to_string());
        assert_eq!(handler.encoder_works(), Some(false));
    }

    #[test]
    fn time_limit_stops_only_the_session_it_was_armed_for() {
        assert!(time_limit_applies(true, 3, 3));
        assert!(!time_limit_applies(true, 4, 3));
        assert!(!time_limit_applies(false, 3, 3));
    }

    #[cfg(windows)]
    #[test]
    fn bgra_packing_keeps_channels_and_skips_row_padding_in_both_orders() {
        let packed: Vec<u8> = (1..=36).collect();
        let reversed: Vec<u8> = packed.as_chunks::<12>().0.iter().rev().flatten().copied().collect();
        for pitch in [12, 16] {
            let mut source = Vec::new();
            for row in packed.as_chunks::<12>().0 {
                source.extend_from_slice(row);
                source.extend(std::iter::repeat_n(0xee, pitch - 12));
            }
            for (bottom_up, expected) in [(false, &packed), (true, &reversed)] {
                let mut output = vec![0xff; 36];
                pack_bgra_rows(&source, pitch, (3, 3), (3, 3), bottom_up, &mut output).unwrap();
                assert_eq!(&output, expected, "pitch={pitch}, bottom_up={bottom_up}");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn bgra_packing_crops_at_top_left_and_clears_reused_padding() {
        let source: Vec<u8> = (1..=36).collect();
        let rows = [&source[0..8], &source[12..20], &source[24..32], &[0; 8]];
        for bottom_up in [false, true] {
            let mut expected: Vec<u8> = rows.concat();
            if bottom_up {
                expected = expected.as_chunks::<8>().0.iter().rev().flatten().copied().collect();
            }
            let mut output = vec![0xff; 32];
            pack_bgra_rows(&source, 12, (3, 3), (2, 4), bottom_up, &mut output).unwrap();
            assert_eq!(output, expected);

            // In the same output buffer, pad the side with black and cut off the extra bottom rows.
            let narrow: Vec<u8> = (1..=32).collect();
            let mut expected = [&narrow[0..8], &[0; 4], &narrow[8..16], &[0; 4]].concat();
            if bottom_up {
                expected = expected.as_chunks::<12>().0.iter().rev().flatten().copied().collect();
            }
            output.resize(24, 0xff);
            pack_bgra_rows(&narrow, 8, (2, 4), (3, 2), bottom_up, &mut output).unwrap();
            assert_eq!(output, expected);
        }
    }

    #[cfg(windows)]
    #[test]
    fn bgra_packing_accepts_a_single_pixel_row_and_skips_padding() {
        for bottom_up in [false, true] {
            let mut output = Vec::new();
            pack_bgra_rows(&[1, 2, 3, 4, 0xee, 0xee, 0xee, 0xee], 8,
                (1, 1), (1, 1), bottom_up, &mut output).unwrap();
            assert_eq!(output, [1, 2, 3, 4]);
        }
    }

    #[cfg(windows)]
    #[test]
    fn bgra_packing_rejects_invalid_extents_before_changing_output() {
        let mut output = vec![7, 8, 9];
        for (pixels, pitch, source, target) in [
            (&[0_u8; 8][..], 4, (0, 1), (1, 1)),
            (&[0_u8; 8][..], 4, (1, 1), (1, 0)),
            (&[0_u8; 8][..], 3, (1, 2), (1, 2)),
            (&[0_u8; 7][..], 4, (1, 2), (1, 2)),
            (&[0_u8; 8][..], usize::MAX, (1, 2), (1, 2)),
            (&[0_u8; 4][..], 4, (1, 1), (u32::MAX, u32::MAX)),
        ] {
            assert!(pack_bgra_rows(pixels, pitch, source, target, true, &mut output).is_err());
            assert_eq!(output, [7, 8, 9]);
        }
    }

    fn region(x: u32, y: u32, width: u32, height: u32) -> CaptureRegion {
        CaptureRegion {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn region_start_accepts_an_even_rectangle_up_to_the_monitor_edge() {
        assert_eq!(region(100, 50, 640, 360).check_on_monitor(1920, 1080), Ok(()));
        assert_eq!(region(1280, 720, 640, 360).check_on_monitor(1920, 1080), Ok(()));
        assert_eq!(region(0, 0, 1920, 1080).check_on_monitor(1920, 1080), Ok(()));
        assert_eq!(region(7, 3, 2, 2).check_on_monitor(1920, 1080), Ok(()));
    }

    #[test]
    fn region_start_rejects_a_rectangle_beyond_the_monitor_without_overflowing() {
        let outside = Err("The selected region is outside the screen. Select the region again".to_string());
        assert_eq!(region(1281, 720, 640, 360).check_on_monitor(1920, 1080), outside);
        assert_eq!(region(1280, 721, 640, 360).check_on_monitor(1920, 1080), outside);
        assert_eq!(region(u32::MAX, 0, 640, 360).check_on_monitor(1920, 1080), outside);
        assert_eq!(region(0, u32::MAX - 1, 640, 360).check_on_monitor(1920, 1080), outside);
    }

    #[test]
    fn region_start_rejects_an_odd_or_empty_size() {
        let bad_size = Err("The region width and height must be even numbers of 2 or more".to_string());
        for (width, height) in [(641, 360), (640, 359), (0, 360), (640, 0), (1, 1)] {
            assert_eq!(
                region(0, 0, width, height).check_on_monitor(1920, 1080),
                bad_size,
                "{width}x{height}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn region_is_read_back_only_while_the_whole_rectangle_fits_the_frame() {
        let selected = Some(region(100, 50, 640, 360));
        assert_eq!(readback_size(selected, 740, 410), Ok((640, 360)));
        assert_eq!(readback_size(selected, 1920, 1080), Ok((640, 360)));
        let no_longer_fits = Err(
            "The screen resolution changed and the region no longer fits on the screen, so the recording ended"
                .to_string(),
        );
        assert_eq!(readback_size(selected, 739, 410), no_longer_fits);
        assert_eq!(readback_size(selected, 740, 409), no_longer_fits);
        assert_eq!(readback_size(None, 1920, 1080), Ok((1920, 1080)));
    }

    #[cfg(windows)]
    #[test]
    fn region_target_size_is_the_rectangle_without_looking_up_the_monitor() {
        // Even for a monitor index that does not exist, return the region dimensions as they are.
        let target = CaptureTarget::Region {
            monitor_index: 99,
            x: 100,
            y: 50,
            width: 640,
            height: 360,
        };
        assert_eq!(target_dimensions(Some(&target)), Some((640, 360)));
    }

    #[test]
    fn a_reassigned_monitor_number_requires_the_selected_name_and_device_path() {
        let expected: ExpectedMonitor = serde_json::from_value(serde_json::json!({
            "name": "Display", "devicePath": "monitor-a",
        }))
        .unwrap();
        for (name, device_path, same) in [
            ("Display", "monitor-a", true),
            ("Display", "monitor-b", false),
            ("Other", "monitor-a", false),
            ("Display", "", false),
        ] {
            let result = check_monitor_identity(Some(&expected), || {
                Some((name.to_string(), device_path.to_string()))
            });
            assert_eq!(result, if same { Ok(()) } else { Err(MONITOR_NOT_FOUND.to_string()) });
        }
        assert_eq!(
            check_monitor_identity(Some(&expected), || None),
            Err(MONITOR_NOT_FOUND.to_string())
        );

        let expected = ExpectedMonitor { device_path: String::new(), ..expected };
        assert!(check_monitor_identity(Some(&expected), || Some(("Display".into(), "".into()))).is_ok());
        assert!(check_monitor_identity(Some(&expected), || Some(("Other".into(), "".into()))).is_err());
        assert!(check_monitor_identity(Some(&expected), || Some(("Display".into(), "monitor-b".into()))).is_err());
        assert!(check_monitor_identity(None, || panic!("CLI start does not look up identity")).is_ok());
    }

    #[test]
    fn a_monitor_without_a_name_is_identified_by_its_device_name() {
        let named = ("Display".to_string(), "monitor-a".to_string());
        assert_eq!(
            identity_or_device_name(Ok::<_, &str>(named.clone()), || panic!("the name is known")),
            Ok(named)
        );
        let unnamed = |device: &str| identity_or_device_name(Err("no path"), || Ok(device.to_string()));
        let first = unnamed(r"\\.\DISPLAY1");
        assert_eq!(first, Ok((String::new(), r"\\.\DISPLAY1".to_string())));

        let (name, device_path) = first.unwrap();
        let expected = ExpectedMonitor { name, device_path };
        assert_eq!(check_monitor_identity(Some(&expected), || unnamed(r"\\.\DISPLAY1").ok()), Ok(()));
        assert!(check_monitor_identity(Some(&expected), || unnamed(r"\\.\DISPLAY2").ok()).is_err());
        assert_eq!(identity_or_device_name(Err("no path"), || Err("no device")), Err("no device"));
    }

    #[cfg(windows)]
    #[test]
    fn only_the_gui_monitor_listing_includes_the_device_path() {
        let info = MonitorInfo { index: 1, name: "Display".into(), primary: true, width: 800, height: 600 };
        let mut expected = serde_json::json!({
            "index": 1, "name": "Display", "primary": true, "width": 800, "height": 600,
        });
        assert_eq!(serde_json::to_value(&info).unwrap(), expected);
        expected["devicePath"] = serde_json::json!("monitor-a");
        let entry = GuiMonitorInfo { info, device_path: "monitor-a".into() };
        assert_eq!(serde_json::to_value(entry).unwrap(), expected);
    }

    #[test]
    fn hotkey_keeps_the_monitor_identity_from_the_target_at_the_press() {
        let state = RecordingState::default();
        let first = CaptureTarget::Monitor { monitor_index: 1 };
        let second = CaptureTarget::Region { monitor_index: 2, x: 0, y: 0, width: 20, height: 20 };
        let expected = ExpectedMonitor { name: "Display".into(), device_path: "monitor-a".into() };
        let other = ExpectedMonitor { device_path: "monitor-b".into(), ..expected.clone() };
        state.set_hotkey_target(Some(first.clone()), Some(expected.clone()), None);
        let press = HotkeyPress::now(&state, false);
        state.set_hotkey_target(Some(second.clone()), Some(other.clone()), None);
        assert!(matches!(
            press.target, Ok(StartTarget::Selected(target, Some(identity)))
                if target == first && identity == expected
        ));
        assert!(matches!(
            state.hotkey_target().start_target(), Ok(StartTarget::Selected(target, Some(identity)))
                if target == second && identity == other
        ));
    }

    #[test]
    fn hotkey_requires_a_gui_target_at_startup_and_after_clearing() {
        let state = RecordingState::default();
        assert!(state.hotkey_target().start_target().is_err());

        let window = CaptureTarget::Window { hwnd: 42 };
        state.set_hotkey_target(Some(window.clone()), None, None);
        assert!(matches!(
            state.hotkey_target().start_target(),
            Ok(StartTarget::Selected(target, None)) if target == window
        ));

        state.set_hotkey_target(None, None, None);
        assert_eq!(
            state.hotkey_target().start_target().err(),
            Some("Select a recording target before using the hotkey")
        );

        state.set_hotkey_target(Some(window.clone()), None, None);
        assert!(matches!(
            state.hotkey_target().start_target(),
            Ok(StartTarget::Selected(target, None)) if target == window
        ));
    }

    #[test]
    fn a_hotkey_press_acts_on_the_state_at_the_press() {
        let before = Instant::now();
        let at = before + Duration::from_secs(1);
        let after = at + Duration::from_secs(1);
        for selecting_region in [false, true] {
            let press = HotkeyPress { request: 0, at, completions: 3, selecting_region, target: Err("") };
            let idle = if selecting_region { HotkeyAction::Ignore } else { HotkeyAction::Start };
            assert_eq!(press.action(None, 3), idle);
            // The session is also there when the capture ended by itself.
            assert_eq!(press.action(Some(before), 3), HotkeyAction::Stop);
            // A start or a stop finished while the press waited for the lock.
            assert_eq!(press.action(Some(after), 3), HotkeyAction::Ignore);
            assert_eq!(press.action(None, 4), HotkeyAction::Ignore);
            assert_eq!(press.action(Some(after), 4), HotkeyAction::Ignore);
        }
    }

    #[test]
    fn a_late_target_write_cannot_replace_a_retry_or_cancel_its_press() {
        let state = RecordingState::default();
        let publish = |hwnd, revision| state.publish_hotkey_target(
            Some(CaptureTarget::Window { hwnd }), None, Some(Channel::new(|_| Ok(()))), Some(revision), false,
        );
        // The first write was accepted, but its reply never reached the UI.
        assert!(publish(41, 0).applied);
        let conflict = publish(42, 0);
        assert!(!conflict.applied);
        let retry = publish(42, conflict.revision);
        assert!(retry.applied);
        let press = HotkeyPress::now(&state, false);
        let id = press.request;
        assert!(state.hotkey_target().request_start(press).is_some());
        let late = publish(41, conflict.revision);
        assert!(!late.applied);
        assert_eq!(late.revision, retry.revision);
        assert!(matches!(
            state.hotkey_target().take_start(id, None, 0),
            Some(StartTarget::Selected(CaptureTarget::Window { hwnd: 42 }, None))
        ));
    }

    #[test]
    fn a_refresh_preserves_a_press_only_for_the_same_region_and_display() {
        let state = RecordingState::default();
        let publish = |x, path: &str, revision, refresh| state.publish_hotkey_target(
            Some(CaptureTarget::Region { monitor_index: 1, x, y: 0, width: 40, height: 20 }),
            Some(ExpectedMonitor { name: "Display".into(), device_path: path.into() }),
            Some(Channel::new(|_| Ok(()))), Some(revision), refresh,
        );
        let mut reply = publish(0, "a", 0, false);
        for (x, path, refresh, kept) in [
            (0, "a", true, true),
            (2, "a", true, false),
            (2, "b", true, false),
            (2, "b", false, false),
        ] {
            let press = HotkeyPress::now(&state, false);
            let id = press.request;
            assert!(state.hotkey_target().request_start(press).is_some());
            reply = publish(x, path, reply.revision, refresh);
            assert!(reply.applied);
            assert_eq!(state.hotkey_target().take_start(id, None, 0).is_some(), kept);
        }
    }

    #[test]
    fn a_hotkey_confirmation_belongs_to_one_press_and_one_publication() {
        let state = RecordingState::default();
        let publish = |hwnd| {
            state.set_hotkey_target(Some(CaptureTarget::Window { hwnd }), None, Some(Channel::new(|_| Ok(()))));
        };
        publish(42);
        let before = HotkeyPress::now(&state, false);
        publish(43);
        assert!(state.hotkey_target().request_start(before).is_none());

        let request = || {
            let press = HotkeyPress::now(&state, false);
            let id = press.request;
            assert!(state.hotkey_target().request_start(press).is_some());
            id
        };
        let old = request();
        publish(42);
        publish(43);
        assert!(state.hotkey_target().take_start(old, None, 0).is_none());
        let first = request();
        let second = request();
        let mut target = state.hotkey_target();
        assert!(target.take_start(first, None, 0).is_none());
        assert!(matches!(
            target.take_start(second, None, 0),
            Some(StartTarget::Selected(CaptureTarget::Window { hwnd: 43 }, None))
        ));
        assert!(target.take_start(second, None, 0).is_none());
    }

    #[test]
    fn cli_stop_cancels_earlier_presses_even_without_an_active_recording() {
        let state = RecordingState::default();
        state.set_hotkey_target(Some(CaptureTarget::Window { hwnd: 42 }), None, Some(Channel::new(|_| Ok(()))));
        let early = HotkeyPress::now(&state, false);
        assert_eq!(state.lifecycle_for_cli_stop().completed_result(), Err("Not recording".into()));
        assert!(state.hotkey_target().request_start(early).is_none());

        let saved = Ok("saved.mp4".into());
        state.lifecycle().retain_completion(&saved, StopCause::TimeLimit);
        for answered in [false, true] {
            let press = HotkeyPress::now(&state, false);
            let request = press.request;
            let (_, reply) = state.hotkey_target().request_start(press).unwrap();
            if answered {
                state.hotkey_target().answer_start(request, true);
            }
            let lifecycle = state.lifecycle_for_cli_stop();
            assert_eq!(lifecycle.completed_result(), saved);
            assert!(lifecycle.status.stopped_by_time_limit);
            let mut target = state.hotkey_target();
            target.answer_start(request, true);
            assert_eq!(reply.try_recv().ok(), answered.then_some(true));
            assert!(target.take_start(request, None, 1).is_none());
        }
    }

    #[test]
    fn a_missing_target_keeps_the_last_result_and_ignores_canceled_presses() {
        let state = RecordingState::default();
        let mut lifecycle = state.lifecycle();
        let key = Arc::new(crate::hotkey::parse("F5").unwrap());
        let registered = Arc::downgrade(&key);
        let removed = crate::hotkey::Registration::new();
        for result in [Ok("saved.mp4".into()), Err("Recording failed: Video saved: saved.mp4".into())] {
            lifecycle.retain_completion(&result, StopCause::Manual);
            let revision = lifecycle.revision();
            let stale = HotkeyPress::now(&state, false);
            let current = HotkeyPress::now(&state, false);
            let target = state.hotkey_target();
            assert!(!target.check_target(&stale, &registered, &mut lifecycle).unwrap());
            assert!(!target.check_target(&current, &removed, &mut lifecycle).unwrap());
            assert!(lifecycle.revision() == revision);
            let error = target.check_target(&current, &registered, &mut lifecycle).unwrap_err();
            assert_eq!(lifecycle.snapshot().confirmation_error, Some(error.as_str()));
            assert_eq!(lifecycle.completed_result(), result);
            assert_eq!(lifecycle.failure_serial, revision.failure_serial);
        }
    }

    #[test]
    fn confirmation_failure_keeps_startup_recovery_until_the_next_attempt() {
        let state = RecordingState::default();
        let mut lifecycle = state.lifecycle();
        let error = "Recording failed: encoder stopped / Output reserved. Check the file and retry with another name: /tmp/partial.mp4";
        lifecycle.record_start_error(error.into());
        let serial = lifecycle.failure_serial;
        lifecycle.record_confirmation_error(1, HOTKEY_CONFIRM_EXPIRED);
        let snapshot = lifecycle.snapshot();
        assert_eq!(snapshot.status.error.as_deref(), Some(error));
        assert_eq!(snapshot.confirmation_error, Some(HOTKEY_CONFIRM_EXPIRED));
        assert_eq!(snapshot.revision.failure_serial, serial);
        assert_eq!(lifecycle.completed_result(), Err(error.into()));
        lifecycle.reset_for_start(&state).unwrap();
        lifecycle.record_start_error("Target unavailable".into());
        assert_eq!(lifecycle.completed_result(), Err("Target unavailable".into()));
        assert!(lifecycle.snapshot().confirmation_error.is_none());
    }

    #[test]
    fn confirmation_failure_keeps_the_completed_result_and_its_acknowledgement() {
        let state = RecordingState::default();
        let mut lifecycle = state.lifecycle();
        lifecycle.record_confirmation_error(1, HOTKEY_CONFIRM_EXPIRED);
        assert_eq!(lifecycle.completed_result(), Err(HOTKEY_CONFIRM_EXPIRED.into()));
        for result in [Ok("saved.mp4".into()), Err("Recording failed / Video saved: saved.mp4".into())] {
            lifecycle.retain_completion(&result, StopCause::TimeLimit);
            lifecycle.acknowledged_failure_serial = lifecycle.failure_serial;
            let previous = lifecycle.revision();
            lifecycle.record_confirmation_error(2, HOTKEY_CONFIRM_EXPIRED);
            let status = lifecycle.start_if_current(Some(previous), |_| panic!("stale countdown")).unwrap();
            assert_eq!(status.confirmation_error, Some(HOTKEY_CONFIRM_EXPIRED));
            assert_eq!(status.revision.failed_confirmation, Some(2));
            assert_eq!(status.revision.failure_serial, lifecycle.acknowledged_failure_serial);
            assert!(status.status.stopped_by_time_limit);
            assert_eq!(lifecycle.completed_result(), result);
            lifecycle.reset_for_start(&state).unwrap();
            assert!(lifecycle.snapshot().confirmation_error.is_none());
            assert!(lifecycle.revision().failed_confirmation.is_none());
        }
    }

    #[test]
    fn a_hotkey_timeout_is_distinct_from_a_cancel_and_late_replies_cannot_authorize_a_retry() {
        let state = RecordingState::default();
        state.set_hotkey_target(Some(CaptureTarget::Window { hwnd: 42 }), None, Some(Channel::new(|_| Ok(()))));
        let request = || {
            let press = HotkeyPress::now(&state, false);
            let id = press.request;
            let (_, reply) = state.hotkey_target().request_start(press).unwrap();
            (id, reply)
        };
        let expired = Instant::now() - HOTKEY_CONFIRM_TIMEOUT;
        let (old, reply) = request();
        assert_eq!(check_hotkey_reply(expired, reply.recv_timeout(Duration::ZERO)), Err(HOTKEY_CONFIRM_EXPIRED));
        let (cancel, reply) = request();
        state.hotkey_target().answer_start(old, true);
        state.hotkey_target().answer_start(cancel, false);
        assert_eq!(check_hotkey_reply(Instant::now(), reply.recv_timeout(Duration::ZERO)), Ok(false));
        let (_, abandoned) = request();
        let (current, reply) = request();
        assert_eq!(check_hotkey_reply(Instant::now(), abandoned.recv_timeout(Duration::ZERO)), Ok(false));
        state.hotkey_target().answer_start(current, true);
        assert_eq!(check_hotkey_reply(expired, reply.recv_timeout(Duration::ZERO)), Err(HOTKEY_CONFIRM_EXPIRED));
        let (retry, reply) = request();
        state.hotkey_target().answer_start(retry, true);
        assert_eq!(check_hotkey_reply(Instant::now(), reply.recv_timeout(Duration::ZERO)), Ok(true));
    }

    #[test]
    fn a_delayed_hotkey_confirmation_cannot_act_on_a_different_session() {
        let state = RecordingState::default();
        state.set_hotkey_target(Some(CaptureTarget::Window { hwnd: 42 }), None, Some(Channel::new(|_| Ok(()))));
        let request = || {
            let press = HotkeyPress::now(&state, false);
            let id = press.request;
            assert!(state.hotkey_target().request_start(press).is_some());
            id
        };
        let ended = request();
        assert!(state.hotkey_target().take_start(ended, None, 1).is_none());
        let pending = request();
        let started = Instant::now();
        assert!(state.hotkey_target().take_start(pending, Some(started), 0).is_none());
        let unresponsive = request();
        let stop = HotkeyPress::now(&state, true);
        assert_eq!(stop.action(Some(started), 0), HotkeyAction::Stop);
        assert!(state.hotkey_target().take_start(unresponsive, None, 0).is_none());
    }

    #[test]
    fn a_selection_after_the_hotkey_press_does_not_count() {
        let state = RecordingState::default();
        let window = CaptureTarget::Window { hwnd: 42 };
        state.set_hotkey_target(Some(window.clone()), None, None);
        let press = HotkeyPress::now(&state, false);
        state.set_hotkey_target(Some(CaptureTarget::Window { hwnd: 43 }), None, None);
        assert!(matches!(press.target, Ok(StartTarget::Selected(target, None)) if target == window));
    }

    #[cfg(windows)]
    #[test]
    fn mp4_is_refused_before_a_launch_without_the_update_interval() {
        for codec in [Codec::H264, Codec::Hevc] {
            assert_eq!(check_mp4_support(codec, true), Ok(()));
            assert_eq!(
                check_mp4_support(codec, false).unwrap_err(),
                "H.264 and HEVC recording needs Windows 11 24H2 or later. Choose Lossless instead"
            );
        }
        assert_eq!(check_mp4_support(Codec::Lossless, false), Ok(()));
    }

    #[cfg(windows)]
    #[test]
    fn lossy_encoder_size_crops_odd_edges_and_rejects_empty_dimensions() {
        assert_eq!(even_encoder_size((1920, 1080)), Ok((1920, 1080)));
        assert_eq!(even_encoder_size((1919, 1079)), Ok((1918, 1078)));
        assert!(even_encoder_size((1, 1080)).is_err());
        assert!(even_encoder_size((1920, 1)).is_err());
        assert!(even_encoder_size((0, 0)).is_err());
    }

    #[cfg(windows)]
    fn timeline_from(ready_at: Instant, origin_ts: i64) -> LossyTimeline {
        LossyTimeline::start(origin_ts, ready_at, ready_at, 60)
    }

    #[cfg(windows)]
    fn running(timeline: LossyTimeline) -> RepeatState {
        RepeatState {
            encoder_active: true,
            encoder_failed: false,
            timeline: Some(timeline),
        }
    }

    #[cfg(windows)]
    #[test]
    fn capture_slots_start_on_a_whole_frame_boundary_with_an_eighth_frame_bias() {
        let callback = Instant::now();
        let ready = callback + Duration::from_millis(425);
        let timeline = LossyTimeline::start(1_000, callback, ready, 60);
        // 25 whole frames elapsed before the encoder became ready.
        let origin = 4_167_666;
        assert_eq!(timeline.ready_at, callback + Duration::from_nanos(416_666_666));
        assert_eq!(timeline.timestamp(0), Some(origin));
        assert_eq!(timeline.capture_slot(1_000), 0);
        assert_eq!(timeline.capture_slot(origin - 1), 0);
        assert_eq!(timeline.capture_slot(origin + 145_833), 0);
        assert_eq!(timeline.capture_slot(origin + 145_834), 1);
        assert_eq!(timeline.capture_slot(origin + 312_499), 1);
        assert_eq!(timeline.capture_slot(origin + 312_500), 2);
    }

    #[cfg(windows)]
    #[test]
    fn capture_slots_group_one_to_four_refreshes_even_with_one_ms_of_jitter() {
        let base = Instant::now();
        let origin = 10_000_000;
        for fps in [30, 60] {
            let timeline = LossyTimeline::start(origin, base, base, fps);
            for n in 1..=4 {
                let hz = fps * n;
                for refresh in 0..hz {
                    let ticks = u128::from(refresh) * TICKS_PER_SECOND / u128::from(hz);
                    for jitter in [-10_000, 0, 10_000] {
                        assert_eq!(
                            timeline.capture_slot(origin + ticks as i64 + jitter),
                            u128::from(refresh / n),
                            "fps={fps}, hz={hz}, refresh={refresh}, jitter={jitter}"
                        );
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn tied_capture_times_keep_both_images_on_either_side_of_a_gap() {
        let now = Instant::now();
        for fps in [30, 60] {
            for slots in [
                [1, 2, 2, 3, 4, 6, 7, 8],
                [1, 2, 4, 4, 5, 6, 7, 8],
                [1, 2, 2, 4, 4, 6, 8, 8],
            ] {
                let mut timeline = LossyTimeline::start(0, now, now, fps);
                let mut submitted = Vec::new();
                let mut previous = 0;
                for slot in slots {
                    // Some tied WGC times differ by a few microseconds.
                    let jitter = if slot == previous { 30 } else { 0 };
                    let stamp = slot * 10_000_000 / i64::from(fps) + jitter;
                    let plan = timeline.plan_frame(stamp, None).unwrap();
                    if let Some(index) = plan.submit {
                        submitted.push(index);
                        timeline.record_submission(index, now);
                    }
                    timeline.pending = Some(plan.slot);
                    previous = slot;
                }
                submitted.extend(timeline.pending);
                assert_eq!(submitted, (0..=8).collect::<Vec<_>>(), "{slots:?} at {fps}");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn last_faster_refresh_can_still_replace_a_shifted_image() {
        let mut cadence = CaptureCadence::default();
        cadence.place(0, 60, 0, None, None);
        cadence.place(166_667, 60, 1, Some(0), None);
        assert_eq!(cadence.place(166_667, 60, 1, Some(1), Some(0)), (2, Some(1)));
        assert_eq!(cadence.place(250_000, 60, 1, Some(2), Some(1)), (2, Some(2)));
        // Keep rejecting out-of-order captures in the lossless mailbox.
        assert_eq!(cadence.place(100_000, 60, 0, Some(2), Some(1)), (0, Some(2)));
    }

    #[cfg(windows)]
    #[test]
    fn cadence_does_not_accumulate_offsets_or_fill_real_pauses() {
        let mut cadence = CaptureCadence::default();
        for (timestamp, slot, expected) in [
            (0, 0, 0), (166_667, 1, 1), (166_667, 1, 2),
            (166_667, 1, 2), (333_333, 2, 3),
            (10_000_000, 60, 60), (10_000_000, 60, 60),
            (10_166_667, 61, 61), (10_333_333, 62, 62),
            (10_333_333, 62, 63), (10_416_667, 62, 62),
        ] {
            assert_eq!(cadence.place(timestamp, 60, slot, None, None).0, expected);
        }
        // At higher refresh rates, multiple distinct times in one slot
        // must continue to pick the last image in that slot.
        for fps in [30, 60] {
            for hz in [90, 120, 144, 240] {
                let mut cadence = CaptureCadence::default();
                for i in 0..hz * 10 {
                    let ts = i * 10_000_000 / hz;
                    let slot = (ts as u128 * fps as u128 + 1_250_000) / 10_000_000;
                    assert_eq!(cadence.place(ts, fps, slot, None, None), (slot, None));
                }
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn encoder_startup_preserves_the_phase_of_60_hz_captures() {
        let callback = Instant::now();
        let first_capture = 7_000;
        // Startup duration in nanoseconds and the number of complete 60 Hz refreshes.
        for (delay_ns, refreshes) in [
            (0, 0_u64),
            (12_000_000, 0),
            (16_666_666, 0),
            (16_666_667, 1),
            (412_000_000, 24),
            (425_000_000, 25),
            (449_000_000, 26),
        ] {
            let ready = callback + Duration::from_nanos(delay_ns);
            for (fps, first_slot_edge) in [(30, 291_667), (60, 145_834)] {
                let timeline = LossyTimeline::start(first_capture, callback, ready, fps);
                let step = 60 / u64::from(fps);
                // At 30 fps slot zero must be on an even refresh.
                let first_refresh = refreshes / step * step;
                let offset = Duration::from_nanos(first_refresh * 1_000_000_000 / 60);
                assert_eq!(timeline.ready_at, callback + offset);
                assert!(timeline.ready_at <= ready);
                assert_eq!(timeline.wall_slot(ready), 0);

                let origin = first_capture + (first_refresh * 10_000_000 / 60) as i64;
                assert_eq!(timeline.capture_slot(origin + first_slot_edge - 1), 0);
                assert_eq!(timeline.capture_slot(origin + first_slot_edge), 1);

                for m in (0..=120_u64).step_by(step as usize) {
                    let ticks = (first_refresh + m) * 10_000_000 / 60;
                    assert_eq!(
                        timeline.capture_slot(first_capture + ticks as i64),
                        u128::from(m / step),
                        "fps={fps}, delay_ns={delay_ns}, m={m}"
                    );
                }
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn slot_timestamps_do_not_accumulate_rounding_errors() {
        let base = Instant::now();
        for (fps, offset) in [(60, 166_666_666_666), (30, 333_333_333_333)] {
            let timeline = LossyTimeline::start(7_000, base, base, fps);
            assert_eq!(timeline.timestamp(1_000_000), Some(7_000 + offset));
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_frame_replaces_the_pending_image_or_submits_it_before_readback() {
        let mut timeline = timeline_from(Instant::now(), 1_000);
        assert_eq!(timeline.pending, Some(0));
        assert_eq!(timeline.last_submitted, None);
        assert_eq!(
            timeline.plan_frame(101_000, None),
            Some(FramePlan { submit: None, slot: 0 })
        );
        assert_eq!(
            timeline.plan_frame(167_667, None),
            Some(FramePlan { submit: Some(0), slot: 1 })
        );
    }

    #[cfg(windows)]
    #[test]
    fn only_the_opening_can_hold_a_second_slot_before_consumer_progress() {
        let base = Instant::now();
        let mut timeline = timeline_from(base, 0);
        timeline.record_submission(0, base);
        assert_eq!(running(timeline).repeat_before(1, || false), None);
        for next in [2, 3] {
            assert_eq!(running(timeline).repeat_before(next, || false), Some(1));
        }
        timeline.record_submission(1, base);
        for next in 2..=6 {
            assert_eq!(running(timeline).repeat_before(next, || false), None);
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_gap_before_a_change_ends_with_the_retained_image() {
        let base = Instant::now();
        let mut timeline = timeline_from(base, 0);
        let no_repeat = || -> bool { panic!("no gap to fill") };
        let pending = timeline.plan_frame(5_000_000, None).unwrap();
        assert_eq!(pending.submit, Some(0));
        assert_eq!(pending.slot, 30);
        timeline.record_submission(pending.submit.unwrap(), base);
        assert_eq!(running(timeline).repeat_before(pending.slot, || true), Some(29));
        // Without consumer progress, only a gap longer than the keep-alive leaves is ended.
        assert_eq!(running(timeline).repeat_before(15, || false), None);
        assert_eq!(running(timeline).repeat_before(16, || false), Some(15));

        // A keep-alive may already have submitted the retained image.
        timeline.record_submission(15, base + KEEP_ALIVE_AFTER);
        let submitted = timeline.plan_frame(5_000_000, None).unwrap();
        assert_eq!(submitted.submit, None);
        assert_eq!(running(timeline).repeat_before(submitted.slot, || true), Some(29));
        timeline.record_submission(29, base + Duration::from_millis(500));
        assert_eq!(running(timeline).repeat_before(submitted.slot, no_repeat), None);
        timeline.pending = Some(30);
        assert_eq!(running(timeline).repeat_before(30, no_repeat), None);
        for next in 31..=33 {
            assert_eq!(running(timeline).repeat_before(next, no_repeat), None);
        }
        assert_eq!(running(timeline).repeat_before(34, || true), Some(33));
    }

    #[cfg(windows)]
    #[test]
    fn a_change_just_before_the_end_is_kept_in_the_last_eligible_slot() {
        let base = Instant::now();
        let end = base + Duration::from_secs(1);
        let mut timeline = timeline_from(base, 0);
        // The first tick within 1/8 frame of the end maps to slot 60 until the end is known.
        let change = 9_979_167;
        assert_eq!(timeline.capture_slot(change - 1), 59);
        assert_eq!(timeline.capture_slot(change), 60);
        let plan = timeline.plan_frame(change, Some(end));
        assert_eq!(plan, Some(FramePlan { submit: Some(0), slot: 59 }));
        let plan = plan.unwrap();
        timeline.record_submission(plan.submit.unwrap(), base);
        assert_eq!(running(timeline).repeat_before(plan.slot, || true), Some(58));
        timeline.record_submission(58, end);
        timeline.pending = Some(plan.slot);
        assert_eq!(
            timeline.plan_frame(change, Some(end)),
            Some(FramePlan { submit: None, slot: 59 })
        );
        // Stop may also latch after the readback.
        timeline.pending = Some(60);
        assert_eq!(running(timeline).final_slots(end), [Some(59), None]);
        timeline.record_submission(59, end);
        assert_eq!(timeline.plan_frame(change, Some(end)), None);
        assert_eq!(running(timeline).final_slots(end), [None, None]);
    }

    #[cfg(windows)]
    #[test]
    fn opening_prefers_a_current_image_over_queued_preparation_frames() {
        let now = Instant::now();
        for fps in [30, 60] {
            let mut timeline = LossyTimeline::start(0, now, now + Duration::from_millis(400), fps);
            let first = FramePlan { submit: None, slot: 0 };
            assert_eq!(timeline.plan_frame(166_667, None).unwrap(), first);
            let due = timeline.ready_at + Duration::from_millis(1_000 / u64::from(fps) + 1);
            assert_eq!(running(timeline).keep_alive_slot(None, due, || false), None);
            let live = u128::from(fps / 30);
            let next = timeline.timestamp(live).unwrap() + 1;
            assert_eq!(timeline.plan_frame(next, None).unwrap(), first);
            assert_eq!(running(timeline).keep_alive_slot(None, due, || false), Some(0));
            assert_eq!(
                timeline.plan_frame(timeline.timestamp(live + 1).unwrap(), None),
                Some(FramePlan { submit: Some(0), slot: live + 1 })
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn opening_never_advances_a_late_change_or_replaces_a_current_first_image() {
        let now = Instant::now();
        let mut timeline = LossyTimeline::start(0, now, now + Duration::from_millis(400), 60);
        let elapsed = timeline.ready_at + Duration::from_millis(35);
        assert_eq!(running(timeline).keep_alive_slot(None, elapsed, || false), Some(0));
        let mut still = timeline;
        assert_eq!(
            still.plan_frame(4_350_000, None),
            Some(FramePlan { submit: Some(0), slot: 2 })
        );
        assert_eq!(timeline.plan_frame(4_000_000, None).unwrap().slot, 0);
        assert_eq!(
            timeline.plan_frame(timeline.timestamp(1).unwrap(), None),
            Some(FramePlan { submit: Some(0), slot: 1 })
        );
    }

    #[cfg(windows)]
    #[test]
    fn stopping_before_encoder_readiness_keeps_the_first_image() {
        let callback = Instant::now();
        let ready = callback + Duration::from_millis(410);
        let timeline = LossyTimeline::start(7_000, callback, ready, 60);
        assert_eq!(timeline.ready_at, callback + Duration::from_millis(400));
        let end = callback + Duration::from_millis(100);
        assert_eq!(running(timeline).final_slots(end), [Some(0), None]);
        assert_eq!(
            running(timeline).final_slots(ready - Duration::from_millis(1)),
            [Some(0), None]
        );
        assert_eq!(timeline.timestamp(0), Some(4_007_000));
        assert_eq!(
            running(timeline).final_slots(ready + Duration::from_secs(1)),
            [Some(0), Some(60)]
        );
    }

    #[cfg(windows)]
    #[test]
    fn keep_alive_flushes_pending_images_without_spending_repeat_credit() {
        let base = Instant::now();
        let mut timeline = timeline_from(base, 0);
        let before = base + Duration::from_nanos(16_666_666);
        let due = base + Duration::from_nanos(16_666_667);
        let no_repeat = || -> bool { panic!("a real image must not take video progress") };
        assert_eq!(running(timeline).keep_alive_slot(None, before, no_repeat), None);
        assert_eq!(running(timeline).keep_alive_slot(None, due, no_repeat), Some(0));
        timeline.record_submission(0, due);
        let repeat_at = due + KEEP_ALIVE_AFTER;
        assert_eq!(running(timeline).keep_alive_slot(None, repeat_at, || false), None);
        assert_eq!(running(timeline).keep_alive_slot(None, repeat_at, || true), Some(15));
    }

    #[cfg(windows)]
    #[test]
    fn keep_alive_leaves_room_for_a_change_in_the_final_slot() {
        let base = Instant::now();
        let mut timeline = timeline_from(base, 0);
        timeline.record_submission(0, base);
        let now = base + Duration::from_millis(500);
        let repeat = running(timeline).keep_alive_slot(None, now, || true).unwrap();
        timeline.record_submission(repeat, now);
        let change = timeline.plan_frame(5_030_000, None).unwrap();
        timeline.pending = Some(change.slot);
        assert_eq!(running(timeline).final_slots(now + Duration::from_millis(8)), [Some(30), None]);
    }

    #[cfg(windows)]
    #[test]
    fn keep_alive_never_sends_beyond_the_latched_end() {
        let base = Instant::now();
        let end = base + Duration::from_secs(1);
        let mut timeline = timeline_from(base, 0);
        let no_repeat = || -> bool { panic!("the recording has ended") };
        timeline.pending = Some(60);
        let now = end + KEEP_ALIVE_AFTER;
        assert_eq!(running(timeline).keep_alive_slot(Some(end), now, no_repeat), None);
        assert_eq!(running(timeline).final_slots(end), [Some(59), None]);
        timeline.record_submission(59, end);
        assert_eq!(running(timeline).keep_alive_slot(Some(end), now, no_repeat), None);
    }

    #[cfg(windows)]
    #[test]
    fn keep_alive_waits_for_a_real_frame_and_250_ms_without_submissions() {
        let base = Instant::now();
        let mut timeline = timeline_from(base, 7_000);
        timeline.record_submission(0, base);
        let due = base + KEEP_ALIVE_AFTER;
        let no_frame_yet = RepeatState {
            timeline: None,
            ..running(timeline)
        };
        assert_eq!(no_frame_yet.keep_alive_slot(None, due, || true), None);
        assert_eq!(
            running(timeline).keep_alive_slot(None, due - Duration::from_nanos(1), || true),
            None
        );
        assert_eq!(running(timeline).keep_alive_slot(None, due, || true), Some(14));
        assert_eq!(running(timeline).keep_alive_slot(Some(due), due, || true), None);
        for stopped in [
            RepeatState { encoder_failed: true, ..running(timeline) },
            RepeatState { encoder_active: false, ..running(timeline) },
        ] {
            assert_eq!(stopped.keep_alive_slot(None, due, || true), None);
            assert_eq!(stopped.repeat_before(15, || panic!("encoder stopped")), None);
        }

        // Wait 250 ms again from the new send. Repeat only in a completed slot.
        timeline.record_submission(54, base + Duration::from_millis(905));
        let state = running(timeline);
        let at = |ms| base + Duration::from_millis(ms);
        assert_eq!(state.keep_alive_slot(None, at(1_154), || true), None);
        assert_eq!(state.keep_alive_slot(None, at(1_155), || true), Some(68));
        // A delayed wall clock must not spend credit or advance into the future.
        timeline.record_submission(70, at(905));
        assert_eq!(running(timeline).keep_alive_slot(None, at(1_155), || panic!()), None);
    }

    #[cfg(windows)]
    #[test]
    fn keep_alive_timestamps_do_not_drift_over_many_heartbeats() {
        let base = Instant::now();
        let mut timeline = timeline_from(base, 1_000_000);
        timeline.record_submission(0, base);
        let step = Duration::from_nanos(250_001_789);
        for beat in 1..=10_000_u32 {
            let now = base + step * beat;
            let slot = running(timeline).keep_alive_slot(None, now, || true).unwrap();
            assert!(slot > timeline.last_submitted.unwrap().0);
            timeline.record_submission(slot, now);
        }
        // The fractions of a slot add up to one extra slot over the full interval.
        let slot = timeline.last_submitted.unwrap().0;
        assert_eq!(slot, 150_000);
        assert_eq!(timeline.timestamp(slot), Some(1_000_000 + 25_000_000_000));
    }

    #[cfg(windows)]
    #[test]
    fn a_real_frame_behind_a_keep_alive_frame_is_placed_just_after_it() {
        let base = Instant::now();
        let mut timeline = timeline_from(base, 0);
        timeline.record_submission(30, base + Duration::from_millis(500));
        // Captures on either side of the slot 30 edge must both advance past the repeat.
        assert_eq!(timeline.capture_slot(4_979_166), 29);
        assert_eq!(timeline.capture_slot(4_979_167), 30);
        for timestamp in [4_000_000, 4_979_166, 4_979_167, 4_999_000, 5_000_000] {
            assert_eq!(
                timeline.plan_frame(timestamp, None),
                Some(FramePlan { submit: None, slot: 31 })
            );
        }
        assert_eq!(timeline.timestamp(31), Some(5_166_666));
        assert_eq!(
            timeline.plan_frame(6_000_000, None),
            Some(FramePlan { submit: None, slot: 36 })
        );
        timeline.pending = Some(31);
        assert_eq!(
            timeline.plan_frame(5_000_000, None),
            Some(FramePlan { submit: None, slot: 31 })
        );
    }

    #[cfg(windows)]
    #[test]
    fn final_frame_starts_in_the_last_frame_slot_before_the_end() {
        let base = Instant::now();
        let timeline = timeline_from(base, 1_000);
        let at = |nanos: u64| base + Duration::from_nanos(nanos);
        let final_timestamp = |timeline: LossyTimeline, end| {
            timeline.timestamp(timeline.final_slot(end))
        };
        assert_eq!(final_timestamp(timeline, base), Some(1_000));
        assert_eq!(final_timestamp(timeline, at(10_000_000)), Some(1_000));
        // Exactly on a slot boundary: the slot before it. 1 ns past: the next slot.
        assert_eq!(final_timestamp(timeline, at(1_000_000_000)), Some(9_834_333));
        assert_eq!(final_timestamp(timeline, at(1_000_000_001)), Some(10_001_000));
        let at_30 = LossyTimeline::start(1_000, base, base, 30);
        assert_eq!(final_timestamp(at_30, at(100_000_000)), Some(667_666));
        assert_eq!(final_timestamp(timeline_from(at(5), 1_000), base), Some(1_000));
        assert_eq!(final_timestamp(LossyTimeline::start(1_000, base, base, 0), at(1)), None);
    }

    #[cfg(windows)]
    #[test]
    fn only_a_cleanly_running_recording_is_padded_to_its_end() {
        let base = Instant::now();
        let mut timeline = timeline_from(base, 0);
        timeline.record_submission(30, base + Duration::from_millis(500));
        let state = running(timeline);
        let after = |millis: u64| base + Duration::from_millis(millis);
        for (ending, end, expected) in [
            ("stop", after(3_200), 191),
            ("time limit", after(10_000), 599),
            ("closed", after(1_000), 59),
        ] {
            assert_eq!(state.final_slots(end), [None, Some(expected)], "{ending}");
        }
        assert_eq!(state.final_slots(after(510)), [None, None]);
        let failed = RepeatState { encoder_failed: true, ..state };
        assert_eq!(failed.final_slots(after(3_200)), [None, None]);
        let finished = RepeatState {
            encoder_active: false,
            ..running(timeline_from(base, 0))
        };
        assert_eq!(finished.final_slots(after(3_200)), [None, None]);
        let never_started = RepeatState {
            encoder_active: false,
            encoder_failed: false,
            timeline: None,
        };
        assert_eq!(never_started.final_slots(after(3_200)), [None, None]);
    }

    #[cfg(windows)]
    fn idle_handler(end_boundary: EndBoundary) -> RecordingHandler {
        RecordingHandler {
            encoder: EncoderSlot::Pending,
            encoder_size: None,
            output: None,
            region: None,
            first_frame: Arc::new(OnceLock::new()),
            with_audio: false,
            audio_bitrate: AppSettings::default().audio_bitrate(),
            codec: Codec::H264,
            fps: 60,
            bitrate: 0,
            readback: Readback::default(),
            send_buffer: VideoBuffers::default(),
            pipeline_error: None,
            audio_error: None,
            encoder_failed: false,
            end_boundary,
            timeline: None,
        }
    }

    #[cfg(windows)]
    #[test]
    fn retained_mp4_audio_callbacks_release_the_video_buffer() {
        let mut handler = idle_handler(EndBoundary::default());
        handler.send_buffer.writable().extend_from_slice(&[0; 4]);
        let buffer = Arc::downgrade(&handler.send_buffer.current.pixels);
        let capture = std::thread::spawn(|| Ok(()));
        let control = CaptureControl::new(capture, Arc::default(), Arc::new(handler.into()));
        let (sink, error_sink) = mp4_audio_callbacks(&control);
        assert_eq!(sink(&[0; 4]), AudioSinkResult::Pending, "the live encoder slot is pending");
        error_sink("device removed".to_string());
        assert_eq!(control.callback().lock().audio_error.as_deref(), Some("device removed"));

        let (resume, paused) = mpsc::channel::<()>();
        let audio = std::thread::spawn(move || {
            paused.recv().expect("the test should release the audio thread after capture ends");
            error_sink("late device error".to_string());
            sink(&[0; 4])
        });
        control.wait().expect("the stand-in capture thread should exit successfully");
        let remaining = buffer.strong_count();
        resume.send(()).expect("the audio thread should still hold the callbacks");
        let result = audio.join().expect("late audio callbacks should return without panicking");
        assert_eq!(remaining, 0, "the video buffer should be freed while audio still holds its callbacks");
        assert_eq!(result, AudioSinkResult::Done, "late audio should see a finished recording");
    }

    #[cfg(windows)]
    #[test]
    fn mp4_resize_clears_old_pixels_in_both_directions() {
        let mut buffers = VideoBuffers::default();
        // Start with unknown contents, then change both dimensions independently.
        // The last two targets have the same byte length but different row strides.
        buffers.writable().resize(8 * 6 * 4, 0xff);
        for (i, (valid, target)) in [
            ((5, 4), (8, 6)), ((3, 5), (8, 6)), ((6, 2), (8, 6)),
            ((1, 1), (8, 6)), ((7, 5), (8, 6)), ((2, 3), (6, 8)),
        ].into_iter().enumerate() {
            let source: Vec<u8> = (0..8).flat_map(|y| [10 * i as u8 + y + 1; 36]).collect();
            buffers.pack(&source, 36, valid, target).unwrap();
            let mut expected = Vec::new();
            for y in (0..target.1).rev() {
                for x in 0..target.0 {
                    let value = if x < valid.0 && y < valid.1 { 10 * i as u8 + y as u8 + 1 } else { 0 };
                    expected.extend([value; 4]);
                }
            }
            assert_eq!(*buffers.current.pixels, expected, "frame {i}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn mp4_margins_stay_black_when_different_sized_frames_return_out_of_order() {
        let mut buffers = VideoBuffers::default();
        let mut held = Vec::new();
        let mut expected = Vec::new();
        let target = (8, 6);
        // Recycle full and padded frames out of order. A single remembered
        // size for the whole pool would leave old pixels in the margins.
        let sizes = [(8, 6), (4, 3), (4, 3), (4, 3), (8, 6), (8, 3), (4, 6), (4, 6)];
        for (i, valid) in sizes.into_iter().enumerate() {
            if i == 2 || i == 4 {
                held.remove(0);
            } else if i >= 3 {
                held.pop();
            }
            let source = vec![i as u8 + 1; 40 * 6];
            pack_bgra_rows(&source, 40, valid, target, true, &mut expected).unwrap();
            buffers.pack(&source, 40, valid, target).unwrap();
            held.push((buffers.current.pixels.clone(), expected.clone()));
            for (frame, reference) in &held {
                assert_eq!(frame.as_slice(), reference, "frame {i}");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn queued_video_is_immutable_and_only_released_storage_is_recycled() {
        let mut buffers = VideoBuffers::default();
        let mut consumer = Vec::new();
        for i in 0..VideoBuffers::MAX_PREVIOUS {
            assert!(buffers.has_spare());
            buffers.writable().resize(4, i as u8);
            consumer.push(buffers.current.pixels.clone());
            buffers.writable();
        }
        assert!(!buffers.has_spare());
        for i in 0..100 {
            *buffers.writable() = vec![i; 4];
        }
        for (i, frame) in consumer.iter().enumerate() {
            assert_eq!(frame.as_slice(), [i as u8; 4]);
        }
        let repeat = consumer[2].clone();
        let released = consumer.remove(2).as_ptr();
        assert!(!buffers.has_spare());
        drop(repeat);
        assert!(buffers.has_spare());
        let pending = buffers.current.pixels.clone();
        assert_eq!(pending.as_slice(), [99; 4]);
        assert_eq!(buffers.writable().as_ptr(), released);
        assert!(!buffers.has_spare());
    }

    #[cfg(windows)]
    #[test]
    fn saturated_encoder_keeps_the_latest_change_for_stop() {
        let mut handler = idle_handler(EndBoundary::default());
        let base = Instant::now();
        let mut timeline = timeline_from(base, 0);
        let mut consumer = Vec::new();
        for slot in 0..VideoBuffers::MAX_PREVIOUS {
            handler.send_buffer.writable().push(slot as u8);
            consumer.push(handler.send_buffer.current.pixels.clone());
            handler.send_buffer.writable();
            timeline.record_submission(slot as u128, base);
        }
        timeline.pending = Some(VideoBuffers::MAX_PREVIOUS as u128);
        handler.timeline = Some(timeline);
        // The idle handler has no encoder. A submission here would fail.
        for slot in (VideoBuffers::MAX_PREVIOUS as u128 + 1)..=59 {
            if slot == 59 {
                // Only the last image has been released, and the gap now needs a repeat.
                drop(consumer.pop().unwrap());
                assert!(!handler.send_buffer.has_spare());
            }
            let timestamp = timeline.timestamp(slot).unwrap();
            let plan = handler.timeline.unwrap().plan_frame(timestamp, None).unwrap();
            handler.advance_frame(plan).unwrap();
            let frame = handler.send_buffer.writable();
            frame.clear();
            frame.push(slot as u8);
        }
        let state = running(handler.timeline.unwrap());
        assert_eq!(state.final_slots(base + Duration::from_secs(1)), [Some(59), None]);
        assert_eq!(handler.send_buffer.current.pixels.as_slice(), [59]);
        let released = consumer.remove(2).as_ptr();
        assert!(handler.send_buffer.has_spare());

        // Media Foundation would show the change early if the old image did not end the gap.
        let sent = |handler: &RecordingHandler, slot| -> Vec<(u128, Vec<u8>)> {
            handler.images_for(slot).map(|(slot, image)| (slot, image.to_vec())).collect()
        };
        let last = VideoBuffers::MAX_PREVIOUS as u128 - 1;
        assert_eq!(sent(&handler, 59), [(58, vec![last as u8]), (59, vec![59])]);
        // Shorter gaps stay as they are, so that a slow encoder gets no more images.
        assert_eq!(sent(&handler, last + 15), [(last + 15, vec![59])]);
        assert_eq!(sent(&handler, last + 16).len(), 2);

        // Model submit_buffer with both images still in flight at the next readback.
        let held: Vec<_> = handler.images_for(59).collect();
        handler.send_buffer.last_sent = None;
        let next = handler.send_buffer.writable();
        assert_eq!(next.as_ptr(), released);
        next[0] = 60;
        assert!(handler.send_buffer.previous.len() <= VideoBuffers::MAX_PREVIOUS);
        assert_eq!(held.len(), 2);
        assert_eq!(held[0].1.as_slice(), [last as u8]);
        assert_eq!(held[1].1.as_slice(), [59]);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires Windows H.264/HEVC encoders and the FFmpeg sidecar"]
    fn mp4_keep_alive_waits_for_consumer_progress_then_resumes() {
        wasapi::initialize_mta().ok().unwrap();
        for codec in [VideoSettingsSubType::H264, VideoSettingsSubType::HEVC] {
            let output = temporary_directory("keep-alive").with_extension("mp4");
            let reservation = claim_output_file(Codec::H264, &output).unwrap();
            drop(reservation.file);
            let mut encoder = VideoEncoder::new(
                VideoSettingsBuilder::new(320, 240).sub_type(codec).frame_rate(60),
                AudioSettingsBuilder::new().disabled(true),
                ContainerSettingsBuilder::new(),
                &output,
            )
            .unwrap();
            // With no video delivered, polling cannot grant any more repeat frames.
            assert_eq!(encoder.video_sample_status(), None);
            assert!(encoder.take_video_progress());
            assert!(!encoder.take_video_progress());
            encoder.check_transcode().unwrap();

            let boundary = EndBoundary::default();
            let mut handler = idle_handler(boundary.clone());
            handler.encoder = EncoderSlot::Active(encoder);
            handler.send_buffer.writable().resize(320 * 240 * 4, 0);
            let start = Instant::now();
            handler.first_frame.set(start).unwrap();
            handler.timeline = Some(timeline_from(start, 0));
            assert_eq!(handler.encoder_works(), None);
            handler.submit_buffer(0).unwrap();
            let deadline = start + Duration::from_secs(10);
            loop {
                let EncoderSlot::Active(encoder) = &mut handler.encoder else {
                    unreachable!()
                };
                encoder.check_transcode().unwrap();
                if encoder.take_video_progress() {
                    assert!(!encoder.take_video_progress());
                    assert_eq!(encoder.video_sample_status(), Some(true));
                    break;
                }
                assert!(Instant::now() < deadline, "first sample was not consumed");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(handler.encoder_works(), Some(true));

            std::thread::sleep(KEEP_ALIVE_AFTER);
            handler.send_keep_alive();
            assert_eq!(
                handler.timeline.unwrap().last_submitted.unwrap().0,
                0,
                "duplicated without progress"
            );
            // A fast encoder can release the current image before the next readback.
            // The next image then reuses that same buffer while it waits for submission.
            let motion = handler.timeline.unwrap().wall_slot(Instant::now());
            handler.timeline.as_mut().unwrap().pending = Some(motion);
            handler.send_buffer.writable().fill(255);
            assert!(handler.send_buffer.previous.is_empty());
            assert_eq!(handler.encoder_works(), Some(true));
            handler.submit_buffer(motion).unwrap();
            while handler.timeline.unwrap().last_submitted.unwrap().0 == motion {
                handler.send_keep_alive();
                assert!(!handler.encoder_failed && Instant::now() < deadline, "repeat did not resume");
                std::thread::sleep(Duration::from_millis(10));
            }
            boundary.end(Instant::now(), None);
            handler.send_final_frame();
            assert!(handler.pipeline_error.is_none());
            let EncoderSlot::Active(encoder) = std::mem::replace(&mut handler.encoder, EncoderSlot::Done) else {
                unreachable!()
            };
            encoder.finish().unwrap();
            let decoded = crate::lossless::tests::ffmpeg()
                .args(["-nostdin", "-v", "error", "-xerror", "-i"])
                .arg(&output)
                .args(["-map", "0:v:0", "-f", "null", "-"])
                .output()
                .unwrap();
            fs::remove_file(output).unwrap();
            assert!(decoded.status.success(), "{}", String::from_utf8_lossy(&decoded.stderr));
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_cause_reported_while_recording_is_not_repeated_when_the_mp4_closes() {
        let sample = "Windows API error: Not enough memory (0x8007000E)";
        let reported = format!("Failed to encode the video: {sample}");
        let finished = |pipeline_error: Option<String>, cause: &str| {
            lossy_output_result(
                Path::new("demo.mp4"),
                HandlerOutcome {
                    mp4_id: None,
                    finish_error: new_finish_error(pipeline_error.as_deref(), cause),
                    pipeline_error,
                    audio_error: None,
                    never_started: false,
                    mp4_closed: false,
                },
                [None, None],
                None,
            )
        };
        assert_eq!(finished(Some(reported.clone()), sample), Err(format!("Recording failed: {reported}")));
        assert_eq!(
            finished(None, sample),
            Err(format!("Recording failed: Failed to finalize the MP4: {sample}"))
        );
        assert_eq!(
            finished(Some(reported.clone()), "disk full"),
            Err(format!("Recording failed: {reported} / Failed to finalize the MP4: disk full"))
        );
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires the Windows H.264 encoder and the FFmpeg sidecar"]
    fn a_failed_sample_ends_both_mp4_streams_and_reaches_the_producer_and_finish() {
        use windows_capture::encoder::FAILING_SAMPLE;
        const CAUSE: &str = "0x8007000E";
        wasapi::initialize_mta().ok().unwrap();
        for (name, with_audio, video_fails, fail_at) in [
            ("first", false, true, 0),
            ("video", true, true, 60),
            ("silent", false, true, 60),
            ("audio", true, false, 60),
        ] {
            let output = temporary_directory("failed-sample").with_extension("mp4");
            let mut encoder = VideoEncoder::new(
                VideoSettingsBuilder::new(320, 240).sub_type(VideoSettingsSubType::H264),
                AudioSettingsBuilder::new().disabled(!with_audio),
                ContainerSettingsBuilder::new(),
                &output,
            )
            .unwrap();
            // Fail on the first sample or after one second, then send until the encoder refuses.
            let mut refused = None;
            for frame in 0..240_i64 {
                let failing = |here: bool| here && frame == fail_at;
                let pixels = if failing(video_fails) { FAILING_SAMPLE.to_vec() } else { vec![0; 320 * 240 * 4] };
                let mut sent = encoder.send_shared_frame_buffer(Arc::new(pixels), frame * 166_667);
                if with_audio && frame % 6 == 0 {
                    let pcm = if failing(!video_fails) { FAILING_SAMPLE.to_vec() } else { vec![0; 19_200] };
                    sent = sent.and_then(|()| encoder.send_audio_buffer(&pcm, 0));
                }
                if let Err(error) = sent {
                    refused = Some((frame, error.to_string()));
                    break;
                }
                std::thread::sleep(Duration::from_millis(16));
            }
            // Startup can poll before the next capture callback reports the failure.
            // The source pixels have been returned even when the very first sample failed.
            let mut handler = idle_handler(EndBoundary::default());
            let mut timeline = timeline_from(Instant::now(), 0);
            timeline.record_submission(0, Instant::now());
            handler.timeline = Some(timeline);
            handler.encoder = EncoderSlot::Active(encoder);
            let startup = handler.encoder_works();
            let EncoderSlot::Active(encoder) = std::mem::replace(&mut handler.encoder, EncoderSlot::Done) else {
                unreachable!()
            };
            let (done, finished) = mpsc::channel();
            let stopping = Instant::now();
            std::thread::spawn(move || done.send(encoder.finish_with_closed()));
            let (result, closed) = finished.recv_timeout(Duration::from_secs(10)).expect("finish did not return");
            let stop_time = stopping.elapsed();
            assert_eq!(startup, Some(false), "{name}: sample failure hidden");
            let error = result.unwrap_err().to_string();
            assert!(error.contains(CAUSE), "{name}: {error}");
            let (frame, error) = refused.expect("the producer never saw the failure");
            assert!(error.contains(CAUSE) && (fail_at..fail_at + 120).contains(&frame), "{name}: frame {frame}, {error}");
            if fail_at == 0 {
                // The encoder had no samples to turn into a playable file.
                fs::remove_file(output).unwrap();
                continue;
            }
            assert!(closed, "{name}: the partially recorded MP4 was not closed");

            // The sidecar cannot decode AAC, but the file duration covers the longer stream.
            let decoded = crate::lossless::tests::ffmpeg()
                .args(["-nostdin", "-hide_banner", "-xerror", "-i"])
                .arg(&output)
                .args(["-map", "0:v:0", "-fps_mode", "passthrough", "-f", "rawvideo", "-pix_fmt", "gray", "pipe:1"])
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&decoded.stderr);
            assert!(decoded.status.success(), "{name}: {log}");
            let video = decoded.stdout.len() as f64 / (320.0 * 240.0 * 60.0);
            let longest: f64 = log
                .split_once("Duration: 00:00:")
                .and_then(|(_, rest)| rest.split(',').next()?.parse().ok())
                .unwrap_or_else(|| panic!("{name}: {log}"));
            println!("{name}: refused at frame {frame}, finish {stop_time:?}, video {video:.2} s, file {longest} s");
            assert!((0.5..2.0).contains(&video), "{name}: {video} s of video");
            assert!((0.5..3.0).contains(&longest), "{name}: one stream ran on to {longest} s");
            fs::remove_file(output).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_lossless_capture_error_before_the_first_frame_is_reported() {
        type CaptureError = windows_capture::capture::GraphicsCaptureApiError<String>;
        for (exit, expected) in [
            (Ok(()), "Failed to record: Could not receive any frames"),
            (
                Err(CaptureError::FailedToInitWinRT),
                "Recording failed: The capture thread exited with an error: Windows capture error: Failed to initialize WinRT",
            ),
        ] {
            let directory = temporary_directory("lossless-start-error");
            let output = directory.join("demo.mkv");
            let claim = claim_output_file(Codec::Lossless, &output).unwrap();
            let shared = LosslessShared::new(Arc::new(OnceLock::new()));
            let halt = Arc::new(AtomicBool::new(false));
            let mut tail = LosslessTail::start(shared.clone(), halt.clone(), claim, true, 30).unwrap();
            let (wav, _) = tail.create_wav(Arc::new(|error| panic!("{error}"))).unwrap();
            let capture = std::thread::spawn(move || exit);
            while !capture.is_finished() {
                std::thread::yield_now();
            }
            let handler = crate::lossless::tests::handler(shared);
            let control = CaptureControl::new(capture, halt, Arc::new(handler.into()));
            let capture = ActiveCapture::Lossless { control, tail: Box::new(tail) };
            let mut session = test_session(capture, &output);
            session.wav = Some(wav);
            let mut session = Some(session);
            assert_eq!(
                accept_encoder_start(&mut session, None, Duration::ZERO, Duration::ZERO),
                Err(expected.to_string())
            );
            assert!(session.is_none());
            drop(claim_output_file(Codec::Lossless, &output).expect("same-path retry should work"));
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires Windows H.264/HEVC encoders and the FFmpeg sidecar"]
    fn an_encoder_that_refuses_the_preferred_rate_control_still_records() {
        use windows_capture::encoder::FAILING_PREPARATIONS;
        wasapi::initialize_mta().ok().unwrap();
        for (codec, refused) in
            [(VideoSettingsSubType::H264, 1), (VideoSettingsSubType::H264, 2), (VideoSettingsSubType::HEVC, 1)]
        {
            let output = temporary_directory("rate-control").with_extension("mp4");
            drop(claim_output_file(Codec::H264, &output).unwrap().file);
            // Each forced refusal leaves a partial header for the next attempt to discard.
            FAILING_PREPARATIONS.set(refused);
            let mut encoder = VideoEncoder::new(
                VideoSettingsBuilder::new(320, 240).sub_type(codec).frame_rate(60),
                AudioSettingsBuilder::new(), ContainerSettingsBuilder::new(), &output,
            )
            .unwrap();
            assert_eq!(FAILING_PREPARATIONS.get(), 0);
            for frame in 0..60 {
                encoder.send_frame_buffer(&vec![0; 320 * 240 * 4], frame * 10_000_000 / 60).unwrap();
                encoder.send_audio_buffer(&[0; 3_200], 0).unwrap();
            }
            encoder.finish().unwrap();
            // The sidecar cannot decode AAC, so only look for the stream.
            let decoded = crate::lossless::tests::ffmpeg()
                .args(["-nostdin", "-hide_banner", "-xerror", "-i"])
                .arg(&output)
                .args(["-map", "0:v:0", "-f", "null", "-"])
                .output()
                .unwrap();
            fs::remove_file(output).unwrap();
            let log = String::from_utf8_lossy(&decoded.stderr);
            assert!(decoded.status.success() && log.contains("Audio: aac"), "{log}");
        }
    }

    // None of these windows is ever shown.
    #[cfg(windows)]
    #[test]
    fn only_hidden_shell_windows_are_left_out_of_the_window_list() {
        use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CLOAK};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, WNDCLASSW, WS_CAPTION,
        };

        for (name, shell) in [
            ("ApplicationFrameWindow", true), ("Windows.UI.Core.CoreWindow", true), ("PxlspoolTestWindow", false),
        ] {
            let class: Vec<u16> = name.encode_utf16().chain([0]).collect();
            // SAFETY: the names outlive the calls, and this thread owns the window.
            unsafe {
                let details = WNDCLASSW {
                    lpfnWndProc: Some(DefWindowProcW), lpszClassName: class.as_ptr(), ..std::mem::zeroed()
                };
                assert_ne!(RegisterClassW(&details), 0);
                let window = CreateWindowExW(
                    0, class.as_ptr(), class.as_ptr(), WS_CAPTION, 0, 0, 240, 160,
                    std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null(),
                );
                assert!(!window.is_null());
                assert!(!is_empty_shell_window(window), "{name} is not hidden yet");
                let cloak = 1_i32;
                assert_eq!(DwmSetWindowAttribute(window, DWMWA_CLOAK as u32, (&raw const cloak).cast(), 4), 0);
                assert_eq!(is_empty_shell_window(window), shell, "{name}");
                DestroyWindow(window);
            }
        }
    }

    // A small window in the top left corner that never takes the focus.
    #[cfg(windows)]
    struct TestWindow(windows_sys::Win32::Foundation::HWND, Instant);

    #[cfg(windows)]
    impl TestWindow {
        fn open() -> Self {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, WS_CAPTION, WS_EX_NOACTIVATE, WS_VISIBLE,
            };
            let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
            // SAFETY: the class is built into Windows and the name outlives the call.
            let window = unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE, class.as_ptr(), class.as_ptr(), WS_CAPTION | WS_VISIBLE,
                    0, 0, 240, 160, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null(),
                )
            };
            assert!(!window.is_null());
            Self(window, Instant::now())
        }

        // Change the size and the content, so that Windows delivers a new frame.
        fn step(&self, width: i32, height: i32) {
            self.paint(width, height, false);
        }

        fn paint(&self, width: i32, height: i32, white: bool) {
            use windows_sys::Win32::Graphics::Gdi::{GetDC, PatBlt, ReleaseDC, WHITENESS};
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                DispatchMessageW, PeekMessageW, SetWindowPos, SetWindowTextW, PM_REMOVE, SWP_NOACTIVATE, SWP_NOMOVE,
                SWP_NOZORDER,
            };
            // SAFETY: this thread owns the window and its messages.
            unsafe {
                SetWindowPos(
                    self.0, std::ptr::null_mut(), 0, 0, width, height, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOZORDER,
                );
                if !white {
                    // Keep changing digits visible even in a narrow, cropped window.
                    let ms = self.1.elapsed().subsec_millis();
                    let text: Vec<u16> = format!("{ms:03} {ms:03} {ms:03}\0").encode_utf16().collect();
                    SetWindowTextW(self.0, text.as_ptr());
                }
                let mut message = std::mem::zeroed();
                while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&message);
                }
                if white {
                    // GetDC clips drawing to this window's client area. Paint after WM_PAINT.
                    let dc = GetDC(self.0);
                    assert!(!dc.is_null());
                    let painted = PatBlt(dc, 0, 0, width, height, WHITENESS);
                    ReleaseDC(self.0, dc);
                    assert_ne!(painted, 0);
                }
            }
            std::thread::sleep(Duration::from_millis(16));
        }

        fn set_minimized(&self, minimized: bool) {
            use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, ShowWindow, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE};
            let state = if minimized { SW_SHOWMINNOACTIVE } else { SW_SHOWNOACTIVATE };
            // SAFETY: this thread owns the window.
            unsafe { ShowWindow(self.0, state) };
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(unsafe { IsIconic(self.0) } != 0, minimized);
        }

        fn record(&self, codec: Codec, region: Option<CaptureRegion>, output: &Path) -> ActiveSession {
            let settings = AppSettings { codec, with_audio: false, with_cursor: false, ..AppSettings::default() };
            let mut session = None;
            launch_for_item(
                Window::from_raw_hwnd(self.0),
                input_log::Target::Window(self.0 as usize),
                region,
                &settings,
                StartOrigin::Cli {
                    max_duration_secs: u64::MAX,
                    output: Some(output),
                    disconnected: &|| false,
                },
                &mut session,
                || Ok(()),
            )
            .unwrap();
            session.unwrap()
        }
    }

    #[cfg(windows)]
    impl Drop for TestWindow {
        fn drop(&mut self) {
            // SAFETY: the window belongs to this thread.
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(self.0) };
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "records its own small window and needs a desktop, the H.264 encoder and the FFmpeg sidecar"]
    fn resizes_keep_an_mp4_recording_running_and_a_failed_frame_ends_any_recording() {
        use windows_capture::graphics_capture_api::FAIL_NEXT_FRAME;
        // Gray frames, scaled to a known size.
        let decode = |output: &Path, size: &str| {
            let decoded = crate::lossless::tests::ffmpeg()
                .args(["-nostdin", "-hide_banner", "-xerror", "-i"])
                .arg(output)
                .args(["-map", "0:v:0", "-fps_mode", "passthrough", "-s", size])
                .args(["-f", "rawvideo", "-pix_fmt", "gray", "pipe:1"])
                .output()
                .unwrap();
            assert!(decoded.status.success(), "{}", String::from_utf8_lossy(&decoded.stderr));
            decoded.stdout
        };
        let directory = temporary_directory("capture-failure");
        fs::create_dir_all(&directory).unwrap();
        let window = TestWindow::open();
        // Keep painting during setup, which can take several seconds on a cold encoder.
        let wait_for_encoder = |session: &ActiveSession, name: &str, step: &mut dyn FnMut()| {
            loop {
                assert!(!session.capture.is_finished(), "{name}: capture ended during startup");
                assert!(session.started_at.elapsed() < ENCODER_SETUP_WAIT, "{name}: encoder did not start");
                match session.capture.encoder_works() {
                    Some(true) => break,
                    Some(false) => panic!("{name}: encoder failed during startup"),
                    None => step(),
                }
            }
            println!("{name}: encoder started after {:?}", session.started_at.elapsed());
        };

        let output = directory.join("resized.mp4");
        let session = window.record(Codec::H264, None, &output);
        let mut step = 0;
        let mut resize = || {
            window.step(200 + step % 60 * 3, 140 + step % 45 * 2);
            step += 1;
        };
        wait_for_encoder(&session, "resized", &mut resize);
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            resize();
        }
        window.set_minimized(true);
        window.set_minimized(false);
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            window.step(240, 160);
        }
        assert!(!session.capture.is_finished(), "a resize ended the recording");
        assert_eq!(stop_session(session), Ok(output.to_string_lossy().into_owned()));
        // WGC can deliver only a few updates per second. Check three seconds at
        // each end, leaving out the transition through the minimized state.
        let pixels = decode(&output, "240x160");
        let frames = pixels.as_chunks::<{ 240 * 160 }>().0;
        let count = 3 * AppSettings::default().fps as usize;
        assert!(frames.len() >= 2 * count, "only {} frames during resize and restore", frames.len());
        for (phase, samples) in [
            ("while resizing", &frames[..count]),
            ("after restoring", &frames[frames.len() - count..]),
        ] {
            let changes = samples.windows(2)
                .filter(|pair| pair[0].iter().zip(&pair[1]).filter(|(old, new)| old.abs_diff(**new) > 64).count() > 20)
                .count();
            println!("resized: {changes} changes {phase} in {count} of {} frames", frames.len());
            assert!(changes >= 4, "{changes} changes {phase}");
        }

        // A smaller window ends a region recording in the same way as a lower screen resolution.
        let output = directory.join("region.mp4");
        let region = CaptureRegion { x: 0, y: 0, width: 200, height: 130 };
        let session = window.record(Codec::H264, Some(region), &output);
        wait_for_encoder(&session, "region", &mut || window.step(240, 160));
        for _ in 0..60 {
            window.step(240, 160);
        }
        assert!(!session.capture.is_finished(), "the region did not fit from the start");
        let deadline = Instant::now() + Duration::from_secs(3);
        while !session.capture.is_finished() {
            assert!(Instant::now() < deadline, "the recording went on without its region");
            window.step(180, 120);
        }
        let cause = readback_size(Some(region), 1, 1).unwrap_err();
        assert_eq!(
            stop_session(session),
            Err(format!("Recording failed: {cause} / Video saved: {}", output.display()))
        );
        let frames = decode(&output, "200x130").len() / (200 * 130);
        println!("region: {frames} frames up to the change");
        assert!(frames >= 30, "{frames} frames");

        // Restoring a static window can produce just one image. Pump its messages
        // without forcing another frame by repainting or resizing the window.
        let capture_restored = |codec, name: &str, output: &Path| {
            use windows_sys::Win32::UI::WindowsAndMessaging::{DispatchMessageW, PM_REMOVE, PeekMessageW};

            window.paint(320, 220, true);
            window.set_minimized(true);
            let session = window.record(codec, None, output);
            std::thread::sleep(Duration::from_millis(500));
            assert_eq!(session.capture.encoder_works(), None, "{name}: started while minimized");
            window.set_minimized(false);
            wait_for_encoder(&session, name, &mut || {
                // SAFETY: this thread owns the test window and its message queue.
                unsafe {
                    let mut message = std::mem::zeroed();
                    while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                        DispatchMessageW(&message);
                    }
                }
                std::thread::sleep(Duration::from_millis(16));
            });
            let GraphicsCaptureItemType::Window((item, _)) =
                Window::from_raw_hwnd(window.0).try_into().unwrap() else { unreachable!() };
            let size = item.Size().unwrap();
            assert!(size.Width >= 240 && size.Height >= 160, "window did not restore");
            (session, (size.Width as u32, size.Height as u32))
        };

        let output = directory.join("minimized.mkv");
        let (session, (width, height)) = capture_restored(Codec::Lossless, "minimized lossless", &output);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut resize_width = 240;
        while !session.capture.is_finished() {
            assert!(Instant::now() < deadline, "lossless kept recording while the window was resizing");
            window.step(resize_width, 160);
            resize_width = if resize_width == 240 { 264 } else { 240 };
        }
        assert_eq!(stop_session(session), Ok(output.to_string_lossy().into_owned()));
        let decoded = crate::lossless::tests::ffmpeg()
            .args(["-nostdin", "-hide_banner", "-xerror", "-i"])
            .arg(&output)
            .args(["-map", "0:v:0", "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "gray", "pipe:1"])
            .output()
            .unwrap();
        assert!(decoded.status.success(), "{}", String::from_utf8_lossy(&decoded.stderr));
        assert_eq!(decoded.stdout.len(), (width * height) as usize, "wrong restored lossless frame size");

        let output = directory.join("minimized.mp4");
        let (session, restored) = capture_restored(Codec::H264, "minimized H.264", &output);
        let ActiveCapture::Lossy { control, .. } = &session.capture else { unreachable!() };
        assert_eq!(control.callback().lock().encoder_size.unwrap(), even_encoder_size(restored).unwrap());
        for (w, h) in [(320, 220), (192, 128)] {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                window.paint(w, h, true);
            }
        }
        assert_eq!(stop_session(session), Ok(output.to_string_lossy().into_owned()));
        let pixels = decode(&output, "240x160");
        let frames = pixels.as_chunks::<{ 240 * 160 }>().0;
        let second = AppSettings::default().fps as usize;
        let end = frames.len();
        assert!(end >= 5 * second, "only {end} frames after restoring");
        // Sample well away from the borders and omit the transitions. The inner
        // patch stays white while the bottom right must turn black after shrinking.
        let mean = |frame: &[u8; 240 * 160], x: usize, y: usize| {
            frame.chunks_exact(240).skip(y).take(8)
                .flat_map(|row| &row[x..x + 8]).map(|&pixel| usize::from(pixel)).sum::<usize>() / 64
        };
        for (shrunk, start) in [(false, second), (true, end - 2 * second)] {
            let matching = frames[start..start + second].iter().filter(|frame| {
                let corner = mean(frame, 192, 128);
                mean(frame, 80, 70) > 200 && if shrunk { corner < 40 } else { corner > 200 }
            }).count();
            assert!(matching * 4 >= second * 3, "shrunk={shrunk}: {matching}/{second} frames matched");
        }

        for (codec, name, frames) in [
            (Codec::H264, "failed.mp4", 60),
            (Codec::Lossless, "failed.mkv", 60),
            (Codec::Lossless, "never-started.mkv", 0),
        ] {
            window.step(240, 160);
            FAIL_NEXT_FRAME.store(frames == 0, Ordering::Relaxed);
            let output = directory.join(name);
            let session = window.record(codec, None, &output);
            if frames != 0 {
                wait_for_encoder(&session, name, &mut || window.step(240, 160));
                for _ in 0..frames {
                    window.step(240, 160);
                }
                FAIL_NEXT_FRAME.store(true, Ordering::Relaxed);
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            while !session.capture.is_finished() {
                assert!(Instant::now() < deadline, "{name}: the recording went on without frames");
                window.step(240, 160);
            }
            let error = stop_session(session).unwrap_err();
            assert_eq!(error.matches("0x80004005").count(), 1, "{name}: {error}");
            if codec == Codec::H264 {
                assert!(error.ends_with(&format!(" / Video saved: {}", output.display())), "{error}");
            }
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn the_first_end_wins_and_stopping_ends_the_keep_alive_worker() {
        // A stop after the target closed does not overwrite the closing time.
        let end_boundary = EndBoundary::default();
        let mut handler = idle_handler(end_boundary.clone());
        let keep_alive = KeepAlive::spawn(end_boundary.clone(), || true).unwrap();
        handler.on_closed().unwrap();
        let closed_at = *end_boundary.get().unwrap();
        keep_alive.begin_stop();
        assert_eq!(keep_alive.join(), None);
        assert_eq!(end_boundary.get(), Some(&closed_at));
        let timeline = timeline_from(closed_at - Duration::from_secs(1), 0);
        assert_eq!(
            running(timeline).final_slots(*end_boundary.get().unwrap()),
            [Some(0), Some(59)]
        );
        // A recording that never started gets no keep-alive or end frame and is not marked as failed.
        handler.send_keep_alive();
        handler.send_final_frame();
        assert!(handler.pipeline_error.is_none() && !handler.encoder_failed);

        // If the stop comes first, its time becomes the end.
        let end_boundary = EndBoundary::default();
        let keep_alive = KeepAlive::spawn(end_boundary.clone(), || true).unwrap();
        let before_stop = Instant::now();
        keep_alive.begin_stop();
        let stopped_at = *end_boundary.get().unwrap();
        assert!(stopped_at >= before_stop);
        idle_handler(end_boundary.clone()).on_closed().unwrap();
        assert_eq!(end_boundary.get(), Some(&stopped_at));
        assert_eq!(keep_alive.join(), None);
    }
}
