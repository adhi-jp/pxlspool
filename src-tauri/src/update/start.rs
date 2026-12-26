// What a start does with a prepared update, before it claims the instance.

use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind, Read};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use semver::Version;

use super::files::{Locked, Stage};
use super::{Installation, LOCK_WAIT};
use crate::ipc;

// Started by another version, after an exchange or a way back. It never exchanges files again.
pub const UPDATED_ARG: &str = "--updated";
// Started by the running app, which is about to end.
pub const RESTARTED_ARG: &str = "--restarted";
// Check again as the program at the public path after an interrupted rollback.
const RESTORED_ARG: &str = "--restored";

#[derive(Debug, PartialEq)]
pub(super) enum Decision {
    GoOn,
    Busy,
    // Take the lock and look again.
    Lock,
    Exchange,
    // This process still is the old version, but the files are already the new one.
    Run,
    PutBack,
    // This process is the new version, which has not reached the end of its setup yet.
    Count,
    // It has failed too often. Put the old version back and run it.
    TakeBack,
}

// Asks the three questions only when an update waits or has just been installed, and who holds the
// name only under the lock: the question takes the name for a moment on Linux, and another start
// must not go on because of that while this one exchanges the files. Without the lock, `exchanged`
// is None.
pub(super) fn decide(
    stage: Option<&Stage>,
    own: &Version,
    updated: bool,
    exchanged: Option<bool>,
    wanted: impl FnOnce() -> bool,
    can_go_back: impl FnOnce() -> bool,
    held: impl FnOnce() -> bool,
) -> Decision {
    let installed = stage.is_some_and(|stage| stage.version == *own);
    // Without a state after the wait for the lock, another start has installed the update and the
    // new version has already cleaned up.
    let waits = stage.map_or(exchanged.is_some(), |stage| stage.version > *own);
    let already_exchanged = exchanged == Some(true) && stage.is_some();
    if !(installed && can_go_back() || waits && !updated && (already_exchanged || wanted())) {
        return Decision::GoOn;
    }
    let Some(exchanged) = exchanged else { return Decision::Lock };
    let decision = match stage {
        Some(stage) if installed && stage.never_starts() => Decision::TakeBack,
        Some(_) if installed => Decision::Count,
        Some(stage) if !exchanged && stage.given_up() => Decision::PutBack,
        Some(_) if !exchanged => Decision::Exchange,
        _ => Decision::Run,
    };
    if !held() {
        decision
    } else if decision == Decision::Count {
        Decision::GoOn
    } else {
        Decision::Busy
    }
}

#[derive(Debug)]
pub enum StartError {
    Busy,
    Incomplete(String),
}

fn incomplete(reason: impl std::fmt::Display) -> StartError {
    StartError::Incomplete(reason.to_string())
}

fn require_idle(system: &System<'_>) -> Result<(), StartError> {
    if (system.held)() { Err(StartError::Busy) } else { Ok(()) }
}

// An existing instance can receive Show if recovery cannot inspect its files.
fn recovery_check<T>(system: &System<'_>, result: io::Result<T>) -> Result<T, StartError> {
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            require_idle(system)?;
            Err(incomplete(error))
        }
    }
}

// Returns when this process is to go on as the version it is. The caller keeps the lock until it
// has claimed the instance, so that no other start exchanges the files under it.
pub fn begin(
    installation: &Installation,
    arguments: &[OsString],
    auto_update: impl Fn() -> bool,
) -> Result<Option<Locked>, StartError> {
    let system = System {
        auto_update: &auto_update,
        updates_itself: &|| installation.updates_itself(),
        // Without an answer, the claim finds out as it does without an update.
        held: &|| ipc::name_is_held().unwrap_or(true),
        run: &|restored| run_other(installation, arguments, restored),
    };
    let updated = arguments.iter().any(|argument| argument == UPDATED_ARG);
    let restarted = arguments.iter().any(|argument| argument == RESTARTED_ARG);
    let restored = arguments.iter().any(|argument| argument == RESTORED_ARG);
    begin_on(&system, installation, updated, restarted, restored, LOCK_WAIT)
}

// What a start asks the system, and how it starts the program that is now in the installation. That
// returns only if it fails.
pub(super) struct System<'a> {
    pub auto_update: &'a dyn Fn() -> bool,
    pub updates_itself: &'a dyn Fn() -> bool,
    pub held: &'a dyn Fn() -> bool,
    pub run: &'a dyn Fn(bool) -> io::Error,
}

pub(super) fn begin_on(
    system: &System,
    installation: &Installation,
    updated: bool,
    restarted: bool,
    restored: bool,
    wait: Duration,
) -> Result<Option<Locked>, StartError> {
    if !(system.updates_itself)() {
        return Ok(None);
    }
    let area = &installation.area;
    #[cfg(target_os = "linux")]
    if let Err(error) = area.update_writable() {
        log_error!("Ignoring the update storage: {error}");
        return Ok(None);
    }
    let own = &installation.version;
    // An update can appear between the first look and the claim.
    let pending = decide(
        area.stage().as_ref(),
        own,
        updated,
        None,
        system.auto_update,
        || area.has_old_program().unwrap_or(false),
        system.held,
    ) == Decision::Lock;
    let lock = match area.lock(wait) {
        Ok(lock) => lock,
        Err(error) if error.kind() == ErrorKind::WouldBlock => return Err(StartError::Busy),
        Err(error) => {
            #[cfg(target_os = "linux")]
            if let Err(error) = area.update_writable() {
                log_error!("Ignoring the update storage: {error}");
                return Ok(None);
            }
            let stage = area.stage();
            let manual_install = stage.as_ref().is_some_and(|stage| stage.version < *own);
            #[cfg(windows)]
            let manual_install = manual_install
                || !updated && matches!(area.installed_version_matches(own), Ok(Some(true)));

            // If the last staged file disappeared, new can be empty even with the
            // original program in place. Only block a read-only start on positive evidence.
            let backups = || {
                if stage.as_ref().is_some_and(|stage| stage.version == *own) {
                    area.has_old_program().unwrap_or(false)
                } else {
                    area.has_backup_files().unwrap_or(false)
                }
            };
            if !manual_install
                && (area.restore_marker_exists().unwrap_or(false)
                    || area.is_prepared() && backups()
                    || area.program_was_not_replaced().unwrap_or(false))
            {
                require_idle(system)?;
                return Err(incomplete(format!("Could not lock the interrupted update: {error}")));
            }
            log_error!("Could not lock the installation for updates: {error}");
            return Ok(None);
        }
    };
    if restarted {
        // The system can need a moment to free the name of a process that has ended.
        let end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < end && (system.held)() {
            thread::sleep(Duration::from_millis(50));
        }
    }

    #[cfg(windows)]
    if let Some(matches) = recovery_check(system, area.installed_version_matches(own))? {
        require_idle(system)?;
        if matches && !updated {
            if let Err(error) = lock.finish_manual_install() {
                log_error!("Could not clean up after the manual installation: {error}");
            }
            return Ok(Some(lock));
        }
        recovery_check(system, lock.remove_installed_marker())?;
    }

    let stage = area.stage();
    // A later manual installation supersedes the whole transaction, including the backups.
    let restoring = stage.as_ref().is_none_or(|stage| stage.version >= *own)
        && recovery_check(system, area.restore_marker_exists())?;
    if stage.is_none() {
        if restoring || recovery_check(system, area.has_backup_files())? {
            require_idle(system)?;
            return Err(incomplete("The update journal is missing or unreadable during recovery"));
        }
        if !pending {
            return Ok(Some(lock));
        }
    }

    let installed = stage.as_ref().is_some_and(|stage| stage.version == *own);
    let old_program = installed && recovery_check(system, area.has_old_program())?;
    if old_program && !recovery_check(system, area.is_exchanged())? {
        // A delayed process or a manual copy can have the staged version even before the
        // last replacement. Counting it would permit a rollback with incomplete backups.
        require_idle(system)?;
        return Err(incomplete("The installed program does not match the unfinished exchange"));
    }
    if installed && !old_program && (restoring || !recovery_check(system, area.new_exists())?) {
        require_idle(system)?;
        if restoring && recovery_check(system, area.has_backup_files())? {
            return Err(incomplete("An interrupted restore still has files to put back"));
        }
        if restored {
            // The public program turned out to be the same version, as after a manual repair.
            lock.discard_restore().map_err(incomplete)?;
            return Ok(Some(lock));
        }
        let error = (system.run)(true);
        return Err(incomplete(format!(
            "Could not start the program at the installation path: {error}"
        )));
    }

    let waiting = stage.as_ref().is_some_and(|stage| stage.version > *own);
    let exchanged = waiting && !restoring && recovery_check(system, area.is_exchanged())?;
    // Finish an interrupted rollback even with updates off. With no staged files
    // left, recover if the public program is still the original one.
    let recover = if restoring {
        true
    } else if !waiting {
        false
    } else if exchanged {
        recovery_check(system, area.program_was_not_replaced())?
    } else {
        area.has_backups() && (updated || !(system.auto_update)())
    };
    let decision = if recover {
        require_idle(system)?;
        if old_program { Decision::TakeBack } else { Decision::PutBack }
    } else {
        decide(
            stage.as_ref(),
            own,
            updated,
            Some(exchanged),
            system.auto_update,
            || old_program,
            system.held,
        )
    };
    let put_back = || lock.put_back(&mut |_| Ok(()));
    match (decision, stage.as_ref()) {
        (Decision::Busy, _) => return Err(StartError::Busy),
        (Decision::Exchange, Some(stage)) => {
            if let Err(error) = lock.install(stage, &mut |_| Ok(())) {
                let context = format!("Could not install the update: {error}");
                if area.restore_marker_exists().unwrap_or(true)
                    || area.has_backup_files().unwrap_or(true)
                {
                    return Err(incomplete(context));
                }
                log_error!("{context}");
                return Ok(Some(lock));
            }
        }
        (Decision::Run, _) => {}
        (Decision::PutBack, _) => {
            put_back().map_err(|error| {
                incomplete(format!("Could not put the files of this version back: {error}"))
            })?;
            return Ok(Some(lock));
        }
        (Decision::Count, Some(stage)) => {
            if let Err(error) = lock.count_start(stage) {
                log_error!("Could not count the start of the new version: {error}");
            }
            return Ok(Some(lock));
        }
        (Decision::TakeBack, _) => {
            // The count in the state also tells the restored version whether to try again.
            put_back().map_err(|error| {
                incomplete(format!("Could not go back to the previous version: {error}"))
            })?;
            let error = (system.run)(false);
            return Err(incomplete(format!("Could not start the restored version: {error}")));
        }
        _ => return Ok(Some(lock)),
    }

    let error = (system.run)(false);
    let same_stage = stage.as_ref().is_some_and(|expected| {
        area.stage().is_some_and(|actual| actual.version == expected.version)
    });
    let rollback_error =
        |rollback| incomplete(format!("Could not start the update: {error} / {rollback}"));
    if same_stage && area.has_old_program().map_err(rollback_error)? {
        put_back().map_err(rollback_error)?;
        log_error!("Could not start the update: {error}");
        Ok(Some(lock))
    } else {
        Err(incomplete(format!("Could not start the update: {error}")))
    }
}

pub(super) fn new_arguments(arguments: &[OsString], restored: bool) -> Vec<OsString> {
    let own = [RESTARTED_ARG, UPDATED_ARG, RESTORED_ARG].map(OsStr::new);
    let kept = arguments.iter().filter(|argument| !own.contains(&argument.as_os_str()));
    kept.cloned()
        .chain([UPDATED_ARG.into()])
        .chain(restored.then(|| RESTORED_ARG.into()))
        .collect()
}

// Returns only if the other version could not be started.
#[cfg(target_os = "linux")]
fn run_other(installation: &Installation, arguments: &[OsString], restored: bool) -> io::Error {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let mut command = Command::new(&installation.program);
    command.args(new_arguments(arguments, restored));
    if arguments.iter().any(|argument| argument == RESTARTED_ARG) {
        // Standard input is the used pipe of the old process.
        command.stdin(Stdio::null());
    }
    command.exec()
}

#[cfg(windows)]
fn run_other(installation: &Installation, arguments: &[OsString], restored: bool) -> io::Error {
    match spawn_detached(&installation.program, &new_arguments(arguments, restored)) {
        Ok(process) => {
            super::allow_foreground(process);
            std::process::exit(0)
        }
        Err(error) => error,
    }
}

// Starts a program that inherits no handle, so that a caller who reads the output of this process to
// its end does not wait for the new one. Returns the process ID.
#[cfg(windows)]
fn spawn_detached(program: &std::path::Path, arguments: &[OsString]) -> std::io::Result<u32> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW,
    };

    let name: Vec<u16> = program.as_os_str().encode_wide().chain([0]).collect();
    let mut line = Vec::new();
    push_quoted(&mut line, program.as_os_str());
    for argument in arguments {
        line.push(u16::from(b' '));
        push_quoted(&mut line, argument);
    }
    line.push(0);
    let startup = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, ..Default::default() };
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: name and line are NUL-terminated UTF-16 and outlive the call, which may change line. On
    // success the two handles belong to this function, which closes each of them once.
    unsafe {
        if CreateProcessW(
            name.as_ptr(),
            line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            FALSE,
            0,
            ptr::null(),
            ptr::null(),
            &startup,
            &mut process,
        ) == FALSE
        {
            return Err(std::io::Error::last_os_error());
        }
        CloseHandle(process.hThread);
        CloseHandle(process.hProcess);
    }
    Ok(process.dwProcessId)
}

// Quotes an argument the way the C runtime and Rust read it.
#[cfg(windows)]
fn push_quoted(line: &mut Vec<u16>, argument: &std::ffi::OsStr) {
    use std::os::windows::ffi::OsStrExt;

    let (quote, backslash) = (u16::from(b'"'), u16::from(b'\\'));
    let mut backslashes = 0;
    line.push(quote);
    for unit in argument.encode_wide() {
        if unit == quote {
            line.extend(std::iter::repeat_n(backslash, backslashes + 1));
        }
        backslashes = if unit == backslash { backslashes + 1 } else { 0 };
        line.push(unit);
    }
    line.extend(std::iter::repeat_n(backslash, backslashes));
    line.push(quote);
}

// Waits until the process that started this one with a pipe as standard input has ended. Returns
// false if this process is not to go on.
pub fn wait_for_hand_over() -> bool {
    handed_over(std::io::stdin(), Duration::from_secs(30))
}

// One byte is the consent, the end of the input is the end of the old process.
pub(super) fn handed_over(mut input: impl Read + Send + 'static, limit: Duration) -> bool {
    let (result, wait) = mpsc::channel();
    thread::spawn(move || {
        let mut received = Vec::new();
        let _ = result.send(input.read_to_end(&mut received).is_ok() && !received.is_empty());
    });
    wait.recv_timeout(limit).unwrap_or(false)
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn arguments_are_quoted_for_the_c_runtime() {
        for (argument, expected) in [
            ("--background", r#""--background""#),
            ("", r#""""#),
            ("a b", r#""a b""#),
            (r"C:\a b\", r#""C:\a b\\""#),
            (r#"a"b"#, r#""a\"b""#),
            (r#"a\"b"#, r#""a\\\"b""#),
        ] {
            let mut line = Vec::new();
            super::push_quoted(&mut line, argument.as_ref());
            assert_eq!(String::from_utf16(&line).unwrap(), expected);
        }
    }
}
