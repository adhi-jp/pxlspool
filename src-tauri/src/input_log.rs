#[cfg(windows)]
use std::collections::HashMap;
use std::collections::{HashSet, VecDeque};
use std::fs::OpenOptions;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Serialize;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::Target;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::Target;
mod keys;
mod motion;
use motion::{Motion, Point};

const CAPACITY: usize = 65_536;
const TIMEOUT: Duration = Duration::from_secs(10);
// About three frame ticks: an older press may predate a focus change.
const STALE_MS: u32 = 50;
// The accessibility settings let a held key wait up to 2 s for its next repeat.
#[cfg(windows)]
const REPEAT_MS: i32 = 2500;
// The origin can lie about 10 s back, the longest wait for the video encoder to start.
const MARGIN: Duration = Duration::from_secs(15);

pub(crate) fn path(video: &Path) -> PathBuf {
    let mut name = video.as_os_str().to_owned();
    name.push(".input.jsonl");
    name.into()
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
struct Position {
    x: i32,
    y: i32,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Pointer {
    Move,
    ButtonDown { button: Button },
    ButtonUp { button: Button },
    Wheel { dx: f64, dy: f64 },
}

// A virtual-key code on Windows, the keysym of the first layout group on X11.
#[cfg(windows)]
const NATIVE: &str = "vk";
#[cfg(not(windows))]
const NATIVE: &str = "keysym";

#[derive(Clone, Copy, Debug, PartialEq)]
struct Key {
    // The scan code on Windows or the X keycode: stable while a key is held,
    // even if the layout changes. A Windows key without a scan code has its
    // virtual key above the low 16 bits.
    id: u32,
    code: Option<&'static str>,
    native: u32,
}

impl Serialize for Key {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("code", self.code.unwrap_or("Unidentified"))?;
        map.serialize_entry(NATIVE, &self.native)?;
        if self.code.is_none() {
            map.serialize_entry("scan", &(self.id & 0xffff))?;
        }
        map.end()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Press {
    Down,
    Repeat,
    Up,
}

enum Event {
    Pointer(Pointer, Position),
    Key(Key, Press),
    Focus(bool),
}

struct Sample {
    at: Instant,
    event: Event,
}

#[derive(Clone, Default)]
pub(crate) struct Clock {
    pub origin: Arc<OnceLock<Instant>>,
    #[cfg(windows)]
    pub end: crate::audio::EndBoundary,
    #[cfg(target_os = "linux")]
    pub end: Arc<OnceLock<Instant>>,
    pub failure: Arc<OnceLock<String>>,
    // The video is finished or was never started, so no origin can follow.
    settled: Arc<OnceLock<()>>,
}

impl Clock {
    #[cfg(windows)]
    pub fn now() -> Instant {
        Instant::now()
    }

    // FFmpeg stamps X11 frames with the wall clock. Follow it through clock
    // steps (WSL can set it back repeatedly), or the log drifts from the video.
    #[cfg(target_os = "linux")]
    pub fn now() -> Instant {
        Self::at(std::time::SystemTime::now())
    }

    #[cfg(target_os = "linux")]
    pub fn at(wall: std::time::SystemTime) -> Instant {
        use std::time::SystemTime;
        static START: OnceLock<(SystemTime, Instant)> = OnceLock::new();
        let &(start, instant) = START.get_or_init(|| (SystemTime::now(), Instant::now()));
        match wall.duration_since(start) {
            Ok(after) => instant + after,
            Err(before) => instant - before.duration(),
        }
    }

    pub fn stop(&self) {
        #[cfg(windows)]
        self.end.end(Self::now(), None);
        #[cfg(target_os = "linux")]
        self.end.get_or_init(Self::now);
    }

    pub fn fail(&self, error: String) {
        let _ = self.failure.set(error);
    }
}

// Tied to the actual video worker, whose lifetime can be shorter than the session.
pub(crate) struct EndGuard(pub Clock);

impl Drop for EndGuard {
    fn drop(&mut self) {
        self.0.stop();
    }
}

#[cfg(windows)]
pub(crate) fn end_on_thread_exit(clock: Option<Clock>) {
    thread_local! {
        static GUARD: std::cell::OnceCell<EndGuard> = const { std::cell::OnceCell::new() };
    }
    if let Some(clock) = clock {
        GUARD.with(|guard| { let _ = guard.set(EndGuard(clock)); });
    }
}

struct Capture {
    clock: Clock,
    tx: mpsc::SyncSender<Sample>,
    tick: Duration,
}

impl Capture {
    fn stopped(&self) -> bool {
        self.clock.end.get().is_some() || self.clock.failure.get().is_some()
    }

    fn send(&self, at: Instant, event: Event) -> io::Result<()> {
        #[cfg(windows)]
        self.clock.end.observe(at);
        if self.clock.end.get().is_some_and(|end| at >= *end) {
            return Ok(());
        }
        self.tx.try_send(Sample { at, event }).map_err(|error| match error {
            mpsc::TrySendError::Full(_) => io::Error::other("Input queue full"),
            mpsc::TrySendError::Disconnected(_) => io::Error::other("Input writer stopped"),
        })
    }
}

// Kept by the capture thread from setup on, so a key held before the origin
// gives repeats and a release but no press.
#[derive(Default)]
struct Keys {
    held: HashSet<u32>,
    sent: HashSet<u32>,
    // The message time of each key's last make.
    #[cfg(windows)]
    makes: HashMap<u32, u32>,
    // Observed only for a window target.
    focused: Option<bool>,
}

impl Keys {
    // A press may be sent only if the target had focus at the previous
    // observation and still has it.
    fn focus(&mut self, capture: &Capture, at: Instant, focused: bool) -> io::Result<bool> {
        let open = self.focused == Some(true) && focused;
        if self.focused != Some(focused) {
            self.focused = Some(focused);
            capture.send(at, Event::Focus(focused))?;
        }
        Ok(open)
    }

    // Windows does not deliver a release while the lock screen or an elevated
    // window has the focus. A make too late for an autorepeat is a new press.
    #[cfg(windows)]
    fn end_lost_hold(&mut self, capture: &Capture, at: Instant, key: Key, time: u32, open: bool)
        -> io::Result<()>
    {
        let last = self.makes.insert(key.id, time);
        if self.held.contains(&key.id)
            && last.is_some_and(|last| time.wrapping_sub(last) as i32 > REPEAT_MS)
        {
            if open {
                return self.key(capture, at, key, false, false, false);
            }
            // The new press belongs to another app, so its time stays out of the log.
            self.held.remove(&key.id);
            self.sent.remove(&key.id);
        }
        Ok(())
    }

    fn key(&mut self, capture: &Capture, at: Instant, key: Key, down: bool, open: bool, fresh: bool)
        -> io::Result<()>
    {
        let press = if !down {
            self.held.remove(&key.id);
            // In a window recording a key pressed in another app stays out.
            if !self.sent.remove(&key.id) && self.focused.is_some() {
                return Ok(());
            }
            Press::Up
        } else if self.held.insert(key.id) {
            if !(open && fresh) {
                return Ok(());
            }
            self.sent.insert(key.id);
            Press::Down
        } else {
            // Another make while held is an autorepeat, never a new press.
            if !(open && fresh && self.sent.contains(&key.id)) {
                return Ok(());
            }
            Press::Repeat
        };
        capture.send(at, Event::Key(key, press))
    }
}

pub(crate) struct InputLog {
    pub clock: Clock,
    activate: Option<mpsc::Sender<PathBuf>>,
    workers: Vec<JoinHandle<()>>,
}

impl InputLog {
    pub fn start(target: Target, fps: u32) -> Result<Self, String> {
        Self::spawn(move |capture, ready| target.run(capture, ready), fps, write_log)
            .map_err(|error| format!("Could not start the input log: {error}"))
    }

    fn spawn(
        run: impl FnOnce(&Capture, mpsc::Sender<()>) -> Result<(), Box<dyn std::error::Error>>
            + Send + 'static,
        fps: u32,
        write: impl FnOnce(&Clock, &Path, mpsc::Receiver<Sample>) -> io::Result<()> + Send + 'static,
    ) -> Result<Self, String> {
        let clock = Clock::default();
        let (tx, rx) = mpsc::sync_channel(CAPACITY);
        let (ready, setup) = mpsc::channel();
        let capture = Capture {
            tx,
            clock: clock.clone(),
            tick: Duration::from_secs_f64(1.0 / f64::from(fps)),
        };
        let worker = thread::Builder::new().name("input-capture".into()).spawn(move || {
            if let Err(error) = run(&capture, ready) {
                capture.clock.fail(error.to_string());
            }
            // A window can vanish before the video worker notices. Release
            // the registration now but keep the queue open until its cutoff.
            let deadline = Instant::now() + TIMEOUT;
            while !capture.stopped() {
                if Instant::now() >= deadline {
                    capture.clock.fail("The recording went on without its input source".into());
                }
                thread::sleep(capture.tick);
            }
        }).map_err(|error| error.to_string())?;
        let (activate, path) = mpsc::channel();
        let mut log = Self { clock: clock.clone(), activate: Some(activate), workers: vec![worker] };
        match setup.recv_timeout(TIMEOUT) {
            Ok(()) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                log.wait(TIMEOUT)?;
                return Err("Input capture exited during setup".into());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Leave the stalled thread behind: the caller holds the recording lock.
                log.workers.clear();
                log.clock.stop();
                return Err("Timed out starting input capture".into());
            }
        }
        log.workers.push(thread::Builder::new().name("input-writer".into()).spawn(move || {
            if let Ok(video) = path.recv() {
                if let Err(error) = write(&clock, &video, rx) {
                    clock.fail(error.to_string());
                }
            }
        }).map_err(|error| error.to_string())?);
        Ok(log)
    }

    // No file until video startup succeeds, even if a frame arrived during setup.
    pub fn activate(&mut self, path: &Path) {
        if let Some(tx) = self.activate.take() {
            let _ = tx.send(path.to_owned());
        }
    }

    fn wait(&mut self, timeout: Duration) -> Result<(), String> {
        self.clock.stop();
        let _ = self.clock.settled.set(());
        self.activate.take();
        let deadline = Instant::now() + timeout;
        for worker in self.workers.drain(..) {
            while !worker.is_finished() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    self.clock.fail("Timed out stopping the input log".into());
                    return Err("Timed out stopping the input log".into());
                }
                thread::sleep(remaining.min(Duration::from_millis(5)));
            }
            if worker.join().is_err() {
                self.clock.fail("Input thread panicked".into());
            }
        }
        self.clock.failure.get().cloned().map_or(Ok(()), Err)
    }

    pub fn finish(mut self) -> Result<(), String> {
        self.wait(TIMEOUT)
    }
}

impl Drop for InputLog {
    fn drop(&mut self) {
        // Failed startup must release the registration before a retry.
        if !self.workers.is_empty() {
            let _ = self.wait(TIMEOUT);
        }
    }
}

fn write_log(clock: &Clock, video: &Path, rx: mpsc::Receiver<Sample>) -> io::Result<()> {
    let mut pending: VecDeque<Sample> = VecDeque::new();
    // Before the origin only the last position and focus count.
    let (mut position, mut focus) = (None, None);
    let origin = loop {
        if clock.failure.get().is_some() {
            return Ok(());
        }
        if let Some(origin) = clock.origin.get() {
            break *origin;
        }
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(sample) => {
                while let Some(old) = pending.pop_front_if(|old| {
                    sample.at.saturating_duration_since(old.at) > MARGIN
                }) {
                    match old.event {
                        Event::Pointer(..) => position = Some(old),
                        Event::Focus(_) => focus = Some(old),
                        Event::Key(..) => {}
                    }
                }
                pending.push_back(sample);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // A stop can end the capture while the first frame is still being
                // prepared. Read the origin after the flag, which is set last.
                if clock.settled.get().is_some() && clock.origin.get().is_none() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    };
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path(video))?;
    let mut log = Writer::new(BufWriter::new(file), origin, video)?;
    let mut pending = position.into_iter().chain(focus).chain(pending);
    let mut flush_at = Instant::now() + Duration::from_secs(1);
    while clock.failure.get().is_none() {
        if Instant::now() >= flush_at {
            log.out.flush()?;
            flush_at = Instant::now() + Duration::from_secs(1);
        }
        let sample = match pending.next().map(Ok).unwrap_or_else(|| {
            rx.recv_timeout(flush_at.saturating_duration_since(Instant::now()))
        }) {
            Ok(sample) => sample,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        log.sample(sample)?;
    }
    if clock.failure.get().is_none() {
        let end = clock.end.get().ok_or_else(|| io::Error::other("Input capture exited early"))?;
        log.end(*end)?;
    }
    log.out.flush()
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Line {
    KeyDown {
        #[serde(flatten)]
        key: Key,
    },
    KeyUp {
        #[serde(flatten)]
        key: Key,
    },
    KeyRepeat {
        #[serde(flatten)]
        key: Key,
        from: f64,
        to: f64,
        count: u32,
    },
    Focus {
        focused: bool,
    },
}

struct Run {
    key: Key,
    from: u64,
    to: u64,
    count: u32,
}

struct Writer<W> {
    out: W,
    origin: Instant,
    motion: Motion,
    last: u64,
    runs: Vec<Run>,
    // The last state seen before the origin, written at t 0.
    started: bool,
    position: Option<Position>,
    focused: Option<bool>,
}

impl<W: Write> Writer<W> {
    fn new(mut out: W, origin: Instant, video: &Path) -> io::Result<Self> {
        let name = video.file_name().unwrap_or_default().to_string_lossy();
        writeln!(out, r#"{{"type":"header","version":1,"video":{},"move_tolerance_px":1}}"#,
            serde_json::to_string(&name)?)?;
        Ok(Self {
            out, origin, motion: Motion::default(), last: 0, runs: Vec::new(),
            started: false, position: None, focused: None,
        })
    }

    fn time(&self, at: Instant) -> u64 {
        let tenths = (at.saturating_duration_since(self.origin).as_nanos() + 50_000) / 100_000;
        self.last.max(tenths as u64)
    }

    fn pointer(&mut self, p: Point, event: Pointer) -> io::Result<()> {
        #[derive(Serialize)]
        struct Line {
            t: f64,
            #[serde(flatten)]
            event: Pointer,
            #[serde(flatten)]
            position: Position,
        }
        let line = Line { t: p.t as f64 / 10.0, event, position: p.pos };
        serde_json::to_writer(&mut self.out, &line)?;
        writeln!(self.out)
    }

    fn line(&mut self, t: u64, line: Line) -> io::Result<()> {
        #[derive(Serialize)]
        struct Timed {
            t: f64,
            #[serde(flatten)]
            line: Line,
        }
        serde_json::to_writer(&mut self.out, &Timed { t: t as f64 / 10.0, line })?;
        writeln!(self.out)
    }

    // Keeps `t` non-decreasing for the line that follows.
    fn flush_motion(&mut self) -> io::Result<()> {
        if let Some(p) = self.motion.flush() {
            self.pointer(p, Pointer::Move)?;
        }
        Ok(())
    }

    // `covered` means the first event already gives the position at t 0.
    fn start(&mut self, covered: bool) -> io::Result<()> {
        if std::mem::replace(&mut self.started, true) {
            return Ok(());
        }
        if let Some(pos) = self.position.take().filter(|_| !covered) {
            if let (Some(p), _) = self.motion.push(Point { t: 0, pos }, false) {
                self.pointer(p, Pointer::Move)?;
            }
        }
        if let Some(focused) = self.focused.take() {
            self.line(0, Line::Focus { focused })?;
        }
        Ok(())
    }

    fn close_runs(&mut self, t: u64, id: Option<u32>) -> io::Result<()> {
        let (closed, open) = std::mem::take(&mut self.runs).into_iter()
            .partition::<Vec<_>, _>(|run| id.is_none_or(|id| run.key.id == id));
        self.runs = open;
        for Run { key, from, to, count } in closed {
            self.line(t, Line::KeyRepeat { key, from: from as f64 / 10.0, to: to as f64 / 10.0, count })?;
        }
        Ok(())
    }

    fn sample(&mut self, sample: Sample) -> io::Result<()> {
        // A clock set back after the start must not drop input.
        if sample.at < self.origin && !self.started {
            match sample.event {
                Event::Pointer(_, pos) => self.position = Some(pos),
                Event::Focus(focused) => self.focused = Some(focused),
                Event::Key(..) => {}
            }
            return Ok(());
        }
        let t = self.time(sample.at);
        self.start(matches!(sample.event, Event::Pointer(..)) && t == 0)?;
        match sample.event {
            Event::Pointer(event, pos) => {
                let discrete = !matches!(event, Pointer::Move);
                let (emit, adjusted) = self.motion.push(Point { t, pos }, discrete);
                if let Some(p) = emit {
                    self.pointer(p, Pointer::Move)?;
                }
                self.last = adjusted;
                if discrete {
                    self.pointer(Point { t: adjusted, pos }, event)?;
                }
            }
            Event::Key(key, Press::Repeat) => match self.runs.iter_mut().find(|run| run.key.id == key.id) {
                Some(run) => {
                    run.to = t;
                    run.count += 1;
                }
                None => self.runs.push(Run { key, from: t, to: t, count: 1 }),
            },
            Event::Key(key, press) => {
                self.flush_motion()?;
                if press == Press::Up {
                    self.close_runs(t, Some(key.id))?;
                    self.line(t, Line::KeyUp { key })?;
                } else {
                    self.line(t, Line::KeyDown { key })?;
                }
                self.last = t;
            }
            Event::Focus(focused) => {
                self.flush_motion()?;
                if !focused {
                    self.close_runs(t, None)?;
                }
                self.line(t, Line::Focus { focused })?;
                self.last = t;
            }
        }
        Ok(())
    }

    fn end(&mut self, at: Instant) -> io::Result<()> {
        self.start(false)?;
        self.flush_motion()?;
        let t = self.time(at);
        self.close_runs(t, None)?;
        writeln!(self.out, r#"{{"t":{}.{},"type":"end"}}"#, t / 10, t % 10)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;

    // Through the capture side, which drops what it observes from the cutoff on.
    fn feed(log: &mut Writer<Vec<u8>>, observed: Vec<(Instant, Event)>, end: Instant) {
        let (tx, rx) = mpsc::sync_channel(64);
        let capture = Capture { clock: Clock::default(), tx, tick: Duration::ZERO };
        #[cfg(windows)]
        capture.clock.end.end(end, None);
        #[cfg(target_os = "linux")]
        capture.clock.end.set(end).unwrap();
        for (at, event) in observed {
            capture.send(at, event).unwrap();
        }
        rx.try_iter().for_each(|sample| log.sample(sample).unwrap());
    }

    #[test]
    fn lines_follow_the_video_clock_and_keep_every_button_and_wheel_step() {
        let origin = Instant::now();
        let end = origin + Duration::from_millis(5);
        let mut log = Writer::new(Vec::new(), origin, Path::new("demo.mp4")).unwrap();
        let mut observed = Vec::new();
        let down = Pointer::ButtonDown { button: Button::Left };
        let up = Pointer::ButtonUp { button: Button::Left };
        for (us, pointer, x) in [
            (-1i64, down, 0), (0, Pointer::Move, 10), (1000, Pointer::Move, 11),
            (2000, down, 15), (2010, up, 16),
            (2250, Pointer::Wheel { dx: 0.0, dy: -0.5 }, 16),
            (2300, Pointer::Wheel { dx: 0.25, dy: 0.0 }, 16),
            (4999, Pointer::Move, 17), (5000, down, 18), (5100, up, 19),
        ] {
            let at = origin + Duration::from_micros((us + 1) as u64) - Duration::from_micros(1);
            let event = Event::Pointer(pointer, Position { x, y: -3 });
            observed.push((at, event));
        }
        feed(&mut log, observed, end);
        log.end(end).unwrap();
        assert_eq!(String::from_utf8(log.out).unwrap(), r#"{"type":"header","version":1,"video":"demo.mp4","move_tolerance_px":1}
{"t":0.0,"type":"move","x":10,"y":-3}
{"t":1.0,"type":"move","x":11,"y":-3}
{"t":2.0,"type":"button_down","button":"left","x":15,"y":-3}
{"t":2.1,"type":"button_up","button":"left","x":16,"y":-3}
{"t":2.3,"type":"wheel","dx":0.0,"dy":-0.5,"x":16,"y":-3}
{"t":2.4,"type":"wheel","dx":0.25,"dy":0.0,"x":16,"y":-3}
{"t":5.0,"type":"move","x":17,"y":-3}
{"t":5.0,"type":"end"}
"#);
    }

    #[test]
    fn key_lines_close_repeat_runs_and_follow_focus_after_pending_motion() {
        let origin = Instant::now() + Duration::from_secs(1);
        let end = origin + Duration::from_millis(9);
        let mut log = Writer::new(Vec::new(), origin, Path::new("demo.mp4")).unwrap();
        let mut observed = Vec::new();
        let a = Key { id: 38, code: Some("KeyA"), native: 0x61 };
        let b = Key { id: 56, code: Some("KeyB"), native: 0x62 };
        let c = Key { id: 0x1234, code: None, native: 0 };
        let move_to = |x| Event::Pointer(Pointer::Move, Position { x, y: 6 });
        // A is held from before the origin.
        for (us, event) in [
            (-30, Event::Focus(false)), (-20, Event::Focus(true)), (-15, Event::Key(a, Press::Down)),
            (-10, move_to(5)), (-5, Event::Key(a, Press::Repeat)),
            (1000, move_to(7)), (2000, Event::Key(a, Press::Repeat)), (2500, Event::Key(a, Press::Repeat)),
            (3000, Event::Key(b, Press::Down)), (4000, Event::Key(a, Press::Up)),
            (5000, Event::Key(b, Press::Repeat)), (5500, Event::Key(b, Press::Repeat)),
            (6000, Event::Focus(false)), (6500, Event::Key(b, Press::Up)), (7000, Event::Focus(true)),
            (7500, Event::Key(c, Press::Down)), (8000, Event::Key(c, Press::Repeat)),
            (9000, Event::Key(c, Press::Up)),
        ] {
            let at = if us < 0 { origin - Duration::from_micros(-us as u64) } else { origin + Duration::from_micros(us as u64) };
            observed.push((at, event));
        }
        feed(&mut log, observed, end);
        log.end(end).unwrap();
        assert_eq!(String::from_utf8(log.out).unwrap(), r#"{"type":"header","version":1,"video":"demo.mp4","move_tolerance_px":1}
{"t":0.0,"type":"move","x":5,"y":6}
{"t":0.0,"type":"focus","focused":true}
{"t":1.0,"type":"move","x":7,"y":6}
{"t":3.0,"type":"key_down","code":"KeyB","keysym":98}
{"t":4.0,"type":"key_repeat","code":"KeyA","keysym":97,"from":2.0,"to":2.5,"count":2}
{"t":4.0,"type":"key_up","code":"KeyA","keysym":97}
{"t":6.0,"type":"key_repeat","code":"KeyB","keysym":98,"from":5.0,"to":5.5,"count":2}
{"t":6.0,"type":"focus","focused":false}
{"t":6.5,"type":"key_up","code":"KeyB","keysym":98}
{"t":7.0,"type":"focus","focused":true}
{"t":7.5,"type":"key_down","code":"Unidentified","keysym":0,"scan":4660}
{"t":9.0,"type":"key_repeat","code":"Unidentified","keysym":0,"scan":4660,"from":8.0,"to":8.0,"count":1}
{"t":9.0,"type":"end"}
"#.replace("keysym", NATIVE));
    }

    #[test]
    fn window_keys_need_focus_before_and_at_the_press_and_releases_follow_presses() {
        let (tx, rx) = mpsc::sync_channel(64);
        let capture = Capture { clock: Clock::default(), tx, tick: Duration::from_millis(16) };
        let key = |id| Key { id, code: None, native: 0 };
        let at = Instant::now();
        let mut keys = Keys::default();
        // A monitor target logs every key, including a release of a key held before setup.
        keys.key(&capture, at, key(1), false, true, true).unwrap();
        for down in [true, true, false] {
            keys.key(&capture, at, key(2), down, true, true).unwrap();
        }
        let mut window = Keys::default();
        let mut press = |id, focused, fresh| {
            let open = window.focus(&capture, at, focused).unwrap();
            window.key(&capture, at, key(id), true, open, fresh).unwrap();
        };
        // Focus gained at the press itself, an old message, and a press while unfocused are dropped.
        press(3, false, true);
        press(4, true, true);
        press(5, true, false);
        press(6, true, true);
        // An old repeat is just as ambiguous as an old press.
        press(6, true, false);
        press(6, true, true);
        press(4, true, true);
        press(6, false, true);
        press(7, false, true);
        press(6, true, true);
        for id in [4, 5, 6, 7] {
            window.key(&capture, at, key(id), false, false, false).unwrap();
        }
        let events: Vec<_> = rx.try_iter().map(|sample| match sample.event {
            Event::Key(key, press) => format!("{}{press:?}", key.id),
            Event::Focus(focused) => format!("{focused}"),
            Event::Pointer(..) => unreachable!(),
        }).collect();
        assert_eq!(events, [
            "1Up", "2Down", "2Repeat", "2Up",
            "false", "true", "6Down", "6Repeat", "false", "true", "6Up",
        ]);
    }

    #[cfg(windows)]
    #[test]
    fn a_press_long_after_the_last_one_ends_a_hold_whose_release_was_lost() {
        let (tx, rx) = mpsc::sync_channel(64);
        let capture = Capture { clock: Clock::default(), tx, tick: Duration::ZERO };
        let key = Key { id: 0x1e, code: Some("KeyA"), native: 0x41 };
        let at = Instant::now();
        let press = |keys: &mut Keys, ms, open| {
            keys.end_lost_hold(&capture, at, key, ms, open).unwrap();
            keys.key(&capture, at, key, true, open, true).unwrap();
        };
        let logged = || rx.try_iter().map(|sample| match sample.event {
            Event::Key(_, press) => format!("{press:?}"),
            Event::Focus(focused) => format!("{focused}"),
            Event::Pointer(..) => unreachable!(),
        }).collect::<Vec<_>>();

        // The first wait is the longest autorepeat delay, across the wrap of the tick count.
        let mut keys = Keys::default();
        for ms in [u32::MAX - 499, 1500, 1530, 60_000] {
            press(&mut keys, ms, true);
        }
        keys.key(&capture, at, key, false, true, true).unwrap();
        press(&mut keys, 120_000, true);
        assert_eq!(logged(), ["Down", "Repeat", "Repeat", "Up", "Down", "Up", "Down"]);

        // A key held in another app never had a press in the log.
        let mut window = Keys::default();
        for (ms, focused) in [(0, false), (59_000, true), (60_000, true)] {
            let open = window.focus(&capture, at, focused).unwrap();
            if !focused || open {
                press(&mut window, ms, open);
            }
        }
        assert_eq!(logged(), ["false", "true", "Down"]);

        // The next press goes to another app, so the log must not show when.
        window.focus(&capture, at, false).unwrap();
        press(&mut window, 90_000, false);
        window.key(&capture, at, key, false, false, true).unwrap();
        for ms in [119_000, 120_000] {
            let open = window.focus(&capture, at, true).unwrap();
            if open {
                press(&mut window, ms, open);
            }
        }
        assert_eq!(logged(), ["false", "true", "Down"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn log_times_follow_the_wall_clock_in_both_directions() {
        let wall = std::time::SystemTime::now();
        let step = Duration::from_millis(700);
        assert_eq!(Clock::at(wall + step) - Clock::at(wall), step);
        assert_eq!(Clock::at(wall) - Clock::at(wall - step), step);
        let now = Clock::at(std::time::SystemTime::now());
        assert!(Clock::now().saturating_duration_since(now) < step);
    }

    #[cfg(windows)]
    #[test]
    fn input_after_a_long_sleep_ends_the_log_before_it() {
        let (tx, rx) = mpsc::sync_channel(64);
        let capture = Capture { clock: Clock::default(), tx, tick: Duration::ZERO };
        let asleep = Instant::now();
        capture.send(asleep, Event::Focus(true)).unwrap();
        capture.send(asleep + Duration::from_secs(40), Event::Focus(false)).unwrap();
        assert_eq!(rx.try_iter().count(), 1);
        assert_eq!(capture.clock.end.get(), Some(&asleep));
    }

    #[test]
    fn a_clock_set_back_keeps_later_input_in_order() {
        let origin = Instant::now();
        let mut log = Writer::new(Vec::new(), origin, Path::new("demo.mp4")).unwrap();
        let key = Key { id: 38, code: Some("KeyA"), native: 65 };
        for (at, press) in [(origin + Duration::from_millis(5), Press::Down), (origin - Duration::from_millis(700), Press::Up)] {
            log.sample(Sample { at, event: Event::Key(key, press) }).unwrap();
        }
        let text = String::from_utf8(log.out).unwrap();
        assert!(text.contains(r#"{"t":5.0,"type":"key_down""#) && text.contains(r#"{"t":5.0,"type":"key_up""#), "{text}");
    }

    #[test]
    fn smooth_motion_at_1000_hz_uses_under_one_percent_of_standard_h264() {
        let origin = Instant::now();
        let mut log = Writer::new(Vec::new(), origin, Path::new("demo.mp4")).unwrap();
        let seconds = 60;
        for ms in 0..seconds * 1000 {
            // Each second has a 600 ms minimum-jerk movement followed by a pause.
            let t = (ms % 1000).min(600) as f64 / 600.0;
            let f = t.powi(3) * (10.0 + t * (-15.0 + t * 6.0));
            let f = if ms / 1000 % 2 == 0 { f } else { 1.0 - f };
            let phase = ms as f64 * std::f64::consts::TAU / 100.0;
            let pos = Position {
                x: (100.0 + 800.0 * f + 0.7 * phase.sin()).round() as i32,
                y: (200.0 + 300.0 * f + 0.5 * phase.cos()).round() as i32,
            };
            let event = Event::Pointer(Pointer::Move, pos);
            log.sample(Sample { at: origin + Duration::from_millis(ms), event }).unwrap();
        }
        log.end(origin + Duration::from_secs(seconds)).unwrap();
        assert!((log.out.len() as u64) * 8 * 100 < 15_000_000 * seconds);
    }

    pub(crate) fn test_log() -> InputLog {
        InputLog::spawn(|capture, ready| {
            ready.send(())?;
            while !capture.stopped() {
                capture.send(Instant::now(), Event::Pointer(Pointer::Move, Position { x: 1, y: 2 }))?;
                thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        }, 60, write_log).unwrap()
    }

    fn video(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("pxlspool-input-{label}-{}.mp4", std::process::id()))
    }

    #[test]
    fn no_frame_or_cancelled_start_leaves_no_log_and_late_collisions_never_overwrite() {
        let video = video("collision");
        let mut log = test_log();
        log.activate(&video);
        log.finish().unwrap();
        assert!(!path(&video).exists());
        let log = test_log();
        log.clock.origin.set(Instant::now()).unwrap();
        drop(log);
        assert!(!path(&video).exists());
        let mut log = test_log();
        let mut file = OpenOptions::new().write(true).create_new(true).open(path(&video)).unwrap();
        file.write_all(b"existing").unwrap();
        drop(file);
        log.clock.origin.set(Instant::now()).unwrap();
        log.activate(&video);
        assert!(log.finish().is_err());
        assert_eq!(fs::read(path(&video)).unwrap(), b"existing");
        fs::remove_file(path(&video)).unwrap();
    }

    #[test]
    fn a_long_wait_for_the_first_frame_keeps_the_last_state_and_later_input() {
        let video = video("long-wait");
        let clock = Clock::default();
        // Without a queue, a sent sample has reached the writer.
        let (tx, rx) = mpsc::sync_channel(0);
        let writer = {
            let (clock, video) = (clock.clone(), video.clone());
            thread::spawn(move || write_log(&clock, &video, rx))
        };
        let start = Instant::now();
        let send = |ms, event| {
            let _ = tx.send(Sample { at: start + Duration::from_millis(ms), event });
        };
        send(0, Event::Focus(true));
        for ms in 0..70_000 {
            send(ms, Event::Pointer(Pointer::Move, Position { x: ms as i32, y: 0 }));
        }
        // The encoder's setup puts the origin before input that has already arrived.
        let origin = start + Duration::from_millis(60_000);
        clock.origin.set(origin).unwrap();
        let click = Pointer::ButtonDown { button: Button::Left };
        send(70_005, Event::Pointer(click, Position { x: 9, y: 9 }));
        let end = start + Duration::from_millis(70_010);
        #[cfg(windows)]
        clock.end.end(end, None);
        #[cfg(target_os = "linux")]
        clock.end.set(end).unwrap();
        drop(tx);
        writer.join().unwrap().unwrap();
        let text = fs::read_to_string(path(&video)).unwrap();
        fs::remove_file(path(&video)).unwrap();
        let lines: Vec<_> = text.lines().skip(1).collect();
        assert_eq!(lines, [
            r#"{"t":0.0,"type":"focus","focused":true}"#,
            r#"{"t":0.0,"type":"move","x":60000,"y":0}"#,
            r#"{"t":9999.0,"type":"move","x":69999,"y":0}"#,
            r#"{"t":10005.0,"type":"button_down","button":"left","x":9,"y":9}"#,
            r#"{"t":10010.0,"type":"end"}"#,
        ]);
    }

    #[test]
    fn a_stop_before_the_first_frame_is_ready_still_writes_the_log() {
        let video = video("late-origin");
        let mut log = test_log();
        log.activate(&video);
        log.clock.stop();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !log.workers[0].is_finished() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        // Leave the writer time to see the closed queue before the video sets its origin.
        thread::sleep(Duration::from_millis(100));
        log.clock.origin.set(Instant::now()).unwrap();
        log.finish().unwrap();
        let text = fs::read_to_string(path(&video)).unwrap();
        assert!(text.starts_with(r#"{"type":"header""#), "{text}");
        assert!(text.trim_end().ends_with(r#"{"t":0.0,"type":"end"}"#), "{text}");
        fs::remove_file(path(&video)).unwrap();
    }

    #[test]
    fn bounded_wait_abandons_a_blocked_writer_and_worker_exit_ends_the_next_log() {
        let (release, blocked) = mpsc::channel();
        let (entered, writing) = mpsc::channel();
        let (unregistered, stopped) = mpsc::channel();
        let mut log = InputLog::spawn(move |capture, ready| {
            ready.send(())?;
            while !capture.stopped() {
                thread::sleep(Duration::from_millis(1));
            }
            unregistered.send(())?;
            Ok(())
        }, 60, move |clock, video, rx| {
            entered.send(()).unwrap();
            blocked.recv().unwrap();
            write_log(clock, video, rx)
        }).unwrap();
        log.clock.origin.set(Instant::now()).unwrap();
        log.activate(&video("blocked"));
        writing.recv_timeout(Duration::from_secs(2)).unwrap();
        let now = Instant::now();
        assert!(log.wait(Duration::from_millis(50)).unwrap_err().contains("Timed out"));
        assert!(now.elapsed() < Duration::from_secs(1));
        stopped.recv_timeout(Duration::from_secs(1)).unwrap();
        drop(log);
        let video = video("guard");
        let mut next = test_log();
        next.activate(&video);
        next.clock.origin.set(Instant::now()).unwrap();
        drop(EndGuard(next.clock.clone()));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !next.workers.iter().all(JoinHandle::is_finished) {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        next.finish().unwrap();
        assert!(fs::read_to_string(path(&video)).unwrap().ends_with("\"type\":\"end\"}\n"));
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(path(&video)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        fs::remove_file(path(&video)).unwrap();
        release.send(()).unwrap();
    }
}
