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
// Links to the files that an exchange replaced.
const OLD: &str = "old";
// Empty files that name what an exchange added.
const ADDED: &str = "added";

const MAX_ATTEMPTS: u32 = 3;
#[cfg(target_os = "linux")]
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
            Self::Io(error) => error.fmt(formatter),
        }
    }
}

fn refused(reason: impl fmt::Display) -> Failure {
    Failure::Refused(reason.to_string())
}

// Tests stop an exchange before any of its steps.
pub type Step<'a> = &'a mut dyn FnMut(&Path) -> io::Result<()>;

#[derive(Clone)]
pub struct Area {
    installation: PathBuf,
}

impl Area {
    pub fn new(installation: PathBuf) -> Self {
        Self { installation }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.installation.join(FOLDER).join(name)
    }

    pub fn stage(&self) -> Option<Stage> {
        serde_json::from_slice(&fs::read(self.at(STATE)).ok()?).ok()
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
        let file = OpenOptions::new().create(true).truncate(false).write(true).open(self.at("lock"))?;
        let end = Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Locked { area: self.clone(), _file: file }),
                Err(TryLockError::WouldBlock) if Instant::now() < end => {
                    sleep(Duration::from_millis(50));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

// Whatever writes into the update folder or exchanges files needs this.
pub struct Locked {
    area: Area,
    _file: File,
}

impl Locked {
    // Replaces everything that was prepared before.
    pub fn store(&self, version: &Version, archive: &[u8]) -> io::Result<()> {
        self.forget()?;
        self.write(ARCHIVE, archive)?;
        self.save(&Stage { version: version.clone(), attempts: 0, starts: 0 })
    }

    pub fn give_up(&self, version: &Version) -> io::Result<()> {
        self.save(&Stage { version: version.clone(), attempts: MAX_ATTEMPTS, starts: 0 })
    }

    pub fn count_start(&self, stage: &Stage) -> io::Result<()> {
        self.save(&Stage { starts: stage.starts + 1, ..stage.clone() })
    }

    // After this, the old version is never put back, whatever happens to its other files. A rename
    // is one step, needs no space and works while the old program still runs.
    pub fn keep_new_version(&self) -> io::Result<()> {
        if self.area.has_old_program() {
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
        write_synced(&temporary, contents, false)?;
        replace(&temporary, &self.area.at(name))?;
        sync_folders(&self.area.at(""), &[PathBuf::from(name)])
    }

    // Drops an update that is not installed. What a stopped exchange has replaced goes back first, so
    // that no files of two versions stay.
    pub fn forget(&self) -> io::Result<()> {
        if !self.area.is_exchanged() {
            self.put_back(&mut |_| Ok(()))?;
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
        self.discard_new()?;
        let archive = fs::read(self.area.at(ARCHIVE))?;
        let folder = self.area.at(UNPACK);
        fs::create_dir(&folder)?;
        extract(&archive, &format!("pxlspool-{version}-{SYSTEM}"), &folder)?;
        #[cfg(target_os = "linux")]
        check_start(&folder.join(PROGRAM), START_LIMIT)?;
        sync_folders(&folder, &files_below(&folder)?)?;
        replace(&folder, &self.area.at(NEW))?;
        Ok(sync_folders(&self.area.at(""), &[PathBuf::from(NEW)])?)
    }

    // Counts the attempt, then exchanges all files or none.
    pub fn install(&self, stage: &Stage, step: Step) -> Result<(), Failure> {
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
        files.sort_by_key(|file| order(file));
        for file in &files {
            let public = self.area.installation.join(file);
            step(file)?;
            if public.try_exists()? {
                link(&public, &old.join(file))?;
            } else {
                create_parent(&added.join(file))?;
                File::create(added.join(file))?;
            }
            step(file)?;
            create_parent(&public)?;
            replace(&new.join(file), &public)?;
        }
        sync_folders(&self.area.installation, &files)
    }

    // The way back. A stop in between unpacks the archive again: what is left of the prepared files
    // cannot tell which ones are back. The program goes first, because the next start must find the
    // old one, which goes on from there. This process can be the new program itself.
    pub fn put_back(&self, step: Step) -> io::Result<()> {
        self.discard_new()?;
        let [old, added, unpack] = [OLD, ADDED, UNPACK].map(|name| self.area.at(name));
        let mut files = files_below(&old)?;
        files.sort_by_key(|file| std::cmp::Reverse(order(file)));
        let mut result = Ok(());
        for file in &files {
            step(file)?;
            let public = self.area.installation.join(file);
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
            remove(&self.area.installation.join(&file))?;
            remove(&added.join(&file))?;
        }
        sync_folders(&self.area.installation, &files)?;
        // A file still in use goes with the next update.
        let _ = remove(&unpack);
        result
    }
}

fn extract(archive: &[u8], top: &str, folder: &Path) -> Result<(), Failure> {
    let mut archive = tar::Archive::new(GzDecoder::new(archive));
    for entry in archive.entries().map_err(refused)? {
        let mut entry = entry.map_err(refused)?;
        let name = entry.path().map_err(refused)?.into_owned();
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
                let mut contents = Vec::new();
                entry.read_to_end(&mut contents).map_err(refused)?;
                create_parent(&target)?;
                let program = [PROGRAM, CLI].iter().any(|name| path == Path::new(name));
                write_synced(&target, &contents, program).map_err(|error| match error.kind() {
                    ErrorKind::AlreadyExists => refused(format!("{} occurs twice", name.display())),
                    _ => error.into(),
                })?;
            }
            _ => return Err(refused(format!("{} is no file and no folder", name.display()))),
        }
    }
    // Reading to the end checks the checksum.
    io::copy(&mut archive.into_inner(), &mut io::sink()).map_err(refused)?;
    match REQUIRED.iter().find(|name| !folder.join(name).is_file()) {
        Some(name) => Err(refused(format!("{name} is missing"))),
        None => Ok(()),
    }
}

// Linux replaces the running process with the new program. By the time that fails because a library
// is missing or too old, nothing could put the old program back.
#[cfg(target_os = "linux")]
pub fn check_start(program: &Path, limit: Duration) -> Result<(), Failure> {
    use std::process::{Command, Stdio};

    let mut command = Command::new(program);
    command.arg("--version").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // Without this process nobody would end a program that hangs.
    crate::recording::kill_with_this_thread(&mut command);
    let end = Instant::now() + limit;
    let mut child = loop {
        match command.spawn() {
            Ok(child) => break child,
            // Another thread is starting a process, which still holds the file open for writing.
            Err(error) if error.kind() == ErrorKind::ExecutableFileBusy && Instant::now() < end => {
                sleep(Duration::from_millis(10));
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
                return Err(refused(format!("{PROGRAM} hangs here")));
            }
        }
    }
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

fn files_below(folder: &Path) -> io::Result<Vec<PathBuf>> {
    fn collect(folder: &Path, path: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
        for entry in fs::read_dir(folder.join(path))? {
            let entry = entry?;
            let path = path.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                collect(folder, &path, files)?;
            } else {
                files.push(path);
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

fn write_synced(path: &Path, contents: &[u8], program: bool) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(contents)?;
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
