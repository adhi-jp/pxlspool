//! Captures real audio with WASAPI loopback.
//! The audio clock of the encoder advances by the cumulative sample count, so
//! the shortfall against the wall clock is filled with silence to keep in sync with the video.
//! The constants are a 0.2 s capture buffer, a 0.1 s push chunk, a 0.8 s queue limit, and a 10 ms hysteresis.
//! On an audio capture error, fall back to supplying silence; the recording itself continues.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wasapi::{
    initialize_mta, DeviceEnumerator, Direction, SampleType, StreamMode, WasapiError, WaveFormat,
};

const SAMPLE_RATE_HZ: usize = 48_000;
const CHANNELS: usize = 2;
const BITS: usize = 16;
const SAMPLE_RATE: u64 = SAMPLE_RATE_HZ as u64;
const BLOCK_ALIGN: usize = CHANNELS * BITS / 8;
const PUSH_CHUNK_SAMPLES: u64 = 4_800;
const PUSH_CHUNK_BYTES: usize = PUSH_CHUNK_SAMPLES as usize * BLOCK_ALIGN;
const MAX_QUEUED_SAMPLES: usize = 38_400;
const HYSTERESIS_SAMPLES: u64 = 480;

pub type FirstFrameSignal = Arc<OnceLock<Instant>>;
// The first video end wins, including a target closing before a manual stop.
pub type EndBoundary = Arc<OnceLock<Instant>>;
pub type AudioSink = Arc<dyn Fn(&[u8]) -> AudioSinkResult + Send + Sync>;
pub type AudioErrorSink = Arc<dyn Fn(String) + Send + Sync>;

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum AudioSinkResult {
    Sent,
    Pending,
    Done,
    Failed,
}

pub struct AudioCapture {
    thread: JoinHandle<()>,
    stop: EndBoundary,
}

pub struct PcmWavFile {
    state: Arc<Mutex<PcmWavState>>,
}

struct PcmWavState {
    file: Option<BufWriter<File>>,
    data_bytes: u32,
    error: Option<String>,
}

impl PcmWavFile {
    pub fn create(path: &Path, error_sink: AudioErrorSink) -> Result<(Self, AudioSink), String> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|error| format!("Could not create the temporary WAV file: {error}"))?;
        if let Err(error) = file.write_all(&wav_header(0)) {
            crate::recording::remove_failed_wav_header(path, file);
            return Err(format!("Could not write the WAV header: {error}"));
        }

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

                let byte_count = match u32::try_from(buffer.len())
                    .ok()
                    .and_then(|length| data_bytes.checked_add(length))
                    .filter(|byte_count| byte_count.checked_add(36).is_some())
                {
                    Some(byte_count) => byte_count,
                    None => {
                        let error = "The WAV data size exceeded the 4 GiB limit".to_string();
                        state.error = Some(error.clone());
                        return report_wav_sink_error(&error_sink, error);
                    }
                };
                match file.write_all(buffer) {
                    Ok(()) => {
                        *data_bytes = byte_count;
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
                report_wav_sink_error(&error_sink, error)
            } else {
                AudioSinkResult::Sent
            }
        });

        Ok((Self { state }, sink))
    }

    pub fn finalize(self) -> Result<(), String> {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(mut writer) = state.file.take() else {
            return state.error.clone().map_or(Ok(()), Err);
        };
        // A full drive can reject the last batch. Detach the writer before
        // seeking so Drop cannot retry a buffered write over the header.
        if let Err(error) = writer.flush() {
            state.error.get_or_insert_with(|| format!("Could not flush PCM audio to the WAV file: {error}"));
        }
        let written = state.data_bytes.saturating_sub(writer.buffer().len() as u32);
        let data_bytes = written - written % BLOCK_ALIGN as u32;
        let (mut file, _) = writer.into_parts();
        let patch_result = (|| -> Result<(), std::io::Error> {
            file.seek(SeekFrom::Start(4))?;
            file.write_all(&data_bytes.saturating_add(36).to_le_bytes())?;
            file.seek(SeekFrom::Start(40))?;
            file.write_all(&data_bytes.to_le_bytes())?;
            file.flush()
        })();

        let patch_error = patch_result
            .err()
            .map(|error| format!("Could not finalize the WAV header size: {error}"));
        match (state.error.take(), patch_error) {
            (None, None) => Ok(()),
            (Some(error), None) | (None, Some(error)) => Err(error),
            (Some(write_error), Some(patch_error)) => Err(format!("{write_error} / {patch_error}")),
        }
    }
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

fn report_wav_sink_error(error_sink: &AudioErrorSink, error: String) -> AudioSinkResult {
    error_sink(error);
    AudioSinkResult::Failed
}

impl AudioCapture {
    pub fn start(
        sink: AudioSink,
        error_sink: AudioErrorSink,
        first_frame: FirstFrameSignal,
        stop: EndBoundary,
    ) -> Result<Self, String> {
        let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
        let thread_stop = stop.clone();
        let thread = thread::spawn(move || {
            run_audio_thread(sink, error_sink, first_frame, thread_stop, ready_sender);
        });

        match ready_receiver.recv() {
            Ok(Ok(())) => Ok(Self { thread, stop }),
            Ok(Err(error)) => {
                if thread.join().is_err() {
                    eprintln!("The audio capture thread terminated abnormally");
                }
                Err(error)
            }
            Err(error) => {
                if thread.join().is_err() {
                    eprintln!("The audio capture thread terminated abnormally");
                }
                Err(format!(
                    "Could not initialize the audio capture thread: {error}"
                ))
            }
        }
    }

    pub fn stop(self) -> Result<(), String> {
        self.stop.get_or_init(Instant::now);
        let Self { thread, .. } = self;
        thread
            .join()
            .map_err(|_| "The audio capture thread terminated abnormally".to_string())
    }
}

fn run_audio_thread(
    sink: AudioSink,
    error_sink: AudioErrorSink,
    first_frame: FirstFrameSignal,
    stop: EndBoundary,
    ready_sender: mpsc::SyncSender<Result<(), String>>,
) {
    if let Err(error) = initialize_mta().ok() {
        let _ = ready_sender.send(Err(format!("Failed to initialize COM for audio: {error}")));
        return;
    }

    let enumerator = match DeviceEnumerator::new() {
        Ok(enumerator) => enumerator,
        Err(error) => {
            let _ = ready_sender.send(Err(format!(
                "Could not initialize the audio device list: {error}"
            )));
            return;
        }
    };
    let device = match enumerator.get_default_device(&Direction::Render) {
        Ok(device) => device,
        Err(error) => {
            let _ = ready_sender.send(Err(format!(
                "Could not get the default audio output device: {error}"
            )));
            return;
        }
    };
    let mut audio_client = match device.get_iaudioclient() {
        Ok(client) => client,
        Err(error) => {
            let _ = ready_sender.send(Err(format!(
                "Could not create the audio capture client: {error}"
            )));
            return;
        }
    };
    let wave_format = WaveFormat::new(BITS, BITS, &SampleType::Int, SAMPLE_RATE_HZ, CHANNELS, None);
    let stream_mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: 2_000_000,
    };
    if let Err(error) =
        audio_client.initialize_client(&wave_format, &Direction::Capture, &stream_mode)
    {
        let _ = ready_sender.send(Err(format!(
            "Could not initialize loopback audio: {error}"
        )));
        return;
    }
    let event_handle = match audio_client.set_get_eventhandle() {
        Ok(handle) => handle,
        Err(error) => {
            let _ = ready_sender.send(Err(format!(
                "Could not initialize the audio event: {error}"
            )));
            return;
        }
    };
    let capture_client = match audio_client.get_audiocaptureclient() {
        Ok(client) => client,
        Err(error) => {
            let _ = ready_sender.send(Err(format!(
                "Could not create the audio input client: {error}"
            )));
            return;
        }
    };
    if let Err(error) = audio_client.start_stream() {
        let _ = ready_sender.send(Err(format!(
            "Could not start loopback audio: {error}"
        )));
        return;
    }
    if ready_sender.send(Ok(())).is_err() {
        let _ = audio_client.stop_stream();
        return;
    }

    let mut queued_audio = VecDeque::new();
    let mut scratch = Vec::new();
    let mut capture_state = Some((event_handle, capture_client));
    let mut wasapi_error_reported = false;
    let t0 = loop {
        // A very short recording may already have ended when we wake.
        // Still fill the interval from the first frame to the latched end.
        let ended = stop.get().is_some();
        if let Some(first_frame) = first_frame.get() {
            break *first_frame;
        }
        if ended {
            let _ = audio_client.stop_stream();
            return;
        }

        let capture_error = if let Some((event_handle, capture_client)) = capture_state.as_ref() {
            match event_handle.wait_for_event(50) {
                Ok(()) | Err(WasapiError::EventTimeout) => {
                    if let Some(first_frame) = first_frame.get() {
                        break *first_frame;
                    }
                    drain_capture_packets(capture_client, &mut queued_audio, &mut scratch, &stop)
                        .err()
                        .map(|error| format!("Failed to capture system audio: {error}"))
                }
                Err(error) => Some(format!("Failed to wait for the system audio event: {error}")),
            }
        } else {
            thread::sleep(Duration::from_millis(100));
            None
        };
        if let Some(error) = capture_error {
            report_wasapi_error_once(&error_sink, &mut wasapi_error_reported, error);
            capture_state = None;
        }
        queued_audio.clear();
    };

    if let Some((_, capture_client)) = capture_state.as_ref() {
        if let Err(error) = drain_capture_packets(capture_client, &mut queued_audio, &mut scratch, &stop) {
            report_wasapi_error_once(
                &error_sink,
                &mut wasapi_error_reported,
                format!("Failed to capture system audio: {error}"),
            );
            capture_state = None;
        }
    }
    queued_audio.clear();

    let mut pushed_samples = 0_u64;
    let stopped_by_flag = loop {
        if stop.get().is_some() {
            break true;
        }

        let capture_error = if let Some((event_handle, capture_client)) = capture_state.as_ref() {
            match event_handle.wait_for_event(100) {
                Ok(()) | Err(WasapiError::EventTimeout) => {
                    drain_capture_packets(capture_client, &mut queued_audio, &mut scratch, &stop)
                        .err()
                        .map(|error| format!("Failed to capture system audio: {error}"))
                }
                Err(error) => Some(format!("Failed to wait for the system audio event: {error}")),
            }
        } else {
            thread::sleep(Duration::from_millis(100));
            None
        };
        if let Some(error) = capture_error {
            report_wasapi_error_once(&error_sink, &mut wasapi_error_reported, error);
            capture_state = None;
            queued_audio.clear();
        }

        if stop.get().is_some() {
            break true;
        }

        trim_excess_audio(&mut queued_audio);
        let target_samples = elapsed_samples(t0, Instant::now());
        let queued_frames = (queued_audio.len() / BLOCK_ALIGN) as u64;
        let silence_target = target_samples.saturating_sub(queued_frames);
        if pushed_samples.saturating_add(HYSTERESIS_SAMPLES) < silence_target {
            match push_silence(&sink, &stop, &mut pushed_samples, silence_target, true) {
                PushResult::Continue => {}
                PushResult::StopRequested => break true,
                PushResult::SinkGone => break false,
            }
        }

        match push_real_audio(
            &sink,
            &stop,
            &mut queued_audio,
            &mut pushed_samples,
            target_samples,
            true,
        ) {
            PushResult::Continue => {}
            PushResult::StopRequested => break true,
            PushResult::SinkGone => break false,
        }
    };

    if stopped_by_flag {
        // Only use PCM accepted before stop. A fresh device drain here
        // could move a later sound into a gap at the end of an idle capture.
        trim_excess_audio(&mut queued_audio);
        // An event timeout, slow capture teardown or a device failure must
        // not add extra samples to the recording after the video has stopped.
        let target_samples = elapsed_samples(t0, *stop.get().expect("latched video end"));
        if push_real_audio(
            &sink,
            &stop,
            &mut queued_audio,
            &mut pushed_samples,
            target_samples,
            false,
        ) != PushResult::SinkGone
        {
            let _ = push_silence(&sink, &stop, &mut pushed_samples, target_samples, false);
        }
    }

    if let Err(error) = audio_client.stop_stream() {
        eprintln!("Failed to stop the audio capture: {error}");
    }
}

fn drain_capture_packets(
    capture_client: &wasapi::AudioCaptureClient,
    queued_audio: &mut VecDeque<u8>,
    scratch: &mut Vec<u8>,
    stop: &OnceLock<Instant>,
) -> Result<(), WasapiError> {
    while stop.get().is_none() {
        match capture_client.get_next_packet_size()? {
            Some(0) | None => return Ok(()),
            Some(packet_frames) => {
                scratch.resize(packet_frames as usize * BLOCK_ALIGN, 0);
                let (frames, buffer_info) = capture_client.read_from_device(scratch)?;
                let bytes = &scratch[..frames as usize * BLOCK_ALIGN];
                queue_packet(queued_audio, bytes, buffer_info.flags.silent, stop);
            }
        }
    }
    Ok(())
}

fn queue_packet(queue: &mut VecDeque<u8>, bytes: &[u8], silent: bool, stop: &OnceLock<Instant>) {
    // Stop can also race the device read itself.
    if stop.get().is_some() {
        return;
    }
    if silent {
        queue.resize(queue.len().saturating_add(bytes.len()), 0);
    } else {
        queue.extend(bytes);
    }
}

fn report_wasapi_error_once(
    error_sink: &AudioErrorSink,
    wasapi_error_reported: &mut bool,
    error: String,
) {
    if !*wasapi_error_reported {
        error_sink(error);
        *wasapi_error_reported = true;
    }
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
        queue_packet(&mut queue, &[1; BLOCK_ALIGN], false, &stop);
        stop.set(Instant::now()).unwrap();
        queue_packet(&mut queue, &[2; BLOCK_ALIGN], false, &stop);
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
}
