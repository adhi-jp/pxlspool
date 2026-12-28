use std::io::{self, IoSlice};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use x11rb::errors::{ConnectError, DisplayParsingError};
use x11rb::reexports::x11rb_protocol::{parse_display::parse_display, xauth::get_auth};
use x11rb::rust_connection::{DefaultStream, PollMode, RustConnection, Stream};
use x11rb::utils::RawFdContainer;

pub(super) const TIMEOUT: &str = "The X11 server did not respond in time";
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) type X11Connection = RustConnection<ReplyStream>;

pub(crate) fn connect(display: &str) -> Result<(X11Connection, usize), ConnectError> {
    // Match x11rb's display discovery and authentication. The wrapper must
    // already be in place when x11rb sends the setup request on the socket.
    let display = parse_display(Some(display))?;
    let screen = display.screen.into();
    let mut error = None;
    for address in display.connect_instruction() {
        match DefaultStream::connect(&address) {
            Ok((stream, (family, peer))) => {
                let (name, data) = get_auth(family, &peer, display.display)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let stream = ReplyStream::new(stream, REPLY_TIMEOUT);
                let connection =
                    RustConnection::connect_to_stream_with_auth_info(stream, screen, name, data)?;
                return Ok((connection, screen));
            }
            Err(err) => error = Some(err),
        }
    }
    Err(match error {
        Some(error) => ConnectError::IoError(error),
        None => DisplayParsingError::Unknown.into(),
    })
}

pub(crate) struct ReplyStream {
    stream: DefaultStream,
    timeout: Duration,
    timed_out: AtomicBool,
}

impl ReplyStream {
    pub(super) fn new(stream: DefaultStream, timeout: Duration) -> Self {
        Self {
            stream,
            timeout,
            timed_out: AtomicBool::new(false),
        }
    }

    pub(super) fn timed_out(&self) -> bool {
        self.timed_out.load(Ordering::Relaxed)
    }

    pub(super) fn check_timeout(&self) -> io::Result<()> {
        if self.timed_out() {
            Err(io::Error::new(io::ErrorKind::TimedOut, TIMEOUT))
        } else {
            Ok(())
        }
    }
}

impl Stream for ReplyStream {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        self.check_timeout()?;
        let mut flags = PollFlags::empty();
        if mode.readable() {
            flags |= PollFlags::IN;
        }
        if mode.writable() {
            flags |= PollFlags::OUT;
        }
        let mut fds = [PollFd::new(&self.stream, flags)];
        let start = Instant::now();
        loop {
            let remaining = self.timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                break;
            }
            let remaining = Timespec {
                tv_sec: remaining.as_secs() as i64,
                tv_nsec: remaining.subsec_nanos().into(),
            };
            match poll(&mut fds, Some(&remaining)) {
                Ok(0) => break,
                // As in DefaultStream, let the following read or write report socket errors.
                Ok(_) => return self.check_timeout(),
                Err(Errno::INTR) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        // A late reply cannot revive a connection after we report a timeout.
        self.timed_out.store(true, Ordering::Relaxed);
        self.check_timeout()
    }

    fn read(&self, buffer: &mut [u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.check_timeout()?;
        self.stream.read(buffer, fds)
    }

    fn write(&self, buffer: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.check_timeout()?;
        self.stream.write(buffer, fds)
    }

    fn write_vectored(
        &self,
        buffers: &[IoSlice<'_>],
        fds: &mut Vec<RawFdContainer>,
    ) -> io::Result<usize> {
        self.check_timeout()?;
        self.stream.write_vectored(buffers, fds)
    }
}
