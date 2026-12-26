// Finds, downloads and prepares a new version while the app runs. The next start installs it.

mod files;
#[cfg(windows)]
mod registry;
pub mod start;

use std::cell::Cell;
use std::fmt::Display;
use std::future::{poll_fn, Future};
use std::path::PathBuf;
use std::pin::pin;
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::task::Poll;
use std::time::Duration;

use semver::Version;
use serde::Serialize;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_updater::{Error as UpdaterError, Updater, UpdaterBuilder, UpdaterExt};
use tokio::sync::Notify;

use crate::recording::RecordingState;
use crate::settings::SettingsState;
use files::{Area, Failure, PROGRAM};

const RELEASE_PAGE: &str = "https://github.com/adhi-jp/pxlspool/releases/latest";
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const RETRY_INTERVAL: Duration = Duration::from_secs(30 * 60);
const IDLE_INTERVAL: Duration = Duration::from_secs(5);
const LOCK_WAIT: Duration = Duration::from_secs(5);

// The program and its folder. Read once and early, because on Linux the path of the running program
// changes when its file is replaced.
pub struct Installation {
    program: PathBuf,
    area: Area,
    version: Version,
}

impl Installation {
    // None for a build that never looks for updates.
    pub fn find(config: &tauri::Config, version: &Version) -> Option<Self> {
        if cfg!(debug_assertions) || !has_public_key(config) {
            return None;
        }
        Self::at(std::env::current_exe().ok()?, version)
    }

    fn at(program: PathBuf, version: &Version) -> Option<Self> {
        let area = Area::new(program.parent()?.to_path_buf());
        Some(Self { program, area, version: version.clone() })
    }

    // Only what the NSIS installer or the Linux archive created, not a copy or an MSI installation.
    #[cfg(windows)]
    fn updates_itself(&self) -> bool {
        let installer = tauri::utils::platform::bundle_type();
        is_nsis_installation(&self.program, installer, registry::uninstaller())
    }

    #[cfg(target_os = "linux")]
    fn updates_itself(&self) -> bool {
        is_unpacked_archive(&self.program)
    }

    #[cfg(windows)]
    fn resume_install_cleanup(&self, installs: bool) -> std::io::Result<bool> {
        if !self.area.has_installed_marker()? {
            return Ok(true);
        }
        if !installs {
            return Ok(false);
        }
        let lock = self.area.lock(LOCK_WAIT)?;
        if self.area.installed_version_matches(&self.version)? != Some(true) {
            return Ok(false);
        }
        lock.finish_manual_install()?;
        Ok(true)
    }
}

fn has_public_key(config: &tauri::Config) -> bool {
    let key = config.plugins.0.get("updater").and_then(|updater| updater["pubkey"].as_str());
    key.is_some_and(|key| !key.trim().is_empty())
}

#[cfg(windows)]
fn is_nsis_installation(
    program: &std::path::Path,
    installer: Option<tauri::utils::config::BundleType>,
    uninstaller: Option<PathBuf>,
) -> bool {
    let folder = |file: &std::path::Path| std::fs::canonicalize(file.parent()?).ok();
    installer == Some(tauri::utils::config::BundleType::Nsis)
        && program.file_name().is_some_and(|name| name.eq_ignore_ascii_case(PROGRAM))
        && folder(program).is_some()
        && folder(program) == uninstaller.and_then(|uninstaller| folder(&uninstaller))
}

#[cfg(target_os = "linux")]
fn is_unpacked_archive(program: &std::path::Path) -> bool {
    program.file_name().is_some_and(|name| name == PROGRAM)
        && [files::CLI, "licenses/application/Dependencies.txt"]
            .iter()
            .all(|name| program.with_file_name(name).is_file())
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Progress {
    // The next start installs it.
    Ready,
    // This installation cannot install it by itself.
    Available,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Status {
    state: Progress,
    version: String,
}

pub struct Updates {
    installation: Option<Installation>,
    status: Mutex<Option<Status>>,
    setting_changed: Notify,
}

// What the update thread needs to know about the app.
struct Host<'a> {
    // Whether this installation updates itself. Otherwise it only looks for new versions.
    installs: bool,
    auto_update: &'a dyn Fn() -> bool,
    idle: &'a dyn Fn() -> bool,
    // Changes the list of installed apps. The tests must not reach the real one.
    #[cfg(windows)]
    set_display_version: &'a dyn Fn(&Version) -> std::io::Result<()>,
}

impl Updates {
    pub fn new(installation: Option<Installation>) -> Self {
        Self { installation, status: Mutex::default(), setting_changed: Notify::new() }
    }

    pub fn setting_changed(&self) {
        self.setting_changed.notify_one();
    }

    fn status(&self) -> MutexGuard<'_, Option<Status>> {
        match self.status.lock() {
            Ok(status) => status,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn show(&self, state: Progress, version: &Version) {
        *self.status() = Some(Status { state, version: version.to_string() });
    }

    fn ready(&self) -> Option<&Installation> {
        let ready = self.status().as_ref().is_some_and(|status| status.state == Progress::Ready);
        self.installation.as_ref().filter(|_| ready)
    }

    // Returns how long to wait until the next round.
    fn round(&self, installation: &Installation, host: &Host, updater: &Updater) -> Duration {
        #[cfg(windows)]
        if !installation.resume_install_cleanup(host.installs).unwrap_or_else(|error| {
            log_error!("Could not clean up after the manual installation: {error}");
            false
        }) {
            return self.manual_round(installation, host, updater, RETRY_INTERVAL);
        }
        #[cfg(target_os = "linux")]
        if !host.installs || !installation.area.update_writable().unwrap_or_else(|error| {
            log_error!("Ignoring the update storage: {error}");
            false
        }) {
            return self.manual_round(installation, host, updater, CHECK_INTERVAL);
        }
        let result = self.finish(installation, host).and_then(|()| {
            if (host.auto_update)() { self.check(installation, host, updater) } else { Ok(()) }
        });
        // Also when the setting was switched off during the check.
        match result.and(self.forget_if_off(installation, host)) {
            Ok(()) => CHECK_INTERVAL,
            Err(error) => {
                log_error!("Could not update pxlspool: {error}");
                RETRY_INTERVAL
            }
        }
    }

    // A manual check bypasses every operation that uses the local update transaction.
    fn manual_round(
        &self,
        installation: &Installation,
        host: &Host,
        updater: &Updater,
        interval: Duration,
    ) -> Duration {
        let mut status = self.status();
        if status.as_ref().is_some_and(|status| status.state == Progress::Ready) {
            *status = None;
        }
        drop(status);
        let mut wait = interval;
        if (host.auto_update)() {
            let manual = Host { installs: false, ..*host };
            if let Err(error) = self.check(installation, &manual, updater) {
                log_error!("Could not check for updates: {error}");
                wait = RETRY_INTERVAL;
            }
        }
        if !(host.auto_update)() {
            *self.status() = None;
        }
        wait
    }

    // Removes what an installed update has left. The program that installed it, and the CLI that
    // started that one, can still be ending and keep their files in use.
    fn finish(&self, installation: &Installation, host: &Host) -> Result<(), String> {
        let area = &installation.area;
        let Some(stage) = area.stage() else { return Ok(()) };
        if stage.version > installation.version {
            return Ok(());
        }
        // The setup is done, so first of all nothing may take this version back.
        let kept = area.lock(LOCK_WAIT).and_then(|lock| {
            if stage.version < installation.version && host.installs {
                lock.discard_restore()?;
            }
            lock.keep_new_version()
        });
        kept.map_err(|error| format!("Could not keep the new version: {error}"))?;
        if !host.installs {
            return Ok(());
        }
        #[cfg(windows)]
        if let Err(error) = (host.set_display_version)(&installation.version) {
            log_error!("Could not set the version in the list of installed apps: {error}");
        }
        let mut tries = 30;
        while let Err(error) = area.lock(LOCK_WAIT).and_then(|lock| lock.clear()) {
            if tries == 0 {
                return Err(format!("Could not remove the previous version: {error}"));
            }
            tries -= 1;
            std::thread::sleep(Duration::from_secs(1));
        }
        Ok(())
    }

    fn forget_if_off(&self, installation: &Installation, host: &Host) -> Result<(), String> {
        if (host.auto_update)() {
            return Ok(());
        }
        *self.status() = None;
        let area = &installation.area;
        let Some(stage) = area.stage().filter(|_| host.installs) else { return Ok(()) };
        let installed = stage.version <= installation.version;
        let removed = area.lock(LOCK_WAIT).and_then(|lock| {
            if installed { lock.clear() } else { lock.forget() }
        });
        removed.map_err(|error| format!("Could not remove the prepared update: {error}"))
    }

    fn check(&self, installation: &Installation, host: &Host, updater: &Updater) -> Result<(), String> {
        let area = &installation.area;
        // Only another start can finish a failed exchange. Keep the files it needs.
        if host.installs && (area.restoring() || area.has_backups()) {
            if let Some(stage) = area.stage() {
                self.show(Progress::Available, &stage.version);
                return Ok(());
            }
        }
        // Prepare an earlier download offline. A retryable failure must not prevent
        // discovery of a newer release that could replace it.
        let prepared = if host.installs { self.prepare(installation, host) } else { Ok(()) };
        let Some(found) = self.unless_switched_off(host, updater.check()) else { return Ok(()) };
        let Some(update) = found.map_err(text)? else {
            if !host.installs || area.stage().is_none() {
                *self.status() = None;
            }
            return prepared;
        };
        let version = Version::parse(&update.version).map_err(text)?;
        if host.installs && area.stage().is_some_and(|stage| stage.version >= version) {
            return prepared;
        }
        // A manual download must not hide the version the next launch will install.
        let offer_download = || {
            let mut status = self.status();
            if status.as_ref().is_none_or(|status| status.state != Progress::Ready) {
                *status = Some(Status { state: Progress::Available, version: version.to_string() });
            }
        };
        if !host.installs
            || area.lock(LOCK_WAIT).and_then(|lock| lock.check_space(0, !(host.idle)())).is_err()
        {
            offer_download();
            return Ok(());
        }
        let archive = match self.unless_switched_off(host, download(&update)) {
            None => return Ok(()),
            Some(Ok(Some(archive))) => archive,
            Some(Ok(None)) => {
                log_error!("The download of pxlspool {version} is too large");
                offer_download();
                return Ok(());
            }
            Some(Err(
                error @ (UpdaterError::Minisign(_)
                | UpdaterError::Base64(_)
                | UpdaterError::SignatureUtf8(_)
                | UpdaterError::SignedVersionMismatch { .. }),
            )) => {
                log_error!("The signature of pxlspool {version} is wrong: {error}");
                offer_download();
                return Ok(());
            }
            Some(Err(error)) => return Err(text(error)),
        };
        let lock = area.lock(LOCK_WAIT).map_err(text)?;
        if !(host.auto_update)() {
            return Ok(());
        }
        if lock.check_space(archive.len() as u64, !(host.idle)()).is_err() {
            offer_download();
            return Ok(());
        }
        *self.status() = None;
        lock.store(&version, &archive).map_err(text)?;
        drop(lock);
        drop(archive);
        self.prepare(installation, host)
    }

    // Unpacks the stored archive while nothing is recorded.
    fn prepare(&self, installation: &Installation, host: &Host) -> Result<(), String> {
        let area = &installation.area;
        let Some(stage) = area.stage().filter(|_| host.installs) else { return Ok(()) };
        if !stage.given_up() && !area.is_prepared() {
            loop {
                if !(host.auto_update)() {
                    return Ok(());
                }
                if !(host.idle)() {
                    self.wait(IDLE_INTERVAL);
                    continue;
                }
                let lock = area.lock(LOCK_WAIT).map_err(text)?;
                let idle = || (host.idle)() && (host.auto_update)();
                if !idle() {
                    continue;
                }
                match lock.unpack_while(&stage.version, &idle) {
                    Ok(()) => break,
                    Err(Failure::Interrupted) => continue,
                    Err(Failure::Io(error)) => {
                        self.show(Progress::Available, &stage.version);
                        return Err(text(error));
                    }
                    Err(error) => {
                        log_error!("Could not prepare pxlspool {}: {error}", stage.version);
                        lock.give_up(&stage.version).map_err(text)?;
                        self.show(Progress::Available, &stage.version);
                        return Ok(());
                    }
                }
            }
        }
        let state = if stage.given_up() { Progress::Available } else { Progress::Ready };
        self.show(state, &stage.version);
        Ok(())
    }

    // Ends early when the setting changes.
    fn wait(&self, limit: Duration) {
        let _ = tauri::async_runtime::block_on(async {
            tokio::time::timeout(limit, self.setting_changed.notified()).await
        });
    }

    fn unless_switched_off<T>(&self, host: &Host, work: impl Future<Output = T>) -> Option<T> {
        tauri::async_runtime::block_on(async {
            let mut work = pin!(work);
            while (host.auto_update)() {
                let mut changed = pin!(self.setting_changed.notified());
                let result = poll_fn(|context| match work.as_mut().poll(context) {
                    Poll::Ready(result) => Poll::Ready(Some(result)),
                    Poll::Pending => changed.as_mut().poll(context).map(|()| None),
                });
                if let Some(result) = result.await {
                    return Some(result);
                }
            }
            None
        })
    }
}

// The plugin buffers the entire archive for verification. Its progress callback cannot
// cancel a download, so stop at the next poll boundary. Several chunks can arrive per poll.
async fn download(update: &tauri_plugin_updater::Update) -> Result<Option<Vec<u8>>, UpdaterError> {
    const LIMIT: u64 = 256 * 1024 * 1024;
    let mut received = 0u64;
    let too_large = Cell::new(false);
    let progress = |bytes: usize, total: Option<u64>| {
        received = received.saturating_add(bytes as u64);
        too_large.set(received > LIMIT || total.is_some_and(|size| size > LIMIT));
    };
    let mut download = pin!(update.download(progress, || {}));
    poll_fn(|context| {
        let result = download.as_mut().poll(context);
        if too_large.get() {
            Poll::Ready(Ok(None))
        } else {
            result.map(|result| result.map(Some))
        }
    })
    .await
}

fn text(error: impl Display) -> String {
    error.to_string()
}

fn updater(app: &AppHandle) -> UpdaterBuilder {
    app.updater_builder().configure_client(|client| {
        client
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(60))
            .timeout(Duration::from_secs(30 * 60))
    })
}

// `claimed` is false for the Windows app without a pipe. Another pxlspool may run beside it.
pub fn spawn(app: &AppHandle, claimed: bool) {
    if app.state::<Updates>().installation.is_none() {
        return;
    }
    let app = app.clone();
    let thread = std::thread::Builder::new().name("pxlspool-update".to_string()).spawn(move || {
        let updates = app.state::<Updates>();
        let Some(installation) = &updates.installation else { return };
        let updater = match updater(&app).build() {
            Ok(updater) => updater,
            Err(error) => {
                log_error!("Could not look for updates: {error}");
                return;
            }
        };
        let host = Host {
            installs: claimed && installation.updates_itself(),
            auto_update: &|| app.state::<SettingsState>().lock().auto_update,
            idle: &|| app.state::<RecordingState>().is_idle(),
            #[cfg(windows)]
            set_display_version: &registry::set_display_version,
        };
        loop {
            let wait = updates.round(installation, &host, &updater);
            updates.wait(wait);
        }
    });
    if let Err(error) = thread {
        log_error!("Could not start the update thread: {error}");
    }
}

#[tauri::command]
pub fn update_status(updates: State<'_, Updates>) -> Option<Status> {
    updates.status().clone()
}

#[tauri::command(async)]
pub fn open_release_page() -> Result<(), String> {
    tauri_plugin_opener::open_url(RELEASE_PAGE, None::<&str>)
        .map_err(|error| format!("Could not open the release page: {error}"))
}

#[tauri::command(async)]
pub fn restart_for_update(app: AppHandle, updates: State<'_, Updates>) -> Result<(), String> {
    let ready = || updates.ready().filter(|_| app.state::<SettingsState>().lock().auto_update);
    let Some(installation) = ready() else {
        return Err(not_started("No update is ready"));
    };
    let recording = app.state::<RecordingState>();
    if !recording.is_idle() {
        return Err(RECORDING.to_string());
    }
    let mut command = Command::new(&installation.program);
    command.arg(start::RESTARTED_ARG);
    hand_over(command, || {
        if ready().is_none() {
            return Err(not_started("No update is ready"));
        }
        recording.begin_closing_if_idle().map_err(|_| RECORDING.to_string())
    })?;
    crate::close_from_cli(&app);
    Ok(())
}

const RECORDING: &str = "Cannot restart while recording";

fn not_started(detail: impl Display) -> String {
    format!("Could not start the new version: {detail}")
}

// Starts the program that goes on when this process has ended. It waits for one byte and then for the
// end of its input, so nothing stays behind if this process does not close after all.
fn hand_over(
    mut command: Command,
    begin_closing: impl FnOnce() -> Result<bool, String>,
) -> Result<(), String> {
    let mut child = command.stdin(Stdio::piped()).spawn().map_err(not_started)?;
    let mut pipe = child.stdin.take().expect("piped stdin");
    // The child still waits for EOF. A broken pipe must leave this process usable.
    let sent = std::io::Write::write_all(&mut pipe, &[1]).map_err(not_started);
    let refusal = match sent.and_then(|()| begin_closing()) {
        Ok(true) => {
            #[cfg(windows)]
            allow_foreground(child.id());
            // Only the end of this process closes the pipe.
            std::mem::forget(pipe);
            return Ok(());
        }
        Ok(false) => not_started("pxlspool is closing"),
        Err(error) => error,
    };
    let _ = child.kill();
    let _ = child.wait();
    drop(pipe);
    Err(refusal)
}

// Lets a program that this one started bring its window to the front. Without a user action in this
// process there is nothing to pass on, and the call fails.
#[cfg(windows)]
fn allow_foreground(process: u32) {
    // SAFETY: only a process ID is passed.
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(process) };
}

#[cfg(test)]
mod tests;
