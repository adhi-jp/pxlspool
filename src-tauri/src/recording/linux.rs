use std::ffi::CString;
use std::fs;
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::process;

use crate::input_log::{Clock, EndGuard, InputLog, Target};
use super::{
    claim_output, finish_recording, write_rate, ActiveSession, AppSettings, Codec, OutputClaim,
    StartOrigin,
};
use crate::disk;
use crate::ffmpeg_keeper;
use crate::x11::{self, Source, TargetWatch};

const TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(20);
const KEEPER_KILL_WAIT: Duration = Duration::from_millis(500);
const STALL: Duration = Duration::from_secs(30);
// A step of the wall clock from this size up interrupts recording. Keep it below the
// threshold in ffmpeg_command(), where FFmpeg starts to invent timestamps.
const JUMP: Duration = Duration::from_secs(30);
const CLOCK_JUMPED: &str = "The system or the app was suspended, or the clock was changed";
const WINDOW_MOVED: &str = "The window was moved off the screen, minimized, hidden or made smaller";
const ERROR_LIMIT: usize = 4096;

pub(super) struct ActiveCapture {
    pub(super) dimensions: (u32, u32),
    stop: mpsc::Sender<()>,
    worker: JoinHandle<Result<(), Failure>>,
    supervision_ended: Arc<AtomicBool>,
    pub(super) output: Arc<OutputClaim>,
}

#[derive(Debug)]
struct Failure {
    detail: String,
    // The file shows evidence of recoverable video. Later frames may be incomplete.
    saved: bool,
}

impl<T: Into<String>> From<T> for Failure {
    fn from(detail: T) -> Self {
        Self { detail: detail.into(), saved: false }
    }
}

impl ActiveCapture {
    pub(super) fn is_finished(&self) -> bool {
        self.worker.is_finished()
    }

    // Recovery may still be running. Only collect the result after is_finished().
    pub(super) fn supervision_ended(&self) -> bool {
        self.supervision_ended.load(Ordering::Acquire)
    }

    // Only on Windows does the time limit worker look for an early end. Here supervise() does.
    pub(super) fn ended_early(&self) -> bool {
        false
    }

    fn finish(self) -> Result<String, Failure> {
        drop(self.stop);
        self.worker
            .join()
            .map_err(|_| "The capture thread exited with an error: FFmpeg worker panicked")??;
        if !output_ready(&self.output)? {
            return Err(invalid_output(&self.output).into());
        }
        Ok(self.output.path.to_string_lossy().into_owned())
    }
}

pub(super) fn launch(
    source: Source,
    settings: &AppSettings,
    origin: StartOrigin<'_>,
    limit: Option<Duration>,
    before_capture: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> Result<ActiveSession, String> {
    // Even an empty fourth plane cannot make room for three 32-bit words
    // in a two-pixel Ut Video packet on affected system FFmpeg versions.
    if settings.codec == Codec::Lossless && matches!((source.width, source.height), (1, 2) | (2, 1)) {
        return Err("Resize the two-pixel window before recording lossless video".into());
    }
    let recoverable = settings.codec != Codec::Lossless && supports_recoverable_mp4();
    let command = ffmpeg_command(&source, settings, recoverable);
    let mut input_log = if settings.with_input_log {
        Some(InputLog::start(Target {
            display: source.display.clone(),
            window: source.window_id,
            x: source.x,
            y: source.y,
        }, settings.fps)?)
    } else {
        None
    };
    let output = Arc::new(claim_output(settings, origin)?);
    let low_space = Arc::new(AtomicBool::new(false));
    let started_at = Instant::now();
    let capture = start(
        command,
        &output,
        (source.width, source.height),
        source.watch,
        settings.codec,
        settings.with_audio,
        Timing {
            start_deadline: limit.map(|duration| started_at + duration.min(TIMEOUT)),
            timeout: TIMEOUT,
            stall: STALL,
            wall_time: SystemTime::now,
            clock: input_log.as_ref().map(|log| log.clock.clone()),
            low_space: Arc::clone(&low_space),
        },
        before_capture,
    )
        .map_err(|error| start_error(&output, error))?;
    if let Some(log) = &mut input_log {
        log.activate(&output.path);
    }
    let rate = write_rate(settings, Some((source.width, source.height)));
    let claim = Arc::downgrade(&output);
    disk::watch(
        move || claim.upgrade().map(|claim| disk::available(&claim.file)),
        move || rate,
        move || low_space.store(true, Ordering::Release),
    );
    Ok(ActiveSession {
        input_log,
        capture,
        started_at,
        minimized_on_start: Arc::default(),
        time_limit: None,
    })
}

fn start_error(output: &OutputClaim, error: String) -> String {
    if matches!(output_ready(output), Ok(false)) {
        if let Err(error) = remove_empty(output) {
            log_error!("Could not remove the empty output file: {error}");
        }
    }
    recording_error(output, error)
}

// Release only our own still-empty reservation, so a retry can use the name again. Another program
// can put its own file there at any time, so check the file under a name that nobody else uses.
fn remove_empty(output: &OutputClaim) -> io::Result<()> {
    let private = OutputClaim {
        path: output.path.with_file_name(format!(".pxlspool-{}.tmp", std::process::id())),
        file: output.file.try_clone()?,
    };
    rename_to_free_name(&output.path, &private.path)?;
    if matches!(output_ready(&private), Ok(false)) {
        return fs::remove_file(&private.path);
    }
    rename_to_free_name(&private.path, &output.path)
        .map_err(|error| io::Error::other(format!("{error}. Another file is now {}", private.path.display())))
}

fn rename_to_free_name(from: &Path, to: &Path) -> io::Result<()> {
    let [from, to] = [from, to].map(|path| CString::new(path.as_os_str().as_bytes()));
    let (from, to, here) = (from?, to?, libc::AT_FDCWD);
    // SAFETY: both paths are NUL-terminated and outlive the call.
    match unsafe { libc::renameat2(here, from.as_ptr(), here, to.as_ptr(), libc::RENAME_NOREPLACE) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

// Identify partial files after startup too, but never suggest a replacement is the recording.
fn recording_error(output: &OutputClaim, error: impl Into<Failure>) -> String {
    let Failure { detail, saved } = error.into();
    let path = output.path.display();
    match output_ready(output) {
        Err(_) => format!("Recording failed: {detail}"),
        Ok(true) if saved => format!("Recording failed: {detail} / Video saved: {path}"),
        Ok(_) => format!("Recording failed: {detail} / Output reserved. Check the file and retry with another name: {path}"),
    }
}

pub(super) fn stop_session(session: ActiveSession) -> Result<String, String> {
    drop(session.time_limit);
    let output = Arc::clone(&session.capture.output);
    let video = session.capture.finish().map_err(|error| recording_error(&output, error));
    finish_recording(video, session.input_log)
}

fn spawn_probe(command: &mut Command) -> io::Result<Child> {
    kill_with_this_thread(command);
    command.process_group(0).stderr(Stdio::null()).spawn()
}

fn kill_and_wait(child: &mut Child) -> io::Result<ExitStatus> {
    let _ = child.kill();
    child.wait()
}

// Whether FFmpeg can keep an MP4 readable while it is still writing it (7.1 and later).
fn supports_recoverable_mp4() -> bool {
    let mut command = Command::new("ffmpeg");
    command.args(["-hide_banner", "-h", "muxer=mp4"]).stdin(Stdio::null()).stdout(Stdio::piped());
    let Ok(mut child) = spawn_probe(&mut command) else { return false };
    // Nothing supervises FFmpeg yet, so a hung one must not block the recorder.
    let supported = child.stdout.take().is_some_and(|mut stdout| {
        let (sender, help) = mpsc::channel();
        let reader = thread::Builder::new().spawn(move || {
            let mut text = Vec::new();
            if stdout.read_to_end(&mut text).is_ok() {
                let _ = sender.send(String::from_utf8_lossy(&text).contains("hybrid_fragmented"));
            }
        });
        reader.is_ok() && help.recv_timeout(TIMEOUT).unwrap_or(false)
    });
    let _ = kill_and_wait(&mut child);
    supported
}

fn ffmpeg_command(source: &Source, settings: &AppSettings, recoverable: bool) -> Command {
    let mut command = Command::new("ffmpeg");
    command
        .args([
            "-hide_banner",
            "-loglevel",
            if settings.with_input_log { "level+info" } else { "error" },
            "-nostats",
            "-xerror",
            "-abort_on",
            "empty_output_stream",
            "-progress",
            "pipe:2",
            "-stats_period",
            "0.1",
            "-f",
            "x11grab",
            "-probesize",
            "32",
            "-draw_mouse",
            if settings.with_cursor { "1" } else { "0" },
        ])
        .arg("-framerate")
        .arg(settings.fps.to_string())
        // Without a limit, FFmpeg would first encode silence for the whole time of a suspend.
        // Above it, sound and picture can lose sync, so supervise() ends the recording earlier.
        .args(["-dts_error_threshold", "60"])
        .arg("-video_size")
        .arg(format!("{}x{}", source.width, source.height));
    if let Some(id) = source.window_id {
        command.arg("-window_id").arg(id.to_string());
    } else {
        command
            .arg("-grab_x")
            .arg(source.x.to_string())
            .arg("-grab_y")
            .arg(source.y.to_string());
    }
    command.arg("-i").arg(&source.display);
    if settings.with_audio {
        // The default Pulse input can be a microphone. Only open the playback monitor.
        // Both devices use the system clock. Preserve the offset if Pulse starts
        // after the first frame rather than shifting the audio back to zero.
        command.args(["-f", "pulse", "-isync", "0", "-i", "@DEFAULT_MONITOR@"]);
    }
    // With a constant frame rate, FFmpeg encodes repeated frames for every gap in the wall clock
    // and acts on neither "q" nor SIGTERM until it is done.
    command.args(["-map", "0:v:0", "-fps_mode", "vfr"]);
    if settings.with_audio {
        // Fill initial silence and gaps in the playback clock at the sample rate.
        // AAC needs 1024 samples before the first one. Normally an edit list hides them. A
        // recoverable MP4 has none, and FFmpeg would move the whole recording by 21 ms instead,
        // so start the sound 1024 samples later.
        let first = if recoverable { 1024 } else { 0 };
        command
            .args(["-map", "1:a:0", "-af"])
            .arg(format!("aresample=async=1:first_pts={first}"));
        if settings.codec == Codec::Lossless {
            command.args(["-c:a", "flac", "-frame_size:a", "4608"]);
        } else {
            command
                .args(["-c:a", "aac", "-b:a"])
                .arg(format!("{}k", settings.audio_bitrate() / 1000));
        }
    }
    command.args(super::ffmpeg_threads(settings.codec, source.width, source.height));
    match settings.codec {
        Codec::Lossless => {
            // System FFmpeg can allocate only one byte per pixel per plane
            // for the payload, without allowing for 32-bit slice padding.
            // A single slice avoids interior padding. For a partial final
            // word, a compressible opaque plane provides room for the tail.
            // Discard any X11 padding byte before creating the opaque plane.
            command.args(["-c:v", "utvideo", "-slices:v", "1"]);
            if super::lossless_opaque_plane(source.width, source.height) {
                command.args(["-vf", "format=bgr0", "-pix_fmt", "gbrap"]);
            } else {
                command.args(["-pix_fmt", "gbrp"]);
            }
            // Three pixels leave exactly three words. Keep alpha constant
            // even at the first pixel so it needs no payload in that case.
            let pred = if matches!((source.width, source.height), (1, 3) | (3, 1)) {
                "none"
            } else {
                "median"
            };
            command.args(["-pred:v", pred, "-f", "matroska"]);
        }
        Codec::H264 | Codec::Hevc => {
            let encoder = if settings.codec == Codec::H264 {
                "libx264"
            } else {
                "libx265"
            };
            // Skip the pad filter for even frames. Round odd dimensions up
            // inside the encoder without enlarging the X11 capture.
            let pad = if source.width.is_multiple_of(2) && source.height.is_multiple_of(2) {
                ""
            } else {
                "pad=ceil(iw/2)*2:ceil(ih/2)*2,"
            };
            // Request yuv420p directly from scale so it applies the BT.709 conversion.
            command
                .arg("-vf")
                .arg(format!("{pad}scale=out_color_matrix=bt709:out_range=tv,format=yuv420p"))
                .args([
                    "-pix_fmt",
                    "yuv420p",
                    "-colorspace",
                    "bt709",
                    "-color_primaries",
                    "bt709",
                    "-color_trc",
                    "bt709",
                    "-color_range",
                    "tv",
                    "-c:v",
                    encoder,
                    "-preset",
                    "ultrafast",
                    "-tune",
                    "zerolatency",
                ])
                .arg("-b:v")
                .arg(settings.video_bitrate().to_string())
                .args(["-f", "mp4"]);
            if recoverable {
                // Index every second of the file at once. A normal end still turns it into a
                // regular MP4. Do not add delay_moov or use_editlist: with FFmpeg 7.1 and 8.0
                // the first damages the finished file and the second an interrupted one.
                command.args(["-movflags", "+hybrid_fragmented", "-frag_duration", "1000000"]);
            }
        }
    }
    // FFmpeg's fd protocol preserves seekability for MP4 trailer updates.
    // MP4 and Matroska flush their headers, so startup can still verify the file.
    // Let AVIO combine small packets (especially static video and AAC) until full or closed.
    command.args(["-flush_packets", "0", "fd:"]);
    command
}

struct Timing<F> {
    start_deadline: Option<Instant>,
    timeout: Duration,
    stall: Duration,
    wall_time: F,
    clock: Option<Clock>,
    low_space: Arc<AtomicBool>,
}

#[allow(clippy::too_many_arguments)]
fn start(
    mut command: Command,
    output: &Arc<OutputClaim>,
    dimensions: (u32, u32),
    watch: Option<TargetWatch>,
    codec: Codec,
    with_audio: bool,
    timing: Timing<impl FnMut() -> SystemTime + Send + 'static>,
    before_capture: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> Result<ActiveCapture, String> {
    let (started, ready) = mpsc::channel();
    let (stop, stopping) = mpsc::channel();
    let claim = Arc::clone(output);
    let supervision_ended = Arc::new(AtomicBool::new(false));
    let ended = Arc::clone(&supervision_ended);
    let window = command.get_args().any(|arg| arg == "-window_id");
    let worker = thread::Builder::new()
        .name("pxlspool-ffmpeg".into())
        .spawn(move || {
            let end = timing.clock.clone().map(EndGuard);
            if let Some(watch) = &watch {
                watch.check()?;
            }
            if timing.start_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(ffmpeg_error("Timed out waiting for video", with_audio).into());
            }
            // Recheck closing after target and deadline checks, before minimization and spawn.
            before_capture()?;
            let mut child = spawn_ffmpeg(&mut command, &claim)?;
            let mut progress = Progress::default();
            let timeout = timing.timeout;
            let result = supervise(
                &mut child,
                &mut progress,
                &claim,
                started,
                stopping,
                watch.as_ref(),
                timing,
            );
            ended.store(true, Ordering::Release);
            if let Err(detail) = result {
                // Nothing after the failure belongs to the recording.
                drop(end);
                let external = matches!(
                    detail.as_str(),
                    x11::WINDOW_UNAVAILABLE | x11::MONITOR_UNAVAILABLE | CLOCK_JUMPED | disk::ALMOST_FULL
                );
                // The window can close after the stop request but before FFmpeg reads it. FFmpeg then
                // ends the file as usual, but reports the image that it could not take. Look before
                // the cleanup, which closes stdin as well.
                let only_lost_image = child.stdin.is_none()
                    && matches!(child.try_wait(), Ok(Some(_)))
                    && progress.lost_image()
                    && (progress.lost_area() || watch.as_ref().is_some_and(|watch| watch.check().is_err()));
                if progress.active {
                    conclude(&mut child, &mut progress, timeout);
                }
                // Also covers pipe failures, an abandoned start and every deadline.
                let status = kill_recording(&mut child, &mut progress);
                // The encoder can report a trailer error between the last poll and exit.
                if let Some(stderr) = &mut child.stderr {
                    if rustix::io::ioctl_fionbio(&*stderr, true).is_ok() {
                        let _ = progress.drain(stderr);
                    }
                }
                progress.finish_line();
                let could_not_start = status.as_ref().is_ok_and(|status| {
                    status.code() == Some(ffmpeg_keeper::START_FAILED)
                });
                let saved = progress.active && if codec == Codec::Lossless {
                    lossless_saved(status, &claim.file, Command::new("ffmpeg")).unwrap_or(false)
                } else {
                    has_index_and_media(&claim.file).unwrap_or(false)
                };
                let output_error = progress.output_error();
                if saved && only_lost_image && output_error.is_none() {
                    return Ok(());
                }
                let detail = if could_not_start {
                    progress.failure(ffmpeg_keeper::START_ERROR)
                } else if external {
                    detail
                } else if window && progress.lost_area() {
                    WINDOW_MOVED.into()
                } else {
                    ffmpeg_error(&detail, with_audio)
                };
                let detail = match output_error {
                    Some(error) if !detail.contains(&error) => format!("{detail}: {error}"),
                    _ => detail,
                };
                return Err(Failure { detail, saved });
            }
            Ok(())
        })
        .map_err(|error| format!("The capture thread exited with an error: {error}"))?;
    let capture = ActiveCapture {
        dimensions,
        stop,
        worker,
        supervision_ended,
        output: Arc::clone(output),
    };
    if ready.recv().is_err() {
        // The worker closed the channel before activation. Retrieve its actual error.
        capture.finish().map_err(|failure| failure.detail)?;
        return Err("Failed to record: Could not receive any frames".into());
    }
    Ok(capture)
}

fn spawn_ffmpeg(command: &mut Command, output: &OutputClaim) -> Result<Child, String> {
    let stdout = output
        .file
        .try_clone()
        .map_err(|error| format!("Could not create the output file: {error}"))?;
    let mut keeper;
    let (command, stdin, error) = if cfg!(test) {
        // The unit tests check the stand-in encoder as a direct child of this thread.
        kill_with_this_thread(command);
        command.stdin(Stdio::piped());
        (command, None, ffmpeg_keeper::START_ERROR)
    } else {
        let error = "Could not run the FFmpeg keeper";
        let (reader, writer) = io::pipe().map_err(|detail| format!("{error}: {detail}"))?;
        let stop = writer.try_clone().map_err(|detail| format!("{error}: {detail}"))?;
        keeper = Command::new("/proc/self/exe");
        // Only the program and its arguments are passed on to the keeper.
        keeper.arg0("pxl-keeper").arg(ffmpeg_keeper::ARG).arg(stop.as_raw_fd().to_string())
            .arg(command.get_program()).args(command.get_args()).stdin(reader);
        // SAFETY: these calls change only the forked child's signal mask and descriptor flags.
        unsafe {
            keeper.pre_exec(move || {
                ffmpeg_keeper::block_signals()?;
                if libc::fcntl(stop.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        signal_with_this_thread(&mut keeper, process::Signal::USR2);
        (&mut keeper, Some(ChildStdin::from(OwnedFd::from(writer))), error)
    };
    command
        .stdout(stdout)
        .stderr(Stdio::piped())
        // Ctrl+C in a terminal must reach only the app, which then ends FFmpeg in order.
        .process_group(0);
    let mut child = command.spawn().map_err(|detail| format!("{error}: {detail}"))?;
    if stdin.is_some() {
        child.stdin = stdin;
    }
    Ok(child)
}

// PR_SET_PDEATHSIG tracks the spawning thread. Keep it alive through wait().
// The keeper takes SIGUSR2 so it can finish the file or kill a stalled FFmpeg. Its child and
// the short probes take SIGKILL because nobody is left to stop them if they stall.
pub(crate) fn kill_with_this_thread(command: &mut Command) {
    signal_with_this_thread(command, process::Signal::KILL);
}

fn signal_with_this_thread(command: &mut Command, signal: process::Signal) {
    let parent = process::getpid();
    // SAFETY: after fork the closure uses only Linux syscalls and allocation-free errors.
    unsafe {
        command.pre_exec(move || {
            process::set_parent_process_death_signal(Some(signal))?;
            if process::getppid() != Some(parent) {
                return Err(io::Error::from_raw_os_error(libc::ECHILD));
            }
            Ok(())
        });
    }
}

fn kill_recording(child: &mut Child, progress: &mut Progress) -> io::Result<ExitStatus> {
    if cfg!(test) {
        return kill_and_wait(child);
    }
    let status = stop_keeper(child, KEEPER_KILL_WAIT)?;
    if let Some(stderr) = child.stderr.as_mut().filter(|_| status.signal().is_some()) {
        // If the keeper itself was killed, give FFmpeg time to close its output.
        drain_stderr(stderr, TIMEOUT, progress);
    }
    Ok(status)
}

fn drain_stderr(stderr: &mut (impl Read + AsFd), limit: Duration, progress: &mut Progress) {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    use rustix::io::Errno;

    if rustix::io::ioctl_fionbio(&*stderr, true).is_err() {
        return;
    }
    let start = Instant::now();
    let mut buffer = [0; 8192];
    while start.elapsed() < limit {
        match stderr.read(&mut buffer) {
            Ok(0) => return,
            Ok(n) => progress.consume(&buffer[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let remaining = limit.saturating_sub(start.elapsed());
                let timeout = Timespec {
                    tv_sec: remaining.as_secs() as i64,
                    tv_nsec: remaining.subsec_nanos().into(),
                };
                let mut fds = [PollFd::new(&*stderr, PollFlags::IN)];
                match poll(&mut fds, Some(&timeout)) {
                    Ok(_) | Err(Errno::INTR) => {}
                    Err(_) => return,
                }
            }
            Err(_) => return,
        }
    }
}

fn stop_keeper(child: &mut Child, wait: Duration) -> io::Result<ExitStatus> {
    if let Some(status) = child.try_wait()? {
        return Ok(status);
    }
    let pid = process::Pid::from_child(child);
    let _ = process::kill_process(pid, process::Signal::USR1);
    let deadline = Instant::now() + wait;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(POLL);
    }
    let _ = process::kill_process_group(pid, process::Signal::KILL);
    child.wait()
}

fn ffmpeg_error(detail: &str, with_audio: bool) -> String {
    if with_audio {
        format!("FFmpeg failed. Check X11 capture, fd output and the selected codec. For audio, check the PulseAudio playback monitor or turn off system audio (--audio off): {detail}")
    } else {
        format!("FFmpeg failed. Check X11 capture, fd output and the selected codec: {detail}")
    }
}

fn invalid_output(claim: &OutputClaim) -> String {
    let detail = claim.path.display();
    format!("The recording output is empty or has been replaced: {detail}")
}

fn output_ready(claim: &OutputClaim) -> Result<bool, String> {
    if let (Ok(open), Ok(named)) = (claim.file.metadata(), fs::symlink_metadata(&claim.path)) {
        if open.dev() == named.dev() && open.ino() == named.ino() {
            return Ok(open.len() > 0);
        }
    }
    Err(invalid_output(claim))
}

// Before FFmpeg 7.1 an MP4 needs a trailer. Ask the keeper to end FFmpeg in order.
// The caller still has to kill and reap the child.
fn conclude(child: &mut Child, progress: &mut Progress, timeout: Duration) {
    if matches!(child.try_wait(), Ok(None)) {
        let signal = if cfg!(test) { process::Signal::TERM } else { process::Signal::USR2 };
        let _ = process::kill_process(process::Pid::from_child(child), signal);
    }
    let deadline = Instant::now() + timeout;
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
        // Keep reading, or a full pipe could block the trailer.
        if let Some(stderr) = &mut child.stderr {
            let _ = progress.drain(stderr);
        }
        thread::sleep(POLL);
    }
}

// Matroska can play without a trailer, but even a positive frame count can
// leave just a header on disk. Check for one decodable frame on failure.
fn lossless_saved(status: io::Result<ExitStatus>, file: &fs::File, mut command: Command) -> io::Result<bool> {
    if status?.code().is_none() {
        return Ok(false);
    }
    // The clone shares the encoder's offset. Rewind only after reaping it,
    // and never open a path that might now point at a different recording.
    let mut input = file.try_clone()?;
    input.rewind()?;
    command
        .args(["-v", "error", "-nostdin", "-threads:v", "1", "-f", "matroska", "-i", "fd:"])
        .args(["-map", "0:v:0", "-frames:v", "1", "-abort_on", "empty_output_stream", "-f", "null", "-"])
        .stdin(input)
        .stdout(Stdio::null());
    Ok(probe_succeeded(spawn_probe(&mut command)?, Duration::from_secs(3)))
}

fn probe_succeeded(mut child: Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => thread::sleep(POLL),
            Err(_) => break,
        }
    }
    let _ = kill_and_wait(&mut child);
    false
}

// FFmpeg writes the index last for a regular MP4. A recoverable MP4 can have an index
// and a fragment header before it holds any media. Check the top-level box sizes in
// either order, since the exit code after SIGTERM is the same even if the disk was full.
fn has_index_and_media(file: &fs::File) -> io::Result<bool> {
    let len = file.metadata()?.len();
    let mut at = 0;
    let mut indexed = false;
    let mut media = false;
    while len - at >= 8 {
        let mut header = [0; 8];
        file.read_exact_at(&mut header, at)?;
        let [a, b, c, d, kind @ ..] = header;
        let (size, smallest) = match u32::from_be_bytes([a, b, c, d]) {
            // The box runs to the end of the file. FFmpeg leaves this in the mdat
            // or moov it is still writing, so even a moov does not count.
            0 => return Ok(false),
            1 => {
                if len - at < 16 {
                    return Ok(false);
                }
                let mut large = [0; 8];
                file.read_exact_at(&mut large, at + 8)?;
                (u64::from_be_bytes(large), 16)
            }
            size => (u64::from(size), 8),
        };
        if size < smallest || size > len - at {
            return Ok(false);
        }
        indexed |= kind == *b"moov" && size > smallest;
        media |= kind == *b"mdat" && size > smallest;
        // An incomplete later fragment does not invalidate earlier footage.
        if indexed && media {
            return Ok(true);
        }
        at += size;
    }
    Ok(false)
}

// FFmpeg stamps frames with the wall clock, so a suspend, a pause and a clock set
// forward all leave the same gap. After a clock set back the picture would stand
// still. Comparing two polls keeps small corrections from adding up.
fn clock_jumped(before: SystemTime, now: SystemTime) -> bool {
    now.duration_since(before).unwrap_or_else(|error| error.duration()) >= JUMP
}

// Tracks whether FFmpeg still adds frames. A static screen does not matter,
// because x11grab delivers every frame period and vfr keeps each one.
struct Advance {
    frames: u64,
    at: Instant,
    polled: Instant,
}

impl Advance {
    fn new(frames: u64) -> Self {
        let now = Instant::now();
        Self { frames, at: now, polled: now }
    }

    fn stalled(&mut self, frames: u64, limit: Duration) -> bool {
        let now = Instant::now();
        // The monotonic clock also runs while a virtual machine or process group
        // is paused, when FFmpeg had no time either. Pauses from JUMP up normally
        // end the recording before this.
        let paused = now.duration_since(self.polled) > Duration::from_secs(1);
        self.polled = now;
        if frames == self.frames && !paused {
            return now.duration_since(self.at) >= limit;
        }
        *self = Self::new(frames);
        false
    }
}

fn supervise(
    child: &mut Child,
    progress: &mut Progress,
    output: &OutputClaim,
    started: mpsc::Sender<()>,
    stop: mpsc::Receiver<()>,
    watch: Option<&TargetWatch>,
    timing: Timing<impl FnMut() -> SystemTime>,
) -> Result<(), String> {
    let stderr = child.stderr.as_ref().ok_or("Could not open ffmpeg stderr")?;
    rustix::io::ioctl_fionbio(stderr, true).map_err(|error| error.to_string())?;
    let Timing { start_deadline, timeout, stall, mut wall_time, clock, low_space } = timing;
    progress.clock = clock;
    let mut advance = Advance::new(0);
    let mut polled = wall_time();
    // A CLI recording's clock already runs while FFmpeg starts. The normal
    // time-limit worker can only take over once we acknowledge the first frame.
    let mut deadline = start_deadline.unwrap_or_else(|| Instant::now() + timeout);
    loop {
        let now = wall_time();
        let jumped = clock_jumped(std::mem::replace(&mut polled, now), now);
        let exited = child.try_wait().map_err(|error| error.to_string())?;
        let stderr = child.stderr.as_mut().ok_or("Could not open ffmpeg stderr")?;
        progress.drain(stderr).map_err(|error| error.to_string())?;
        // Check before acknowledging startup or even a clean encoder exit.
        // The XID or root coordinates may already belong to a different target.
        // After a stop request the footage is complete, so a lost target no longer matters.
        if let Some(watch) = watch.filter(|_| child.stdin.is_some()) {
            watch.check()?;
        }
        if let Some(status) = exited {
            if progress.active && status.success() {
                return Ok(());
            }
            return Err(progress.failure(&status.to_string()));
        }
        if !progress.active {
            if jumped {
                return Err(CLOCK_JUMPED.into());
            }
            let ready = progress.frames > 0 && output_ready(output)?;
            if Instant::now() >= deadline {
                return Err(progress.failure("Timed out waiting for video"));
            }
            if ready {
                progress.require_origin();
                started
                    .send(())
                    .map_err(|_| "Recording start was cancelled")?;
                progress.active = true;
                advance = Advance::new(progress.frames);
            }
        }
        if child.stdin.is_none() {
            if Instant::now() >= deadline {
                return Err(progress.failure("Timed out stopping FFmpeg"));
            }
            thread::sleep(POLL);
        } else if progress.active && jumped {
            return Err(CLOCK_JUMPED.into());
        } else if progress.active && low_space.load(Ordering::Acquire) {
            return Err(disk::ALMOST_FULL.into());
        } else if progress.active && advance.stalled(progress.frames, stall) {
            return Err(progress.failure("FFmpeg stopped adding video frames. The system clock may have been set back or the audio source may have stalled"));
        } else if !matches!(
            stop.recv_timeout(POLL),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            let mut stdin = child.stdin.take().ok_or("Could not open ffmpeg stdin")?;
            if let Some(clock) = &progress.clock {
                clock.stop();
            }
            if let Err(error) = stdin.write_all(b"q") {
                // A naturally ending capture can close the pipe after try_wait.
                // In that case let its exit status decide the result.
                if error.kind() != io::ErrorKind::BrokenPipe {
                    return Err(error.to_string());
                }
            }
            deadline = Instant::now() + timeout;
        }
    }
}

fn start_instant(epoch: &str) -> Option<Instant> {
    let start = Duration::try_from_secs_f64(epoch.parse().ok()?).ok()?;
    let start = UNIX_EPOCH.checked_add(start)?;
    // Any other time base would give the log meaningless times.
    let offset = start.elapsed().unwrap_or_else(|ahead| ahead.duration());
    (offset <= TIMEOUT).then(|| Clock::at(start))
}

#[derive(Default)]
struct Progress {
    clock: Option<Clock>,
    input_zero: bool,
    // The recording has started, so its file may hold footage worth keeping.
    active: bool,
    frames: u64,
    pending: Vec<u8>,
    errors: Vec<u8>,
}

impl Progress {
    fn require_origin(&self) {
        if let Some(clock) = &self.clock {
            if clock.origin.get().is_none() {
                clock.fail("FFmpeg did not report the X11 start time".into());
            }
        }
    }

    fn diagnostic(&mut self) {
        let line = String::from_utf8_lossy(&self.pending);
        if let Some(detail) = line.strip_prefix(ffmpeg_keeper::START_ERROR)
            .and_then(|line| line.strip_prefix(": "))
        {
            // The keeper reports spawn errors before FFmpeg can emit any of its log levels.
            self.errors.extend_from_slice(detail.as_bytes());
        } else if let Some(clock) = &self.clock {
            // Zero or more component prefixes come before the level.
            let mut rest = &*line;
            let (level, body) = loop {
                let Some((prefix, after)) = rest.split_once("] ") else { return };
                if matches!(prefix, "[info" | "[warning" | "[error" | "[fatal" | "[panic") {
                    break (prefix, after);
                }
                rest = after;
            };
            match level {
                "[info" => {
                    if body.starts_with("Input #") {
                        self.input_zero = body.starts_with("Input #0,");
                    } else if self.input_zero && body.trim_start().starts_with("Duration:") {
                        if let Some((_, start)) = body.split_once("start:") {
                            self.input_zero = false;
                            let epoch = start.split(',').next().unwrap_or_default().trim();
                            if let Some(origin) = start_instant(epoch) {
                                let _ = clock.origin.set(origin);
                            }
                        }
                    }
                    return;
                }
                "[warning" | "[error" | "[fatal" | "[panic" => {
                    self.errors.extend_from_slice(body.as_bytes());
                }
                _ => return,
            }
        } else {
            self.errors.extend_from_slice(&self.pending);
        }
        self.errors.drain(..self.errors.len().saturating_sub(ERROR_LIMIT));
    }

    fn drain(&mut self, stderr: &mut impl Read) -> io::Result<()> {
        let mut chunk = [0; ERROR_LIMIT];
        // Read while the encoder runs, with a per-poll budget so even continuous
        // diagnostics cannot starve a stop or deadline check.
        for _ in 0..16 {
            match stderr.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => self.consume(&chunk[..n]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn consume(&mut self, bytes: &[u8]) {
        for part in bytes.split_inclusive(|&byte| byte == b'\n') {
            let available = ERROR_LIMIT - self.pending.len();
            self.pending
                .extend_from_slice(&part[..available.min(part.len())]);
            if !part.ends_with(b"\n") {
                continue;
            }
            let line = String::from_utf8_lossy(&self.pending);
            // FFmpeg writes progress as key=value records interleaved with diagnostics.
            match line.split_once('=') {
                Some(("frame", count)) => {
                    if let Ok(frames) = count.trim().parse() {
                        self.frames = frames;
                    }
                }
                Some((key, _))
                    if key
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') => {}
                _ => self.diagnostic(),
            }
            self.pending.clear();
        }
    }

    fn lost_image(&self) -> bool {
        let errors = String::from_utf8_lossy(&self.errors);
        [
            "Cannot get the image data",
            "Failed to query xcb pointer",
            "Failed to get xcb geometry",
            "Failed to translate xcb geometry",
        ]
        .iter()
        .any(|error| errors.contains(error))
    }

    // X11 refuses an image (BadMatch) unless the whole area lies in the window and on the screen.
    fn lost_area(&self) -> bool {
        String::from_utf8_lossy(&self.errors)
            .lines()
            .any(|line| line.contains("Cannot get the image data") && line.contains(" error_code:8 "))
    }

    fn output_error(&self) -> Option<String> {
        super::ffmpeg_output_error(&String::from_utf8_lossy(&self.errors)).map(str::to_owned)
    }

    fn finish_line(&mut self) {
        if !self.pending.is_empty() {
            self.consume(b"\n");
        }
    }

    fn failure(&mut self, reason: &str) -> String {
        self.finish_line();
        let details = String::from_utf8_lossy(&self.errors);
        if details.trim().is_empty() {
            return reason.into();
        }
        format!("{reason}: {}", details.trim())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use crate::recording::tests::{claim_output_file, temporary_directory};
    use crate::recording::{time_limit_stop, StopCause};
    use crate::settings::{Audio, Preset, Quality, RecordingOverrides};

    #[test]
    fn lossless_preserves_the_exact_extent_for_partial_ut_video_words() {
        let settings = AppSettings { codec: Codec::Lossless, ..AppSettings::default() };
        for (width, height, format, pred) in [
            (641, 360, "gbrp", "median"),
            (642, 362, "gbrp", "median"),
            (641, 361, "gbrap", "median"),
            (641, 362, "gbrap", "median"),
            (3, 1, "gbrap", "none"),
        ] {
            let source = Source {
                display: ":17".into(),
                window_id: Some(42),
                watch: None,
                x: 0,
                y: 0,
                width,
                height,
            };
            let command = ffmpeg_command(&source, &settings, false);
            let args: Vec<_> = command.get_args().map(|arg| arg.to_str().unwrap()).collect();
            let size = format!("{width}x{height}");
            for pair in [
                ["-video_size", &size],
                ["-slices:v", "1"],
                ["-pix_fmt", format],
                ["-pred:v", pred],
            ] {
                assert!(args.windows(2).any(|args| args == pair), "{pair:?}");
            }
            assert_eq!(args.windows(2).any(|args| args == ["-vf", "format=bgr0"]), format == "gbrap");
        }
    }

    #[test]
    fn mp4_pads_only_odd_capture_sizes_before_color_conversion() {
        for codec in [Codec::H264, Codec::Hevc] {
            let settings = AppSettings { codec, ..AppSettings::default() };
            for (width, height, padded) in [
                (320, 240, false), (321, 240, true), (320, 241, true), (321, 241, true),
            ] {
                let source = Source {
                    display: ":17".into(), window_id: Some(42), x: 0, y: 0, width, height, watch: None,
                };
                let command = ffmpeg_command(&source, &settings, false);
                let args: Vec<_> = command.get_args().map(|arg| arg.to_str().unwrap()).collect();
                let filter = args.windows(2).find(|pair| pair[0] == "-vf").unwrap()[1];
                let pad = "pad=ceil(iw/2)*2:ceil(ih/2)*2,";
                assert_eq!(filter.starts_with(pad), padded, "{width}x{height}");
                assert_eq!(filter.strip_prefix(pad).unwrap_or(filter),
                    "scale=out_color_matrix=bt709:out_range=tv,format=yuv420p");
            }
        }
    }

    #[test]
    fn command_uses_the_selected_input_and_encoder_with_seekable_output() {
        let mut source = Source {
            display: ":17".into(),
            window_id: Some(42),
            watch: None,
            x: 0,
            y: 0,
            width: 320,
            height: 240,
        };
        for (codec, encoder, format, audio, rate) in [
            (Codec::H264, "libx264", "mp4", "aac", "30000000"),
            (Codec::Hevc, "libx265", "mp4", "aac", "20000000"),
            (Codec::Lossless, "utvideo", "matroska", "flac", ""),
        ] {
            let settings = AppSettings {
                codec,
                preset: Preset::High,
                fps: 30,
                with_cursor: false,
                with_audio: true,
                ..AppSettings::default()
            };
            let command = ffmpeg_command(&source, &settings, false);
            let logged = ffmpeg_command(&source, &AppSettings {
                with_input_log: true,
                ..settings.clone()
            }, false);
            let mut expected: Vec<_> = command.get_args().collect();
            assert_eq!(expected[1], "-loglevel");
            assert_eq!(expected[2], "error");
            expected[2] = std::ffi::OsStr::new("level+info");
            assert_eq!(logged.get_args().collect::<Vec<_>>(), expected);
            let args: Vec<_> = command
                .get_args()
                .map(|arg| arg.to_str().unwrap())
                .collect();
            for pair in [
                ["-window_id", "42"],
                ["-draw_mouse", "0"],
                ["-framerate", "30"],
                ["-dts_error_threshold", "60"],
                ["-fps_mode", "vfr"],
                ["-video_size", "320x240"],
                ["-i", ":17"],
                ["-c:v", encoder],
                ["-f", format],
                ["-map", "1:a:0"],
                ["-isync", "0"],
                ["-af", "aresample=async=1:first_pts=0"],
                ["-c:a", audio],
                ["-progress", "pipe:2"],
                ["-flush_packets", "0"],
                if codec == Codec::Lossless {
                    ["-pix_fmt", "gbrp"]
                } else {
                    ["-b:v", rate]
                },
            ] {
                assert!(args.windows(2).any(|args| args == pair), "{pair:?}");
            }
            if codec == Codec::Lossless {
                for option in [
                    "-b:a",
                    "-vf",
                    "-colorspace",
                    "-color_primaries",
                    "-color_trc",
                    "-color_range",
                ] {
                    assert!(!args.contains(&option), "{option}");
                }
            } else {
                for pair in [
                    ["-pix_fmt", "yuv420p"],
                    ["-colorspace", "bt709"],
                    ["-color_primaries", "bt709"],
                    ["-color_trc", "bt709"],
                    ["-color_range", "tv"],
                ] {
                    assert!(args.windows(2).any(|args| args == pair), "{pair:?}");
                }
            }
            let inputs: Vec<_> = args
                .windows(2)
                .filter(|args| args[0] == "-i")
                .map(|args| args[1])
                .collect();
            assert_eq!(inputs, [":17", "@DEFAULT_MONITOR@"]);
            assert_eq!(args.last(), Some(&"fd:"));
            assert!(!args.contains(&"-y"));

            let check_video_rates = |settings: &AppSettings, expected: &[&str]| {
                let command = ffmpeg_command(&source, settings, false);
                let args: Vec<_> = command.get_args().map(|arg| arg.to_str().unwrap()).collect();
                let rates: Vec<_> = args
                    .windows(2)
                    .filter(|args| args[0] == "-b:v")
                    .map(|args| args[1])
                    .collect();
                assert_eq!(rates, expected, "{encoder}");
            };
            let custom = AppSettings {
                video_bitrate_kbps: Some(12_000),
                ..settings.clone()
            };
            check_video_rates(&custom, if codec == Codec::Lossless { &[] } else { &["12000000"] });

            let silent = AppSettings { with_audio: false, ..settings.clone() };
            assert!(!ffmpeg_command(&source, &silent, false).get_args().any(|arg| arg == "-b:a"));
            if codec != Codec::Lossless {
                let check_audio_rate = |args: &[&str], rate: &str| {
                    assert_eq!(args.iter().filter(|&&arg| arg == "-b:a").count(), 1, "{encoder}");
                    assert!(args.windows(2).any(|pair| pair == ["-b:a", rate]), "{encoder} {rate}");
                };
                check_audio_rate(&args, "192k");
                for audio_bitrate_kbps in [96, 128, 160, 192] {
                    let recording = silent
                        .with_overrides(&RecordingOverrides {
                            with_audio: Some(Audio::Bitrate { audio_bitrate_kbps }),
                            ..RecordingOverrides::default()
                        })
                        .unwrap();
                    let command = ffmpeg_command(&source, &recording, false);
                    let args: Vec<_> = command.get_args().map(|arg| arg.to_str().unwrap()).collect();
                    check_audio_rate(&args, &format!("{audio_bitrate_kbps}k"));
                }

                let explicit = settings
                    .with_overrides(&RecordingOverrides {
                        preset: Some(Quality::VideoBitrate {
                            video_bitrate_kbps: 4000,
                        }),
                        ..RecordingOverrides::default()
                    })
                    .unwrap();
                check_video_rates(&explicit, &["4000000"]);
            }
        }
        source.window_id = None;
        source.x = 1925;
        source.y = 7;
        let settings = AppSettings {
            fps: 60,
            with_cursor: true,
            with_audio: false,
            ..AppSettings::default()
        };
        let command = ffmpeg_command(&source, &settings, false);
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        for pair in [
            ["-grab_x", "1925"],
            ["-grab_y", "7"],
            ["-draw_mouse", "1"],
            ["-framerate", "60"],
            ["-dts_error_threshold", "60"],
            ["-fps_mode", "vfr"],
        ] {
            assert!(args.windows(2).any(|args| args == pair), "{pair:?}");
        }
        assert!(!args.contains(&"-window_id"));
        assert!(!args.contains(&"pulse"));
        assert!(!args.contains(&"-af"));
        assert_eq!(args.iter().filter(|&&arg| arg == "-i").count(), 1);
    }

    #[test]
    fn a_recoverable_mp4_is_indexed_every_second() {
        let source = Source {
            display: ":17".into(), window_id: Some(42), x: 0, y: 0, width: 320, height: 240, watch: None,
        };
        for codec in [Codec::H264, Codec::Hevc] {
            let settings = AppSettings { codec, with_audio: true, ..AppSettings::default() };
            let command = ffmpeg_command(&source, &settings, true);
            let args: Vec<_> = command.get_args().map(|arg| arg.to_str().unwrap()).collect();
            for pair in [
                ["-movflags", "+hybrid_fragmented"],
                ["-frag_duration", "1000000"],
                ["-af", "aresample=async=1:first_pts=1024"],
            ] {
                assert!(args.windows(2).any(|args| args == pair), "{pair:?}");
            }
            let regular = ffmpeg_command(&source, &settings, false);
            assert!(!regular.get_args().any(|arg| arg == "-movflags" || arg == "-frag_duration"));
        }
    }

    #[test]
    fn diagnostics_are_bounded_and_partial_progress_lines_require_a_real_frame() {
        let mut progress = Progress::default();
        progress.consume(&vec![b'X'; ERROR_LIMIT * 4]);
        assert_eq!(progress.pending.len(), ERROR_LIMIT);
        progress.consume(b"\nframe=0\nprogress=continue\nframe=invalid\nfra");
        assert_eq!(progress.frames, 0);
        progress.consume(b"me=12");
        assert_eq!(progress.frames, 0);
        progress.consume(b"\nfps=60\nencoder failed");
        assert_eq!(progress.frames, 12);
        let message = progress.failure("exit");
        assert!(message.ends_with("encoder failed"));
        assert!(!message.contains("frame="));
        assert!(!message.contains("fps="));
        assert!(progress.errors.len() <= ERROR_LIMIT);
    }

    #[test]
    fn level_filter_keeps_progress_and_only_the_first_input_clock() {
        let clock = Clock::default();
        let mut progress = Progress { clock: Some(clock.clone()), ..Progress::default() };
        let before = Clock::now();
        let epoch = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let lines = format!("[info] Input #0, x11grab, from ':99':\n\
            [info]   Duration: N/A, start: {epoch:.6}, bitrate: 123 kb/s\n\
            frame=0\n[x11grab @ 0x123] [warning] short probe\n\
            [info] Input #1, pulse, from 'audio':\n\
            [info]   Duration: N/A, start: 1.000000, bitrate: 123 kb/s\n\
            [libx264 @ 0xa] [info] profile\nframe=7\nprogress=continue\n\
            [error] failed\n[parent @ 0xb] [codec @ 0xc] [fatal] closed");
        for chunk in lines.as_bytes().chunks(3) {
            progress.consume(chunk);
        }
        progress.require_origin();
        let origin = *clock.origin.get().unwrap();
        assert!(origin >= before - Duration::from_millis(1));
        assert!(origin <= Clock::now() + Duration::from_millis(1));
        assert!(clock.failure.get().is_none());
        assert_eq!(progress.frames, 7);
        assert_eq!(progress.failure("exit"), "exit: short probe\nfailed\nclosed");
    }

    #[test]
    fn output_failure_requires_a_write_or_close_diagnostic() {
        for (diagnostic, failed) in [
            ("Error writing trailer: File too large", true),
            ("Error closing file: Input/output error", true),
            ("Error muxing a packet", true),
            ("Input/output error", false),
            ("No space left on device", false),
            ("Cannot get the image data event_error: response_type:0 error_code:8 ", false),
            ("Failed to query xcb pointer", false),
        ] {
            let mut progress = Progress { clock: Some(Clock::default()), ..Progress::default() };
            progress.consume(format!("[error] {diagnostic}\n").as_bytes());
            assert_eq!(progress.output_error().is_some(), failed, "{diagnostic}");
        }
    }

    #[test]
    fn missing_input_zero_start_fails_only_the_log() {
        let fixture = Fixture::new();
        let clock = Clock::default();
        let mut command = Command::new("/bin/sh");
        // Neither another input's plausible time nor another time base may be used.
        let now = UNIX_EPOCH.elapsed().unwrap().as_secs();
        command.args(["-c", &format!(
            r"printf '[info] Input #0, x11grab\n[info] Duration: N/A, start: 5.0,\n[info] Input #1, pulse\n[info] Duration: N/A, start: {now}.0,\n' >&2; {UNTIL_STOP}"
        )]);
        let capture = start(command, &fixture.0, (320, 240), None, Codec::H264, false, Timing {
            start_deadline: None, timeout: Duration::from_secs(1), stall: STALL, wall_time: SystemTime::now, clock: Some(clock.clone()),
            low_space: Arc::default(),
        }, || Ok(())).unwrap();
        assert_eq!(clock.failure.get().unwrap(), "FFmpeg did not report the X11 start time");
        assert!(clock.origin.get().is_none());
        capture.finish().unwrap();
        assert!(clock.end.get().is_some());
        assert_eq!(fs::read(&fixture.0.path).unwrap(), b"videotrailer");
    }

    #[test]
    fn a_keeper_spawn_error_is_reported_with_input_logging_enabled() {
        let fixture = Fixture::new();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", &format!(
            "printf '%s\\n' '{}: No such file or directory' >&2; exit {}",
            ffmpeg_keeper::START_ERROR, ffmpeg_keeper::START_FAILED,
        )]);
        let result = start(command, &fixture.0, (320, 240), None, Codec::H264, false, Timing {
            start_deadline: None, timeout: Duration::from_secs(1), stall: STALL, wall_time: SystemTime::now,
            clock: Some(Clock::default()), low_space: Arc::default(),
        }, || Ok(()));
        assert_eq!(result.err().unwrap(),
            "Could not run FFmpeg. Install ffmpeg on PATH: No such file or directory");
    }

    #[test]
    fn draining_stderr_waits_only_until_the_limit_if_a_writer_stays_open() {
        let (mut reader, writer) = io::pipe().unwrap();
        let (release, released) = mpsc::channel::<()>();
        let writer = thread::spawn(move || {
            // Close the pipe even if a blocking read prevents the test from releasing it.
            let _ = released.recv_timeout(Duration::from_secs(3));
            drop(writer);
        });
        let limit = Duration::from_millis(50);
        let start = Instant::now();
        drain_stderr(&mut reader, limit, &mut Progress::default());
        let elapsed = start.elapsed();
        let read = reader.read(&mut [0]);
        drop(release);
        writer.join().unwrap();
        assert!(elapsed >= limit);
        assert!(elapsed < Duration::from_secs(2));
        assert_eq!(read.unwrap_err().kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn draining_stderr_keeps_pending_data_and_returns_at_eof() {
        let (mut reader, mut writer) = io::pipe().unwrap();
        writer.write_all(b"pending diagnostic").unwrap();
        drop(writer);
        let start = Instant::now();
        let mut progress = Progress::default();
        drain_stderr(&mut reader, TIMEOUT, &mut progress);
        assert_eq!(progress.failure("exit"), "exit: pending diagnostic");
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);
    }

    fn keeper_stand_in(script: &str) -> Child {
        Command::new("/bin/sh").args(["-c", script])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).process_group(0)
            .spawn().unwrap()
    }

    #[test]
    fn stop_keeper_returns_the_status_from_the_usr1_handler() {
        let mut keeper = keeper_stand_in("trap 'exit 37' USR1; printf 'ready\\n'; read -r _");
        let mut ready = String::new();
        BufReader::new(keeper.stdout.take().unwrap()).read_line(&mut ready).unwrap();
        assert_eq!(ready, "ready\n");
        // A long wait keeps a busy machine from turning this into the forced kill.
        assert_eq!(stop_keeper(&mut keeper, Duration::from_secs(5)).unwrap().code(), Some(37));
    }

    #[test]
    fn stop_keeper_kills_the_group_after_waiting_for_an_unresponsive_keeper() {
        use rustix::event::{poll, PollFd, PollFlags, Timespec};

        let mut keeper = keeper_stand_in(r#"
            trap '' USR1
            exec 3<&0
            (read -r _ <&3) &
            printf '%s\n' "$!"
            wait
        "#);
        // Hold stdin open so the background child can only exit when signaled.
        let _stdin = keeper.stdin.take().unwrap();
        let mut pid = String::new();
        BufReader::new(keeper.stdout.take().unwrap()).read_line(&mut pid).unwrap();
        let pid = process::Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
        let background = process::pidfd_open(pid, process::PidfdFlags::empty()).unwrap();

        let start = Instant::now();
        let status = stop_keeper(&mut keeper, KEEPER_KILL_WAIT).unwrap();
        assert!(start.elapsed() >= KEEPER_KILL_WAIT);
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        let mut fds = [PollFd::new(&background, PollFlags::IN)];
        assert_eq!(poll(&mut fds, Some(&Timespec { tv_sec: 3, tv_nsec: 0 })).unwrap(), 1);
        assert!(fds[0].revents().contains(PollFlags::IN));
    }

    // Stand-ins use the same pipes, descriptor, cancellation and supervisor as FFmpeg.
    struct Fixture(Arc<OutputClaim>);

    impl Fixture {
        fn new() -> Self {
            let path = temporary_directory("linux-recorder").join("out.mp4");
            Self(Arc::new(claim_output_file(Codec::H264, &path).unwrap()))
        }

        fn run(&self, script: &str) -> Result<ActiveCapture, String> {
            self.run_until_stall(Codec::H264, script, STALL)
        }

        fn run_until_stall(&self, codec: Codec, script: &str, stall: Duration) -> Result<ActiveCapture, String> {
            self.run_with_clock(codec, script, stall, SystemTime::now)
        }

        fn run_with_clock(
            &self,
            codec: Codec,
            script: &str,
            stall: Duration,
            wall_time: impl FnMut() -> SystemTime + Send + 'static,
        ) -> Result<ActiveCapture, String> {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]);
            start(
                command,
                &self.0,
                (320, 240),
                None,
                codec,
                true,
                Timing { start_deadline: None, timeout: Duration::from_millis(500), stall, wall_time, clock: None, low_space: Arc::default() },
                || Ok(()),
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(self.0.path.parent().unwrap()).unwrap();
        }
    }

    const UNTIL_STOP: &str = r#"
        printf video
        printf 'frame=1\n' >&2
        read -r action || :
        test "$action" = q && printf trailer
    "#;

    // Takes the stop request but exits only once the file in $1 exists.
    const WAIT_FOR_RELEASE: &str = r#"
        printf video
        printf 'frame=1\n' >&2
        read -r action || :
        retries=200
        while ! test -f "$1"; do
            retries=$((retries - 1))
            test "$retries" -gt 0 || exit 1
            sleep 0.01
        done
        test "$action" = q && printf trailer
    "#;

    #[test]
    fn gui_polls_show_processing_until_recovery_finishes_and_keep_collecting() {
        let fixture = Fixture::new();
        let recording = crate::recording::RecordingState::default();
        let (stop, release) = mpsc::channel();
        let capture = ActiveCapture {
            dimensions: (320, 240),
            stop,
            worker: thread::spawn(move || {
                let _ = release.recv();
                Err("Recovery failed".into())
            }),
            supervision_ended: Arc::new(AtomicBool::new(true)),
            output: Arc::clone(&fixture.0),
        };
        recording.lifecycle().session = Some(ActiveSession {
            input_log: None,
            capture,
            started_at: Instant::now(),
            minimized_on_start: Arc::default(),
            time_limit: None,
        });
        let mut polls = 0;
        for _ in 0..2 {
            assert!(recording.poll_gui_status(|_| polls += 1).finalizing);
        }
        assert_eq!(polls, 2);
        let reply = recording.poll_gui_status(|lifecycle| {
            let result = stop_session(lifecycle.session.take().unwrap());
            lifecycle.retain_completion(&result, StopCause::Manual);
        });
        assert!(!reply.finalizing);
        assert!(reply.snapshot.status.error.unwrap().contains("Recovery failed"));
    }

    #[test]
    fn a_recording_that_started_before_the_next_poll_blocks_the_region_picker() {
        let fixture = Fixture::new();
        let recording = crate::recording::RecordingState::default();
        let region = crate::region::RegionState::default();
        recording.lifecycle().session = Some(ActiveSession {
            input_log: None,
            capture: fixture.run(UNTIL_STOP).unwrap(),
            started_at: Instant::now(),
            minimized_on_start: Arc::default(),
            time_limit: None,
        });
        let refused = recording.begin_region_selection(&region).is_err();
        stop_session(recording.lifecycle().session.take().unwrap()).unwrap();
        assert!(refused);
        assert!(!region.is_selecting());
        let _selection = recording.begin_region_selection(&region).unwrap();
        assert!(region.is_selecting());
    }

    #[test]
    fn expired_cli_deadline_prevents_spawning_the_encoder() {
        let fixture = Fixture::new();
        let result = start(
            Command::new(fixture.0.path.with_extension("missing")),
            &fixture.0,
            (320, 240),
            None,
            Codec::H264,
            false,
            Timing { start_deadline: Some(Instant::now()), timeout: Duration::from_secs(1), stall: STALL, wall_time: SystemTime::now, clock: None, low_space: Arc::default() },
            || panic!("the capture must still be eligible before preparing the window"),
        );
        assert!(result
            .err()
            .unwrap()
            .contains("Timed out waiting for video"));
        assert!(fixture.0.path.exists());
    }

    #[test]
    fn closing_during_preparation_cancels_before_spawn_and_releases_the_name() {
        let fixture = Fixture::new();
        let clock = Clock::default();
        let state = crate::recording::RecordingState::default();
        let result = start(
            Command::new(fixture.0.path.with_extension("missing")),
            &fixture.0,
            (320, 240),
            None,
            Codec::H264,
            false,
            Timing {
                start_deadline: None, timeout: Duration::from_secs(1), stall: STALL,
                wall_time: SystemTime::now, clock: Some(clock.clone()), low_space: Arc::default(),
            },
            move || {
                state.begin_closing();
                state.prepare_capture(|| panic!("must not minimize while closing"))
            },
        );
        let error = start_error(&fixture.0, result.err().unwrap());
        assert_eq!(error, "Recording failed: Cannot start recording because the app is closing");
        assert!(clock.end.get().is_some());
        assert!(clock.origin.get().is_none());
        drop(claim_output_file(Codec::H264, &fixture.0.path).expect("immediate retry"));
    }

    #[test]
    fn capture_preparation_runs_before_spawning_the_encoder() {
        let fixture = Fixture::new();
        // Spawning fails if the working directory does not exist yet.
        let working_directory = fixture.0.path.with_extension("ready");
        let mut command = Command::new("/bin/sh");
        command.args(["-c", UNTIL_STOP]).current_dir(&working_directory);
        let capture = start(command, &fixture.0, (320, 240), None, Codec::H264, false, Timing {
            start_deadline: None, timeout: Duration::from_secs(1), stall: STALL, wall_time: SystemTime::now,
            clock: None, low_space: Arc::default(),
        }, move || {
            fs::create_dir(working_directory).unwrap();
            Ok(())
        }).unwrap();
        capture.finish().unwrap();
    }

    #[test]
    fn a_ready_frame_cannot_override_the_cli_deadline_after_spawn() {
        let fixture = Fixture::new();
        let mut command = Command::new("/bin/sh");
        // Write the output last so its presence also guarantees a queued progress line.
        command.args([
            "-c",
            r"printf 'frame=1\n' >&2; printf video; read -r action || :",
        ]);
        let mut child = spawn_ffmpeg(&mut command, &fixture.0).unwrap();
        let deadline = Instant::now();
        while !output_ready(&fixture.0).unwrap() && deadline.elapsed() < Duration::from_secs(3) {
            thread::sleep(POLL);
        }
        let (started, ready) = mpsc::channel();
        let (stop, stopping) = mpsc::channel();
        // Even a broken supervisor that accepts the frame should return promptly.
        stop.send(()).unwrap();
        let result = supervise(
            &mut child,
            &mut Progress::default(),
            &fixture.0,
            started,
            stopping,
            None,
            Timing { start_deadline: Some(deadline), timeout: Duration::from_secs(1), stall: STALL, wall_time: SystemTime::now, clock: None, low_space: Arc::default() },
        );
        let _ = child.kill();
        child.wait().unwrap();
        assert_eq!(fs::read(&fixture.0.path).unwrap(), b"video");
        assert!(result.unwrap_err().contains("Timed out waiting for video"));
        assert!(ready.try_recv().is_err());
    }

    #[test]
    fn stop_waits_for_the_trailer_and_rejects_a_replaced_output() {
        for replace in [false, true] {
            let fixture = Fixture::new();
            let capture = fixture.run(UNTIL_STOP).unwrap();
            let path = &fixture.0.path;
            assert_eq!(fs::read(path).unwrap(), b"video");
            if replace {
                let moved = path.with_extension("original");
                fs::rename(path, &moved).unwrap();
                fs::write(path, b"other").unwrap();
                assert!(capture.finish().unwrap_err().detail.contains("replaced"));
                assert_eq!(fs::read(path).unwrap(), b"other");
                assert_eq!(fs::read(moved).unwrap(), b"videotrailer");
            } else {
                assert_eq!(capture.finish().unwrap(), path.to_str().unwrap());
                assert_eq!(fs::read(path).unwrap(), b"videotrailer");
            }
        }
    }

    #[test]
    fn failures_preserve_partial_outputs_and_report_the_encoder_error() {
        let fixture = Fixture::new();
        let error = fixture
            .run("printf partial; printf 'missing codec' >&2; exit 1")
            .err()
            .unwrap();
        assert!(error.contains("missing codec"));
        assert!(error.contains(" or turn off system audio (--audio off): "));
        assert_eq!(fs::read(&fixture.0.path).unwrap(), b"partial");

        let fixture = Fixture::new();
        let capture = fixture
            .run(&format!("{UNTIL_STOP}\nprintf 'trailer error' >&2; exit 2"))
            .unwrap();
        assert_eq!(time_limit_stop(&capture).0, StopCause::TimeLimit);
        let error = recording_error(&fixture.0, capture.finish().unwrap_err());
        assert!(error.contains("trailer error"));
        assert!(error.ends_with(fixture.0.path.to_str().unwrap()));
        fs::rename(&fixture.0.path, fixture.0.path.with_extension("partial")).unwrap();
        for saved in [false, true] {
            let error = recording_error(&fixture.0, Failure { detail: "failed".into(), saved });
            assert_eq!(error, "Recording failed: failed");
        }
    }

    // Never sends a stop request. A script that traps TERM waits for a background
    // sleep, because a shell handles a signal only after its foreground child.
    fn ends_by_itself(fixture: &Fixture, codec: Codec, script: &str) -> String {
        failure(fixture, fixture.run_until_stall(codec, script, Duration::from_millis(500)).unwrap())
    }

    fn failure(fixture: &Fixture, capture: ActiveCapture) -> String {
        let started = Instant::now();
        while !capture.is_finished() {
            assert!(started.elapsed() < Duration::from_secs(6), "the recording went on without frames");
            thread::sleep(POLL);
        }
        recording_error(&fixture.0, capture.finish().unwrap_err())
    }

    #[test]
    fn a_recording_without_new_frames_ends_and_keeps_the_finished_file() {
        let fixture = Fixture::new();
        let path = fixture.0.path.display();
        let error = ends_by_itself(&fixture, Codec::H264, r"
            trap 'printf \\000\\000\\000\\011moovX; exit 255' TERM
            printf '\000\000\000\010ftyp\000\000\000\011mdatX'; printf 'frame=1\n' >&2
            while :; do sleep 0.05 & wait; done");
        assert!(error.contains("FFmpeg stopped adding video frames"), "{error}");
        assert!(error.ends_with(&format!(" / Video saved: {path}")), "{error}");
        assert_eq!(fs::read(&fixture.0.path).unwrap(), b"\0\0\0\x08ftyp\0\0\0\x09mdatX\0\0\0\x09moovX");
    }

    #[test]
    fn the_file_decides_whether_a_failed_recording_is_saved() {
        const MOOV: &str = "printf '\\000\\000\\000\\011moovX'";
        for (codec, end, saved) in [
            (Codec::H264, "exit 255".into(), false),
            (Codec::Hevc, "exit 1".into(), false),
            (Codec::H264, format!("{MOOV}; exit 1"), true),
            (Codec::Hevc, format!("{MOOV}; kill -9 $$"), true),
            (Codec::Lossless, "exit 1".into(), false),
            (Codec::Lossless, "kill -9 $$".into(), false),
        ] {
            // The encoder fails by itself, or only once it is asked to finish.
            for script in [format!("sleep 0.2; {end}"), format!("trap \"{end}\" TERM; while :; do sleep 0.05 & wait; done")] {
                let fixture = Fixture::new();
                let error = ends_by_itself(&fixture, codec,
                    &format!("printf '\\000\\000\\000\\010ftyp\\000\\000\\000\\011mdatX'; printf 'frame=1\\n' >&2; {script}"));
                assert_eq!(error.contains("Video saved"), saved, "{codec:?} {script}: {error}");
                assert_eq!(error.contains("Output reserved"), !saved, "{codec:?} {script}: {error}");
            }
        }
    }

    #[test]
    fn lossless_recovery_requires_a_decodable_frame_even_after_exit_zero() {
        use std::os::unix::process::ExitStatusExt;

        // Stand in for FFmpeg's Matroska decoder. It must see the beginning
        // of the original file and require video output, even without audio.
        let decoder = r#"
            test "$*" = '-v error -nostdin -threads:v 1 -f matroska -i fd: -map 0:v:0 -frames:v 1 -abort_on empty_output_stream -f null -' &&
            read -r format && test "$format" = matroska &&
            read -r frame && test "$frame" = video
        "#;
        for (content, decodable) in [("", false), ("matroska\n", false), ("matroska\nvideo\n", true)] {
            for raw in [0, 1 << 8, libc::SIGKILL] {
                let fixture = Fixture::new();
                let mut file = &fixture.0.file;
                file.write_all(content.as_bytes()).unwrap();
                let mut command = Command::new("/bin/sh");
                command.args(["-c", decoder, "ffmpeg"]);
                let saved = lossless_saved(Ok(ExitStatus::from_raw(raw)), file, command).unwrap();
                assert_eq!(saved, decodable && raw != libc::SIGKILL, "{content:?} {raw}");
                assert_eq!(fs::read(&fixture.0.path).unwrap(), content.as_bytes());
            }
        }
    }

    #[test]
    fn a_clean_stop_or_signal_does_not_rewind_the_lossless_output() {
        for end in ["exit 0", "kill -9 $$"] {
            let fixture = Fixture::new();
            let mut file = &fixture.0.file;
            file.write_all_at(b"video", 0).unwrap();
            // A recovery probe would move the shared offset back into the file.
            file.seek(io::SeekFrom::Start(1024)).unwrap();
            let script = format!(r"printf 'frame=1\n' >&2; read -r action || :; {end}");
            let capture = fixture.run_until_stall(Codec::Lossless, &script, STALL).unwrap();
            assert_eq!(capture.finish().is_ok(), end == "exit 0");
            assert_eq!(file.stream_position().unwrap(), 1024);
        }
    }

    #[test]
    fn a_hung_recovery_probe_is_killed_and_reaped() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exec /bin/sleep 10"]).stdin(Stdio::null()).stdout(Stdio::null());
        let child = spawn_probe(&mut command).unwrap();
        let pid = process::Pid::from_child(&child);
        let group = process::getpgid(Some(pid));
        let start = Instant::now();
        assert!(!probe_succeeded(child, POLL));
        assert!(start.elapsed() < Duration::from_secs(3));
        assert_eq!(group.unwrap(), pid);
        assert!(matches!(
            process::waitpid(Some(pid), process::WaitOptions::NOHANG),
            Err(rustix::io::Errno::CHILD)
        ));
    }

    #[test]
    fn only_a_complete_moov_and_media_data_count_as_saved() {
        let fixture = Fixture::new();
        let file = &fixture.0.file;
        let boxed = |size: u32, kind: &[u8; 4], body: &[u8]| [&size.to_be_bytes(), &kind[..], body].concat();
        let start = [boxed(16, b"ftyp", &[7; 8]), boxed(8, b"free", b"")].concat();
        let large = |size: u64| boxed(1, b"mdat", &[&size.to_be_bytes()[..], &[7; 5]].concat());
        let moov = boxed(20, b"moov", &[7; 12]);
        let moof = boxed(16, b"moof", &[7; 8]);
        let mdat = boxed(13, b"mdat", &[7; 5]);
        for (name, rest, complete) in [
            ("complete", [mdat.clone(), moov.clone()].concat(), true),
            ("moov alone", moov.clone(), false),
            ("padding after moov", [moov.clone(), boxed(8, b"free", b"")].concat(), false),
            ("empty moov", [mdat.clone(), boxed(8, b"moov", b"")].concat(), false),
            ("empty mdat", [moov.clone(), boxed(8, b"mdat", b"")].concat(), false),
            ("index first", [moov.clone(), mdat.clone()].concat(), true),
            ("64-bit mdat", [large(21), moov.clone()].concat(), true),
            ("empty 64-bit mdat", [moov.clone(), large(16)[..16].to_vec()].concat(), false),
            ("truncated 64-bit size", [moov.clone(), large(21)[..15].to_vec()].concat(), false),
            ("64-bit mdat cut off", large(u64::MAX), false),
            ("64-bit size below its header", [large(15), moov.clone()].concat(), false),
            ("cut off in moov", [mdat.clone(), moov[..19].to_vec()].concat(), false),
            ("moov without its size", [mdat.clone(), boxed(0, b"moov", &[7; 12])].concat(), false),
            ("without moov", mdat.clone(), false),
            ("recoverable, cut off in the first second", [moov.clone(), boxed(99, b"mdat", &[7; 5])].concat(), false),
            ("first fragment header only", [moov.clone(), moof.clone()].concat(), false),
            ("first fragment cut off", [moov.clone(), moof.clone(), mdat[..12].to_vec()].concat(), false),
            ("recoverable, cut off later", [moov.clone(), moof, mdat, boxed(99, b"moof", b"")].concat(), true),
            ("mdat still open", [boxed(0, b"mdat", b""), moov.clone()].concat(), false),
            ("cut off in mdat", boxed(99, b"mdat", &moov), false),
            ("size below the header", [boxed(7, b"mdat", b""), moov.clone()].concat(), false),
            ("cut off in a header", moov[..7].to_vec(), false),
        ] {
            file.set_len(0).unwrap();
            file.write_all_at(&[start.clone(), rest].concat(), 0).unwrap();
            assert_eq!(has_index_and_media(file).unwrap(), complete, "{name}");
        }
        file.set_len(0).unwrap();
        assert!(!has_index_and_media(file).unwrap());
    }

    #[test]
    fn an_encoder_that_ignores_sigterm_is_killed_and_reaped() {
        let fixture = Fixture::new();
        let capture = fixture.run_until_stall(Codec::H264, r#"
            trap '' TERM
            printf '%s' "$$"; printf 'frame=1\n' >&2
            while :; do sleep 0.05; done"#, Duration::from_millis(500)).unwrap();
        // The limit expires while conclude() is still waiting on the failed encoder.
        let deadline = Instant::now() + Duration::from_secs(6);
        while !capture.supervision_ended() && !capture.is_finished() {
            assert!(Instant::now() < deadline);
            thread::sleep(POLL);
        }
        let cause = time_limit_stop(&capture).0;
        let error = failure(&fixture, capture);
        assert_eq!(cause, StopCause::Manual);
        assert!(error.contains("Output reserved"), "{error}");
        let pid = fs::read_to_string(&fixture.0.path).unwrap().parse().unwrap();
        assert!(matches!(
            process::waitpid(process::Pid::from_raw(pid), process::WaitOptions::NOHANG),
            Err(rustix::io::Errno::CHILD)
        ));
    }

    #[test]
    fn repeated_reports_of_one_frame_end_a_recording_even_if_audio_grows_the_file() {
        let fixture = Fixture::new();
        let error = ends_by_itself(&fixture, Codec::H264, r"
            while :; do printf audio; printf 'frame=1\n' >&2; sleep 0.05; done");
        assert!(error.contains("FFmpeg stopped adding video frames"), "{error}");
    }

    #[test]
    fn only_a_clock_step_from_the_limit_up_is_a_jump() {
        let start = UNIX_EPOCH;
        for (seconds, jumped) in [(0, false), (29, false), (30, true), (3600, true)] {
            let later = start + Duration::from_secs(seconds);
            assert_eq!(clock_jumped(start, later), jumped, "{seconds}");
            assert_eq!(clock_jumped(later, start), jumped, "-{seconds}");
        }
    }

    #[test]
    fn a_jump_during_startup_refuses_start_and_reports_partial_output() {
        let earlier = UNIX_EPOCH;
        let later = earlier + Duration::from_secs(31);
        for (before, after) in [(earlier, later), (later, earlier)] {
            for (script, with_frame) in [
                ("read -r _", false),
                (r"printf 'frame=1\n' >&2; printf video; read -r _", true),
            ] {
                let fixture = Fixture::new();
                let output = Arc::clone(&fixture.0);
                let mut baseline = Some(before);
                let result = fixture.run_with_clock(Codec::H264, script, STALL, move || {
                    let Some(before) = baseline.take() else {
                        return after;
                    };
                    if with_frame {
                        // The shell writes the output after its progress line, so both are ready
                        // on the same poll that observes the jump.
                        let deadline = Instant::now() + Duration::from_secs(3);
                        while !output_ready(&output).unwrap() {
                            assert!(
                                Instant::now() < deadline,
                                "the encoder did not write its first frame"
                            );
                            thread::sleep(POLL);
                        }
                    }
                    before
                });
                let detail = result.err().expect("the jump must prevent the start acknowledgement");
                assert_eq!(detail, CLOCK_JUMPED);
                let error = start_error(&fixture.0, detail);
                let path = &fixture.0.path;
                if with_frame {
                    assert_eq!(
                        error,
                        format!(
                            "Recording failed: {CLOCK_JUMPED} / Output reserved. Check the file and retry with another name: {}",
                            path.display()
                        )
                    );
                    assert_eq!(fs::read(path).unwrap(), b"video");
                } else {
                    assert_eq!(error, format!("Recording failed: {CLOCK_JUMPED}"));
                    assert!(!path.exists());
                }
            }
        }
    }

    #[test]
    fn a_jump_while_waiting_for_the_trailer_does_not_interrupt_stop() {
        let fixture = Fixture::new();
        let clock = Clock::default();
        let end = Arc::clone(&clock.end);
        let release = fixture.0.path.with_extension("release");
        let mut command = Command::new("/bin/sh");
        command.args(["-c", WAIT_FOR_RELEASE, "sh"]).arg(&release);
        let mut jumped = false;
        let capture = start(command, &fixture.0, (320, 240), None, Codec::H264, false, Timing {
            start_deadline: None, timeout: Duration::from_secs(1), stall: STALL, clock: Some(clock),
            low_space: Arc::default(),
            wall_time: move || {
                // Closing stdin stops the input clock. Let the encoder exit only
                // after the supervisor has seen the jump while it is still alive.
                if end.get().is_none() {
                    return UNIX_EPOCH;
                }
                if jumped {
                    fs::write(&release, []).unwrap();
                }
                jumped = true;
                UNIX_EPOCH + JUMP
            },
        }, || Ok(())).unwrap();
        capture.finish().unwrap();
        assert_eq!(fs::read(&fixture.0.path).unwrap(), b"videotrailer");
    }

    #[test]
    fn a_target_lost_while_waiting_for_the_trailer_does_not_fail_the_recording() {
        let fixture = Fixture::new();
        let clock = Clock::default();
        let end = Arc::clone(&clock.end);
        let release = fixture.0.path.with_extension("release");
        let mut command = Command::new("/bin/sh");
        command.args(["-c", WAIT_FOR_RELEASE, "sh"]).arg(&release);
        let (watch, peer) = x11::tests::window_watch();
        let mut peer = Some(peer);
        let capture = start(command, &fixture.0, (320, 240), Some(watch), Codec::H264, false, Timing {
            start_deadline: None, timeout: Duration::from_secs(1), stall: STALL, clock: Some(clock),
            low_space: Arc::default(),
            wall_time: move || {
                // Lose the target after the stop request. Let the encoder exit
                // only on the next poll, so one poll sees the loss before the exit.
                if end.get().is_some() && peer.take().is_none() {
                    fs::write(&release, []).unwrap();
                }
                UNIX_EPOCH
            },
        }, || Ok(())).unwrap();
        capture.finish().unwrap();
        assert_eq!(fs::read(&fixture.0.path).unwrap(), b"videotrailer");
    }

    #[test]
    fn a_window_that_closes_before_ffmpeg_reads_the_stop_request_does_not_fail_the_recording() {
        const LOST: &str = "Failed to query xcb pointer";
        const TRAILER: &str = r"printf '\000\000\000\011moovX'";
        for (name, after_stop, window_closed, message, trailer, fails, assert_saved) in [
            ("pointer", true, true, LOST, TRAILER, false, false),
            ("geometry", true, true, "Failed to get xcb geometry", TRAILER, false, false),
            ("without a cursor", true, true, "Failed to translate xcb geometry", TRAILER, false, false),
            ("image", true, true, "Cannot get the image data event_error: response_type:0 error_code:9 ", TRAILER, false, false),
            ("minimized", true, false, "Cannot get the image data event_error: response_type:0 error_code:8 ", TRAILER, false, false),
            ("no stop request", false, true, LOST, TRAILER, true, false),
            ("target and write failure", false, true, "Error writing trailer: File too large", TRAILER, true, true),
            ("window still there", true, false, LOST, TRAILER, true, false),
            ("other error", true, true, "malloc failed", TRAILER, true, false),
            ("no trailer", true, true, LOST, ":", true, false),
            ("trailer write failed", true, true, "Failed to query xcb pointer\n\
                [out#0/mp4 @ 0x6f] [error] Error writing trailer: File too large", TRAILER, true, true),
            ("file close failed", true, true, "Failed to query xcb pointer\n\
                [out#0/mp4 @ 0x6f] [error] Error closing file: File too large", TRAILER, true, true),
        ] {
            let fixture = Fixture::new();
            let clock = Clock::default();
            let end = Arc::clone(&clock.end);
            let release = fixture.0.path.with_extension("release");
            let mut command = Command::new("/bin/sh");
            // Never reads the stop request.
            command.args(["-c", &format!(
                r"printf '\000\000\000\010ftyp\000\000\000\011mdatX'; printf 'frame=1\n' >&2
                while ! test -f $1; do sleep 0.01; done
                printf '[in#0 @ 0x5f] [error] {message}\n' >&2; {trailer}; exit 187"
            ), "sh"]).arg(&release);
            let (watch, peer) = x11::tests::window_watch();
            // Not dropped with the clock, because the supervisor looks at the window after that.
            let window = peer.try_clone().unwrap();
            let ready = Arc::new(AtomicBool::new(false));
            let started = Arc::clone(&ready);
            let capture = start(command, &fixture.0, (320, 240), Some(watch), Codec::H264, false, Timing {
                start_deadline: None, timeout: Duration::from_secs(1), stall: STALL, clock: Some(clock),
                low_space: Arc::default(),
                wall_time: move || {
                    if end.get().is_some() || !after_stop && started.load(Ordering::Acquire) {
                        // One poll finds both the end of FFmpeg and the closed window.
                        fs::write(&release, []).unwrap();
                        thread::sleep(Duration::from_millis(100));
                        if window_closed {
                            // A drop has no effect while another test forks a process.
                            window.shutdown(std::net::Shutdown::Both).unwrap();
                        }
                    }
                    UNIX_EPOCH
                },
            }, || Ok(())).unwrap();
            ready.store(true, Ordering::Release);
            while !after_stop && !capture.supervision_ended.load(Ordering::Acquire) {
                thread::sleep(POLL);
            }
            let result = capture.finish();
            assert_eq!(result.is_err(), fails, "{name}: {result:?}");
            if assert_saved {
                let failure = result.unwrap_err();
                assert!(failure.saved, "{name}");
                assert_eq!(failure.detail.matches("File too large").count(), 1, "{name}: {failure:?}");
                if !after_stop {
                    assert!(failure.detail.contains(x11::WINDOW_UNAVAILABLE));
                }
            }
            drop(peer);
        }
    }

    #[test]
    fn a_target_lost_before_a_stop_request_fails_the_recording() {
        let fixture = Fixture::new();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", UNTIL_STOP]);
        let (watch, peer) = x11::tests::window_watch();
        let capture = start(command, &fixture.0, (320, 240), Some(watch), Codec::H264, false, Timing {
            start_deadline: None, timeout: Duration::from_millis(500), stall: STALL, clock: None,
            low_space: Arc::default(), wall_time: SystemTime::now,
        }, || Ok(())).unwrap();
        drop(peer);
        let error = failure(&fixture, capture);
        assert!(error.contains(x11::WINDOW_UNAVAILABLE), "{error}");
    }

    #[test]
    fn recovery_preserves_a_final_write_error_without_a_newline() {
        let fixture = Fixture::new();
        let jumped = Arc::new(AtomicBool::new(false));
        let changed = Arc::clone(&jumped);
        let capture = fixture.run_with_clock(Codec::H264, r#"
            trap 'printf "[error] Error closing file: File too large" >&2; exit 255' TERM
            printf video; printf 'frame=1\n' >&2
            while :; do sleep 0.05 & wait; done"#, STALL, move || {
                UNIX_EPOCH + Duration::from_secs(if changed.load(Ordering::Acquire) { 31 } else { 0 })
            }).unwrap();
        jumped.store(true, Ordering::Release);
        let error = failure(&fixture, capture);
        assert!(error.contains(CLOCK_JUMPED), "{error}");
        assert_eq!(error.matches("Error closing file: File too large").count(), 1, "{error}");
        assert!(error.contains("Output reserved"), "{error}");
    }

    #[test]
    fn a_jump_ends_the_recording_and_keeps_the_finished_file() {
        let fixture = Fixture::new();
        let jumped = Arc::new(AtomicBool::new(false));
        let changed = Arc::clone(&jumped);
        let capture = fixture.run_with_clock(Codec::H264, r"
            trap 'printf \\000\\000\\000\\011moovX; exit 255' TERM
            printf '\000\000\000\010ftyp\000\000\000\011mdatX'; printf 'frame=1\n' >&2
            while :; do sleep 0.05 & wait; done", STALL, move || {
                if changed.load(Ordering::Acquire) {
                    UNIX_EPOCH + Duration::from_secs(31)
                } else {
                    UNIX_EPOCH
                }
            }).unwrap();
        jumped.store(true, Ordering::Release);
        assert_eq!(
            failure(&fixture, capture),
            format!("Recording failed: {CLOCK_JUMPED} / Video saved: {}", fixture.0.path.display())
        );
    }

    #[test]
    fn ctrl_c_in_a_terminal_does_not_reach_ffmpeg() {
        let fixture = Fixture::new();
        let mut command = Command::new("/bin/sh");
        let mut child = spawn_ffmpeg(command.args(["-c", "read -r _"]), &fixture.0).unwrap();
        let pid = process::Pid::from_child(&child);
        let group = process::getpgid(Some(pid));
        drop(child.stdin.take());
        child.wait().unwrap();
        assert_eq!(group.unwrap(), pid);
    }

    #[test]
    fn a_nearly_full_drive_ends_a_recording_but_refuses_no_start() {
        let fixture = Fixture::new();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", r"
            trap 'printf \\000\\000\\000\\011moovX; exit 255' TERM
            printf '\000\000\000\010ftyp\000\000\000\011mdatX'; printf 'frame=1\n' >&2
            while :; do sleep 0.05 & wait; done"]);
        let capture = start(command, &fixture.0, (320, 240), None, Codec::H264, true, Timing {
            start_deadline: None, timeout: Duration::from_millis(500), stall: STALL, wall_time: SystemTime::now, clock: None,
            low_space: Arc::new(AtomicBool::new(true)),
        }, || Ok(())).unwrap();
        assert_eq!(
            failure(&fixture, capture),
            format!(
                "Recording failed: The drive for the recording is almost full / Video saved: {}",
                fixture.0.path.display()
            )
        );
    }

    #[test]
    fn a_window_off_the_screen_is_named_without_the_x11_error() {
        const REPLY: &str = "Cannot get the image data event_error: response_type:0 error_code:";
        for (option, code, named) in [("-window_id", 8, true), ("-window_id", 9, false), ("-grab_x", 8, false)] {
            let fixture = Fixture::new();
            let mut command = Command::new("/bin/sh");
            command.args(["-c", &format!(
                r"printf video; printf 'frame=1\n' >&2; sleep 0.2
                printf '[x11grab @ 0x5f] {REPLY}{code} sequence:355 resource_id:1 minor_code:4 major_code:130.\n' >&2
                exit 243"
            ), option]);
            let capture = start(command, &fixture.0, (320, 240), None, Codec::Lossless, false, Timing {
                start_deadline: None, timeout: Duration::from_millis(500), stall: STALL, wall_time: SystemTime::now, clock: None,
                low_space: Arc::default(),
            }, || Ok(())).unwrap();
            let error = failure(&fixture, capture);
            let reserved = format!(" / Output reserved. Check the file and retry with another name: {}", fixture.0.path.display());
            if named {
                assert_eq!(error, format!("Recording failed: The window was moved off the screen, minimized, hidden or made smaller{reserved}"));
            } else {
                assert!(error.contains(&format!("{REPLY}{code}")) && error.ends_with(&reserved), "{error}");
            }
        }
    }

    #[test]
    fn a_failed_start_releases_only_its_own_empty_file() {
        let fail = |fixture: &Fixture, script: &str| {
            start_error(&fixture.0, fixture.run(script).err().unwrap())
        };
        let fixture = Fixture::new();
        let path = &fixture.0.path;
        let error = fail(&fixture, "printf 'missing codec' >&2; exit 1");
        assert!(error.starts_with("Recording failed: ") && error.ends_with("missing codec"), "{error}");
        assert!(!path.exists());

        let fixture = Fixture::new();
        let path = &fixture.0.path;
        let error = fail(&fixture, "printf partial; exit 1");
        assert!(error.ends_with(&format!("Output reserved. Check the file and retry with another name: {}", path.display())), "{error}");
        assert_eq!(fs::read(path).unwrap(), b"partial");

        let fixture = Fixture::new();
        let path = &fixture.0.path;
        fs::rename(path, path.with_extension("original")).unwrap();
        fs::write(path, b"").unwrap();
        fail(&fixture, "exit 1");
        assert!(path.exists(), "an empty file of someone else was deleted");
    }

    #[test]
    fn a_file_put_in_place_of_the_empty_output_at_the_last_moment_is_kept() {
        for content in ["", "video of someone else"] {
            let fixture = Fixture::new();
            let path = &fixture.0.path;
            fs::remove_file(path).unwrap();
            fs::write(path, content).unwrap();
            let other = fs::metadata(path).unwrap().ino();
            remove_empty(&fixture.0).unwrap();
            assert_eq!(fs::metadata(path).unwrap().ino(), other);
            assert_eq!(fs::read_to_string(path).unwrap(), content);
            assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        }

        // The file system refuses the first move, here because the private name is taken.
        let fixture = Fixture::new();
        let path = &fixture.0.path;
        let private = path.with_file_name(format!(".pxlspool-{}.tmp", std::process::id()));
        fs::write(&private, "taken").unwrap();
        assert!(remove_empty(&fixture.0).is_err());
        assert!(path.exists());
        assert_eq!(fs::read_to_string(&private).unwrap(), "taken");
    }

    #[test]
    fn slow_frames_do_not_end_a_recording() {
        let fixture = Fixture::new();
        let capture = fixture.run_until_stall(Codec::H264, r"
            i=1; printf video; printf 'frame=1\n' >&2
            while :; do i=$((i+1)); printf 'frame=%s\n' $i >&2; sleep 0.2; done", Duration::from_secs(1)).unwrap();
        thread::sleep(Duration::from_millis(2500));
        assert!(!capture.is_finished());
        let _ = capture.finish();
    }

    #[test]
    fn failed_activation_and_stalled_stop_terminate_and_reap_the_child() {
        for activate in [false, true] {
            let fixture = Fixture::new();
            let script = format!(
                r#"printf '%s' "$$"; printf 'frame={}\n' >&2; exec /bin/sleep 30"#,
                u8::from(activate)
            );
            let result = fixture.run(&script);
            if activate {
                assert!(result
                    .unwrap()
                    .finish()
                    .unwrap_err()
                    .detail
                    .contains("Timed out stopping"));
            } else {
                assert!(result
                    .err()
                    .unwrap()
                    .contains("Timed out waiting for video"));
            }
            let pid = fs::read_to_string(&fixture.0.path)
                .unwrap()
                .parse()
                .unwrap();
            let pid = process::Pid::from_raw(pid).unwrap();
            assert!(matches!(
                process::waitpid(Some(pid), process::WaitOptions::NOHANG),
                Err(rustix::io::Errno::CHILD)
            ));
        }

        let fixture = Fixture::new();
        assert!(fixture
            .run("printf 'frame=1\\n' >&2; exec /bin/sleep 30")
            .is_err());
        assert_eq!(fs::metadata(&fixture.0.path).unwrap().len(), 0);
    }
}
