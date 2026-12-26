//! Watches the free space on the drive of a running recording.
//! An MP4 gets its index last, so a full drive can cost the whole recording.

use std::io;
use std::thread;
use std::time::{Duration, Instant};

pub(crate) const ALMOST_FULL: &str = "The drive for the recording is almost full";
const INTERVAL: Duration = Duration::from_secs(1);
// The encoder still writes its queued images and the index after the end.
pub(crate) const RESERVE_BYTES: u64 = 64_000_000;
const RESERVE_SECONDS: u64 = 5;
// Another program can take many gigabytes at once, for example to copy a file. That is no rate.
const FASTEST_LOSS: u64 = 200_000_000;

// A background write can count towards the recording drive's measured loss for a second.
pub(crate) fn room_for_update(free: u64, bytes: u64, recording: bool) -> bool {
    // Even if idle now, a recording can start before the write finishes.
    let loss = if recording { FASTEST_LOSS } else { bytes.min(FASTEST_LOSS) };
    free.saturating_sub(bytes) >= RESERVE_BYTES + loss * RESERVE_SECONDS
}

#[derive(Default)]
struct Space {
    last: Option<(u64, Instant)>,
}

impl Space {
    // `rate` is the expected number of bytes per second. Real content can need more.
    fn is_low(&mut self, free: u64, rate: u64, now: Instant) -> bool {
        let seen = self.last.replace((free, now)).map_or(0.0, |(before, at)| {
            before.saturating_sub(free) as f64 / now.duration_since(at).as_secs_f64()
        });
        let rate = rate.max((seen as u64).min(FASTEST_LOSS));
        free < rate.saturating_mul(RESERVE_SECONDS).saturating_add(RESERVE_BYTES)
    }
}

// Calls `low` once if the drive is almost full. `query` returns None when the recording is over.
// It may hang, for example on a dead network share, so nothing ever waits for this thread.
pub(crate) fn watch(
    query: impl Fn() -> Option<io::Result<u64>> + Send + 'static,
    rate: impl Fn() -> u64 + Send + 'static,
    low: impl FnOnce() + Send + 'static,
) {
    watch_every(INTERVAL, query, rate, low);
}

fn watch_every(
    interval: Duration,
    query: impl Fn() -> Option<io::Result<u64>> + Send + 'static,
    rate: impl Fn() -> u64 + Send + 'static,
    low: impl FnOnce() + Send + 'static,
) {
    let spawned = thread::Builder::new().name("pxlspool-disk".to_string()).spawn(move || {
        let mut space = Space::default();
        loop {
            thread::sleep(interval);
            let Some(free) = query() else { return };
            if free.is_ok_and(|free| space.is_low(free, rate(), Instant::now())) {
                return low();
            }
        }
    });
    if let Err(error) = spawned {
        log_error!("Could not watch the free drive space (recording continues): {error}");
    }
}

// The bytes that this user can still write, which a quota can make fewer than the free ones.
#[cfg(windows)]
pub(crate) fn available(folder: &std::path::Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    // A network share needs the trailing separator.
    let folder: Vec<u16> = folder.join("").as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0;
    // SAFETY: the path is NUL-terminated, free is a valid output and the other two are optional.
    if unsafe { GetDiskFreeSpaceExW(folder.as_ptr(), &mut free, null_mut(), null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(free)
}

#[cfg(target_os = "linux")]
pub(crate) fn available(file: &std::fs::File) -> io::Result<u64> {
    use std::os::fd::AsRawFd;

    let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the descriptor is open, and a successful call fills info.
    let info = unsafe {
        if libc::fstatvfs(file.as_raw_fd(), info.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        info.assume_init()
    };
    Ok(info.f_bavail.saturating_mul(info.f_frsize))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const MB: u64 = 1_000_000;

    #[test]
    fn updates_leave_room_for_recording_and_finalization() {
        assert!(room_for_update(1_070 * MB, 6 * MB, true));
        assert!(!room_for_update(1_070 * MB - 1, 6 * MB, true));
        assert!(room_for_update(100 * MB, 6 * MB, false));
        assert!(!room_for_update(100 * MB - 1, 6 * MB, false));
        assert!(room_for_update(1_364 * MB, 300 * MB, false));
        assert!(!room_for_update(1_364 * MB - 1, 300 * MB, false));
    }

    #[test]
    fn the_reserve_covers_five_seconds_of_the_faster_of_both_rates() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut space = Space::default();
        // 64 MB plus five seconds at 10 MB/s.
        assert!(!space.is_low(114 * MB, 10 * MB, at(0)));
        assert!(Space::default().is_low(114 * MB - 1, 10 * MB, at(0)));

        // The drive really loses 100 MB in two seconds.
        assert!(!space.is_low(1_000 * MB, 10 * MB, at(1)));
        assert!(!space.is_low(900 * MB, 10 * MB, at(3)));
        assert!(!space.is_low(314 * MB, 10 * MB, at(3 + 600)));
        assert!(space.is_low(214 * MB, 10 * MB, at(3 + 602)));
        // A file of 20 GB that someone else reserves at once does not fill the drive.
        assert!(!space.is_low(100_000 * MB, 10 * MB, at(1_000)));
        assert!(!space.is_low(1_064 * MB, 10 * MB, at(1_001)));
        assert!(!space.is_low(500 * MB, 10 * MB, at(1_100)));
        // Space that someone else frees is no rate.
        assert!(!space.is_low(600 * MB, 10 * MB, at(1_101)));
        assert!(!space.is_low(550 * MB, 10 * MB, at(1_102)));
    }

    #[test]
    fn failed_queries_change_nothing_and_a_low_drive_is_reported_once() {
        let (sender, answers) = mpsc::channel();
        let (low, reported) = mpsc::channel();
        for answer in [Err(io::ErrorKind::TimedOut.into()), Ok(u64::MAX), Err(io::ErrorKind::Other.into())] {
            sender.send(answer).unwrap();
        }
        let query = move || answers.recv().ok();
        watch_every(Duration::from_millis(1), query, || 0, move || low.send(()).unwrap());
        assert_eq!(reported.recv_timeout(Duration::from_millis(200)), Err(mpsc::RecvTimeoutError::Timeout));
        sender.send(Ok(RESERVE_BYTES - 1)).unwrap();
        assert_eq!(reported.recv_timeout(Duration::from_secs(5)), Ok(()));
        // The thread is gone, with its end of both channels.
        assert_eq!(reported.recv_timeout(Duration::from_secs(5)), Err(mpsc::RecvTimeoutError::Disconnected));
        let deadline = Instant::now() + Duration::from_secs(5);
        while sender.send(Ok(0)).is_ok() {
            assert!(Instant::now() < deadline, "the thread still asks for the free space");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_hung_query_holds_up_nobody_and_is_not_repeated() {
        let (entered, queries) = mpsc::channel();
        let (release, hang) = mpsc::channel::<()>();
        let (low, reported) = mpsc::channel::<()>();
        watch_every(Duration::from_millis(1), move || {
            entered.send(()).unwrap();
            hang.recv_timeout(Duration::from_secs(5)).ok().map(|()| Ok(0))
        }, || 0, move || low.send(()).unwrap());
        queries.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(queries.recv_timeout(Duration::from_millis(100)), Err(mpsc::RecvTimeoutError::Timeout));
        // The recording is over. The thread ends as soon as the query returns.
        drop(release);
        assert_eq!(reported.recv_timeout(Duration::from_secs(5)), Err(mpsc::RecvTimeoutError::Disconnected));
    }

    #[test]
    fn the_free_space_of_a_real_drive_is_known() {
        #[cfg(windows)]
        let free = available(&std::env::temp_dir());
        #[cfg(target_os = "linux")]
        let free = available(&std::fs::File::open(std::env::temp_dir()).unwrap());
        assert!(free.unwrap() > 0);
    }
}
