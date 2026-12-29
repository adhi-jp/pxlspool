use std::ffi::OsString;
use std::io;
use std::os::fd::RawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{self, Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use rustix::process::{kill_process, Pid, Signal};

pub(crate) const ARG: &str = "--ffmpeg-keeper";
// Reserved for a failed spawn. FFmpeg uses other exit codes for its own errors.
pub(crate) const START_FAILED: i32 = 125;
pub(crate) const START_ERROR: &str = "Could not run FFmpeg. Install ffmpeg on PATH";
const GRACE: Duration = Duration::from_secs(10);

pub(crate) fn selected(arguments: &[OsString]) -> bool {
    arguments.first().is_some_and(|argument| argument == ARG)
}

// Also used before exec so a parent-death signal cannot arrive before run().
pub(crate) fn block_signals() -> io::Result<libc::sigset_t> {
    // SAFETY: only this thread's mask changes, and all signal numbers are valid.
    unsafe {
        let mut signals = std::mem::zeroed();
        libc::sigemptyset(&mut signals);
        for signal in [
            libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGCHLD, libc::SIGUSR1, libc::SIGUSR2,
        ] {
            libc::sigaddset(&mut signals, signal);
        }
        set_mask(libc::SIG_BLOCK, &signals)?;
        Ok(signals)
    }
}

fn set_mask(how: libc::c_int, signals: &libc::sigset_t) -> io::Result<()> {
    // SAFETY: signals points to a valid set and the old mask is not needed.
    match unsafe { libc::sigprocmask(how, signals, std::ptr::null_mut()) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

pub(crate) fn run(arguments: &[OsString]) -> ! {
    // Linux names a process started through /proc/self/exe "exe".
    // SAFETY: the name is a NUL-terminated string and outlives the call.
    unsafe { libc::prctl(libc::PR_SET_NAME, c"pxl-keeper".as_ptr(), 0, 0, 0) };
    let signals = block_signals().unwrap_or_else(|error| keeper_failed(error));
    let Some((stop_fd, arguments)) = arguments.split_first() else {
        keeper_failed(io::Error::new(io::ErrorKind::InvalidInput, "No stop descriptor was specified"));
    };
    let stop_fd: RawFd = stop_fd.to_str().and_then(|fd| fd.parse().ok()).unwrap_or_else(|| {
        keeper_failed(io::Error::new(io::ErrorKind::InvalidInput, "Invalid stop descriptor"));
    });
    // SAFETY: F_SETFD takes an integer and fails if the descriptor is not open.
    if unsafe { libc::fcntl(stop_fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        keeper_failed(io::Error::last_os_error());
    }
    // An inherited SIG_IGN for SIGCHLD would let Linux reap the child for us.
    // SAFETY: SIGCHLD is valid and the default disposition has no handler pointer.
    if unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) } == libc::SIG_ERR {
        keeper_failed(io::Error::last_os_error());
    }
    let mut child = spawn(arguments).unwrap_or_else(|error| {
        log_error!("{START_ERROR}: {error}");
        process::exit(START_FAILED);
    });
    // SAFETY: the keeper has no use for these inherited descriptors after spawn.
    unsafe {
        libc::close(libc::STDIN_FILENO);
        libc::close(libc::STDOUT_FILENO);
    }
    match wait(&mut child, &signals, stop_fd, grace()) {
        Ok(status) => exit_like(status),
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            keeper_failed(error);
        }
    }
}

fn spawn(arguments: &[OsString]) -> io::Result<Child> {
    let (program, arguments) = arguments.split_first().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "No program was specified")
    })?;
    let mut command = Command::new(program);
    command.args(arguments);
    // SAFETY: the forked child uses only signal functions and allocation-free errors.
    unsafe {
        command.pre_exec(|| {
            let mut signals = std::mem::zeroed();
            libc::sigemptyset(&mut signals);
            set_mask(libc::SIG_SETMASK, &signals)
        });
    }
    crate::recording::kill_with_this_thread(&mut command);
    command.spawn()
}

fn grace() -> Duration {
    // The integration tests run the debug executable with a shorter deadline.
    if cfg!(debug_assertions) {
        if let Some(ms) = std::env::var("PXLSPOOL_FFMPEG_KEEPER_TEST_GRACE_MS")
            .ok().and_then(|value| value.parse().ok())
        {
            return GRACE.min(Duration::from_millis(ms));
        }
    }
    GRACE
}

fn wait(child: &mut Child, signals: &libc::sigset_t, stop_fd: RawFd, grace: Duration) -> io::Result<ExitStatus> {
    let mut term_at: Option<Instant> = None;
    let mut kill_at: Option<Instant> = None;
    let mut signalled = false;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let now = Instant::now();
        if kill_at.is_some_and(|at| at <= now) {
            child.kill()?;
            return child.wait();
        }
        if term_at.is_some_and(|at| at <= now) {
            term_at = None;
            if !signalled {
                match kill_process(Pid::from_child(child), Signal::TERM) {
                    Ok(()) | Err(rustix::io::Errno::SRCH) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        let remaining = term_at.or(kill_at).map(|at| at.saturating_duration_since(Instant::now()));
        let timeout = remaining.map(|duration| libc::timespec {
            tv_sec: duration.as_secs() as libc::time_t,
            tv_nsec: duration.subsec_nanos() as _,
        });
        let timeout = timeout.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);
        // SAFETY: the signals are blocked and the optional timeout lives through the call.
        match unsafe { libc::sigtimedwait(signals, std::ptr::null_mut(), timeout) } {
            libc::SIGUSR1 => {
                child.kill()?;
                return child.wait();
            }
            libc::SIGUSR2 if kill_at.is_none() => {
                let now = Instant::now();
                term_at = Some(now + grace / 2);
                kill_at = Some(now + grace);
                // SAFETY: the byte is valid for the duration of the write.
                unsafe { libc::write(stop_fd, b"q".as_ptr().cast(), 1) };
            }
            -1 => {
                let error = io::Error::last_os_error();
                if !matches!(error.raw_os_error(), Some(libc::EAGAIN | libc::EINTR)) {
                    return Err(error);
                }
            }
            // TERM, INT and HUP may also have reached FFmpeg or the app. Forwarding them, or
            // a SIGTERM of our own afterwards, could cost the file because FFmpeg gives up at
            // its second termination signal.
            libc::SIGTERM | libc::SIGINT | libc::SIGHUP => signalled = true,
            _ => {}
        }
    }
}

fn exit_like(status: ExitStatus) -> ! {
    if let Some(code) = status.code() {
        process::exit(code);
    }
    let signal = status.signal().expect("a reaped child exited or was signaled");
    // SAFETY: status gives a valid signal, and the only disposition we install is SIG_DFL.
    unsafe {
        // A signal such as SIGABRT must give the same status without dumping the keeper.
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        if signal != libc::SIGKILL {
            libc::signal(signal, libc::SIG_DFL);
            let mut signals = std::mem::zeroed();
            libc::sigemptyset(&mut signals);
            libc::sigaddset(&mut signals, signal);
            let _ = set_mask(libc::SIG_UNBLOCK, &signals);
        }
        libc::raise(signal);
    }
    process::exit(1);
}

fn keeper_failed(error: io::Error) -> ! {
    log_error!("FFmpeg keeper failed: {error}");
    process::exit(1);
}
