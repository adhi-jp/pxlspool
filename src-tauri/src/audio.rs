//! Captures real audio with WASAPI loopback.
//! The audio clock of the encoder advances by the cumulative sample count, so
//! the shortfall against the wall clock is filled with silence to keep in sync with the video.
//! That is for breaks in the sound. A device whose clock differs is followed by repeating or
//! dropping single frames.
//! The constants are a 0.2 s capture buffer, a 0.1 s push chunk, a 0.1 s queue limit, and a 10 ms hysteresis.
//! Capture follows the default output device. While no device can be captured,
//! silence is supplied and the recording itself continues.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Seek, Write};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wasapi::{
    initialize_mta, AudioCaptureClient, AudioClient, Device, DeviceEnumerator, Direction, Handle,
    SampleType, StreamMode, WasapiError, WaveFormat,
};

const SAMPLE_RATE_HZ: usize = 48_000;
const CHANNELS: usize = 2;
const BITS: usize = 16;
const SAMPLE_RATE: u64 = SAMPLE_RATE_HZ as u64;
const BLOCK_ALIGN: usize = CHANNELS * BITS / 8;
const PUSH_CHUNK_SAMPLES: u64 = 4_800;
const PUSH_CHUNK_BYTES: usize = PUSH_CHUNK_SAMPLES as usize * BLOCK_ALIGN;
// Of sound that is not due yet, for example after a device delivered too much at once.
const MAX_QUEUED_SAMPLES: usize = 4_800;
const HYSTERESIS_SAMPLES: u64 = 480;
// How long to measure the clock of the device, and how much drift to leave alone.
const DRIFT_WINDOW: i64 = SAMPLE_RATE_HZ as i64;
const DRIFT_TOLERANCE: i64 = 48;
// How far a device can drift until its next measurement is done.
const DRIFT_MARGIN: i64 = 12;
// A larger change is no drift but a pause. Edits must not make up for it.
const DRIFT_LIMIT: i64 = 240;
// A change that so many wakes in a row find is a pause and not a late wake.
const PAUSE_WAKES: u32 = 3;
// Each 10 ms of sound get at most one edit.
const EDIT_SECTION: usize = 480;
const DEVICE_POLL_INTERVAL: Duration = Duration::from_millis(500);
const MIN_REPORTED_OUTAGE: Duration = Duration::from_secs(2);
// While a device closes or opens, how often silence is sent, and how far it stays behind the
// clock, because the new sound has its place from the start of the device on.
const REOPEN_WAKE: Duration = Duration::from_millis(20);
const REOPEN_LAG: Duration = Duration::from_millis(100);
// How long a start or a stop waits for a device call that does not return.
pub(crate) const DEVICE_TIMEOUT: Duration = Duration::from_secs(10);

// All recording threads share this clock. A single slow writer cannot signal a pause.
const PAUSE_GAP: Duration = Duration::from_secs(1);
const SUSPEND_GAP: Duration = Duration::from_secs(30);
const SUSPENDED: &str = "The system or the app was suspended";
const NO_RESPONSE: &str = "The audio device does not respond";

pub type FirstFrameSignal = Arc<OnceLock<Instant>>;
pub type EndBoundary = Arc<VideoEnd>;

// The video end that all threads of a recording share. `Instant` goes on during sleep, and
// any thread can be the first to run afterwards. So each one reports the time that it is
// about to use, and a long gap ends the recording at the last time reported before it.
#[derive(Default)]
pub struct VideoEnd {
    at: OnceLock<Instant>,
    observed: Mutex<Observed>,
}

#[derive(Default)]
struct Observed {
    last: Option<Instant>,
    // Last observation before the most recent short pause and first one after it.
    latest_pause: Option<(Instant, Instant)>,
    // Before the CLI timer can be armed, all observers share the first frame's deadline.
    setup_limit: Option<(FirstFrameSignal, Duration)>,
    setup_timed_out: bool,
    // Why the recording ended before anyone asked it to.
    reason: Option<&'static str>,
}

impl VideoEnd {
    pub fn get(&self) -> Option<&Instant> {
        self.at.get()
    }

    // Use `now` for the recording only if this returns no end.
    pub fn observe(&self, now: Instant) -> Option<&Instant> {
        drop(self.advance(now));
        self.at.get()
    }

    // The first end wins, including a target closing before a manual stop.
    pub fn end(&self, now: Instant, reason: Option<&'static str>) -> Instant {
        let mut observed = self.advance(now);
        *self.at.get_or_init(|| {
            observed.reason = reason;
            // Another thread may have accepted a frame since we read the clock.
            observed.last.unwrap_or(now)
        })
    }

    pub fn reason(&self) -> Option<&'static str> {
        self.lock().reason
    }

    pub(crate) fn latest_pause(&self) -> Option<(Instant, Instant)> {
        self.lock().latest_pause
    }

    pub(crate) fn limit_setup(&self, first_frame: &FirstFrameSignal, limit: Duration) {
        self.lock().setup_limit = Some((first_frame.clone(), limit));
    }

    pub(crate) fn finish_setup(&self, now: Instant) -> Option<FirstFrameSignal> {
        self.advance(now).setup_limit.take().map(|(first, _)| first)
    }

    pub(crate) fn setup_timed_out(&self) -> bool {
        self.lock().setup_timed_out
    }

    fn advance(&self, now: Instant) -> MutexGuard<'_, Observed> {
        let mut observed = self.lock();
        let last = observed.last.unwrap_or(now);
        if self.at.get().is_none() {
            let gap = now.saturating_duration_since(last);
            if gap >= SUSPEND_GAP {
                let _ = self.at.set(last);
                observed.reason = Some(SUSPENDED);
            } else if let Some(deadline) = observed.setup_limit.as_ref()
                .and_then(|(first, limit)| first.get()?.checked_add(*limit))
                .filter(|&deadline| deadline <= last.max(now))
            {
                // Publication can lag the first frame. Never retract time already used.
                let _ = self.at.set(observed.last.map_or(deadline, |at| at.max(deadline)));
                observed.setup_timed_out = true;
            } else if gap >= PAUSE_GAP {
                observed.latest_pause = Some((last, now));
            }
        }
        observed.last = Some(last.max(now));
        observed
    }

    fn lock(&self) -> MutexGuard<'_, Observed> {
        self.observed.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub type AudioSink = Arc<dyn Fn(&[u8]) -> AudioSinkResult + Send + Sync>;
pub type AudioErrorSink = Arc<dyn Fn(String) + Send + Sync>;

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum AudioSinkResult {
    Sent,
    Pending,
    Done,
    Failed,
}

// Large PCM packets, including 100 ms of silence, caused MP4 video frames to
// disappear in tests. Sending those bursts in 5 ms pieces reduced the losses.
// Keep ordinary 10 ms packets intact and let the encoder count the same samples.
pub(crate) fn send_mp4_audio<E>(
    buffer: &[u8],
    mut send: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<(), E> {
    const TEN_MS: usize = SAMPLE_RATE_HZ / 100 * BLOCK_ALIGN;
    const FIVE_MS: usize = SAMPLE_RATE_HZ / 200 * BLOCK_ALIGN;
    if buffer.is_empty() {
        Ok(())
    } else if buffer.len() <= TEN_MS {
        send(buffer)
    } else {
        buffer.chunks(FIVE_MS).try_for_each(send)
    }
}

pub struct AudioCapture {
    thread: JoinHandle<()>,
    // Gets the result of the opening, and disconnects when the thread is done.
    ready: mpsc::Receiver<Result<(), String>>,
    stop: EndBoundary,
}

pub struct PcmWavFile {
    state: Arc<Mutex<PcmWavState>>,
}

struct PcmWavState {
    file: Option<BufWriter<File>>,
    data_bytes: u64,
    error: Option<String>,
}

impl PcmWavFile {
    pub fn create(claim: &File, error_sink: AudioErrorSink) -> Result<(Self, AudioSink), String> {
        // The original handle keeps the WAV reserved through finalization and muxing.
        let mut file = claim.try_clone()
            .map_err(|error| format!("Could not create the temporary WAV file: {error}"))?;
        file.write_all(&disk_wav_header(0))
            .map_err(|error| format!("Could not write the WAV header: {error}"))?;

        let state = Arc::new(Mutex::new(PcmWavState {
            // Combine small loopback packets into at most 100 ms of PCM.
            // Write the placeholder header before buffering to catch setup failures.
            file: Some(BufWriter::with_capacity(PUSH_CHUNK_BYTES, file)),
            data_bytes: 0,
            error: None,
        }));
        let sink_state = state.clone();
        let sink: AudioSink = Arc::new(move |buffer| {
            let error = {
                let mut state = match sink_state.lock() {
                    Ok(state) => state,
                    Err(poisoned) => poisoned.into_inner(),
                };
                let PcmWavState { file, data_bytes, error } = &mut *state;
                let Some(file) = file else {
                    return AudioSinkResult::Done;
                };
                if error.is_some() {
                    return AudioSinkResult::Failed;
                }

                match file.write_all(buffer) {
                    Ok(()) => {
                        *data_bytes += buffer.len() as u64;
                        None
                    }
                    Err(write_error) => {
                        let error = format!("Could not write PCM audio to the WAV file: {write_error}");
                        state.error = Some(error.clone());
                        Some(error)
                    }
                }
            };

            if let Some(error) = error {
                error_sink(error);
                AudioSinkResult::Failed
            } else {
                AudioSinkResult::Sent
            }
        });

        Ok((Self { state }, sink))
    }

    // Keep write and header errors separate. The sink may already have
    // reported the write error, but cannot have seen the header error.
    pub fn finalize(self) -> Result<(), Vec<String>> {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(writer) = state.file.take() else {
            return state.error.take().map_or(Ok(()), |error| Err(vec![error]));
        };
        finalize_wav(writer, state.data_bytes, state.error.take())
    }
}

fn finalize_wav(
    mut writer: BufWriter<impl Write + Seek>,
    accepted: u64,
    mut write_error: Option<String>,
) -> Result<(), Vec<String>> {
    // A full drive can reject the last batch. Detach the writer before
    // seeking so Drop cannot retry a buffered write over the header.
    if let Err(error) = writer.flush() {
        write_error.get_or_insert_with(|| format!("Could not flush PCM audio to the WAV file: {error}"));
    }
    let written = accepted.saturating_sub(writer.buffer().len() as u64);
    let data_bytes = written - written % BLOCK_ALIGN as u64;
    let (mut file, _) = writer.into_parts();
    let patch_result = (|| -> Result<(), std::io::Error> {
        file.rewind()?;
        file.write_all(&disk_wav_header(data_bytes))?;
        file.flush()
    })();
    let patch_error = patch_result
        .err()
        .map(|error| format!("Could not finalize the WAV header size: {error}"));
    let errors: Vec<_> = write_error.into_iter().chain(patch_error).collect();
    if errors.is_empty() { Ok(()) } else { Err(errors) }
}

pub(crate) fn wav_header(data_bytes: u32) -> [u8; 44] {
    let mut header = [0_u8; 44];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&data_bytes.saturating_add(36).to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16_u32.to_le_bytes());
    header[20..22].copy_from_slice(&1_u16.to_le_bytes());
    header[22..24].copy_from_slice(&(CHANNELS as u16).to_le_bytes());
    header[24..28].copy_from_slice(&(SAMPLE_RATE_HZ as u32).to_le_bytes());
    let byte_rate = SAMPLE_RATE_HZ as u32 * BLOCK_ALIGN as u32;
    header[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    header[32..34].copy_from_slice(&(BLOCK_ALIGN as u16).to_le_bytes());
    header[34..36].copy_from_slice(&(BITS as u16).to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    header
}

// The live pipe keeps the 44-byte streaming header. On disk, reserving a
// 28-byte ds64 chunk as JUNK lets us switch to RF64 without moving the PCM.
pub(crate) const WAV_HEADER_BYTES: usize = 80;

pub(crate) fn disk_wav_header(data_bytes: u64) -> [u8; WAV_HEADER_BYTES] {
    let streaming = wav_header(u32::MAX);
    let mut header = [0; WAV_HEADER_BYTES];
    header[..12].copy_from_slice(&streaming[..12]);
    header[48..].copy_from_slice(&streaming[12..]);
    header[16..20].copy_from_slice(&28_u32.to_le_bytes());
    let riff_size = data_bytes + (WAV_HEADER_BYTES as u64 - 8);
    if let Ok(size) = u32::try_from(riff_size) {
        header[4..8].copy_from_slice(&size.to_le_bytes());
        header[12..16].copy_from_slice(b"JUNK");
        header[76..80].copy_from_slice(&(data_bytes as u32).to_le_bytes());
    } else {
        // Both 32-bit sizes stay at the streaming sentinel.
        header[..4].copy_from_slice(b"RF64");
        header[12..16].copy_from_slice(b"ds64");
        header[20..28].copy_from_slice(&riff_size.to_le_bytes());
        header[28..36].copy_from_slice(&data_bytes.to_le_bytes());
        header[36..44].copy_from_slice(&(data_bytes / BLOCK_ALIGN as u64).to_le_bytes());
    }
    header
}

// A partial rewrite can leave a plausible data length and inconsistent
// sizes elsewhere. Only trust an exact header we could have finalized.
pub(crate) fn wav_data_bytes(header: &[u8; WAV_HEADER_BYTES], file_size: u64) -> Option<u64> {
    let available = file_size.checked_sub(WAV_HEADER_BYTES as u64)?;
    let bytes = if &header[..4] == b"RF64" {
        u64::from_le_bytes(header[28..36].try_into().ok()?)
    } else {
        u64::from(u32::from_le_bytes(header[76..80].try_into().ok()?))
    };
    if bytes == 0 || bytes > available || !bytes.is_multiple_of(BLOCK_ALIGN as u64) {
        return None;
    }
    (*header == disk_wav_header(bytes)).then_some(bytes)
}

impl AudioCapture {
    pub fn start(
        sink: AudioSink,
        error_sink: AudioErrorSink,
        first_frame: FirstFrameSignal,
        stop: EndBoundary,
    ) -> Result<Self, String> {
        let thread_stop = stop.clone();
        Self::spawn(stop, DEVICE_TIMEOUT, move |ready_sender| {
            struct AudioComGuard(std::marker::PhantomData<*const ()>);

            impl Drop for AudioComGuard {
                fn drop(&mut self) {
                    wasapi::deinitialize();
                }
            }

            if let Err(error) = initialize_mta().ok() {
                let _ = ready_sender.send(Err(format!(
                    "Failed to initialize COM for audio: {error}"
                )));
                return;
            }
            // Balance both S_OK and S_FALSE after run_audio_thread drops its sinks.
            let _com = AudioComGuard(std::marker::PhantomData);
            run_audio_thread(sink, error_sink, first_frame, thread_stop, ready_sender);
        })
    }

    fn spawn(
        stop: EndBoundary,
        limit: Duration,
        run: impl FnOnce(&mpsc::SyncSender<Result<(), String>>) + Send + 'static,
    ) -> Result<Self, String> {
        let (ready_sender, ready) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("pxlspool-audio".into())
            .spawn(move || run(&ready_sender))
            .map_err(|error| format!("Could not initialize the audio capture thread: {error}"))?;
        let audio = Self { thread, ready, stop };
        let error = match audio.ready.recv_timeout(limit) {
            Ok(Ok(())) => return Ok(audio),
            Ok(Err(error)) => error,
            // If the device opens after all, the thread closes it, because nobody receives that.
            Err(mpsc::RecvTimeoutError::Timeout) => return Err(NO_RESPONSE.to_string()),
            Err(error) => format!("Could not initialize the audio capture thread: {error}"),
        };
        if let Err(error) = audio.join(limit) {
            log_error!("{error}");
        }
        Err(error)
    }

    pub fn stop(self) -> Result<(), String> {
        self.stop_within(DEVICE_TIMEOUT)
    }

    fn stop_within(self, limit: Duration) -> Result<(), String> {
        self.stop.end(Instant::now(), None);
        self.join(limit)
    }

    // A thread that does not end is left alone. It only has the sink of its own recording, which
    // takes nothing more once that is finished.
    fn join(self, limit: Duration) -> Result<(), String> {
        if self.ready.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Timeout) {
            return Err(NO_RESPONSE.to_string());
        }
        self.thread.join().map_err(|_| "The audio capture thread terminated abnormally".to_string())
    }
}

fn run_audio_thread(
    sink: AudioSink,
    error_sink: AudioErrorSink,
    first_frame: FirstFrameSignal,
    stop: EndBoundary,
    ready_sender: &mpsc::SyncSender<Result<(), String>>,
) {
    let enumerator = match DeviceEnumerator::new() {
        Ok(enumerator) => enumerator,
        Err(error) => {
            let _ = ready_sender.send(Err(format!(
                "Could not initialize the audio device list: {error}"
            )));
            return;
        }
    };
    let capture = Capture::new(WasapiSource { enumerator }, first_frame, stop);
    open_and_run(capture, &sink, &error_sink, ready_sender);
}

fn open_and_run<S: CaptureSource>(
    mut capture: Capture<S>,
    sink: &AudioSink,
    error_sink: &AudioErrorSink,
    ready_sender: &mpsc::SyncSender<Result<(), String>>,
) {
    if let Err(error) = capture.open() {
        let _ = ready_sender.send(Err(error));
        return;
    }
    if ready_sender.send(Ok(())).is_err() {
        capture.close();
        return;
    }
    capture.run(sink, error_sink);
}

// The device calls and the clock of the audio thread. Tests replace them.
trait CaptureSource {
    type Stream;

    fn now(&self) -> Instant;
    fn default_id(&self) -> Result<String, String>;
    // Return the device ID, stream and time immediately before starting capture.
    fn open(&self) -> Result<(String, Self::Stream, Instant), String>;
    fn close(&self, stream: Self::Stream);
    // Returns after an audio event or the timeout. Without a stream it only sleeps.
    fn wait(&self, stream: Option<&Self::Stream>, timeout: Duration) -> Result<(), String>;
    // Copies the next packet and returns its length in bytes and the silence flag.
    fn read_packet(
        &self,
        stream: &Self::Stream,
        scratch: &mut Vec<u8>,
    ) -> Result<Option<(usize, bool)>, String>;
}

struct WasapiSource {
    enumerator: DeviceEnumerator,
}

struct WasapiStream {
    capture_client: AudioCaptureClient,
    audio_client: AudioClient,
    event_handle: Handle,
}

impl WasapiSource {
    fn default_device(&self) -> Result<(String, Device), String> {
        self.enumerator
            .get_default_device(&Direction::Render)
            .and_then(|device| Ok((device.get_id()?, device)))
            .map_err(|error| format!("Could not get the default audio output device: {error}"))
    }
}

impl CaptureSource for WasapiSource {
    type Stream = WasapiStream;

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn default_id(&self) -> Result<String, String> {
        self.default_device().map(|(id, _)| id)
    }

    fn open(&self) -> Result<(String, WasapiStream, Instant), String> {
        let (id, device) = self.default_device()?;
        let mut audio_client = device
            .get_iaudioclient()
            .map_err(|error| format!("Could not create the audio capture client: {error}"))?;
        let wave_format =
            WaveFormat::new(BITS, BITS, &SampleType::Int, SAMPLE_RATE_HZ, CHANNELS, None);
        let stream_mode = StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns: 2_000_000,
        };
        audio_client
            .initialize_client(&wave_format, &Direction::Capture, &stream_mode)
            .map_err(|error| format!("Could not initialize loopback audio: {error}"))?;
        let event_handle = audio_client
            .set_get_eventhandle()
            .map_err(|error| format!("Could not initialize the audio event: {error}"))?;
        let capture_client = audio_client
            .get_audiocaptureclient()
            .map_err(|error| format!("Could not create the audio input client: {error}"))?;
        let started_at = self.now();
        audio_client
            .start_stream()
            .map_err(|error| format!("Could not start loopback audio: {error}"))?;
        Ok((id, WasapiStream { capture_client, audio_client, event_handle }, started_at))
    }

    fn close(&self, stream: WasapiStream) {
        if let Err(error) = stream.audio_client.stop_stream() {
            log_error!("Failed to stop the audio capture: {error}");
        }
    }

    fn wait(&self, stream: Option<&WasapiStream>, timeout: Duration) -> Result<(), String> {
        let Some(stream) = stream else {
            thread::sleep(timeout);
            return Ok(());
        };
        match stream.event_handle.wait_for_event(timeout.as_millis() as u32) {
            Ok(()) | Err(WasapiError::EventTimeout) => Ok(()),
            Err(error) => Err(format!("Failed to wait for the system audio event: {error}")),
        }
    }

    fn read_packet(
        &self,
        stream: &WasapiStream,
        scratch: &mut Vec<u8>,
    ) -> Result<Option<(usize, bool)>, String> {
        let client = &stream.capture_client;
        (|| match client.get_next_packet_size()? {
            Some(0) | None => Ok(None),
            Some(packet_frames) => {
                scratch.resize(packet_frames as usize * BLOCK_ALIGN, 0);
                let (frames, buffer_info) = client.read_from_device(scratch)?;
                Ok(Some((frames as usize * BLOCK_ALIGN, buffer_info.flags.silent)))
            }
        })()
        .map_err(|error: WasapiError| format!("Failed to capture system audio: {error}"))
    }
}

struct OpenStream<T> {
    id: String,
    opened_at: Instant,
    empty_at: Option<Instant>,
    stream: T,
}

#[derive(Default)]
struct Received {
    reopen: bool,
    // Keep the last accepted packet even if the next read fails or stop cuts the drain short.
    last_packet: Option<Instant>,
    interrupted: bool,
}

// Follows the clock of a device while its sound has no break. An offset is the number of frames
// that the sound lies behind the PC clock. A late wake can only make it look larger, so the
// lowest one in a window is the true one if any wake was on time. If none was, the sound moves
// by a part of the lateness, which does no harm.
#[derive(Default)]
struct Drift {
    // Frames received in this window, and the lowest offset seen with them.
    received: i64,
    lowest: i64,
    // Where the sound began, up to 10 ms off. Edits keep it there.
    origin: Option<i64>,
    // How far the last window was from the origin. None until one is complete.
    distance: Option<i64>,
    // Wakes with sound in a row that found it too late for drift. An empty wake between them does
    // not reset it.
    late: u32,
}

impl Drift {
    fn is_new(&self) -> bool {
        self.received == 0 && self.origin.is_none()
    }

    // The frames to add in this window, or to drop if negative. A steady device drifts as many.
    fn excess(&self) -> i64 {
        self.distance.map_or(0, |distance| distance - distance.clamp(-DRIFT_TOLERANCE, DRIFT_TOLERANCE))
    }

    // How far the sound is from the origin by now, as far as that is known.
    fn drift(&self) -> i64 {
        self.distance.map_or(0, |distance| distance + self.excess())
    }

    // Where the sound stands by now, if that is behind the clock.
    fn standing(&self) -> i64 {
        let origin = self.origin.filter(|_| self.distance.is_some());
        origin.map_or(self.lowest, |origin| origin + self.drift()).max(0)
    }

    // Whether a pause before this offset must be filled.
    fn is_pause(&mut self, offset: i64, received: bool) -> bool {
        let change = offset - self.standing();
        if change > HYSTERESIS_SAMPLES as i64 + DRIFT_MARGIN {
            return true;
        }
        if !received {
            return false;
        }
        // One wake can be late by almost 10 ms. If the next ones find the same, it was a pause.
        self.late = if change > DRIFT_LIMIT { self.late + 1 } else { 0 };
        if self.late < PAUSE_WAKES {
            return false;
        }
        // Fill it if the sound is early by more than 10 ms, and not only because of drift.
        let fill = offset.min(offset - self.drift() + DRIFT_MARGIN) > HYSTERESIS_SAMPLES as i64;
        // Otherwise the sound may be early from now on. The next window tells. Only it can move
        // the origin, because three late wakes can also meet by chance.
        (self.received, self.distance, self.late) = (0, None, 0);
        fill
    }

    // `queue` holds the new sound from the frame `new` on.
    fn follow(&mut self, offset: i64, queue: &mut VecDeque<u8>, new: usize) {
        if self.received == 0 || offset < self.lowest {
            self.lowest = offset;
        }
        let excess = self.excess();
        let end = queue.len() / BLOCK_ALIGN;
        // Spread the edits over the window. Go backward because an edit moves what follows it.
        for from in (new..end).step_by(EDIT_SECTION).rev() {
            let to = end.min(from + EDIT_SECTION);
            let due = |frame| (self.received + (frame - new) as i64) * excess.abs() / DRIFT_WINDOW;
            if due(from) < due(to) && edit_frame(queue, from..to, excess > 0) {
                self.lowest -= excess.signum();
            }
        }
        self.received += (end - new) as i64;
        if self.received < DRIFT_WINDOW {
            return;
        }
        self.received = 0;
        let origin = self.origin.get_or_insert(self.lowest);
        let mut distance = self.lowest - *origin;
        if distance.abs() > DRIFT_LIMIT {
            // Being early by more than 10 ms must stay a reason to fill.
            *origin = self.lowest.min(HYSTERESIS_SAMPLES as i64);
            distance = 0;
        }
        self.distance = Some(distance);
    }
}

struct Capture<S: CaptureSource> {
    source: S,
    stream: Option<OpenStream<S::Stream>>,
    // Only the first receive after a device change during recording needs this bound.
    restarted_at: Option<Instant>,
    // When to compare the default device next or, without a stream, to open it.
    next_poll: Instant,
    queued_audio: VecDeque<u8>,
    // Absolute sample positions so a stop can resume a partially sent gap.
    gap: std::ops::Range<u64>,
    drift: Drift,
    scratch: Vec<u8>,
    first_frame: FirstFrameSignal,
    stop: EndBoundary,
    lost_since: Option<Instant>,
    lost: Duration,
    first_error: Option<String>,
}

impl<S: CaptureSource> Capture<S> {
    fn new(source: S, first_frame: FirstFrameSignal, stop: EndBoundary) -> Self {
        Self {
            next_poll: source.now(),
            source,
            restarted_at: None,
            stream: None,
            queued_audio: VecDeque::new(),
            gap: 0..0,
            drift: Drift::default(),
            scratch: Vec::new(),
            first_frame,
            stop,
            lost_since: None,
            lost: Duration::ZERO,
            first_error: None,
        }
    }

    fn run(mut self, sink: &AudioSink, error_sink: &AudioErrorSink) {
        if let Some(t0) = self.wait_for_first_frame() {
            self.record(sink, t0);
            if let Some(error) = self.outage_error() {
                error_sink(error);
            }
        }
        self.close();
    }

    fn wait_for_first_frame(&mut self) -> Option<Instant> {
        let t0 = loop {
            // A very short recording may already have ended when we wake.
            // Still fill the interval from the first frame to the latched end.
            let ended = self.stop.get().is_some();
            if let Some(first_frame) = self.first_frame.get() {
                break *first_frame;
            }
            if ended {
                return None;
            }
            if self.receive(Duration::from_millis(50)).reopen {
                let _ = self.reopen();
            }
            self.queued_audio.clear();
        };
        if self.drain_packets().reopen {
            // Video has started and the replacement stream has not been drained.
            self.restarted_at = self.reopen();
        }
        self.queued_audio.clear();
        Some(t0)
    }

    fn record(&mut self, sink: &AudioSink, t0: Instant) {
        let mut pushed_samples = 0_u64;
        loop {
            if self.stop.get().is_some() {
                break;
            }
            match self.step(sink, t0, &mut pushed_samples) {
                PushResult::Continue => {}
                PushResult::StopRequested => break,
                PushResult::SinkGone => return,
            }
        }

        // Only use PCM accepted before stop. A fresh device drain here
        // could move a later sound into a gap at the end of an idle capture.
        // An event timeout, slow capture teardown or a device failure must
        // not add extra samples to the recording after the video has stopped.
        let target_samples = elapsed_samples(t0, *self.stop.get().expect("latched video end"));
        if self.push_due(sink, &mut pushed_samples, target_samples, false) != PushResult::SinkGone {
            let _ = push_silence(sink, &self.stop.at, &mut pushed_samples, target_samples, false);
        }
    }

    fn push_due(
        &mut self,
        sink: &AudioSink,
        pushed_samples: &mut u64,
        target: u64,
        observe_stop: bool,
    ) -> PushResult {
        if !self.gap.is_empty() {
            let result = push_real_audio(
                sink, &self.stop.at, &mut self.queued_audio, pushed_samples, self.gap.start.min(target), observe_stop,
            );
            if result != PushResult::Continue {
                return result;
            }
            let result = push_silence(sink, &self.stop.at, pushed_samples, self.gap.end.min(target), observe_stop);
            if result != PushResult::Continue {
                return result;
            }
            self.gap = 0..0;
        }
        push_real_audio(sink, &self.stop.at, &mut self.queued_audio, pushed_samples, target, observe_stop)
    }

    fn step(&mut self, sink: &AudioSink, t0: Instant, pushed_samples: &mut u64) -> PushResult {
        let old = (self.queued_audio.len() / BLOCK_ALIGN) as u64;
        let mut timeout = Duration::from_millis(100);
        let restart = self.restarted_at.take();
        let empty = self.stream.as_mut().and_then(|open| open.empty_at.take());
        if let Some(at) = restart.or(empty) {
            // Count time spent starting the stream or returning from an empty
            // read against this wait. Round a fractional wait up for WASAPI.
            let elapsed = self.source.now().saturating_duration_since(at);
            timeout = timeout.saturating_sub(Duration::from_millis(elapsed.as_millis() as u64));
        }
        let received = self.receive(timeout);
        let now = self.source.now();
        let target_samples = elapsed_samples(t0, now);
        // Previously queued PCM is due first. Place new sound against its last
        // read time, even if the next read failed or returned empty after stop.
        let new = (self.queued_audio.len() / BLOCK_ALIGN) as u64 - old;
        let start = pushed_samples.saturating_add(old);
        let end = match received.last_packet {
            Some(at) => elapsed_samples(t0, at).saturating_sub(new),
            None => {
                let empty_at = self.stream.as_ref().and_then(|open| open.empty_at);
                empty_at.map_or(target_samples, |at| elapsed_samples(t0, at))
            }
        };
        // Silence sent during a slow start can overlap the first sound of the device. Drop that
        // part, or all sound after it would be late.
        let overlap = restart.map_or(0, |at| start.saturating_sub(end.max(elapsed_samples(t0, at))));
        drop(self.queued_audio.drain(..overlap as usize * BLOCK_ALIGN));
        let (new, end) = (new - overlap, end + overlap);
        let offset = end as i64 - start as i64;
        // Drift is no gap, not even with a late wake on top of it.
        let first = self.drift.is_new();
        let pause = first || self.drift.is_pause(offset, new > 0);
        let end = if pause { end } else { end.min(start + HYSTERESIS_SAMPLES) };
        let opened = match &self.stream {
            Some(open) if new > 0 || restart.is_some() => elapsed_samples(t0, open.opened_at),
            _ => 0,
        };
        let restart = restart.map(|at| elapsed_samples(t0, at));
        let interrupted = new > 0 && received.interrupted;
        self.gap = start..gap_end(start, end, opened, restart, interrupted);
        if new > 0 && !interrupted && first {
            // Silence comes before this sound, so fill it up to here. If this wake is late, the
            // sound begins up to 10 ms late. That leaves room for later wakes that are late too,
            // while a rest of the silence would become a hole at the first of them.
            self.gap.end = self.gap.end.max(end);
        }
        // Reopening counted the whole call as an outage. Give back only
        // the part covered by accepted PCM, including a drain cut by stop.
        if restart.is_some() && new > 0 && self.gap.end < opened {
            let recovered = opened - self.gap.end;
            self.lost = self.lost.saturating_sub(Duration::from_secs(recovered) / SAMPLE_RATE_HZ as u32);
        }
        if self.stop.observe(now).is_some() {
            return PushResult::StopRequested;
        }
        if !self.gap.is_empty() {
            self.drift = Drift::default();
        }
        if new > 0 {
            let filled = self.gap.end.saturating_sub(start) as i64;
            self.drift.follow(offset - filled, &mut self.queued_audio, old as usize);
        }
        let result = self.push_due(sink, pushed_samples, target_samples, true);
        if result != PushResult::Continue {
            return result;
        }
        // Not earlier: after a stall of this thread the queue is long, but all of it is due.
        trim_excess_audio(&mut self.queued_audio);
        if !received.reopen {
            return result;
        }

        self.restarted_at = self.reopen_during_recording(sink, t0, pushed_samples);
        let observed = match &self.stream {
            Some(open) => open.opened_at,
            None => self.source.now(),
        };
        if self.stop.observe(observed).is_some() {
            return PushResult::StopRequested;
        }
        // Fill only the known gap. The first drain will place the new sound.
        let target_samples = elapsed_samples(t0, self.restarted_at.unwrap_or(observed));
        push_silence(sink, &self.stop.at, pushed_samples, target_samples, true)
    }

    fn receive(&mut self, timeout: Duration) -> Received {
        let Some(open) = &self.stream else {
            let until_retry = self.next_poll.saturating_duration_since(self.source.now());
            let _ = self.source.wait(None, timeout.min(until_retry));
            return Received { reopen: self.source.now() >= self.next_poll, ..Received::default() };
        };
        let waited = self.source.wait(Some(&open.stream), timeout);
        // Sound from after a long gap must not fill the end before it.
        self.stop.observe(self.source.now());
        if let Err(error) = waited {
            self.lose_stream(error);
            return Received { reopen: true, ..Received::default() };
        }
        let mut changed = false;
        if self.stop.get().is_none() && self.source.now() >= self.next_poll {
            // A failed lookup says nothing about the stream that is still open.
            changed = self.source.default_id().is_ok_and(|id| id != open.id);
            self.next_poll = self.source.now() + DEVICE_POLL_INTERVAL;
        }
        let mut received = self.drain_packets();
        received.reopen |= changed;
        received
    }

    fn drain_packets(&mut self) -> Received {
        let Some(open) = &mut self.stream else { return Received::default() };
        let mut received = Received::default();
        let before = self.source.now();
        while self.stop.get().is_none() {
            match self.source.read_packet(&open.stream, &mut self.scratch) {
                Ok(None) => {
                    // PCM can arrive while the thread is returning from an empty
                    // read. Only fill silence up to the start of that check.
                    open.empty_at = (received.last_packet.is_none() && self.stop.get().is_none()).then_some(before);
                    return received;
                }
                Ok(Some((length, silent))) => {
                    // A suspend between reads ends the recording before the new PCM.
                    let at = self.source.now();
                    if self.stop.observe(at).is_some() {
                        break;
                    }
                    if queue_packet(&mut self.queued_audio, &self.scratch[..length], silent, &self.stop.at) {
                        received.last_packet = Some(at);
                    }
                }
                Err(error) => {
                    self.lose_stream(error);
                    received.reopen = true;
                    return received;
                }
            }
        }
        received.interrupted = true;
        received
    }

    fn lose_stream(&mut self, error: String) {
        self.lost_since.get_or_insert(self.source.now());
        self.first_error.get_or_insert(error);
    }

    // FFmpeg reads no video that is far ahead of the sound, and a device can take long to close
    // or open. The device calls stay on this thread, so another one sends the silence meanwhile.
    fn reopen_during_recording(&mut self, sink: &AudioSink, t0: Instant, pushed_samples: &mut u64) -> Option<Instant> {
        if self.stop.get().is_some() {
            return None;
        }
        // The silence takes the place of this sound.
        self.queued_audio.clear();
        let stop = self.stop.clone();
        let (done, reopening) = mpsc::channel::<()>();
        thread::scope(|scope| {
            // It cannot share the source, so it reads the clock itself.
            let send_silence = move || {
                while reopening.recv_timeout(REOPEN_WAKE) == Err(mpsc::RecvTimeoutError::Timeout) {
                    let now = Instant::now();
                    // Also fill up to the end, because the device may never return.
                    let end = stop.observe(now).copied();
                    let target = match end {
                        Some(end) => elapsed_samples(t0, end),
                        None => elapsed_samples(t0 + REOPEN_LAG, now),
                    };
                    let result = push_silence(sink, &stop.at, pushed_samples, target, end.is_none());
                    if end.is_some() || result == PushResult::SinkGone {
                        return;
                    }
                }
            };
            // Without this thread, the same silence follows after the call.
            let _ = thread::Builder::new().name("pxlspool-silence".into()).spawn_scoped(scope, send_silence);
            let started_at = self.reopen();
            drop(done);
            started_at
        })
    }

    fn reopen(&mut self) -> Option<Instant> {
        // The queue still holds sound for the time up to the latched end.
        if self.stop.get().is_some() {
            return None;
        }
        // Sound of the old device that is not due yet would play over the new one.
        self.queued_audio.clear();
        self.drift = Drift::default();
        if let Some(old) = self.stream.take() {
            self.lost_since.get_or_insert(self.source.now());
            self.source.close(old.stream);
            // A device that opens but fails at once must not be reopened in a tight loop.
            self.next_poll = old.opened_at + DEVICE_POLL_INTERVAL;
        }
        if self.stop.get().is_some() || self.source.now() < self.next_poll {
            return None;
        }
        match self.open() {
            Ok((started_at, opened_at)) => {
                // A device that opened only after the video end stays lost.
                if self.stop.observe(opened_at).is_none_or(|end| opened_at <= *end) {
                    self.end_outage(opened_at);
                }
                Some(started_at)
            }
            Err(error) => {
                self.first_error.get_or_insert(error);
                None
            }
        }
    }

    fn open(&mut self) -> Result<(Instant, Instant), String> {
        let result = self.source.open();
        let opened_at = self.source.now();
        self.next_poll = opened_at + DEVICE_POLL_INTERVAL;
        let (id, stream, started_at) = result?;
        self.stream = Some(OpenStream { id, opened_at, empty_at: None, stream });
        Ok((started_at, opened_at))
    }

    fn end_outage(&mut self, opened_at: Instant) {
        let Some(since) = self.lost_since.take() else { return };
        match self.first_frame.get() {
            Some(t0) if *t0 < opened_at => {
                self.lost += opened_at.saturating_duration_since(since.max(*t0));
            }
            // Nothing was missing from the video, so this error explains no gap.
            _ => self.first_error = None,
        }
    }

    fn outage_error(&mut self) -> Option<String> {
        // A device lost after the end, for example by a sleep, is not missing from the video.
        let lost_at_end = self.lost_since.is_some_and(|since| self.stop.get().is_none_or(|end| since < *end));
        if !lost_at_end && self.lost < MIN_REPORTED_OUTAGE {
            return None;
        }
        Some(self.first_error.take().unwrap_or_else(|| {
            "System audio was interrupted while the output device changed".to_string()
        }))
    }

    fn close(&mut self) {
        if let Some(open) = self.stream.take() {
            self.source.close(open.stream);
        }
    }
}

fn queue_packet(queue: &mut VecDeque<u8>, bytes: &[u8], silent: bool, stop: &OnceLock<Instant>) -> bool {
    // Stop can also race the device read itself.
    if bytes.is_empty() || stop.get().is_some() {
        return false;
    }
    if silent {
        queue.resize(queue.len().saturating_add(bytes.len()), 0);
    } else {
        queue.extend(bytes);
    }
    true
}

// Repeats or drops the frame in this range where that changes the sound least.
fn edit_frame(queue: &mut VecDeque<u8>, range: std::ops::Range<usize>, repeat: bool) -> bool {
    let pcm = &queue.make_contiguous()[range.start * BLOCK_ALIGN..range.end * BLOCK_ALIGN];
    // A repeated frame stands before the next one. A dropped one makes its neighbors meet.
    let reach = if repeat { 1 } else { 2 };
    let sample = |at| i32::from(i16::from_le_bytes([pcm[at], pcm[at + 1]]));
    let change = |frame: &usize| -> u32 {
        let left = frame * BLOCK_ALIGN;
        [left, left + 2].map(|at| sample(at).abs_diff(sample(at + reach * BLOCK_ALIGN))).iter().sum()
    };
    let Some(best) = (0..range.len().saturating_sub(reach)).min_by_key(change) else {
        return false;
    };
    let at = (range.start + best + 1) * BLOCK_ALIGN;
    if repeat {
        for byte in at..at + BLOCK_ALIGN {
            queue.insert(byte, queue[byte - BLOCK_ALIGN]);
        }
    } else {
        drop(queue.drain(at..at + BLOCK_ALIGN));
    }
    true
}

fn gap_end(start: u64, raw: u64, opened: u64, restart: Option<u64>, interrupted: bool) -> u64 {
    // Sound may have accumulated while Start was returning.
    let floor = restart.map_or(opened, |at| raw.clamp(at, opened));
    if interrupted {
        // Unread packets may follow. Do not move a partial backlog past open.
        return start.max(floor);
    }
    // Keep the same 10 ms tolerance after a switch even when some of
    // the gap before the new device was filled on this step.
    let base = if restart.is_some() { start.max(floor) } else { start };
    let end = if base.saturating_add(HYSTERESIS_SAMPLES) < raw { raw } else { start };
    end.max(floor)
}

fn elapsed_samples(t0: Instant, end: Instant) -> u64 {
    let elapsed = end.saturating_duration_since(t0);
    elapsed
        .as_secs()
        .saturating_mul(SAMPLE_RATE)
        .saturating_add(
            u64::from(elapsed.subsec_nanos()).saturating_mul(SAMPLE_RATE) / 1_000_000_000,
        )
}

fn trim_excess_audio(queued_audio: &mut VecDeque<u8>) {
    let max_bytes = MAX_QUEUED_SAMPLES.saturating_mul(BLOCK_ALIGN);
    let excess_bytes = queued_audio.len().saturating_sub(max_bytes);
    let aligned_excess = excess_bytes - excess_bytes % BLOCK_ALIGN;
    drop(queued_audio.drain(..aligned_excess));
}

fn push_real_audio(
    sink: &AudioSink,
    stop: &OnceLock<Instant>,
    queued_audio: &mut VecDeque<u8>,
    pushed_samples: &mut u64,
    target_samples: u64,
    observe_stop: bool,
) -> PushResult {
    // A packet can straddle the clock boundary. Leave its remaining
    // samples queued until due, or discard them when draining at stop.
    let mut allowed_samples = target_samples.saturating_sub(*pushed_samples);

    while allowed_samples > 0 && queued_audio.len() >= BLOCK_ALIGN {
        if observe_stop && stop.get().is_some() {
            return PushResult::StopRequested;
        }
        let queued_samples = (queued_audio.len() / BLOCK_ALIGN) as u64;
        let chunk_samples = queued_samples.min(allowed_samples).min(PUSH_CHUNK_SAMPLES);
        let chunk_bytes = chunk_samples as usize * BLOCK_ALIGN;
        let result = sink(&queued_audio.make_contiguous()[..chunk_bytes]);
        drop(queued_audio.drain(..chunk_bytes));
        match result {
            AudioSinkResult::Sent => {
                *pushed_samples = pushed_samples.saturating_add(chunk_samples);
                allowed_samples -= chunk_samples;
            }
            AudioSinkResult::Pending => return PushResult::Continue,
            AudioSinkResult::Done | AudioSinkResult::Failed => return PushResult::SinkGone,
        }
    }

    PushResult::Continue
}

fn push_silence(
    sink: &AudioSink,
    stop: &OnceLock<Instant>,
    pushed_samples: &mut u64,
    target_samples: u64,
    observe_stop: bool,
) -> PushResult {
    while *pushed_samples < target_samples {
        if observe_stop && stop.get().is_some() {
            return PushResult::StopRequested;
        }
        let chunk_samples = target_samples
            .saturating_sub(*pushed_samples)
            .min(PUSH_CHUNK_SAMPLES);
        static SILENCE: [u8; PUSH_CHUNK_BYTES] = [0; PUSH_CHUNK_BYTES];
        match sink(&SILENCE[..chunk_samples as usize * BLOCK_ALIGN]) {
            AudioSinkResult::Sent => {
                *pushed_samples = pushed_samples.saturating_add(chunk_samples);
            }
            AudioSinkResult::Pending => return PushResult::Continue,
            AudioSinkResult::Done | AudioSinkResult::Failed => return PushResult::SinkGone,
        }
    }

    PushResult::Continue
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PushResult {
    Continue,
    StopRequested,
    SinkGone,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::io::Cursor;
    use std::rc::Rc;

    #[test]
    fn mp4_splits_only_long_packets_and_preserves_whole_pcm_frames_in_order() {
        for (frames, expected_bytes) in [
            (0, vec![]),
            (1, vec![4]),
            (480, vec![1_920]),
            (481, vec![960, 960, 4]),
            (4_800, vec![960; 20]),
        ] {
            let pcm: Vec<u8> = (0..frames).flat_map(u32::to_le_bytes).collect();
            let mut lengths = Vec::new();
            let mut rejoined = Vec::new();
            send_mp4_audio(&pcm, |chunk| {
                assert!(chunk.len().is_multiple_of(BLOCK_ALIGN));
                lengths.push(chunk.len());
                rejoined.extend_from_slice(chunk);
                Ok::<_, ()>(())
            })
            .unwrap();
            assert_eq!(lengths, expected_bytes);
            assert_eq!(rejoined, pcm);
        }
    }

    #[test]
    fn mp4_stops_sending_a_burst_at_the_first_error() {
        let mut calls = 0;
        let result = send_mp4_audio(&[0; PUSH_CHUNK_BYTES], |_| {
            calls += 1;
            if calls == 2 { Err("encoder stopped") } else { Ok(()) }
        });
        assert_eq!(result, Err("encoder stopped"));
        assert_eq!(calls, 2);
    }

    #[test]
    fn the_wav_sink_keeps_accepting_pcm_past_four_gib() {
        let path = crate::recording::tests::temporary_directory("large-wav").with_extension("wav");
        let file = File::create_new(&path).unwrap();
        let (wav, sink) = PcmWavFile::create(&file, Arc::new(|error| panic!("{error}"))).unwrap();
        // Advance only the counter, then submit two real packets across the boundary.
        wav.state.lock().unwrap().data_bytes = 4_294_967_220;
        assert!(sink(&[1; 80]) == AudioSinkResult::Sent);
        assert!(sink(&[2; 4]) == AudioSinkResult::Sent);
        wav.finalize().unwrap();
        drop(file);
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(bytes[..WAV_HEADER_BYTES], disk_wav_header(4_294_967_304));
        assert_eq!(bytes[WAV_HEADER_BYTES..WAV_HEADER_BYTES + 80], [1; 80]);
        assert_eq!(bytes[WAV_HEADER_BYTES + 80..], [2; 4]);
    }

    #[test]
    fn disk_wav_uses_rf64_from_the_first_frame_that_cannot_fit_in_riff() {
        let live = wav_header(u32::MAX);
        assert_eq!(live.len(), 44);
        assert_eq!(&live[..4], b"RIFF");
        assert_eq!(live[4..8], u32::MAX.to_le_bytes());
        assert_eq!(live[40..44], u32::MAX.to_le_bytes());
        for bytes in [4_u64, 4_294_967_220, 4_294_967_224, 4_294_967_296, 12_000_000_000] {
            let mut header = disk_wav_header(0);
            let writer = BufWriter::new(Cursor::new(&mut header[..]));
            // Only patch the header. The simulated PCM never needs storage.
            finalize_wav(writer, bytes, None).unwrap();
            assert_eq!(header.len(), 80);
            assert_eq!(&header[8..12], b"WAVE");
            assert_eq!(header[16..20], 28_u32.to_le_bytes());
            assert_eq!(header[48..76], live[12..40]);
            if bytes <= 4_294_967_220 {
                assert_eq!(&header[..4], b"RIFF");
                assert_eq!(header[4..8], ((bytes + 72) as u32).to_le_bytes());
                assert_eq!(&header[12..16], b"JUNK");
                assert_eq!(header[20..48], [0; 28]);
                assert_eq!(header[76..80], (bytes as u32).to_le_bytes());
            } else {
                assert_eq!(&header[..4], b"RF64");
                assert_eq!(header[4..8], u32::MAX.to_le_bytes());
                assert_eq!(&header[12..16], b"ds64");
                assert_eq!(header[20..28], (bytes + 72).to_le_bytes());
                assert_eq!(header[28..36], bytes.to_le_bytes());
                assert_eq!(header[36..44], (bytes / 4).to_le_bytes());
                assert_eq!(header[44..48], [0; 4]);
                assert_eq!(header[76..80], u32::MAX.to_le_bytes());
            }
            assert_eq!(wav_data_bytes(&header, bytes + 80), Some(bytes));
            assert_eq!(wav_data_bytes(&header, bytes + 84), Some(bytes));
            assert_eq!(wav_data_bytes(&header, bytes + 79), None);
        }
    }

    #[test]
    fn wav_recovery_requires_consistent_sizes_and_complete_sample_frames() {
        for bytes in [0, 3, 4_294_967_227] {
            assert_eq!(wav_data_bytes(&disk_wav_header(bytes), u64::MAX), None);
        }
        let mut sentinel = disk_wav_header(960);
        sentinel[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        sentinel[76..80].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(wav_data_bytes(&sentinel, u64::MAX), None);
        for bytes in [960, 4_294_967_224, 12_000_000_000] {
            let header = disk_wav_header(bytes);
            assert_eq!(wav_data_bytes(&header, 79), None);
            for index in 0..header.len() {
                let mut damaged = header;
                damaged[index] ^= 1;
                assert_eq!(wav_data_bytes(&damaged, u64::MAX), None, "{bytes} at {index}");
                let mut interrupted = disk_wav_header(0);
                interrupted[..index].copy_from_slice(&header[..index]);
                if interrupted != header {
                    assert_eq!(wav_data_bytes(&interrupted, bytes + 80), None, "{bytes} at {index}");
                }
            }
        }
    }

    #[test]
    fn a_partial_wav_flush_counts_only_whole_frames_and_preserves_the_pcm() {
        // The last byte will not fit. It must not be retried after rewinding.
        for accepted in [8, 4_294_967_224, 4_294_967_304] {
            let mut bytes = [0; WAV_HEADER_BYTES + 7];
            let mut file = Cursor::new(&mut bytes[..]);
            file.set_position(WAV_HEADER_BYTES as u64);
            let mut writer = BufWriter::new(file);
            writer.write_all(&[42; 8]).unwrap();
            let errors = finalize_wav(writer, accepted, None).unwrap_err();
            assert_eq!(errors.len(), 1);
            assert!(errors[0].starts_with("Could not flush PCM audio to the WAV file: "));
            assert_eq!(bytes[..WAV_HEADER_BYTES], disk_wav_header(accepted - 4));
            assert_eq!(bytes[WAV_HEADER_BYTES..], [42; 7]);
        }
        let mut short = [0; WAV_HEADER_BYTES - 1];
        let writer = BufWriter::new(Cursor::new(&mut short[..]));
        let errors = finalize_wav(writer, 960, Some("write failed".into())).unwrap_err();
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[0], "write failed");
        assert!(errors[1].starts_with("Could not finalize the WAV header size: "));
    }

    #[test]
    fn audio_cannot_run_past_the_video_end_while_waiting_for_a_device() {
        let start = Instant::now();
        let stop = OnceLock::new();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let output = bytes.clone();
        let sink: AudioSink = Arc::new(move |packet| {
            output.lock().unwrap().extend_from_slice(packet);
            AudioSinkResult::Sent
        });
        let mut queue = (0..48).collect::<VecDeque<u8>>();
        let mut pushed = 0;
        // 125 microseconds is exactly six samples. Hold the packet tail.
        let now = start + Duration::from_micros(125);
        let due = elapsed_samples(start, now);
        assert!(push_real_audio(&sink, &stop, &mut queue, &mut pushed, due, true) == PushResult::Continue);
        assert_eq!((pushed, queue.len()), (6, 24));

        let end = *stop.get_or_init(|| start + Duration::from_micros(188));
        assert_eq!(elapsed_samples(end, start), 0);
        let due = elapsed_samples(start, end);
        assert!(push_real_audio(&sink, &stop, &mut queue, &mut pushed, due, true) == PushResult::StopRequested);
        assert!(push_real_audio(&sink, &stop, &mut queue, &mut pushed, due, false) == PushResult::Continue);
        assert!(push_silence(&sink, &stop, &mut pushed, due, false) == PushResult::Continue);
        assert_eq!((pushed, queue.len()), (9, 12));
        assert_eq!(*bytes.lock().unwrap(), (0..36).collect::<Vec<_>>());
    }

    #[test]
    fn a_late_packet_cannot_replace_silence_at_stop() {
        let stop = OnceLock::new();
        let mut queue = VecDeque::new();
        assert!(queue_packet(&mut queue, &[1; BLOCK_ALIGN], false, &stop));
        stop.set(Instant::now()).unwrap();
        assert!(!queue_packet(&mut queue, &[2; BLOCK_ALIGN], false, &stop));
        let output = Arc::new(Mutex::new(Vec::new()));
        let bytes = output.clone();
        let sink: AudioSink = Arc::new(move |pcm| {
            bytes.lock().unwrap().extend_from_slice(pcm);
            AudioSinkResult::Sent
        });
        let mut pushed = 0;
        push_real_audio(&sink, &stop, &mut queue, &mut pushed, 2, false);
        push_silence(&sink, &stop, &mut pushed, 2, false);
        assert_eq!(*output.lock().unwrap(), [1, 1, 1, 1, 0, 0, 0, 0]);
    }

    #[test]
    fn silence_stays_between_early_and_fresh_pcm_even_when_stop_interrupts_delivery() {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        enum Case {
            Idle, IdleStop, Running, FinalRead, StopAfter(u64), PartialDrain, MixedError, LateError, LateStop, Suspend,
            ReopenedStop(u64),
        }
        use Case::*;

        struct Source {
            case: Case,
            start: Instant,
            stop: EndBoundary,
            ms: Cell<u64>,
            packet: Cell<Option<(u8, u64)>>,
        }

        impl CaptureSource for Source {
            type Stream = ();

            fn now(&self) -> Instant { self.start + Duration::from_millis(self.ms.get()) }
            fn default_id(&self) -> Result<String, String> { Ok("test".into()) }
            fn open(&self) -> Result<(String, (), Instant), String> {
                if matches!(self.case, ReopenedStop(_)) && self.ms.get() == 1_000 {
                    let started = self.now();
                    self.ms.set(1_150);
                    return Ok((self.default_id()?, (), started));
                }
                if matches!(self.case, LateError | LateStop) {
                    // Video began at 0, but the device has no PCM before 800 ms.
                    self.ms.set(800);
                }
                Ok((self.default_id()?, (), self.now()))
            }
            fn close(&self, _: ()) {}

            fn wait(&self, stream: Option<&()>, _: Duration) -> Result<(), String> {
                let (at, packet) = match (self.ms.get(), self.case) {
                    (0, ReopenedStop(_)) => (1_000, None),
                    (1_150, ReopenedStop(_)) => (1_150, Some((B, 50))),
                    // Half the first packet will still be queued at the next wake.
                    (0, _) => (10, Some((A, 20))),
                    (10, Idle | IdleStop) => (100, None),
                    (10, Running | FinalRead | MixedError) => (100, Some((B, 10))),
                    (10, Suspend) => (100, Some((B, 70))),
                    (10, StopAfter(_)) => (300, Some((B, 120))),
                    (10, PartialDrain) => (500, Some((B, 100))),
                    (800, LateError | LateStop) => (810, Some((B, 10))),
                    (100, MixedError) | (810, LateError) => {
                        // Stop before the failed device is due for a retry.
                        assert!(stream.is_none());
                        self.stop.end(self.now(), None);
                        return Ok(());
                    }
                    (100, Running | Idle) => {
                        self.stop.end(self.now(), None);
                        return Ok(());
                    }
                    _ => panic!("unexpected wait after stop"),
                };
                self.ms.set(at);
                self.packet.set(packet);
                Ok(())
            }

            fn read_packet(&self, _: &(), scratch: &mut Vec<u8>) -> Result<Option<(usize, bool)>, String> {
                assert!(self.stop.get().is_none());
                if let Some((tag, ms)) = self.packet.take() {
                    scratch.clear();
                    scratch.resize(frames(ms) as usize * BLOCK_ALIGN, tag);
                    return Ok(Some((scratch.len(), false)));
                }
                match (self.ms.get(), self.case) {
                    (1_000, ReopenedStop(_)) => return Err("device lost".into()),
                    (1_150, ReopenedStop(at)) => {
                        // Stop during the next read, possibly well after accepting B.
                        self.ms.set(at);
                        self.stop.end(self.now(), None);
                        scratch.fill(A);
                        return Ok(Some((scratch.len(), false)));
                    }
                    (100, MixedError) | (810, LateError) => return Err("read failed".into()),
                    (100, Suspend) => {
                        // The first post-sleep packet must not fill the remaining 10 ms.
                        self.ms.set(60_100);
                        scratch.fill(A);
                        return Ok(Some((scratch.len(), false)));
                    }
                    (810, LateStop) => {
                        self.stop.end(self.now(), None);
                        scratch.fill(A);
                        return Ok(Some((scratch.len(), false)));
                    }
                    (100, FinalRead | IdleStop) => {
                        // The empty read ends later than both the last PCM and the stop.
                        self.stop.end(self.start + Duration::from_millis(125), None);
                        self.ms.set(130);
                    }
                    (500, PartialDrain) => {
                        // The first 100 ms came from a backlog. Stop rejects the next packet.
                        self.stop.end(self.now(), None);
                        return Ok(Some((scratch.len(), false)));
                    }
                    _ => {}
                }
                Ok(None)
            }
        }

        // Interrupt the same delivery after the old packet, partway through
        // the silence, or partway through the fresh PCM.
        let interrupted = &[(A, 20), (0, 160), (B, 120), (0, 35)];
        let cases: &[(Case, &[(u8, u64)])] = &[
            (Idle, &[(A, 20), (0, 80)]),
            (IdleStop, &[(A, 20), (0, 105)]),
            (Running, &[(A, 20), (0, 70), (B, 10)]),
            (FinalRead, &[(A, 20), (0, 70), (B, 10), (0, 25)]),
            (StopAfter(20), interrupted),
            (StopAfter(120), interrupted),
            (StopAfter(280), interrupted),
            (PartialDrain, &[(A, 20), (B, 100), (0, 380)]),
            (MixedError, &[(A, 20), (0, 70), (B, 10)]),
            (LateError, &[(0, 800), (B, 10)]),
            (LateStop, &[(0, 800), (B, 10)]),
            (ReopenedStop(1_150), &[(0, 1_100), (B, 50)]),
            (ReopenedStop(1_250), &[(0, 1_100), (B, 50), (0, 100)]),
            (Suspend, &[(A, 20), (B, 70), (0, 10)]),
        ];
        let mut mismatches = Vec::new();
        for &(case, expected) in cases {
            let start = Instant::now();
            let stop = EndBoundary::default();
            let source = Source { case, start, stop: stop.clone(), ms: Cell::new(0), packet: Cell::new(None) };
            let mut capture = Capture::new(source, FirstFrameSignal::default(), stop.clone());
            capture.open().unwrap();
            capture.first_frame.set(start).unwrap();
            let pcm = Arc::new(Mutex::new(Vec::new()));
            let output = pcm.clone();
            let sink: AudioSink = Arc::new(move |packet| {
                let mut bytes = output.lock().unwrap();
                bytes.extend_from_slice(packet);
                if matches!(case, StopAfter(ms) if bytes.len() == frames(ms) as usize * BLOCK_ALIGN) {
                    stop.end(start + Duration::from_millis(335), None);
                }
                AudioSinkResult::Sent
            });
            capture.record(&sink, start);
            if case == Suspend {
                assert_eq!(capture.stop.reason(), Some(SUSPENDED));
            }
            let error = match case {
                MixedError | LateError => Some("read failed"),
                ReopenedStop(_) => {
                    assert_eq!(capture.lost, Duration::from_millis(100));
                    assert!(capture.outage_error().is_none());
                    Some("device lost")
                }
                _ => None,
            };
            assert_eq!(capture.first_error.as_deref(), error, "{case:?}");
            let expected = expected.iter()
                .flat_map(|&(tag, ms)| std::iter::repeat_n(tag, frames(ms) as usize * BLOCK_ALIGN));
            if !pcm.lock().unwrap().iter().copied().eq(expected) {
                mismatches.push(case);
            }
        }
        assert!(mismatches.is_empty(), "unexpected PCM in {mismatches:?}");
    }

    #[test]
    fn a_slow_empty_read_preserves_arriving_pcm_and_the_next_idle_deadline() {
        #[derive(Clone, Copy, Default)]
        enum Event {
            Packet(u64, u64),
            Empty(Duration),
            #[default]
            Timeout,
        }
        use Event::*;

        struct Source {
            start: Instant,
            elapsed: Cell<Duration>,
            event: Cell<Event>,
            timeout: Cell<Duration>,
        }

        impl CaptureSource for Source {
            type Stream = ();

            fn now(&self) -> Instant { self.start + self.elapsed.get() }
            fn default_id(&self) -> Result<String, String> { Ok("test".into()) }
            fn open(&self) -> Result<(String, (), Instant), String> {
                Ok((self.default_id()?, (), self.now()))
            }
            fn close(&self, _: ()) {}

            fn wait(&self, stream: Option<&()>, timeout: Duration) -> Result<(), String> {
                assert!(stream.is_some());
                self.timeout.set(timeout);
                let now = self.elapsed.get();
                self.elapsed.set(match self.event.get() {
                    Packet(_, end) => Duration::from_millis(end),
                    Empty(_) => now,
                    Timeout => now + timeout,
                });
                assert!((now..=now + timeout).contains(&self.elapsed.get()));
                Ok(())
            }

            fn read_packet(&self, _: &(), scratch: &mut Vec<u8>) -> Result<Option<(usize, bool)>, String> {
                match self.event.take() {
                    Packet(from, to) => {
                        scratch.clear();
                        for id in frames(from) + 1..=frames(to) {
                            scratch.extend_from_slice(&(id as u32).to_le_bytes());
                        }
                        return Ok(Some((scratch.len(), false)));
                    }
                    Empty(delay) => self.elapsed.set(self.elapsed.get() + delay),
                    Timeout => {}
                }
                Ok(None)
            }
        }

        let start = Instant::now();
        let source = Source { start, elapsed: Cell::default(), event: Cell::default(), timeout: Cell::default() };
        let mut capture = Capture::new(source, FirstFrameSignal::default(), EndBoundary::default());
        capture.open().unwrap();
        let pcm = Arc::new(Mutex::new(Vec::new()));
        let output = pcm.clone();
        let sink: AudioSink = Arc::new(move |packet| {
            let ids = packet.chunks_exact(BLOCK_ALIGN).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
            output.lock().unwrap().extend(ids);
            AudioSinkResult::Sent
        });
        let mut pushed = 0;
        let mut step = |capture: &mut Capture<Source>, event| {
            capture.source.event.set(event);
            assert!(capture.step(&sink, start, &mut pushed) == PushResult::Continue);
            capture.source.timeout.get()
        };

        step(&mut capture, Packet(0, 100));
        // An extra wake sees no PCM, then the thread stalls before returning.
        step(&mut capture, Empty(Duration::from_millis(150)));
        assert_eq!(pcm.lock().unwrap().len(), frames(100) as usize);
        assert_eq!(step(&mut capture, Packet(100, 250)), Duration::ZERO);
        assert!(pcm.lock().unwrap().iter().copied().eq(1..=frames(250) as u32));

        // Now the device really is idle. Round the remaining 0.4 ms up.
        let full = Duration::from_millis(100);
        assert_eq!(step(&mut capture, Empty(Duration::from_micros(99_600))), full);
        assert_eq!(step(&mut capture, Timeout), Duration::from_millis(1));
        assert_eq!(capture.source.elapsed.get(), Duration::from_micros(350_600));
        let due = elapsed_samples(start, capture.source.now()) as usize;
        assert_eq!(pcm.lock().unwrap()[frames(250) as usize..], vec![0; due - frames(250) as usize]);
        assert_eq!(step(&mut capture, Timeout), full);
        step(&mut capture, Empty(Duration::from_millis(50)));
        let _ = capture.reopen();
        assert_eq!(step(&mut capture, Timeout), full);
    }

    #[test]
    fn wrapped_pcm_and_partial_silence_reach_the_sink_in_sample_order() {
        let mut queue = VecDeque::with_capacity(16);
        queue.extend(0..16);
        drop(queue.drain(..12));
        queue.extend(16..24);
        assert!(!queue.as_slices().1.is_empty());
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let output = bytes.clone();
        let sink: AudioSink = Arc::new(move |packet| {
            output.lock().unwrap().extend_from_slice(packet);
            AudioSinkResult::Sent
        });
        let stop = OnceLock::new();
        let mut pushed = 0;
        assert!(push_real_audio(&sink, &stop, &mut queue, &mut pushed, 3, true) == PushResult::Continue);
        assert!(queue.is_empty());
        assert_eq!(pushed, 3);
        assert!(push_silence(&sink, &stop, &mut pushed, PUSH_CHUNK_SAMPLES + 4, true) == PushResult::Continue);
        let mut expected: Vec<_> = (12..24).collect();
        expected.resize(PUSH_CHUNK_BYTES + 4 * BLOCK_ALIGN, 0);
        assert_eq!(*bytes.lock().unwrap(), expected);
        assert_eq!(pushed, PUSH_CHUNK_SAMPLES + 4);
    }

    const A: u8 = 1;
    const B: u8 = 2;
    const IDLE: u8 = 3;

    // Time in milliseconds. It moves only inside source calls, so positions are exact.
    struct Script {
        defaults: &'static [(u64, u8)],
        first_frame: u64,
        stop: u64,
        stream_fails: Option<u64>,
        opening_fails: std::ops::Range<u64>,
        // Extra PCM that device A delivers at 200 ms.
        burst_frames: u64,
        // Time device B spends in Start and capturing before open returns.
        start_delay: Duration,
        return_delay: Duration,
        // Holds the thread up right after it has read the opening time.
        delay_after_opening: Duration,
        // Latches the stop inside the sink call that reaches this position.
        stop_at_frame: Option<u64>,
        // The PC sleeps for 40 s in the wait or the opening that begins at this time.
        sleep_at: Option<u64>,
        // The audio thread does not run for 500 ms in the wait that begins at this time.
        stall_at: Option<u64>,
    }

    impl Default for Script {
        fn default() -> Self {
            Self {
                defaults: &[(0, A)],
                first_frame: 100,
                stop: 1_100,
                stream_fails: None,
                opening_fails: 0..0,
                burst_frames: 0,
                start_delay: Duration::ZERO,
                return_delay: Duration::ZERO,
                delay_after_opening: Duration::ZERO,
                stop_at_frame: None,
                sleep_at: None,
                stall_at: None,
            }
        }
    }

    const SLEEP: Duration = Duration::from_secs(40);
    const STALL: Duration = Duration::from_millis(500);

    // The fraction checks that the total is rounded down to a whole sample.
    const STOP_FRACTION: Duration = Duration::from_micros(333);
    const OPENING_TIME: Duration = Duration::from_millis(20);

    struct FakeState {
        script: Script,
        start: Instant,
        now: Cell<Duration>,
        just_opened: Cell<bool>,
        first_frame: FirstFrameSignal,
        stop: EndBoundary,
        log: RefCell<Vec<(u64, String)>>,
    }

    struct FakeSource(Rc<FakeState>);

    struct FakeStream {
        device: u8,
        opened_at: u64,
        read_until: Cell<Duration>,
    }

    impl FakeState {
        fn ms(&self) -> u64 {
            self.now.get().as_millis() as u64
        }

        fn advance(&self, time: Duration) {
            self.now.set(self.now.get() + time);
            let first_frame = Duration::from_millis(self.script.first_frame);
            if self.now.get() >= first_frame {
                let _ = self.first_frame.set(self.start + first_frame);
            }
            let stop = Duration::from_millis(self.script.stop) + STOP_FRACTION;
            if self.now.get() >= stop {
                self.stop.end(self.start + stop, None);
            }
        }

        fn sleep(&self) -> bool {
            let sleeps = self.script.sleep_at == Some(self.ms());
            if sleeps {
                self.advance(SLEEP);
            }
            sleeps
        }

        fn default(&self) -> u8 {
            self.script.defaults.iter().rfind(|(from, _)| *from <= self.ms()).unwrap().1
        }

        fn log(&self, event: String) {
            self.log.borrow_mut().push((self.ms(), event));
        }
    }

    impl CaptureSource for FakeSource {
        type Stream = FakeStream;

        fn now(&self) -> Instant {
            let now = self.0.start + self.0.now.get();
            if self.0.just_opened.take() {
                self.0.advance(self.0.script.delay_after_opening);
            }
            now
        }

        fn default_id(&self) -> Result<String, String> {
            self.0.log("look up".to_string());
            Ok(self.0.default().to_string())
        }

        fn open(&self) -> Result<(String, FakeStream, Instant), String> {
            let device = self.0.default();
            let at = self.0.ms();
            self.0.log(format!("open {device}"));
            self.0.sleep();
            self.0.advance(OPENING_TIME);
            if self.0.script.opening_fails.contains(&at) {
                return Err(format!("opening failed at {at}"));
            }
            let started_at = self.0.start + self.0.now.get();
            if device == B {
                self.0.advance(self.0.script.start_delay);
            }
            let stream = FakeStream {
                device,
                opened_at: self.0.ms(),
                read_until: self.0.now.clone(),
            };
            if device == B {
                self.0.advance(self.0.script.return_delay);
            }
            self.0.just_opened.set(true);
            Ok((device.to_string(), stream, started_at))
        }

        fn close(&self, stream: FakeStream) {
            self.0.log(format!("close {}", stream.device));
        }

        fn wait(&self, stream: Option<&FakeStream>, timeout: Duration) -> Result<(), String> {
            let slept = self.0.sleep();
            if self.0.script.stall_at == Some(self.0.ms()) {
                self.0.advance(STALL);
            }
            if stream.is_some_and(|s| s.device == B && s.read_until.get() < self.0.now.get())
                && !self.0.script.return_delay.is_zero()
            {
                self.0.log(format!("backlog wait {}", timeout.as_millis()));
            }
            let event = Duration::from_millis(10);
            let has_events = stream.is_some_and(|stream| stream.device != IDLE);
            self.0.advance(if has_events { event.min(timeout) } else { timeout });
            if slept { Err("the sleep removed the device".to_string()) } else { Ok(()) }
        }

        fn read_packet(
            &self,
            stream: &FakeStream,
            scratch: &mut Vec<u8>,
        ) -> Result<Option<(usize, bool)>, String> {
            let now = self.0.ms();
            if let Some(at) = self.0.script.stream_fails {
                if stream.opened_at < at && at <= now {
                    return Err(format!("reading failed at {now}"));
                }
            }
            let previous = stream.read_until.replace(self.0.now.get());
            if stream.device == IDLE || previous == self.0.now.get() {
                return Ok(None);
            }
            let played = |until: Duration| elapsed_samples(self.0.start, self.0.start + until);
            let mut frames = played(self.0.now.get()) - played(previous);
            if stream.device == A && previous.as_millis() < 200 && now >= 200 {
                frames += self.0.script.burst_frames;
            }
            scratch.clear();
            scratch.resize(frames as usize * BLOCK_ALIGN, stream.device);
            Ok(Some((scratch.len(), false)))
        }
    }

    struct Recorded {
        // Runs of equal samples in frames, with 0 for silence.
        runs: Vec<(u8, u64)>,
        log: Vec<(u64, String)>,
        errors: Vec<String>,
    }

    impl Recorded {
        fn log(&self) -> Vec<(u64, &str)> {
            self.log.iter().map(|(at, event)| (*at, event.as_str())).collect()
        }

        fn openings(&self) -> Vec<u64> {
            let openings = self.log.iter().filter(|(_, event)| event.starts_with("open"));
            openings.map(|(at, _)| *at).collect()
        }
    }

    fn frames(milliseconds: u64) -> u64 {
        milliseconds * SAMPLE_RATE / 1_000
    }

    // The part of the last 10 ms event that the stop cuts off.
    const TAIL: (u8, u64) = (0, 15);

    fn fake_state(script: Script) -> Rc<FakeState> {
        Rc::new(FakeState {
            script,
            start: Instant::now(),
            now: Cell::default(),
            just_opened: Cell::default(),
            first_frame: FirstFrameSignal::default(),
            stop: EndBoundary::default(),
            log: RefCell::default(),
        })
    }

    const PACKET: u64 = 480;

    // A device that plays by its own clock and hands over packets of 10 ms.
    struct Clocked {
        start: Instant,
        now: Cell<Duration>,
        // How much faster than the PC its clock runs, in millionths.
        ppm: i64,
        // How many packets come together, and the time between two of them.
        burst: u64,
        spacing: Duration,
        // The audio thread wakes up to 4 ms late, and 10 to 20 ms late once in 50 times.
        late: bool,
        // How late three wakes in a row are, every 20 seconds.
        three_late: Duration,
        // When its sound begins, and when it stands still for how long.
        begins: Duration,
        pause: (Duration, Duration),
        sound: Option<fn(u64) -> [u8; BLOCK_ALIGN]>,
        packets: Cell<u64>,
        random: Cell<u64>,
    }

    impl Clocked {
        fn new(ppm: i64) -> Self {
            Self {
                start: Instant::now(),
                now: Cell::default(),
                ppm,
                burst: 1,
                spacing: Duration::ZERO,
                late: false,
                three_late: Duration::ZERO,
                begins: Duration::ZERO,
                pause: (Duration::MAX, Duration::ZERO),
                sound: None,
                packets: Cell::default(),
                random: Cell::new(1),
            }
        }

        fn played_at(&self, frame: u64) -> Duration {
            let rate = u128::from(SAMPLE_RATE * 1_000_000_u64.checked_add_signed(self.ppm).unwrap());
            let played = Duration::from_nanos((u128::from(frame) * 1_000_000_000_000_000).div_ceil(rate) as u64);
            let at = self.begins + played;
            let (from, length) = self.pause;
            if at > from { at + length } else { at }
        }

        fn next_packet_at(&self) -> Duration {
            let packet = self.packets.get();
            let end = (packet / self.burst + 1) * self.burst * PACKET;
            self.played_at(end) + self.spacing * (packet % self.burst) as u32
        }

        fn random_below(&self, limit: u64) -> u64 {
            self.random.set(self.random.get().wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1));
            (self.random.get() >> 33) % limit
        }
    }

    impl CaptureSource for Clocked {
        type Stream = ();

        fn now(&self) -> Instant { self.start + self.now.get() }
        fn default_id(&self) -> Result<String, String> { Ok("test".into()) }
        fn open(&self) -> Result<(String, (), Instant), String> { Ok((self.default_id()?, (), self.now())) }
        fn close(&self, _: ()) {}

        fn wait(&self, _: Option<&()>, timeout: Duration) -> Result<(), String> {
            let late = match self.late.then(|| self.random_below(50)) {
                None => 0,
                Some(0) => 10_000 + self.random_below(10_000),
                Some(_) => self.random_below(4_000),
            };
            let three_late = if self.packets.get() % 2_000 < 1_997 { Duration::ZERO } else { self.three_late };
            let now = self.now.get();
            self.now.set(self.next_packet_at().clamp(now, now + timeout) + Duration::from_micros(late) + three_late);
            Ok(())
        }

        fn read_packet(&self, _: &(), scratch: &mut Vec<u8>) -> Result<Option<(usize, bool)>, String> {
            if self.now.get() < self.next_packet_at() {
                return Ok(None);
            }
            let first = self.packets.replace(self.packets.get() + 1) * PACKET;
            scratch.resize(PACKET as usize * BLOCK_ALIGN, A);
            if let Some(sound) = self.sound {
                for (frame, at) in scratch.chunks_exact_mut(BLOCK_ALIGN).zip(first..) {
                    frame.copy_from_slice(&sound(at));
                }
            }
            Ok(Some((scratch.len(), false)))
        }
    }

    #[derive(Default)]
    struct Heard {
        // Position and length of each run of added silence.
        gaps: Vec<(u64, u64)>,
        // When a wake added (1) or dropped (-1) frames.
        edits: Vec<(Duration, i64)>,
        // How late the sound is after the first five seconds, at least and at most, in frames.
        delays: Option<(i64, i64)>,
        pcm: Vec<u8>,
    }

    fn listen(source: Clocked, seconds: u64) -> Heard {
        let start = source.start;
        let mut capture = Capture::new(source, FirstFrameSignal::default(), EndBoundary::default());
        capture.open().unwrap();
        let output = Arc::new(Mutex::new((0, Heard::default())));
        let written = output.clone();
        let keep = capture.source.sound.is_some();
        let sink: AudioSink = Arc::new(move |packet| {
            let (position, heard) = &mut *written.lock().unwrap();
            let length = (packet.len() / BLOCK_ALIGN) as u64;
            if packet[..BLOCK_ALIGN] == [0; BLOCK_ALIGN] {
                match heard.gaps.last_mut() {
                    Some((from, silent)) if *from + *silent == *position => *silent += length,
                    _ => heard.gaps.push((*position, length)),
                }
            }
            if keep {
                heard.pcm.extend_from_slice(packet);
            }
            *position += length;
            AudioSinkResult::Sent
        });
        let mut pushed = 0;
        let mut edited = 0;
        while capture.source.now.get() < Duration::from_secs(seconds) {
            let before = capture.source.packets.get();
            assert!(capture.step(&sink, start, &mut pushed) == PushResult::Continue);
            let heard = &mut output.lock().unwrap().1;
            let silence: u64 = heard.gaps.iter().map(|(_, length)| length).sum();
            let received = capture.source.packets.get() * PACKET;
            let end = pushed + (capture.queued_audio.len() / BLOCK_ALIGN) as u64;
            let change = (end - silence) as i64 - received as i64 - edited;
            if change != 0 {
                edited += change;
                heard.edits.push((capture.source.now.get(), change));
            }
            if capture.source.now.get() > Duration::from_secs(5) && capture.source.packets.get() > before {
                let due = elapsed_samples(start, start + capture.source.played_at(received));
                let delay = end as i64 - due as i64;
                let (least, most) = heard.delays.unwrap_or((delay, delay));
                heard.delays = Some((least.min(delay), most.max(delay)));
            }
        }
        drop(sink);
        Arc::into_inner(output).unwrap().into_inner().unwrap().1
    }

    fn record(script: Script) -> Recorded {
        let expected_frames = match script.sleep_at {
            Some(sleep) => frames(sleep.saturating_sub(script.first_frame)),
            None => frames(script.stop - script.first_frame) + TAIL.1,
        };
        let state = fake_state(script);
        let pcm = Arc::new(Mutex::new(Vec::new()));
        let output = pcm.clone();
        let stop = state.stop.clone();
        let stop_at_frame = state.script.stop_at_frame;
        let end = state.start + Duration::from_millis(state.script.stop) + STOP_FRACTION;
        let sink: AudioSink = Arc::new(move |packet| {
            let mut output = output.lock().unwrap();
            output.extend_from_slice(packet);
            if stop_at_frame.is_some_and(|frame| output.len() as u64 / BLOCK_ALIGN as u64 >= frame) {
                stop.end(end, None);
            }
            AudioSinkResult::Sent
        });
        let errors = Arc::new(Mutex::new(Vec::new()));
        let reported = errors.clone();
        let error_sink: AudioErrorSink = Arc::new(move |error| reported.lock().unwrap().push(error));

        let source = FakeSource(state.clone());
        let mut capture = Capture::new(source, state.first_frame.clone(), state.stop.clone());
        capture.open().unwrap();
        capture.run(&sink, &error_sink);

        let mut runs: Vec<(u8, u64)> = Vec::new();
        for frame in pcm.lock().unwrap().chunks(BLOCK_ALIGN) {
            assert_eq!(frame, [frame[0]; BLOCK_ALIGN]);
            match runs.last_mut() {
                Some((value, count)) if *value == frame[0] => *count += 1,
                _ => runs.push((frame[0], 1)),
            }
        }
        assert_eq!(runs.iter().map(|(_, count)| count).sum::<u64>(), expected_frames);
        let errors = errors.lock().unwrap().clone();
        let log = state.log.borrow().clone();
        Recorded { runs, log, errors }
    }

    #[test]
    fn a_new_default_device_replaces_a_healthy_one_without_its_queued_sound() {
        let recorded = record(Script {
            defaults: &[(0, A), (450, B)],
            burst_frames: frames(300),
            ..Script::default()
        });
        assert_eq!(recorded.runs, [(A, frames(420)), (0, frames(20)), (B, frames(560)), TAIL]);
        assert_eq!(
            recorded.log(),
            [
                (0, "open 1"),
                (520, "look up"),
                (520, "close 1"),
                (520, "open 2"),
                (1_040, "look up"),
                (1_110, "close 2"),
            ]
        );
        assert!(recorded.errors.is_empty());
    }

    #[test]
    fn a_new_default_device_is_found_while_no_audio_events_arrive() {
        let recorded = record(Script { defaults: &[(0, IDLE), (450, B)], ..Script::default() });
        assert_eq!(recorded.runs, [(0, frames(440)), (B, frames(560)), TAIL]);
        assert_eq!(recorded.openings(), [0, 520]);
    }

    #[test]
    fn a_failed_stream_reopens_the_same_device_at_once() {
        let recorded = record(Script { stream_fails: Some(700), ..Script::default() });
        assert_eq!(recorded.runs, [(A, frames(590)), (0, frames(30)), (A, frames(380)), TAIL]);
        assert_eq!(
            recorded.log(),
            [(0, "open 1"), (520, "look up"), (700, "close 1"), (700, "open 1"), (1_110, "close 1")]
        );
        assert!(recorded.errors.is_empty());
    }

    #[test]
    fn a_device_that_fails_right_after_opening_waits_for_the_next_retry() {
        let recorded = record(Script { stream_fails: Some(300), ..Script::default() });
        assert_eq!(recorded.runs, [(A, frames(190)), (0, frames(250)), (A, frames(560)), TAIL]);
        assert_eq!(recorded.openings(), [0, 520]);
    }

    #[test]
    fn only_a_long_recovered_outage_is_reported() {
        let retry = |opening_fails: std::ops::Range<u64>| {
            record(Script {
                defaults: &[(0, A), (450, B)],
                stop: 3_100,
                opening_fails,
                ..Script::default()
            })
        };
        let short = retry(500..1_400);
        assert_eq!(short.runs, [(A, frames(420)), (0, frames(1_060)), (B, frames(1_520)), TAIL]);
        assert_eq!(short.openings(), [0, 520, 1_040, 1_560]);
        assert!(short.errors.is_empty());

        let long = retry(500..2_400);
        assert_eq!(long.runs, [(A, frames(420)), (0, frames(2_100)), (B, frames(480)), TAIL]);
        assert_eq!(long.openings(), [0, 520, 1_040, 1_560, 2_080, 2_600]);
        assert_eq!(long.errors, ["opening failed at 520"]);
    }

    #[test]
    fn audio_collected_during_reopening_does_not_count_toward_the_outage_limit() {
        // A fails to switch at 520 ms. The fourth attempt calls Start at
        // 2,100 ms. Switching back to A costs another 20 ms.
        for delay in [399, 400] {
            for lag in [0, 150] {
                let recorded = record(Script {
                    defaults: &[(0, A), (450, B), (2_800, A)],
                    stop: 3_800,
                    opening_fails: 520..2_080,
                    start_delay: Duration::from_millis(delay),
                    return_delay: Duration::from_millis(lag),
                    ..Script::default()
                });
                assert_eq!(recorded.runs[1], (0, frames(1_580 + delay)));
                assert_eq!(recorded.runs[3], (0, frames(20)));
                assert_eq!(recorded.errors.is_empty(), delay == 399, "{delay} ms to start, {lag} ms to return");
            }
        }
    }

    #[test]
    fn an_outage_that_lasts_until_stop_is_reported() {
        let recorded = record(Script {
            stream_fails: Some(700),
            opening_fails: 700..u64::MAX,
            ..Script::default()
        });
        assert_eq!(recorded.runs, [(A, frames(590)), (0, frames(410) + TAIL.1)]);
        assert_eq!(recorded.openings(), [0, 700]);
        assert_eq!(recorded.errors, ["reading failed at 700"]);
    }

    #[test]
    fn audio_opening_after_stop_pads_only_the_recorded_interval() {
        // The video starts and ends before the fake device finishes its 20 ms opening.
        let recorded = record(Script {
            defaults: &[(0, IDLE)],
            first_frame: 5,
            stop: 15,
            ..Script::default()
        });
        assert_eq!(recorded.runs, [(0, frames(10) + TAIL.1)]);
        assert!(recorded.errors.is_empty());
    }

    #[test]
    fn a_stop_during_reopening_adds_no_sound_from_the_new_device() {
        let recorded = record(Script {
            defaults: &[(0, A), (450, B)],
            stop: 530,
            ..Script::default()
        });
        assert_eq!(recorded.runs, [(A, frames(420)), (0, frames(10) + TAIL.1)]);
        assert_eq!(recorded.log().last(), Some(&(540, "close 2")));
        assert_eq!(
            recorded.errors,
            ["System audio was interrupted while the output device changed"]
        );
    }

    #[test]
    fn a_delay_after_reopening_does_not_move_the_new_sound() {
        let recorded = record(Script {
            defaults: &[(0, A), (450, B)],
            delay_after_opening: Duration::from_millis(30),
            ..Script::default()
        });
        assert_eq!(recorded.runs, [(A, frames(420)), (0, frames(20)), (B, frames(560)), TAIL]);
    }

    #[test]
    fn a_reopened_device_keeps_all_pcm_collected_before_open_returns() {
        // The switch at 520 ms fails. The retry starts capturing at 1,060 ms
        // after another 20 ms of setup, then the thread stalls inside open.
        for (delay, wait) in [(60, "backlog wait 40"), (150, "backlog wait 0")] {
            let recorded = record(Script {
                defaults: &[(0, A), (450, B)],
                opening_fails: 520..540,
                return_delay: Duration::from_millis(delay),
                stop: 1_600,
                ..Script::default()
            });
            assert_eq!(recorded.openings(), [0, 520, 1_040]);
            assert!(recorded.log().contains(&(1_060 + delay, wait)));
            assert_eq!(recorded.runs, [(A, frames(420)), (0, frames(540)), (B, frames(540)), TAIL]);
            assert!(recorded.errors.is_empty());
        }

        // If Start itself takes time there is no sound to recover from it.
        for delay in [8, 80] {
            let recorded = record(Script {
                defaults: &[(0, A), (450, B)],
                start_delay: Duration::from_millis(delay),
                stop: 1_100 + delay,
                ..Script::default()
            });
            assert_eq!(recorded.runs, [(A, frames(420)), (0, frames(20 + delay)), (B, frames(560)), TAIL]);
        }
    }

    #[test]
    fn a_failed_drain_at_the_first_frame_keeps_pcm_from_the_replacement_device() {
        let state = fake_state(Script {
            defaults: &[(0, A), (450, B)],
            first_frame: 1_000,
            stream_fails: Some(1_000),
            return_delay: Duration::from_millis(150),
            stop: 1_500,
            ..Script::default()
        });
        let mut capture = Capture::new(FakeSource(state.clone()), state.first_frame.clone(), state.stop.clone());
        capture.open().unwrap();
        // A fails when the first frame is already available. B starts 20 ms later.
        state.advance(Duration::from_millis(1_000) - OPENING_TIME);
        let t0 = capture.wait_for_first_frame().unwrap();
        let pcm = Arc::new(Mutex::new(Vec::new()));
        let output = pcm.clone();
        let sink: AudioSink = Arc::new(move |packet| {
            output.lock().unwrap().extend_from_slice(packet);
            AudioSinkResult::Sent
        });
        let mut pushed = 0;
        assert!(capture.step(&sink, t0, &mut pushed) == PushResult::Continue);
        let expected = [(0, 20), (B, 150)].into_iter()
            .flat_map(|(tag, ms)| std::iter::repeat_n(tag, frames(ms) as usize * BLOCK_ALIGN));
        assert!(pcm.lock().unwrap().iter().copied().eq(expected));
    }

    #[test]
    fn a_reopen_keeps_the_tolerance_and_the_limit_for_an_interrupted_backlog() {
        let start = frames(1_000);
        let opened = frames(1_001);
        let at_limit = opened + frames(10);
        let end = |raw, interrupted| gap_end(start, raw, opened, Some(start), interrupted);
        assert_eq!(end(at_limit, false), opened);
        assert_eq!(end(at_limit + 1, false), at_limit + 1);
        assert_eq!(end(0, false), start);
        assert_eq!(end(0, true), start);
        assert_eq!(end(at_limit + 1, true), opened);
        // An initial opening keeps its original tolerance relative to video start.
        assert_eq!(gap_end(0, at_limit, opened, None, false), at_limit);
    }

    #[test]
    fn opening_before_the_first_frame_still_discards_the_initial_backlog() {
        // Initial opening, then a switch while waiting for the first frame.
        const INITIAL: &[(u64, u8)] = &[(0, B)];
        const SWITCH: &[(u64, u8)] = &[(0, A), (450, B)];
        for (defaults, first_frame, returned) in [(INITIAL, 50, 170), (SWITCH, 600, 690)] {
            let recorded = record(Script {
                defaults,
                first_frame,
                return_delay: Duration::from_millis(150),
                ..Script::default()
            });
            assert_eq!(recorded.runs, [(0, frames(returned - first_frame)), (B, frames(1_100 - returned)), TAIL]);
        }
    }

    #[test]
    fn a_stop_that_meets_a_device_change_is_not_an_outage() {
        let before_reopening = record(Script {
            defaults: &[(0, A), (450, B)],
            stop: 525,
            burst_frames: frames(300),
            stop_at_frame: Some(frames(420)),
            ..Script::default()
        });
        assert_eq!(before_reopening.runs, [(A, frames(425) + TAIL.1)]);
        assert_eq!(before_reopening.openings(), [0]);
        assert!(before_reopening.errors.is_empty());

        let after_opening = record(Script {
            defaults: &[(0, A), (450, B)],
            stop: 545,
            delay_after_opening: Duration::from_millis(30),
            ..Script::default()
        });
        assert_eq!(after_opening.runs, [(A, frames(420)), (0, frames(25) + TAIL.1)]);
        assert_eq!(after_opening.openings(), [0, 520]);
        assert!(after_opening.errors.is_empty());
    }

    #[test]
    fn a_device_with_a_wrong_clock_stays_close_to_the_video() {
        let hear = |ppm: i64, seconds: u64| {
            let heard = listen(Clocked { late: true, begins: Duration::from_millis(7), ..Clocked::new(ppm) }, seconds);
            // Silence only before the sound. The first wake is late too.
            assert!(matches!(heard.gaps[..], [(0, 336..=528)]), "{ppm} ppm: {:?}", heard.gaps);
            let (least, most) = heard.delays.unwrap();
            // 5 ms, and the drift of the two seconds until the edits answer it.
            let limit = 240 + 96 * ppm.abs() / 1_000;
            assert!(least >= -limit && most <= limit, "{ppm} ppm: {least} to {most} frames late");
            // One edit for each frame of drift, except for the last 3 ms.
            assert!(heard.edits.iter().all(|(_, frames)| frames.signum() == -ppm.signum()), "{ppm} ppm");
            let edits: u64 = heard.edits.iter().map(|(_, frames)| frames.unsigned_abs()).sum();
            let drift = ppm.unsigned_abs() * seconds * SAMPLE_RATE / 1_000_000;
            assert!((drift.saturating_sub(150)..=drift).contains(&edits), "{ppm} ppm: {edits} edits");
        };
        thread::scope(|scope| {
            for ppm in [-100, -22, 0, 22, 100] {
                scope.spawn(move || hear(ppm, 3_600));
            }
            for ppm in [-1_000, 1_000] {
                scope.spawn(move || hear(ppm, 120));
            }
        });
    }

    #[test]
    fn late_wakes_in_a_row_do_not_move_the_sound() {
        for ppm in [-100, -22, 22, 100] {
            for three_late in [5_500, 7_000, 9_000].map(Duration::from_micros) {
                let heard = listen(Clocked { three_late, ..Clocked::new(ppm) }, 600);
                assert!(heard.gaps.is_empty(), "{ppm} ppm, {three_late:?}: {:?}", heard.gaps);
                let (least, most) = heard.delays.unwrap();
                let limit = 240 + 96 * ppm.abs() / 1_000;
                assert!(least >= -limit && most <= limit, "{ppm} ppm, {three_late:?}: {least} to {most} frames late");
            }
        }
    }

    #[test]
    fn drift_since_the_last_measurement_makes_no_hole_at_a_late_wake() {
        for random in 0..40 {
            let heard = listen(Clocked { late: true, random: Cell::new(random), ..Clocked::new(-100) }, 30);
            assert!(heard.gaps.iter().all(|(from, _)| *from == 0), "{random}: {:?}", heard.gaps);
        }
    }

    #[test]
    fn a_clock_too_wrong_for_edits_cannot_shift_the_sound_far() {
        for ppm in [-10_000, -5_000, -2_500, 2_500, 5_000, 10_000] {
            let (least, most) = listen(Clocked::new(ppm), 120).delays.unwrap();
            // Early by the usual 10 ms, 5 ms of pause that count as drift, and one second of it.
            assert!(least >= -768 && most <= frames(100) as i64, "{ppm} ppm: {least} to {most} frames late");
        }
    }

    #[test]
    fn edits_are_spread_over_the_sound() {
        for ppm in [-22, 22] {
            let heard = listen(Clocked::new(ppm), 600);
            let times = heard.edits.iter().map(|(at, _)| at.as_millis());
            let closest = times.clone().zip(times.skip(1)).map(|(at, next)| next - at).min();
            assert!(closest.is_some_and(|time| time >= 400), "{ppm} ppm: {closest:?} ms");
        }
    }

    #[test]
    fn a_device_that_delivers_in_bursts_gets_no_holes_either() {
        for (ppm, seconds) in [(-1_000, 40), (-100, 150), (100, 150), (1_000, 40)] {
            for (late, spacing) in [(false, 0), (false, 100), (true, 0), (true, 100)] {
                let spacing = Duration::from_micros(spacing);
                let heard = listen(Clocked { late, burst: 5, spacing, ..Clocked::new(ppm) }, seconds);
                // A wake that is late or meets half a burst can take the wait for a pause. From
                // then on the queue holds enough sound for it.
                assert!(heard.gaps.iter().all(|(from, _)| *from < 5 * SAMPLE_RATE), "{ppm} ppm: {:?}", heard.gaps);
                let (least, most) = heard.delays.unwrap();
                let queued = if spacing.is_zero() { 0 } else { 40 }.max(if late { 20 } else { 0 });
                let limit = frames(queued) as i64 + 240;
                assert!(least >= -240 && most <= limit, "{ppm} ppm: {least} to {most} frames late");
                assert!(heard.edits.iter().all(|(_, frames)| frames.signum() == -ppm.signum()), "{ppm} ppm");
            }
        }
    }

    #[test]
    fn a_late_wake_makes_no_hole_in_sound_that_begins_at_any_time() {
        for begins in 0..10 {
            // The sound also stops for a while, so it begins twice.
            let begins = Duration::from_millis(begins);
            let pause = (Duration::from_secs(20), Duration::from_millis(300) + begins);
            let heard = listen(Clocked { late: true, begins, pause, ..Clocked::new(0) }, 60);
            let expected = |from: u64| from == 0 || (959_000..=961_000).contains(&from);
            assert!(heard.gaps.iter().all(|(from, _)| expected(*from)), "{begins:?}: {:?}", heard.gaps);
            // Late by no more than the first wake after the silence.
            let (least, most) = heard.delays.unwrap();
            assert!(least >= 0 && most <= 480, "{begins:?}: {least} to {most} frames late");
            assert!(heard.edits.is_empty());
        }
    }

    #[test]
    fn a_reopened_device_is_measured_anew() {
        let source = Clocked { late: true, ..Clocked::new(-1_000) };
        let start = source.start;
        let mut capture = Capture::new(source, FirstFrameSignal::default(), EndBoundary::default());
        capture.open().unwrap();
        let silence = Arc::new(Mutex::new(0));
        let added = silence.clone();
        let sink: AudioSink = Arc::new(move |packet| {
            *added.lock().unwrap() += if packet[0] == 0 { packet.len() / BLOCK_ALIGN } else { 0 };
            AudioSinkResult::Sent
        });
        let mut pushed = 0;
        let mut listen = |capture: &mut Capture<Clocked>, wakes| {
            for _ in 0..wakes {
                assert!(capture.step(&sink, start, &mut pushed) == PushResult::Continue);
            }
            std::mem::take(&mut *silence.lock().unwrap())
        };
        listen(&mut capture, 350);
        assert!(capture.drift.distance > Some(DRIFT_TOLERANCE));
        assert!(capture.reopen().is_some());
        assert!(capture.drift.is_new());
        assert_eq!(capture.drift.distance, None);
        // Silence only until the new sound begins.
        assert!(listen(&mut capture, 1) <= 480);
        assert_eq!(listen(&mut capture, 1_000), 0);
    }

    #[test]
    fn a_pause_of_the_device_is_not_spread_over_the_sound_after_it() {
        for ppm in [-22, 0, 22] {
            let pause = |length| {
                let pause = (Duration::from_secs(20), Duration::from_millis(length));
                listen(Clocked { pause, ..Clocked::new(ppm) }, 40)
            };
            // Without a drift of 1 ms there is nothing to edit yet.
            let long = pause(15);
            assert!(matches!(long.gaps[..], [(959_520..=960_000, 690..=750)]), "{ppm} ppm: {:?}", long.gaps);
            assert!(long.edits.is_empty(), "{ppm} ppm: {} edits", long.edits.len());
            let short = pause(8);
            assert_eq!(short.gaps, []);
            assert!(short.edits.is_empty(), "{ppm} ppm: {} edits", short.edits.len());
        }
    }

    #[test]
    fn a_pause_is_filled_where_it_is_or_not_at_all() {
        for (late, ppm) in [false, true].into_iter().flat_map(|late| [-100, -22, 0, 22].map(|ppm| (late, ppm))) {
            for length in [7_000, 9_000, 10_000, 10_800, 12_000].map(Duration::from_micros) {
                // At several points of the measurement that is going on.
                for from in (12_000..14_000).step_by(170).map(Duration::from_millis) {
                    let random = Cell::new(from.as_millis() as u64);
                    let heard = listen(Clocked { late, random, pause: (from, length), ..Clocked::new(ppm) }, 20);
                    let case = format!("{ppm} ppm, late {late}, {length:?} at {from:?}: {:?}", heard.gaps);
                    // The first late wake also leaves a gap before the sound.
                    let gaps: Vec<_> = heard.gaps.iter().filter(|(at, _)| *at > 0).collect();
                    let paused = frames(from.as_millis() as u64);
                    let place = paused - frames(20)..=paused + frames(50);
                    assert!(gaps.iter().all(|(at, _)| place.contains(at)), "{case}");
                    if !late {
                        // The sound may stay early by up to 10 ms and the drift, because three
                        // late wakes look like a shorter pause. So one lost packet of exactly
                        // that length is filled only if the device is already behind.
                        let drift = -ppm * from.as_millis() as i64 * 48 / 1_000_000;
                        let missing = (length.as_micros() * 48 / 1_000) as i64 + drift;
                        let filled: u64 = gaps.iter().map(|(_, length)| length).sum();
                        let expected = if length >= Duration::from_millis(10) && missing > 480 { missing } else { 0 };
                        assert!((filled as i64 - expected).abs() <= 10, "{case}");
                        assert!(gaps.len() <= 1, "{case}");
                    }
                }
            }
        }
    }

    #[test]
    fn an_edit_changes_one_frame_where_the_sound_hardly_moves() {
        // Neighbors are far apart, except from 100 to 101 and, across one frame, from 200 to 202.
        // Around 300 only the left channel stands still.
        fn sound(frame: u64) -> [u8; BLOCK_ALIGN] {
            let noise = |at: u64| (at as u16 + 1).wrapping_mul(40_503) as i16;
            let at = frame % PACKET;
            let [left, right] = match at {
                101 => [noise(100) + 1, noise(100)],
                202 => [noise(200), noise(200) - 1],
                300..=302 => [noise(300), noise(at)],
                _ => [noise(at); 2],
            };
            let ([a, b], [c, d]) = (left.to_le_bytes(), right.to_le_bytes());
            [a, b, c, d]
        }

        for (ppm, place) in [(-1_000, 100), (1_000, 201)] {
            let heard = listen(Clocked { sound: Some(sound), ..Clocked::new(ppm) }, 20);
            let mut next = 0;
            let mut edits = Vec::new();
            for frame in heard.pcm.chunks_exact(BLOCK_ALIGN) {
                if frame != sound(next) {
                    let edited = if ppm < 0 { next - 1 } else { next };
                    edits.push(edited);
                    next = if ppm < 0 { edited } else { edited + 1 };
                    assert_eq!(frame, sound(next), "{ppm} ppm at {next}");
                }
                next += 1;
            }
            assert!(edits.iter().all(|frame| frame % PACKET == place), "{ppm} ppm: {edits:?}");
            // Twenty seconds of drift, except for the last 3 ms.
            assert!((810..=960).contains(&edits.len()), "{ppm} ppm: {}", edits.len());
        }
    }

    #[test]
    fn a_stall_of_the_audio_thread_loses_no_sound() {
        let recorded = record(Script { stall_at: Some(600), stop: 1_500, ..Script::default() });
        assert_eq!(recorded.runs, [(A, frames(1_400)), TAIL]);
        // The stop comes while the sound of the stall is being sent.
        let recorded = record(Script {
            stall_at: Some(600),
            stop: 1_115,
            stop_at_frame: Some(frames(550)),
            ..Script::default()
        });
        assert_eq!(recorded.runs, [(A, frames(1_010)), (0, frames(5) + TAIL.1)]);
    }

    #[test]
    fn a_sleep_ends_the_sound_before_it_even_if_audio_wakes_first() {
        // In the wait for sound. The device is gone afterwards, which is no outage of this recording.
        let waiting = record(Script { stop: 60_000, sleep_at: Some(600), ..Script::default() });
        assert_eq!(waiting.runs, [(A, frames(500))]);
        assert_eq!(waiting.errors, [""; 0]);
        // While a device opens, after the step has already looked at the clock.
        let opening = record(Script {
            defaults: &[(0, A), (450, B)],
            stop: 60_000,
            sleep_at: Some(520),
            ..Script::default()
        });
        assert_eq!(opening.runs, [(A, frames(420))]);
        assert_eq!(opening.errors, [""; 0]);
        // Before the first frame.
        let waiting = record(Script { first_frame: 60_000, stop: 70_000, sleep_at: Some(600), ..Script::default() });
        assert_eq!(waiting.runs, []);
        assert_eq!(waiting.errors, [""; 0]);
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Call {
        // The part of an opening before the device captures, and the part after it.
        Open(u32),
        Start(u32),
        Close(u32),
    }

    // A device in real time. The first stream fails after 600 ms, so another one replaces it.
    // Each frame of its sound holds its own number since `start`. A test can hold up its calls.
    struct RealDevice {
        start: Instant,
        openings: Cell<u32>,
        read: Cell<u64>,
        hold: Box<dyn Fn(Call) + Send>,
    }

    impl CaptureSource for RealDevice {
        type Stream = u32;

        fn now(&self) -> Instant {
            Instant::now()
        }

        fn default_id(&self) -> Result<String, String> {
            Ok("test".to_string())
        }

        fn open(&self) -> Result<(String, u32, Instant), String> {
            let number = self.openings.get() + 1;
            self.openings.set(number);
            (self.hold)(Call::Open(number));
            let started_at = self.now();
            self.read.set(elapsed_samples(self.start, started_at));
            (self.hold)(Call::Start(number));
            Ok(("test".to_string(), number, started_at))
        }

        fn close(&self, number: u32) {
            (self.hold)(Call::Close(number));
        }

        fn wait(&self, _: Option<&u32>, timeout: Duration) -> Result<(), String> {
            thread::sleep(timeout.min(Duration::from_millis(10)));
            Ok(())
        }

        fn read_packet(&self, number: &u32, scratch: &mut Vec<u8>) -> Result<Option<(usize, bool)>, String> {
            let played = elapsed_samples(self.start, self.now());
            if *number == 1 && played > frames(600) {
                return Err("device lost".to_string());
            }
            // Packets of 10 ms, of which the device keeps the last second.
            let end = played - played % frames(10);
            let from = self.read.replace(end).max(end.saturating_sub(frames(1_000)));
            scratch.clear();
            scratch.extend((from..end).flat_map(|frame| (frame as u32).to_le_bytes()));
            Ok((from < end).then_some((scratch.len(), false)))
        }
    }

    #[test]
    fn silence_goes_on_while_a_device_closes_or_opens_slowly() {
        let check = |slow: Call, stop_during_call: bool| {
            let start = Instant::now();
            let stop = EndBoundary::default();
            let end = stop.clone();
            let hold = Box::new(move |call| {
                if call == slow {
                    thread::sleep(Duration::from_millis(700));
                    if stop_during_call {
                        end.end(Instant::now(), None);
                    }
                    thread::sleep(Duration::from_millis(800));
                }
            });
            let device = RealDevice { start, openings: Cell::new(0), read: Cell::new(0), hold };
            let mut capture = Capture::new(device, FirstFrameSignal::default(), stop.clone());
            capture.open().unwrap();
            let pushes = Arc::new(Mutex::new((vec![start], Vec::new())));
            let output = pushes.clone();
            let sink: AudioSink = Arc::new(move |packet| {
                let mut output = output.lock().unwrap();
                output.0.push(Instant::now());
                output.1.extend_from_slice(packet);
                AudioSinkResult::Sent
            });
            thread::scope(|scope| {
                scope.spawn(|| {
                    thread::sleep(Duration::from_millis(2_600));
                    stop.end(Instant::now(), None);
                });
                capture.record(&sink, start);
            });

            let (times, pcm) = &*pushes.lock().unwrap();
            let longest = times.windows(2).map(|pair| pair[1] - pair[0]).max().unwrap();
            assert!(longest < Duration::from_millis(600), "{slow:?}: no sound for {longest:?}");
            let total = elapsed_samples(start, *stop.get().unwrap());
            assert_eq!((pcm.len() / BLOCK_ALIGN) as u64, total, "{slow:?}");
            // All sound stands at its own time, before the call and after it.
            let sound: Vec<_> = pcm.chunks(BLOCK_ALIGN).zip(0_i64..)
                .map(|(frame, at)| (at, i64::from(u32::from_le_bytes(frame.try_into().unwrap()))))
                .filter(|(_, frame)| *frame != 0)
                .collect();
            let late = sound.iter().map(|(at, frame)| at - frame).max_by_key(|late| late.abs()).unwrap();
            assert!(late.unsigned_abs() < frames(200), "{slow:?}: a frame is {late} frames late");
            let last = sound.last().unwrap().0 as u64;
            let silent_end = total - last;
            assert_eq!(silent_end > frames(100), stop_during_call, "{slow:?}: {silent_end} silent frames at the end");
        };
        thread::scope(|scope| {
            for (slow, stop_during_call) in
                [(Call::Close(1), false), (Call::Open(2), false), (Call::Start(2), false), (Call::Open(2), true)]
            {
                scope.spawn(move || check(slow, stop_during_call));
            }
        });
    }

    #[test]
    fn silence_during_a_slow_opening_ends_with_the_sink() {
        let start = Instant::now();
        let hold = Box::new(|call| {
            if call == Call::Open(2) {
                thread::sleep(Duration::from_millis(500));
            }
        });
        let device = RealDevice { start, openings: Cell::new(0), read: Cell::new(0), hold };
        let mut capture = Capture::new(device, FirstFrameSignal::default(), EndBoundary::default());
        capture.open().unwrap();
        let refused = Arc::new(Mutex::new(0));
        let output = refused.clone();
        let sink: AudioSink = Arc::new(move |_| {
            // The first stream is lost before that, and the second one starts after it.
            if start.elapsed() < Duration::from_millis(850) {
                return AudioSinkResult::Sent;
            }
            *output.lock().unwrap() += 1;
            AudioSinkResult::Done
        });
        capture.record(&sink, start);
        // Once during the opening, and once after it.
        assert_eq!(*refused.lock().unwrap(), 2);
    }

    // Fails instead of waiting for ever.
    fn returned<T: Send + 'static>(call: impl FnOnce() -> T + Send + 'static) -> T {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || sender.send(call()));
        receiver.recv_timeout(Duration::from_secs(5)).expect("the hung device held up the caller")
    }

    #[test]
    fn a_hung_device_holds_up_neither_start_nor_stop_and_adds_no_sound_later() {
        const LIMIT: Duration = Duration::from_millis(600);
        for hung in [Call::Open(1), Call::Open(2), Call::Close(1)] {
            let path = crate::recording::tests::temporary_directory("hung-audio").with_extension("wav");
            let file = File::create_new(&path).unwrap();
            let error_sink: AudioErrorSink = Arc::new(|_| {});
            let (wav, sink) = PcmWavFile::create(&file, error_sink.clone()).unwrap();
            let (release, released) = mpsc::channel::<()>();
            let (calls_sender, calls) = mpsc::channel();

            let start = Instant::now();
            let stop = EndBoundary::default();
            let thread_stop = stop.clone();
            let limit = if hung == Call::Open(1) { LIMIT } else { DEVICE_TIMEOUT };
            let started = returned({
                let stop = stop.clone();
                move || AudioCapture::spawn(stop, limit, move |ready| {
                    let hold = Box::new(move |call| {
                        calls_sender.send(call).unwrap();
                        if call == hung {
                            let _ = released.recv();
                        }
                    });
                    let device = RealDevice { start, openings: Cell::new(0), read: Cell::new(0), hold };
                    let capture = Capture::new(device, Arc::new(OnceLock::from(start)), thread_stop);
                    open_and_run(capture, &sink, &error_sink, ready);
                })
            });
            if hung == Call::Open(1) {
                assert_eq!(started.err().as_deref(), Some(NO_RESPONSE));
                stop.end(Instant::now(), None);
            } else {
                let audio = started.unwrap();
                if hung == Call::Open(2) {
                    while calls.recv().unwrap() != hung {}
                }
                assert_eq!(returned(move || audio.stop_within(LIMIT)).unwrap_err(), NO_RESPONSE);
            }

            // The finished file has silence up to the end, and stays as it is.
            wav.finalize().unwrap();
            let finished = std::fs::read(&path).unwrap();
            let expected = if hung == Call::Open(1) { 0 } else { elapsed_samples(start, *stop.get().unwrap()) };
            assert_eq!(((finished.len() - WAV_HEADER_BYTES) / BLOCK_ALIGN) as u64, expected, "{hung:?}");
            drop(release);
            // The thread closes what it opened. The list ends when it is done with the device.
            let calls: Vec<_> = calls.iter().collect();
            assert!(matches!(calls.last(), Some(Call::Close(_))), "{calls:?}");
            assert_eq!(std::fs::read(&path).unwrap(), finished, "{hung:?}");
            drop(file);
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn a_delayed_stop_cannot_retract_an_accepted_frame() {
        let stop = Instant::now();
        let frame = stop + Duration::from_millis(1);
        let later = frame + Duration::from_millis(1);

        let end = VideoEnd::default();
        assert_eq!(end.observe(frame), None);
        assert_eq!(end.end(stop, Some("first reason")), frame);
        assert_eq!(end.observe(later), Some(&frame));
        assert_eq!(end.end(later, Some("later reason")), frame);
        assert_eq!(end.reason(), Some("first reason"));

        let end = VideoEnd::default();
        assert_eq!(end.end(stop, None), stop);
        assert_eq!(end.observe(frame), Some(&stop));
        assert_eq!(end.end(later, Some("later reason")), stop);
        assert_eq!(end.reason(), None);
    }

    #[test]
    fn the_cli_setup_limit_starts_at_the_first_frame_without_retracting_observed_time() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let limit = Duration::from_secs(1);
        for (prior, expected) in [(None, 1_000), (Some(500), 1_000), (Some(1_200), 1_200)] {
            let end = VideoEnd::default();
            let first = FirstFrameSignal::default();
            end.limit_setup(&first, limit);
            if let Some(prior) = prior {
                assert_eq!(end.observe(at(prior)), None);
            }
            first.set(start).unwrap();
            // Setup itself may be the first observer after the limit.
            let signal = end.finish_setup(at(2_250)).unwrap();
            assert!(Arc::ptr_eq(&signal, &first));
            assert!(end.finish_setup(at(2_250)).is_none());
            assert_eq!(end.get(), Some(&at(expected)));
            assert_eq!(end.end(at(2_500), Some("later error")), at(expected));
            assert_eq!(end.reason(), None);
            assert!(end.setup_timed_out());
        }
    }

    #[test]
    fn the_setup_limit_respects_earlier_ends_sleep_and_handoff_to_the_timer() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let setup = |secs| {
            let end = VideoEnd::default();
            let first = FirstFrameSignal::default();
            first.set(start).unwrap();
            end.limit_setup(&first, Duration::from_secs(secs));
            end
        };
        let end = setup(1);
        assert_eq!(end.observe(at(999)), None);
        assert_eq!(end.observe(at(1_000)), Some(&at(1_000)));
        assert!(end.finish_setup(at(1_200)).is_some());
        assert!(end.setup_timed_out());

        let end = setup(1);
        assert_eq!(end.end(at(1_200), Some("later error")), at(1_000));
        assert!(end.setup_timed_out());
        assert_eq!(end.reason(), None);

        let end = setup(1);
        end.end(at(900), None);
        assert!(end.finish_setup(at(1_200)).is_some());
        assert_eq!(end.get(), Some(&at(900)));
        assert!(!end.setup_timed_out());

        let end = setup(1);
        end.observe(start);
        assert!(end.finish_setup(at(30_000)).is_some());
        assert_eq!(end.get(), Some(&start));
        assert_eq!(end.reason(), Some(SUSPENDED));
        assert!(!end.setup_timed_out());

        for (limit, handoff) in [(1, 900), (u64::MAX, 1_200)] {
            let end = setup(limit);
            assert!(end.finish_setup(at(handoff)).is_some());
            assert_eq!(end.observe(at(2_000)), None);
            assert!(!end.setup_timed_out());
        }
    }

    #[test]
    fn only_a_shared_pause_before_the_end_updates_the_latest_pause() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let end = VideoEnd::default();
        end.observe(at(0));
        end.observe(at(999));
        assert_eq!(end.latest_pause(), None);
        assert_eq!(end.observe(at(1_999)), None);
        assert_eq!(end.latest_pause(), Some((at(999), at(1_999))));
        // An older observation cannot move the clock back and cause a false pause.
        end.observe(at(500));
        end.observe(at(2_998));
        assert_eq!(end.latest_pause(), Some((at(999), at(1_999))));
        // Stop can be the first observer after another pause.
        assert_eq!(end.end(at(3_998), None), at(3_998));
        assert_eq!(end.latest_pause(), Some((at(2_998), at(3_998))));
        end.observe(at(6_000));
        assert_eq!(end.latest_pause(), Some((at(2_998), at(3_998))));
    }

    #[test]
    fn only_a_long_time_without_any_look_at_the_clock_ends_a_recording() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let end = VideoEnd::default();
        // Ten minutes of a still screen, then the longest pause that is no sleep.
        for tick in 0..6_000 {
            assert_eq!(end.observe(at(tick * 100)), None);
        }
        assert_eq!(end.observe(at(629_899)), None);
        assert_eq!(end.latest_pause(), Some((at(599_900), at(629_899))));
        // A time read before another thread reported a later one changes nothing.
        assert_eq!(end.observe(at(600_000)), None);
        assert_eq!(end.end(at(630_000), None), at(630_000));
        assert_eq!(end.reason(), None);

        // Whoever comes first after a gap finds the end before it. Later ends and reasons do not count.
        for stop_first in [false, true] {
            let end = VideoEnd::default();
            end.observe(at(1_000));
            if stop_first {
                end.end(at(31_000), Some("another reason"));
            }
            assert_eq!(end.observe(at(31_000)), Some(&at(1_000)));
            assert_eq!(end.end(at(31_001), Some("another reason")), at(1_000));
            assert_eq!(end.reason(), Some(SUSPENDED));
            assert_eq!(end.latest_pause(), None);
        }

        // A requested end stays, with its reason, even if a gap follows.
        let end = VideoEnd::default();
        end.end(at(1_000), Some("the first reason"));
        assert_eq!(end.observe(at(60_000)), Some(&at(1_000)));
        assert_eq!(end.reason(), Some("the first reason"));
    }

    #[test]
    fn an_outage_counts_only_from_the_first_video_frame() {
        let recorded = record(Script {
            first_frame: 1_000,
            stop: 3_000,
            stream_fails: Some(60),
            opening_fails: 500..2_400,
            ..Script::default()
        });
        assert_eq!(recorded.openings(), [0, 520, 1_040, 1_560, 2_080, 2_600]);
        assert_eq!(recorded.runs, [(0, frames(1_620)), (A, frames(380)), TAIL]);
        assert!(recorded.errors.is_empty());
    }
}
