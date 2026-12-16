use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::process;

use super::{claim_output, ActiveSession, AppSettings, Codec, OutputClaim, StartTarget};
use crate::x11::{self, Source, TargetWatch};

const TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(20);
const ERROR_LIMIT: usize = 4096;

pub(super) struct ActiveCapture {
    pub(super) dimensions: (u32, u32),
    stop: mpsc::Sender<()>,
    worker: JoinHandle<Result<(), String>>,
    output: Arc<OutputClaim>,
}

impl ActiveCapture {
    pub(super) fn is_finished(&self) -> bool {
        self.worker.is_finished()
    }

    fn finish(self) -> Result<String, String> {
        drop(self.stop);
        self.worker
            .join()
            .map_err(|_| "The capture thread exited with an error: FFmpeg worker panicked")??;
        if !output_ready(&self.output)? {
            return Err(invalid_output(&self.output));
        }
        Ok(self.output.path.to_string_lossy().into_owned())
    }
}

pub(super) fn launch(
    target: StartTarget,
    settings: &AppSettings,
    output: Option<&Path>,
    limit: Option<Duration>,
) -> Result<ActiveSession, String> {
    let source = x11::resolve(match &target {
        StartTarget::Selected(target) => Some(target),
        StartTarget::PrimaryMonitor => None,
    })?;
    let command = ffmpeg_command(&source, settings);
    let output = Arc::new(claim_output(settings, output)?);
    let started_at = Instant::now();
    let capture = start(
        command,
        &output,
        (source.width, source.height),
        source.watch,
        settings.with_audio,
        limit.map(|duration| started_at + duration.min(TIMEOUT)),
        TIMEOUT,
    )
        .map_err(|error| {
            // Linux cannot atomically check an inode and unlink only that inode.
            // Even an empty failed reservation stays in place so a replacement is always safe.
            let path = output.path.display();
            format!("Recording failed: {error} / Output reserved. Check the file and retry with another name: {path}")
        })?;
    Ok(ActiveSession {
        capture,
        started_at,
        minimized_on_start: false,
        time_limit: None,
    })
}

pub(super) fn stop_session(session: ActiveSession) -> Result<String, String> {
    drop(session.time_limit);
    session
        .capture
        .finish()
        .map_err(|error| format!("Recording failed: {error}"))
}

fn ffmpeg_command(source: &Source, settings: &AppSettings) -> Command {
    let mut command = Command::new("ffmpeg");
    command
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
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
    command.args(["-map", "0:v:0", "-fps_mode", "cfr"]);
    if settings.with_audio {
        // Fill initial silence and gaps in the playback clock at the sample rate.
        command.args(["-map", "1:a:0", "-af", "aresample=async=1:first_pts=0"]);
        if settings.codec == Codec::Lossless {
            command.args(["-c:a", "flac"]);
        } else {
            command.args(["-c:a", "aac", "-b:a", "192k"]);
        }
    }
    match settings.codec {
        Codec::Lossless => {
            command.args(["-c:v", "utvideo", "-pix_fmt", "gbrp", "-f", "matroska"]);
        }
        Codec::H264 | Codec::Hevc => {
            let encoder = if settings.codec == Codec::H264 {
                "libx264"
            } else {
                "libx265"
            };
            // Pad odd client extents inside the encoder. Never enlarge the X11 capture.
            // Request yuv420p directly from scale so it applies the BT.709 conversion.
            command
                .args([
                    "-vf",
                    "pad=ceil(iw/2)*2:ceil(ih/2)*2,scale=out_color_matrix=bt709:out_range=tv,format=yuv420p",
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
                .arg(settings.codec.bitrate(settings.preset).to_string())
                .args(["-f", "mp4"]);
        }
    }
    // FFmpeg's fd protocol preserves seekability for MP4 trailer updates.
    command.args(["-flush_packets", "1", "fd:"]);
    command
}

fn start(
    mut command: Command,
    output: &Arc<OutputClaim>,
    dimensions: (u32, u32),
    watch: Option<TargetWatch>,
    with_audio: bool,
    start_deadline: Option<Instant>,
    timeout: Duration,
) -> Result<ActiveCapture, String> {
    let (started, ready) = mpsc::channel();
    let (stop, stopping) = mpsc::channel();
    let claim = Arc::clone(output);
    let worker = thread::Builder::new()
        .name("pxlspool-ffmpeg".into())
        .spawn(move || {
            if let Some(watch) = &watch {
                watch.check()?;
            }
            if start_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(ffmpeg_error("Timed out waiting for video", with_audio));
            }
            let mut child = spawn_ffmpeg(&mut command, &claim)?;
            let result = supervise(
                &mut child,
                &claim,
                started,
                stopping,
                watch.as_ref(),
                start_deadline,
                timeout,
            );
            if let Err(detail) = result {
                // Also covers pipe failures, an abandoned start and both deadlines.
                let _ = child.kill();
                let _ = child.wait();
                if matches!(
                    detail.as_str(),
                    x11::WINDOW_UNAVAILABLE | x11::MONITOR_UNAVAILABLE
                ) {
                    return Err(detail);
                }
                return Err(ffmpeg_error(&detail, with_audio));
            }
            Ok(())
        })
        .map_err(|error| format!("The capture thread exited with an error: {error}"))?;
    let capture = ActiveCapture {
        dimensions,
        stop,
        worker,
        output: Arc::clone(output),
    };
    if ready.recv().is_err() {
        // The worker closed the channel before activation. Retrieve its actual error.
        capture.finish()?;
        return Err("Failed to record: Could not receive any frames".into());
    }
    Ok(capture)
}

fn spawn_ffmpeg(command: &mut Command, output: &OutputClaim) -> Result<Child, String> {
    let stdout = output
        .file
        .try_clone()
        .map_err(|error| format!("Could not create the output file: {error}"))?;
    command
        .stdout(stdout)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped());
    let parent = process::getpid();
    // PR_SET_PDEATHSIG tracks the spawning thread. Keep this worker alive through wait().
    // SAFETY: after fork the closure uses only Linux syscalls and allocation-free errors.
    unsafe {
        command.pre_exec(move || {
            process::set_parent_process_death_signal(Some(process::Signal::KILL))?;
            if process::getppid() != Some(parent) {
                return Err(io::Error::from_raw_os_error(libc::ECHILD));
            }
            Ok(())
        });
    }
    command
        .spawn()
        .map_err(|detail| format!("Could not run FFmpeg. Install ffmpeg on PATH: {detail}"))
}

fn ffmpeg_error(detail: &str, with_audio: bool) -> String {
    if with_audio {
        format!("FFmpeg failed. Check X11 capture, fd output and the selected codec. For audio, check the PulseAudio playback monitor or use --audio off: {detail}")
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

fn supervise(
    child: &mut Child,
    output: &OutputClaim,
    started: mpsc::Sender<()>,
    stop: mpsc::Receiver<()>,
    watch: Option<&TargetWatch>,
    start_deadline: Option<Instant>,
    timeout: Duration,
) -> Result<(), String> {
    let mut stderr = child.stderr.take().ok_or("Could not open ffmpeg stderr")?;
    rustix::io::ioctl_fionbio(&stderr, true).map_err(|error| error.to_string())?;
    let mut progress = Progress::default();
    let mut starting = true;
    // A CLI recording's clock already runs while FFmpeg starts. The normal
    // time-limit worker can only take over once we acknowledge the first frame.
    let mut deadline = start_deadline.unwrap_or_else(|| Instant::now() + timeout);
    loop {
        let exited = child.try_wait().map_err(|error| error.to_string())?;
        progress
            .drain(&mut stderr)
            .map_err(|error| error.to_string())?;
        // Check before acknowledging startup or even a clean encoder exit.
        // The XID or root coordinates may already belong to a different target.
        if let Some(watch) = watch {
            watch.check()?;
        }
        if let Some(status) = exited {
            if !starting && status.success() {
                return Ok(());
            }
            return Err(progress.failure(&status.to_string()));
        }
        if starting {
            let ready = progress.frame && output_ready(output)?;
            if Instant::now() >= deadline {
                return Err(progress.failure("Timed out waiting for video"));
            }
            if ready {
                started
                    .send(())
                    .map_err(|_| "Recording start was cancelled")?;
                starting = false;
            }
        }
        if child.stdin.is_none() {
            if Instant::now() >= deadline {
                return Err(progress.failure("Timed out stopping FFmpeg"));
            }
            thread::sleep(POLL);
        } else if !matches!(
            stop.recv_timeout(POLL),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            let mut stdin = child.stdin.take().ok_or("Could not open ffmpeg stdin")?;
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

#[derive(Default)]
struct Progress {
    frame: bool,
    pending: Vec<u8>,
    errors: Vec<u8>,
}

impl Progress {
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
                    self.frame |= count.trim().parse::<u64>().is_ok_and(|n| n > 0);
                }
                Some((key, _))
                    if key
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') => {}
                _ => {
                    self.errors.extend_from_slice(&self.pending);
                    self.errors
                        .drain(..self.errors.len().saturating_sub(ERROR_LIMIT));
                }
            }
            self.pending.clear();
        }
    }

    fn failure(&mut self, reason: &str) -> String {
        if !self.pending.is_empty() {
            self.consume(b"\n");
        }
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
    use crate::recording::{claim_output_file, tests::temporary_directory};
    use crate::settings::Preset;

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
            let command = ffmpeg_command(&source, &settings);
            let args: Vec<_> = command
                .get_args()
                .map(|arg| arg.to_str().unwrap())
                .collect();
            for pair in [
                ["-window_id", "42"],
                ["-draw_mouse", "0"],
                ["-framerate", "30"],
                ["-video_size", "320x240"],
                ["-i", ":17"],
                ["-c:v", encoder],
                ["-f", format],
                ["-map", "1:a:0"],
                ["-isync", "0"],
                ["-af", "aresample=async=1:first_pts=0"],
                ["-c:a", audio],
                ["-progress", "pipe:2"],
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
                    [
                        "-vf",
                        "pad=ceil(iw/2)*2:ceil(ih/2)*2,scale=out_color_matrix=bt709:out_range=tv,format=yuv420p",
                    ],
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
        let command = ffmpeg_command(&source, &settings);
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        for pair in [
            ["-grab_x", "1925"],
            ["-grab_y", "7"],
            ["-draw_mouse", "1"],
            ["-framerate", "60"],
        ] {
            assert!(args.windows(2).any(|args| args == pair), "{pair:?}");
        }
        assert!(!args.contains(&"-window_id"));
        assert!(!args.contains(&"pulse"));
        assert!(!args.contains(&"-af"));
        assert_eq!(args.iter().filter(|&&arg| arg == "-i").count(), 1);
    }

    #[test]
    fn diagnostics_are_bounded_and_partial_progress_lines_require_a_real_frame() {
        let mut progress = Progress::default();
        progress.consume(&vec![b'X'; ERROR_LIMIT * 4]);
        assert_eq!(progress.pending.len(), ERROR_LIMIT);
        progress.consume(b"\nframe=0\nprogress=continue\nframe=invalid\nfra");
        assert!(!progress.frame);
        progress.consume(b"me=12");
        assert!(!progress.frame);
        progress.consume(b"\nfps=60\nencoder failed");
        assert!(progress.frame);
        let message = progress.failure("exit");
        assert!(message.ends_with("encoder failed"));
        assert!(!message.contains("frame="));
        assert!(!message.contains("fps="));
        assert!(progress.errors.len() <= ERROR_LIMIT);
    }

    // Stand-ins use the same pipes, descriptor, cancellation and supervisor as FFmpeg.
    struct Fixture(Arc<OutputClaim>);

    impl Fixture {
        fn new() -> Self {
            let path = temporary_directory("linux-recorder").join("out.mp4");
            Self(Arc::new(claim_output_file(Codec::H264, &path).unwrap()))
        }

        fn run(&self, script: &str) -> Result<ActiveCapture, String> {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]);
            start(
                command,
                &self.0,
                (320, 240),
                None,
                true,
                None,
                Duration::from_millis(500),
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

    #[test]
    fn expired_cli_deadline_prevents_spawning_the_encoder() {
        let fixture = Fixture::new();
        let result = start(
            Command::new(fixture.0.path.with_extension("missing")),
            &fixture.0,
            (320, 240),
            None,
            false,
            Some(Instant::now()),
            Duration::from_secs(1),
        );
        assert!(result
            .err()
            .unwrap()
            .contains("Timed out waiting for video"));
        assert!(fixture.0.path.exists());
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
            &fixture.0,
            started,
            stopping,
            None,
            Some(deadline),
            Duration::from_secs(1),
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
                assert!(capture.finish().unwrap_err().contains("replaced"));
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
        assert!(error.contains("--audio off"));
        assert_eq!(fs::read(&fixture.0.path).unwrap(), b"partial");

        let fixture = Fixture::new();
        let capture = fixture
            .run(&format!("{UNTIL_STOP}\nprintf 'trailer error' >&2; exit 2"))
            .unwrap();
        assert!(capture.finish().unwrap_err().contains("trailer error"));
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
