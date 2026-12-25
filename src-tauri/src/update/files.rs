// The files of an installation and the folder beside them that holds a prepared update. Both are on
// one file system, so a file changes hands with a hard link and a rename, and its public name never
// disappears.

use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use semver::Version;
use serde::{Deserialize, Serialize};
use tar::EntryType;

#[cfg(windows)]
pub const PROGRAM: &str = "pxlspool.exe";
#[cfg(target_os = "linux")]
pub const PROGRAM: &str = "pxlspool";
#[cfg(windows)]
pub const CLI: &str = "pxlspool-cli.exe";
#[cfg(target_os = "linux")]
pub const CLI: &str = "pxlspool-cli";
#[cfg(windows)]
const REQUIRED: &[&str] = &[PROGRAM, CLI, "ffmpeg.exe"];
#[cfg(target_os = "linux")]
const REQUIRED: &[&str] = &[PROGRAM, CLI];
#[cfg(windows)]
const SYSTEM: &str = "windows-x64";
#[cfg(target_os = "linux")]
const SYSTEM: &str = "linux-x64";

const FOLDER: &str = ".update";
const STATE: &str = "state.json";
const ARCHIVE: &str = "archive.tar.gz";
// Being written, or the old program that is no longer needed.
const PART: &str = "part";
// Being unpacked, or no longer needed.
const UNPACK: &str = "unpack";
// Complete when it appears. An exchange moves its files out, so without files it is done.
const NEW: &str = "new";
// Renamed from NEW before restoring the first file. Its presence prevents cleanup.
const RESTORING: &str = "restoring";
// Links to the files that an exchange replaced.
const OLD: &str = "old";
// Empty files that name what an exchange added.
const ADDED: &str = "added";

const MAX_ATTEMPTS: u32 = 3;
const START_LIMIT: Duration = Duration::from_secs(5);

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Stage {
    pub version: Version,
    pub attempts: u32,
    // Starts of this version after its exchange. None of them has reached the end of the setup.
    #[serde(default)]
    pub starts: u32,
}

impl Stage {
    pub fn given_up(&self) -> bool {
        self.attempts >= MAX_ATTEMPTS || self.never_starts()
    }

    pub fn never_starts(&self) -> bool {
        self.starts >= MAX_ATTEMPTS
    }
}

#[derive(Debug)]
pub enum Failure {
    // The archive itself is wrong. Another attempt cannot help.
    Refused(String),
    Interrupted,
    Io(io::Error),
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(reason) => write!(formatter, "The archive was refused: {reason}"),
            Self::Interrupted => formatter.write_str("Update preparation was interrupted"),
            Self::Io(error) => error.fmt(formatter),
        }
    }
}

fn refused(reason: impl fmt::Display) -> Failure {
    Failure::Refused(reason.to_string())
}

// A disk read can fail partway through a stream. Only format errors rule out this release.
fn archive_error(error: io::Error) -> Failure {
    use std::error::Error;
    let mut cause: &(dyn Error + 'static) = &error;
    loop {
        if cause.downcast_ref::<io::Error>().is_some_and(|e| e.raw_os_error().is_some()) {
            return Failure::Io(error);
        }
        let Some(source) = cause.source() else { return refused(error) };
        cause = source;
    }
}

// Tests stop an exchange before any of its steps.
pub type Step<'a> = &'a mut dyn FnMut(&Path) -> io::Result<()>;

#[derive(Clone)]
pub struct Area {
    installation: PathBuf,
    #[cfg(all(windows, test))]
    pub skip_probe: bool,
}

impl Area {
    pub fn new(installation: PathBuf) -> Self {
        Self {
            installation,
            #[cfg(all(windows, test))]
            skip_probe: false,
        }
    }

    fn at(&self, name: &str) -> PathBuf {
        // A trailing separator would make symlink_metadata follow the last link on Linux.
        let folder = self.installation.join(FOLDER);
        if name.is_empty() {
            folder
        } else {
            folder.join(name)
        }
    }

    pub fn stage(&self) -> Option<Stage> {
        check_directory(&self.at("")).ok()?;
        check_file(&self.at(STATE)).ok()?;
        serde_json::from_slice(&fs::read(self.at(STATE)).ok()?).ok()
    }

    pub fn restoring(&self) -> bool {
        self.at(RESTORING).try_exists().unwrap_or(true)
    }

    pub fn has_backups(&self) -> bool {
        [OLD, ADDED].iter().any(|name| self.at(name).try_exists().unwrap_or(true))
    }

    // Whether files wait for an exchange.
    pub fn is_prepared(&self) -> bool {
        files_below(&self.at(NEW)).is_ok_and(|files| !files.is_empty())
    }

    pub fn is_exchanged(&self) -> bool {
        self.at(NEW).is_dir() && files_below(&self.at(NEW)).is_ok_and(|files| files.is_empty())
    }

    // Whether the version before this one can be put back.
    pub fn has_old_program(&self) -> bool {
        self.at(OLD).join(PROGRAM).exists()
    }

    pub fn lock(&self, wait: Duration) -> io::Result<Locked> {
        fs::create_dir_all(self.at(""))?;
        check_directory(&self.at(""))?;
        check_file(&self.at("lock"))?;
        let file =
            OpenOptions::new().create(true).truncate(false).write(true).open(self.at("lock"))?;
        let end = Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Locked { area: self.clone(), file }),
                Err(TryLockError::WouldBlock) if Instant::now() < end => {
                    sleep(Duration::from_millis(50));
                }
                Err(TryLockError::WouldBlock) => return Err(ErrorKind::WouldBlock.into()),
                Err(error) => return Err(error.into()),
            }
        }
    }
}

// Whatever writes into the update folder or exchanges files needs this.
pub struct Locked {
    area: Area,
    #[cfg_attr(windows, allow(dead_code))]
    file: File,
}

impl Locked {
    pub fn check_space(&self, bytes: u64, recording: bool) -> io::Result<()> {
        #[cfg(windows)]
        let free = crate::disk::available(&self.area.installation)?;
        #[cfg(target_os = "linux")]
        let free = crate::disk::available(&self.file)?;
        if !crate::disk::room_for_update(free, bytes, recording) {
            return Err(io::Error::new(
                ErrorKind::StorageFull,
                "Too little free space to prepare the update",
            ));
        }
        Ok(())
    }

    // Replaces everything that was prepared before.
    pub fn store(&self, version: &Version, archive: &[u8]) -> io::Result<()> {
        self.forget()?;
        self.write(ARCHIVE, archive)?;
        self.save(&Stage { version: version.clone(), attempts: 0, starts: 0 }).inspect_err(|_| {
            if self.area.stage().is_none() {
                let _ = remove(&self.area.at(ARCHIVE));
            }
        })
    }

    pub fn give_up(&self, version: &Version) -> io::Result<()> {
        self.save(&Stage { version: version.clone(), attempts: MAX_ATTEMPTS, starts: 0 })
    }

    pub fn count_start(&self, stage: &Stage) -> io::Result<()> {
        self.save(&Stage { starts: stage.starts + 1, ..stage.clone() })
    }

    // Only after a later version was installed by hand.
    pub fn discard_restore(&self) -> io::Result<()> {
        remove(&self.area.at(RESTORING))
    }

    // After this, the old version is never put back, whatever happens to its other files. A rename
    // is one step, needs no space and works while the old program still runs.
    pub fn keep_new_version(&self) -> io::Result<()> {
        if self.area.restoring() {
            return Err(io::Error::other("The previous version is still being restored"));
        }
        if self.area.has_old_program() {
            check_directory(&self.area.at(OLD))?;
            let program = Path::new(OLD).join(PROGRAM);
            replace(&self.area.at("").join(&program), &self.area.at(PART))?;
            sync_folders(&self.area.at(""), &[program])?;
        }
        Ok(())
    }

    fn save(&self, stage: &Stage) -> io::Result<()> {
        self.write(STATE, &serde_json::to_vec(stage)?)
    }

    fn write(&self, name: &str, contents: &[u8]) -> io::Result<()> {
        let temporary = self.area.at(PART);
        remove(&temporary)?;
        write_synced(&temporary, contents)
            .and_then(|()| replace(&temporary, &self.area.at(name)))
            .inspect_err(|_| {
                let _ = remove(&temporary);
            })?;
        sync_folders(&self.area.at(""), &[PathBuf::from(name)])
    }

    // Only startup can restore files. A running app may still need them for a recording.
    pub fn forget(&self) -> io::Result<()> {
        if self.area.has_backups() {
            return Err(io::Error::other("The exchange must finish at the next start"));
        }
        self.clear()
    }

    // The state goes last and only after the rest, so that whatever is left is tried again.
    pub fn clear(&self) -> io::Result<()> {
        self.clear_in_steps(&mut |_| Ok(()))
    }

    pub fn clear_in_steps(&self, step: Step) -> io::Result<()> {
        self.keep_new_version()?;
        step(Path::new(NEW))?;
        self.discard_new()?;
        for name in [OLD, ADDED, ARCHIVE, PART, STATE] {
            step(Path::new(name))?;
            remove(&self.area.at(name))?;
        }
        Ok(())
    }

    // Takes the name away first, because a folder that is only partly deleted looks like an exchange
    // that was stopped.
    fn discard_new(&self) -> io::Result<()> {
        remove(&self.area.at(UNPACK))?;
        if self.area.at(NEW).exists() {
            replace(&self.area.at(NEW), &self.area.at(UNPACK))?;
            remove(&self.area.at(UNPACK))?;
        }
        Ok(())
    }

    pub fn unpack(&self, version: &Version) -> Result<(), Failure> {
        self.unpack_while(version, &|| true)
    }

    pub fn unpack_while(&self, version: &Version, idle: &dyn Fn() -> bool) -> Result<(), Failure> {
        if self.area.restoring() {
            return Err(io::Error::other("The previous version is still being restored").into());
        }
        self.discard_new()?;
        self.unpack_archive(version, idle).inspect_err(|_| {
            let _ = remove(&self.area.at(UNPACK));
        })
    }

    fn unpack_archive(&self, version: &Version, idle: &dyn Fn() -> bool) -> Result<(), Failure> {
        check_file(&self.area.at(ARCHIVE))?;
        let archive = io::BufReader::new(File::open(self.area.at(ARCHIVE))?);
        let folder = self.area.at(UNPACK);
        fs::create_dir(&folder)?;
        let check = || if idle() { Ok(()) } else { Err(Failure::Interrupted) };
        self.extract(archive, &format!("pxlspool-{version}-{SYSTEM}"), &folder, &check)?;
        check()?;
        #[cfg(all(windows, test))]
        let probe = !self.area.skip_probe;
        #[cfg(not(all(windows, test)))]
        let probe = true;
        if probe {
            check_start(&folder.join(PROGRAM), START_LIMIT)?;
        }
        check()?;
        sync_folders(&folder, &files_below(&folder)?)?;
        replace(&folder, &self.area.at(NEW))?;
        Ok(sync_folders(&self.area.at(""), &[PathBuf::from(NEW)])?)
    }

    // Counts the attempt, then exchanges all files or none.
    pub fn install(&self, stage: &Stage, step: Step) -> Result<(), Failure> {
        if self.area.restoring() {
            self.put_back(&mut |_| Ok(()))?;
        }
        self.save(&Stage { attempts: stage.attempts + 1, ..stage.clone() })?;
        if !self.area.is_prepared() {
            self.unpack(&stage.version).inspect_err(|error| {
                if matches!(error, Failure::Refused(_)) {
                    let _ = self.give_up(&stage.version);
                }
            })?;
        }
        self.exchange(step).map_err(|error| match self.put_back(&mut |_| Ok(())) {
            Ok(()) => error.into(),
            Err(rollback) => io::Error::other(format!("{error} / {rollback}")).into(),
        })
    }

    // Goes on where a stopped exchange ended: a file that no longer waits is done, and a link that
    // exists already holds the old file.
    fn exchange(&self, step: Step) -> io::Result<()> {
        let [new, old, added] = [NEW, OLD, ADDED].map(|name| self.area.at(name));
        for name in REQUIRED {
            // A virus scanner can take a file away.
            if !new.join(name).exists() && !old.join(name).exists() {
                return Err(io::Error::other(format!("{name} is missing in the prepared update")));
            }
        }
        let mut files = files_below(&new)?;
        // Refuse redirected or non-file destinations before replacing anything. A backup
        // of a link would prevent the rollback from reading the rest of the backups.
        for file in &files {
            check_target(&self.area.installation, file)?;
            check_target(&self.area.at(""), &Path::new(OLD).join(file))?;
            check_target(&self.area.at(""), &Path::new(ADDED).join(file))?;
        }
        files.sort_by_key(|file| order(file));
        for file in &files {
            let public = self.area.installation.join(file);
            step(file)?;
            let backup = if public.try_exists()? {
                link(&public, &old.join(file))?;
                OLD
            } else {
                create_parent(&added.join(file))?;
                File::create(added.join(file))?;
                ADDED
            };
            sync_folders(&self.area.at(""), &[Path::new(backup).join(file)])?;
            step(file)?;
            create_parent(&public)?;
            replace(&new.join(file), &public)?;
        }
        sync_folders(&self.area.installation, &files)
    }

    // Restore the program first so the next launch can resume with the old version.
    // A backup disappears only once the corresponding public file has been restored.
    pub fn put_back(&self, step: Step) -> io::Result<()> {
        let restoring = self.area.at(RESTORING);
        if self.area.at(NEW).try_exists()? {
            replace(&self.area.at(NEW), &restoring)?;
            sync_folders(&self.area.at(""), &[PathBuf::from(RESTORING)])?;
        }
        let [old, added, unpack] = [OLD, ADDED, UNPACK].map(|name| self.area.at(name));
        let mut files = files_below(&old)?;
        files.sort_by_key(|file| std::cmp::Reverse(order(file)));
        let mut result = Ok(());
        for file in &files {
            step(file)?;
            check_parents(&self.area.installation, file)?;
            let public = self.area.installation.join(file);
            check_parents(&self.area.at(""), &Path::new(UNPACK).join(file))?;
            // Windows replaces the file of a running program only if it has a second link.
            let _ = link(&public, &unpack.join(file));
            let restored = replace(&old.join(file), &public);
            // Without the old program the other old files are of no use.
            if restored.is_err() && file == Path::new(PROGRAM) {
                return restored;
            }
            result = result.and(restored);
        }
        for file in files_below(&added)? {
            step(&file)?;
            check_parents(&self.area.installation, &file)?;
            if let Err(error) = fs::remove_file(self.area.installation.join(&file)) {
                if error.kind() != ErrorKind::NotFound {
                    return Err(error);
                }
            }
            remove(&added.join(&file))?;
        }
        sync_folders(&self.area.installation, &files)?;
        // A file still in use goes with the next update.
        let _ = remove(&unpack);
        result?;
        remove(&old)?;
        remove(&added)?;
        remove(&restoring)
    }

    fn extract(
        &self,
        archive: impl Read,
        top: &str,
        folder: &Path,
        check: &dyn Fn() -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let mut archive = tar::Archive::new(GzDecoder::new(archive));
        let mut buffer = vec![0; 128 * 1024];
        for entry in archive.entries().map_err(archive_error)? {
            check()?;
            let mut entry = entry.map_err(archive_error)?;
            let name = entry.path().map_err(archive_error)?.into_owned();
            let mut parts = name.components();
            let inside = parts.next() == Some(Component::Normal(top.as_ref()));
            // Look at the rest by itself: on Windows, C:x is a name behind a folder and a drive in front.
            let path = parts.as_path();
            if !inside || !path.components().all(|part| matches!(part, Component::Normal(_))) {
                return Err(refused(format!("{} is not inside {top}", name.display())));
            }
            let target = folder.join(path);
            match entry.header().entry_type() {
                EntryType::Directory => fs::create_dir_all(target)?,
                EntryType::Regular => {
                    self.check_space(entry.size(), false)?;
                    create_parent(&target)?;
                    let program = [PROGRAM, CLI].iter().any(|name| path == Path::new(name));
                    let mut file =
                        File::create_new(&target).map_err(|error| match error.kind() {
                            ErrorKind::AlreadyExists => {
                                refused(format!("{} occurs twice", name.display()))
                            }
                            _ => error.into(),
                        })?;
                    loop {
                        check()?;
                        let read = entry.read(&mut buffer).map_err(archive_error)?;
                        if read == 0 {
                            break;
                        }
                        file.write_all(&buffer[..read])?;
                    }
                    sync_file(file, program)?;
                }
                _ => return Err(refused(format!("{} is no file and no folder", name.display()))),
            }
        }
        // Reading to the end checks the checksum.
        let mut gzip = archive.into_inner();
        loop {
            check()?;
            if gzip.read(&mut buffer).map_err(archive_error)? == 0 {
                break;
            }
        }
        match REQUIRED.iter().find(|name| !folder.join(name).is_file()) {
            Some(name) => Err(refused(format!("{name} is missing"))),
            None => Ok(()),
        }
    }
}

// Missing libraries can stop the new program before it counts a failed start on either platform.
pub fn check_start(program: &Path, limit: Duration) -> Result<(), Failure> {
    use std::process::{Command, Stdio};

    let mut command = Command::new(program);
    command.arg("--version").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // Without this process nobody would end a program that hangs.
    #[cfg(target_os = "linux")]
    crate::recording::kill_with_this_thread(&mut command);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let end = Instant::now() + limit;
    let mut child = loop {
        #[cfg(windows)]
        let started = start_without_dialog(&mut command);
        #[cfg(target_os = "linux")]
        let started = command.spawn();
        match started {
            Ok(child) => break child,
            // Another thread is starting a process, which still holds the file open for writing.
            Err(error) if error.kind() == ErrorKind::ExecutableFileBusy && Instant::now() < end => {
                sleep(Duration::from_millis(10));
            }
            #[cfg(windows)]
            Err(error)
                if error.kind() == ErrorKind::PermissionDenied
                    || matches!(error.raw_os_error(), Some(32 | 33)) =>
            {
                return Err(error.into())
            }
            Err(error) => return Err(refused(format!("{PROGRAM} does not start here: {error}"))),
        }
    };
    loop {
        match child.try_wait()? {
            Some(status) if status.success() => return Ok(()),
            Some(status) => {
                return Err(refused(format!("{PROGRAM} does not start here ({status})")));
            }
            None if Instant::now() < end => sleep(Duration::from_millis(10)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                #[cfg(windows)]
                return Err(io::Error::new(ErrorKind::TimedOut, "Update launch timed out").into());
                #[cfg(target_os = "linux")]
                return Err(refused(format!("{PROGRAM} hangs here")));
            }
        }
    }
}

// CreateProcess can wait for a modal error dialog even before it returns a child handle.
#[cfg(windows)]
fn start_without_dialog(command: &mut std::process::Command) -> io::Result<std::process::Child> {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        GetThreadErrorMode, SetThreadErrorMode, SEM_FAILCRITICALERRORS,
    };

    // SAFETY: These calls affect only this thread and need no output pointer.
    let previous = unsafe { GetThreadErrorMode() };
    if unsafe { SetThreadErrorMode(previous | SEM_FAILCRITICALERRORS, std::ptr::null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let child = command.spawn();
    // SAFETY: Restore this thread's own mode before returning to the caller.
    unsafe { SetThreadErrorMode(previous, std::ptr::null_mut()) };
    child
}

fn order(file: &Path) -> u8 {
    match file.to_str() {
        Some(PROGRAM) => 4,
        Some(CLI) => 3,
        Some("uninstall.exe") => 2,
        Some("ffmpeg.exe") => 1,
        _ => 0,
    }
}

fn check_target(root: &Path, file: &Path) -> io::Result<()> {
    check_parents(root, file)?;
    check_file(&root.join(file))
}

fn check_file(path: &Path) -> io::Result<()> {
    match metadata(path) {
        Ok(entry) if entry.is_file() => Ok(()),
        Ok(_) => Err(io::Error::other(format!("{} is not a regular file", path.display()))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn metadata(path: &Path) -> io::Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other(format!("{} is redirected", path.display())));
        }
    }
    Ok(metadata)
}

fn check_directory(path: &Path) -> io::Result<()> {
    if metadata(path)?.is_dir() {
        Ok(())
    } else {
        Err(io::Error::other(format!("{} is not a directory", path.display())))
    }
}

fn check_parents(root: &Path, file: &Path) -> io::Result<()> {
    let mut path = root.to_owned();
    for part in file.parent().unwrap().components() {
        path.push(part);
        match check_directory(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound => break,
            result => result?,
        }
    }
    Ok(())
}

fn files_below(folder: &Path) -> io::Result<Vec<PathBuf>> {
    fn collect(folder: &Path, path: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
        let dir = if path.as_os_str().is_empty() { folder.to_owned() } else { folder.join(path) };
        check_directory(&dir)?;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = path.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                collect(folder, &path, files)?;
            } else if kind.is_file() {
                files.push(path);
            } else {
                return Err(io::Error::other("Unexpected link in the update"));
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    match collect(folder, Path::new(""), &mut files) {
        Err(error) if error.kind() == ErrorKind::NotFound && !folder.exists() => Ok(files),
        result => result.map(|()| files),
    }
}

fn create_parent(path: &Path) -> io::Result<()> {
    path.parent().map_or(Ok(()), fs::create_dir_all)
}

fn link(file: &Path, link: &Path) -> io::Result<()> {
    create_parent(link)?;
    match fs::hard_link(file, link) {
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

// Renames a file or folder. On Windows a virus scanner can hold a file for a moment.
fn replace(from: &Path, to: &Path) -> io::Result<()> {
    let mut tries = if cfg!(windows) { 10 } else { 0 };
    while let Err(error) = fs::rename(from, to) {
        if tries == 0 {
            return Err(error);
        }
        tries -= 1;
        sleep(Duration::from_millis(100));
    }
    // A rename between two links of the same file leaves both.
    remove(from)
}

fn remove(path: &Path) -> io::Result<()> {
    let removed = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match removed {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn write_synced(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut file = File::create_new(path)?;
    file.write_all(contents)?;
    sync_file(file, false)
}

fn sync_file(file: File, program: bool) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if program { 0o755 } else { 0o644 };
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    #[cfg(windows)]
    let _ = program;
    file.sync_all()
}

// Makes the names of these files below `root` durable. NTFS writes them to its journal by itself.
#[cfg(target_os = "linux")]
fn sync_folders(root: &Path, files: &[PathBuf]) -> io::Result<()> {
    let folders: std::collections::BTreeSet<&Path> =
        files.iter().flat_map(|file| file.ancestors().skip(1)).collect();
    for folder in folders {
        File::open(root.join(folder))?.sync_all()?;
    }
    Ok(())
}

#[cfg(windows)]
fn sync_folders(_root: &Path, _files: &[PathBuf]) -> io::Result<()> {
    Ok(())
}
