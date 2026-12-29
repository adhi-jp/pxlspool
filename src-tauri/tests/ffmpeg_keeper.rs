#![cfg(target_os = "linux")]

use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{self, Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(10);
const QUIET: Duration = Duration::from_millis(150);
const FINISH_BYTE: &str = "PXLSPOOL_TEST_KEEPER_FINISH_BYTE";
const IGNORE_TERM: &str = "trap '' TERM; printf 'child %s\\n' \"$$\"; read -r _";

fn keeper() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pxlspool"));
    command.arg0("pxl-keeper").arg("--ffmpeg-keeper").stdout(Stdio::piped());
    command.env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY");
    command.env_remove("PXLSPOOL_FFMPEG_KEEPER_TEST_GRACE_MS");
    command
}

fn spawn_keeper(mut command: Command, program: impl AsRef<OsStr>, arguments: &[&str]) -> Child {
    let (reader, writer) = io::pipe().unwrap();
    let stop = writer.try_clone().unwrap();
    command.arg(stop.as_raw_fd().to_string()).arg(program).args(arguments)
        .stdin(reader).process_group(0);
    // SAFETY: fcntl changes the descriptor flags only in the forked child.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(stop.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    child.stdin = Some(ChildStdin::from(OwnedFd::from(writer)));
    child
}

fn shell(arguments: &[&str]) -> Running {
    Running::new(spawn_keeper(keeper(), "/bin/sh", arguments))
}

fn spawn_reporter(mut command: Command, finish: &str) -> Child {
    command.env(FINISH_BYTE, finish);
    spawn_keeper(command, std::env::current_exe().unwrap(),
        &["--exact", "--ignored", "--nocapture", "--quiet", "reports_child_events"])
}

#[test]
#[ignore = "run as a stand-in encoder"]
fn reports_child_events() {
    extern "C" fn report_signal(signal: libc::c_int) {
        let line: &[u8] = match signal {
            libc::SIGTERM => b"signal TERM\n",
            libc::SIGINT => b"signal INT\n",
            libc::SIGHUP => b"signal HUP\n",
            _ => return,
        };
        // SAFETY: write is async-signal-safe and the line is static.
        unsafe { libc::write(libc::STDOUT_FILENO, line.as_ptr().cast(), line.len()) };
    }

    let finish = std::env::var(FINISH_BYTE).unwrap().as_bytes()[0];
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the handler writes a static line and takes no locks.
        let old = unsafe { libc::signal(signal, report_signal as *const () as libc::sighandler_t) };
        assert_ne!(old, libc::SIG_ERR);
    }
    println!("child {}", process::id());
    for byte in io::stdin().lock().bytes() {
        let byte = byte.unwrap();
        println!("byte {:?}", char::from(byte));
        if byte == finish {
            println!("trailer");
            process::exit(0);
        }
    }
    panic!("the keeper closed stdin before the encoder finished");
}

fn signal(pid: u32, signal: libc::c_int) {
    // SAFETY: pid identifies a process started by the test, and signal is valid.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, signal) }, 0, "{}", io::Error::last_os_error());
}

struct Running {
    child: Child,
    lines: Receiver<String>,
}

impl Running {
    fn new(mut child: Child) -> Self {
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (send, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in stdout.lines() {
                if send.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    fn process(&self, prefix: &str) -> ObservedProcess {
        let deadline = Instant::now() + WAIT;
        loop {
            let line = self.line(deadline);
            if let Some(pid) = line.strip_prefix(prefix) {
                return ObservedProcess::new(pid.parse().unwrap());
            }
        }
    }

    fn line(&self, deadline: Instant) -> String {
        self.lines.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap()
    }

    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "keeper or its parent did not exit");
            thread::sleep(POLL);
        }
    }

    fn finish_reporter(&mut self, encoder: ObservedProcess) {
        self.child.stdin.as_mut().unwrap().write_all(b"x").unwrap();
        assert_eq!(self.lines.recv_timeout(WAIT).unwrap(), "byte 'x'");
        assert_eq!(self.lines.recv_timeout(WAIT).unwrap(), "trailer");
        assert!(self.wait().success());
        assert_eq!(self.lines.recv_timeout(WAIT), Err(mpsc::RecvTimeoutError::Disconnected));
        encoder.assert_reaped();
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct ObservedProcess {
    pid: u32,
    start: String,
}

impl ObservedProcess {
    fn new(pid: u32) -> Self {
        let (_, start) = Self::stat(pid).expect("the script printed its PID before waiting");
        Self { pid, start }
    }

    fn stat(pid: u32) -> Option<(String, String)> {
        let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(error) => panic!("could not check process {pid}: {error}"),
        };
        // The command in parentheses can contain spaces or closing parentheses.
        let mut fields = stat.rsplit_once(") ").unwrap().1.split_whitespace();
        let state = fields.next().unwrap().to_owned();
        let start = fields.nth(18).unwrap().to_owned();
        Some((state, start))
    }

    fn assert_reaped(&self) {
        assert!(Self::stat(self.pid).is_none_or(|(_, start)| start != self.start),
            "process {} was not reaped", self.pid);
    }

    fn wait_for_death(&self) {
        let deadline = Instant::now() + WAIT;
        // The process can be reparented to a PID 1 that has not reaped it yet.
        while Self::stat(self.pid).is_some_and(|(state, start)| {
            start == self.start && !matches!(state.as_str(), "Z" | "X")
        }) {
            assert!(Instant::now() < deadline, "process {} did not exit", self.pid);
            thread::sleep(POLL);
        }
    }
}

#[test]
fn forwards_the_child_exit_code() {
    // The program's argument must not make the app print its version.
    let mut running = shell(&["-c", "test \"$0\" = --version && exit 37", "--version"]);
    assert_eq!(running.wait().code(), Some(37));
}

#[test]
fn forwards_the_child_exit_signal() {
    let mut running = shell(&["-c", "kill -TERM \"$$\"; exit 42"]);
    assert_eq!(running.wait().signal(), Some(libc::SIGTERM));
}

#[test]
fn usr2_lets_the_child_write_its_trailer_without_a_signal() {
    let mut running = Running::new(spawn_reporter(keeper(), "x"));
    let encoder = running.process("child ");
    let pid = running.child.id();
    assert_eq!(fs::read_to_string(format!("/proc/{pid}/comm")).unwrap().trim_end(), "pxl-keeper");
    let command_line = fs::read(format!("/proc/{pid}/cmdline")).unwrap();
    let mut arguments = command_line.split(|byte| *byte == 0);
    assert_eq!(arguments.next().unwrap(), b"pxl-keeper");
    let stop_fd = std::str::from_utf8(arguments.nth(1).unwrap()).unwrap();
    let stop_pipe = fs::read_link(format!("/proc/{pid}/fd/{stop_fd}")).unwrap();
    match fs::read_link(format!("/proc/{}/fd/{stop_fd}", encoder.pid)) {
        Ok(target) => assert_ne!(target, stop_pipe),
        Err(error) => assert_eq!(error.kind(), io::ErrorKind::NotFound),
    }
    signal(pid, libc::SIGUSR2);
    assert_eq!(running.lines.recv_timeout(WAIT).unwrap(), "byte 'q'");
    assert_eq!(running.lines.recv_timeout(QUIET), Err(mpsc::RecvTimeoutError::Timeout));
    running.finish_reporter(encoder);
}

#[test]
fn termination_signals_to_the_keeper_leave_the_child_running() {
    let mut running = Running::new(spawn_reporter(keeper(), "x"));
    let encoder = running.process("child ");
    for termination in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        signal(running.child.id(), termination);
    }
    assert_eq!(running.lines.recv_timeout(QUIET), Err(mpsc::RecvTimeoutError::Timeout));
    assert!(running.child.try_wait().unwrap().is_none());
    running.finish_reporter(encoder);
}

#[test]
fn group_term_then_usr2_gives_the_child_one_term() {
    let mut running = Running::new(spawn_reporter(keeper(), "x"));
    let encoder = running.process("child ");
    let group = -(running.child.id() as libc::pid_t);
    // SAFETY: this is the new process group created by spawn_keeper.
    assert_eq!(unsafe { libc::kill(group, libc::SIGTERM) }, 0);
    assert_eq!(running.lines.recv_timeout(WAIT).unwrap(), "signal TERM");
    signal(running.child.id(), libc::SIGUSR2);
    assert_eq!(running.lines.recv_timeout(WAIT).unwrap(), "byte 'q'");
    assert_eq!(running.lines.recv_timeout(QUIET), Err(mpsc::RecvTimeoutError::Timeout));
    running.finish_reporter(encoder);
}

// Only debug keepers accept a shorter grace period.
#[cfg(debug_assertions)]
#[test]
fn a_child_ignoring_q_can_finish_on_term_after_half_the_grace_period() {
    // Leave the stand-in a second between the signal and the kill on a busy machine.
    let grace = Duration::from_secs(2);
    let mut command = keeper();
    command.env("PXLSPOOL_FFMPEG_KEEPER_TEST_GRACE_MS", grace.as_millis().to_string());
    // read waits for a line, so a lone q cannot make this script finish.
    let mut running = Running::new(spawn_keeper(command, "/bin/sh", &[
        "-c", "trap 'printf \"trailer\\n\"; exit 0' TERM; printf 'child %s\\n' \"$$\"; read -r _",
    ]));
    let encoder = running.process("child ");
    let start = Instant::now();
    signal(running.child.id(), libc::SIGUSR2);
    assert_eq!(running.lines.recv_timeout(WAIT).unwrap(), "trailer");
    let elapsed = start.elapsed();
    assert!(elapsed >= grace / 2 && elapsed < grace, "trailer arrived after {elapsed:?}");
    assert!(running.wait().success());
    encoder.assert_reaped();
}

#[cfg(debug_assertions)]
#[test]
fn a_child_ignoring_q_and_term_is_killed_on_the_first_deadline() {
    let grace = Duration::from_secs(1);
    let mut command = keeper();
    command.env("PXLSPOOL_FFMPEG_KEEPER_TEST_GRACE_MS", grace.as_millis().to_string());
    let mut running = Running::new(spawn_reporter(command, "x"));
    let encoder = running.process("child ");
    let start = Instant::now();
    signal(running.child.id(), libc::SIGUSR2);
    // Repeated requests must leave the first deadline in place.
    let status = loop {
        if let Some(status) = running.child.try_wait().unwrap() {
            break status;
        }
        assert!(start.elapsed() < WAIT, "repeated USR2 requests kept the child alive");
        signal(running.child.id(), libc::SIGUSR2);
        thread::sleep(POLL);
    };
    assert!(start.elapsed() >= grace);
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert_eq!(running.lines.recv_timeout(WAIT).unwrap(), "byte 'q'");
    assert_eq!(running.lines.recv_timeout(WAIT).unwrap(), "signal TERM");
    assert_eq!(running.lines.recv_timeout(WAIT), Err(mpsc::RecvTimeoutError::Disconnected));
    encoder.assert_reaped();
}

#[cfg(debug_assertions)]
#[test]
fn after_an_outside_term_the_keeper_sends_none_of_its_own() {
    let grace = Duration::from_secs(1);
    let mut command = keeper();
    command.env("PXLSPOOL_FFMPEG_KEEPER_TEST_GRACE_MS", grace.as_millis().to_string());
    let mut running = Running::new(spawn_reporter(command, "x"));
    let encoder = running.process("child ");
    let group = -(running.child.id() as libc::pid_t);
    // SAFETY: this is the new process group created by spawn_keeper.
    assert_eq!(unsafe { libc::kill(group, libc::SIGTERM) }, 0);
    assert_eq!(running.lines.recv_timeout(WAIT).unwrap(), "signal TERM");
    signal(running.child.id(), libc::SIGUSR2);
    assert_eq!(running.lines.recv_timeout(WAIT).unwrap(), "byte 'q'");
    // The child ignores q, so only the kill at the end of the grace period may follow.
    assert_eq!(running.wait().signal(), Some(libc::SIGKILL));
    assert_eq!(running.lines.recv_timeout(WAIT), Err(mpsc::RecvTimeoutError::Disconnected));
    encoder.assert_reaped();
}

#[test]
fn usr1_kills_and_reaps_the_child_without_waiting_for_the_grace_period() {
    let mut running = shell(&["-c", IGNORE_TERM]);
    let encoder = running.process("child ");
    signal(running.child.id(), libc::SIGUSR2);
    signal(running.child.id(), libc::SIGUSR1);
    assert_eq!(running.wait().signal(), Some(libc::SIGKILL));
    encoder.assert_reaped();
}

#[test]
fn parent_death_lets_the_child_write_its_trailer() {
    const HELPER: &str = "PXLSPOOL_TEST_KEEPER_PARENT";
    if std::env::var_os(HELPER).is_some() {
        let mut command = keeper();
        command.stdout(Stdio::inherit());
        // SAFETY: the pre-exec closure uses only async-signal-safe calls.
        unsafe {
            let parent = libc::getpid();
            command.pre_exec(move || {
                let mut blocked = std::mem::zeroed();
                libc::sigemptyset(&mut blocked);
                libc::sigaddset(&mut blocked, libc::SIGUSR2);
                if libc::sigprocmask(libc::SIG_BLOCK, &blocked, std::ptr::null_mut()) == -1
                    || libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGUSR2, 0, 0, 0) == -1
                {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(io::Error::from_raw_os_error(libc::ECHILD));
                }
                Ok(())
            });
        }
        let mut keeper = spawn_reporter(command, "q");
        println!("keeper {}", keeper.id());
        keeper.wait().unwrap();
        return;
    }

    let mut parent = Running::new(Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--nocapture", "--quiet", "parent_death_lets_the_child_write_its_trailer"])
        .env(HELPER, "1").stdout(Stdio::piped()).spawn().unwrap());
    // The two PIDs can be printed in either order.
    let mut keeper = None;
    let mut encoder = None;
    let deadline = Instant::now() + WAIT;
    while keeper.is_none() || encoder.is_none() {
        let line = parent.line(deadline);
        if let Some(pid) = line.strip_prefix("keeper ") {
            keeper = Some(ObservedProcess::new(pid.parse().unwrap()));
        }
        if let Some(pid) = line.strip_prefix("child ") {
            encoder = Some(ObservedProcess::new(pid.parse().unwrap()));
        }
    }
    parent.child.kill().unwrap();
    assert_eq!(parent.wait().signal(), Some(libc::SIGKILL));
    assert_eq!(parent.lines.recv_timeout(WAIT).unwrap(), "byte 'q'");
    assert_eq!(parent.lines.recv_timeout(WAIT).unwrap(), "trailer");
    keeper.unwrap().wait_for_death();
    encoder.unwrap().assert_reaped();
}

#[test]
fn killing_the_keeper_kills_its_child() {
    let mut running = shell(&["-c", IGNORE_TERM]);
    let encoder = running.process("child ");
    running.child.kill().unwrap();
    assert_eq!(running.wait().signal(), Some(libc::SIGKILL));
    encoder.wait_for_death();
}

#[test]
fn missing_program_has_a_distinct_exit_code_and_one_diagnostic() {
    let mut command = keeper();
    command.stderr(Stdio::piped());
    let output = spawn_keeper(command, "/dev/null/ffmpeg", &[]).wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(125));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(stderr.lines().count(), 1);
    assert!(stderr.starts_with("Could not run FFmpeg. Install ffmpeg on PATH: "));
}

#[test]
fn an_invalid_stop_descriptor_fails_before_starting_the_program() {
    for stop_fd in [i32::MAX.to_string(), "invalid".to_owned()] {
        let output = keeper().args([&stop_fd, "/bin/sh", "-c", "printf 'started\\n'"])
            .output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(stderr.lines().count(), 1);
        assert!(stderr.starts_with("FFmpeg keeper failed: "));
    }
}
