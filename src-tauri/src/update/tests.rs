use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use flate2::{write::GzEncoder, Compression};
use serde_json::json;
use tar::EntryType;

use super::files::{Failure, Locked, Stage, CLI};
use super::start::{begin_on, decide, handed_over, Decision, System};
use super::*;

#[cfg(target_os = "linux")]
mod http;

#[cfg(windows)]
const SYSTEM: &str = "windows-x64";
#[cfg(target_os = "linux")]
const SYSTEM: &str = "linux-x64";

struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("pxlspool-update-{}-{number}", std::process::id());
        let path = std::env::temp_dir().join(name);
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn version(text: &str) -> Version {
    Version::parse(text).unwrap()
}

fn top(version: &str) -> String {
    format!("pxlspool-{version}-{SYSTEM}")
}

// The Windows names are ordinary files on Linux. The last file comes with the update.
const FILES: [&str; 6] =
    [PROGRAM, CLI, "ffmpeg.exe", "uninstall.exe", "licenses/a.txt", "licenses/deep/b.txt"];

// On Linux the program has to start before it is accepted.
fn contents(version: &str, file: &str) -> Vec<u8> {
    format!("#!/bin/sh\nexit 0\n{version} {file}").into_bytes()
}

type Entry = (String, EntryType, Vec<u8>);

fn entries(version: &str) -> Vec<Entry> {
    let entry = |file: &str| {
        (format!("{}/{file}", top(version)), EntryType::Regular, contents(version, file))
    };
    FILES.map(entry).to_vec()
}

fn archive(entries: &[Entry]) -> Vec<u8> {
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (name, kind, contents) in entries {
        let mut header = tar::Header::new_ustar();
        // set_path refuses the names that the app has to refuse.
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header.set_entry_type(*kind);
        header.set_size(contents.len() as u64);
        header.set_mode(0o600);
        if !matches!(kind, EntryType::Regular | EntryType::Directory) {
            header.set_link_name("target").unwrap();
        }
        header.set_cksum();
        tar.append(&header, contents.as_slice()).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn installation() -> (Folder, Installation) {
    let folder = Folder::new();
    for file in &FILES[..5] {
        let path = folder.0.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents("1.0.0", file)).unwrap();
    }
    let installation = Installation::at(folder.0.join(PROGRAM), &version("1.0.0")).unwrap();
    // Windows cannot run the shell scripts used as stand-ins for the different versions.
    #[cfg(windows)]
    let installation = {
        let mut installation = installation;
        installation.area.skip_probe = true;
        installation
    };
    (folder, installation)
}

fn lock(installation: &Installation) -> Locked {
    installation.area.lock(LOCK_WAIT).unwrap()
}

fn store(installation: &Installation) -> Locked {
    let lock = lock(installation);
    lock.store(&version("2.0.0"), &archive(&entries("2.0.0"))).unwrap();
    lock
}

fn stage(installation: &Installation) -> Stage {
    installation.area.stage().unwrap()
}

// The files of an installation without the folder for updates.
fn snapshot(folder: &Folder) -> BTreeMap<String, Vec<u8>> {
    fn collect(root: &Path, folder: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if path != root.join(".update") {
                    collect(root, &path, files);
                }
            } else {
                let name = path.strip_prefix(root).unwrap().to_str().unwrap().replace('\\', "/");
                files.insert(name, fs::read(&path).unwrap());
            }
        }
    }
    let mut files = BTreeMap::new();
    collect(&folder.0, &folder.0, &mut files);
    files
}

fn files_of(version: &str) -> BTreeMap<String, Vec<u8>> {
    let count = if version == "1.0.0" { 5 } else { 6 };
    FILES[..count].iter().map(|file| (file.to_string(), contents(version, file))).collect()
}

fn update_folder(folder: &Folder) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(folder.0.join(".update"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn no_stop(_: &Path) -> io::Result<()> {
    Ok(())
}

// A panic stands for the end of the process, because nothing after it runs.
fn stop_at(stop: usize) -> impl FnMut(&Path) -> io::Result<()> {
    let mut step = 0;
    move |_| {
        assert!(step != stop, "stopped by the test");
        step += 1;
        Ok(())
    }
}

#[test]
fn an_exchange_never_takes_a_name_away_and_changes_the_program_last() {
    let (folder, installation) = installation();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let (mut looks, mut missing) = (0, 0);
            while !done.load(Ordering::Relaxed) {
                for file in &FILES[..5] {
                    looks += 1;
                    missing += u32::from(File::open(folder.0.join(file)).is_err());
                }
            }
            (looks, missing)
        });
        let lock = lock(&installation);
        let mut orders = Vec::new();
        for round in 1..=20 {
            let next = format!("2.0.{round}");
            lock.store(&version(&next), &archive(&entries(&next))).unwrap();
            let mut order = Vec::new();
            let result = lock.install(&stage(&installation), &mut |file| {
                order.push(file.to_path_buf());
                Ok(())
            });
            order.dedup();
            orders.push((result.is_ok(), order, snapshot(&folder) == files_of(&next)));
            assert!(installation.area.is_exchanged() && lock.clear().is_ok());
        }
        done.store(true, Ordering::Relaxed);
        let (looks, missing) = reader.join().unwrap();
        assert_eq!(missing, 0, "of {looks} looks");
        assert!(looks > 0);
        for (installed, order, complete) in orders {
            assert!(installed && complete);
            assert_eq!(order.len(), FILES.len());
            let last = ["ffmpeg.exe", "uninstall.exe", CLI, PROGRAM].map(PathBuf::from);
            assert_eq!(order[2..], last);
        }
    });
    assert_eq!(update_folder(&folder), ["lock"]);
}

#[cfg(target_os = "linux")]
#[test]
fn only_programs_are_executable() {
    use std::os::unix::fs::PermissionsExt;

    let (folder, installation) = installation();
    store(&installation).install(&stage(&installation), &mut no_stop).unwrap();
    for file in FILES {
        let mode = fs::metadata(folder.0.join(file)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, if [PROGRAM, CLI].contains(&file) { 0o755 } else { 0o644 }, "{file}");
    }
}

#[test]
fn an_error_at_any_file_restores_the_old_version_and_the_third_one_gives_up() {
    // Each file has one step before its link and one before its rename.
    for failing in 0..FILES.len() * 2 {
        let (folder, installation) = installation();
        let lock = store(&installation);
        let failures = failing % 3 + 1;
        for _ in 0..failures {
            let mut step = 0;
            lock.install(&stage(&installation), &mut |_| {
                step += 1;
                if step > failing { Err(io::Error::other("test")) } else { Ok(()) }
            })
            .unwrap_err();
            assert_eq!(snapshot(&folder), files_of("1.0.0"), "step {failing}");
        }
        assert_eq!(stage(&installation).given_up(), failures == 3);
        lock.install(&stage(&installation), &mut no_stop).unwrap();
        assert_eq!(snapshot(&folder), files_of("2.0.0"), "step {failing}");
    }
}

#[test]
fn a_new_attempt_finishes_an_exchange_that_was_stopped_anywhere() {
    for stop in 0..FILES.len() * 2 {
        let (folder, installation) = installation();
        let lock = store(&installation);
        catch_unwind(AssertUnwindSafe(|| {
            lock.install(&stage(&installation), &mut stop_at(stop))
        }))
        .unwrap_err();
        let stopped = snapshot(&folder);
        assert_eq!(stopped[PROGRAM], contents("1.0.0", PROGRAM), "step {stop}");
        assert!(stopped.contains_key(CLI));
        assert!(!installation.area.is_exchanged());
        lock.install(&stage(&installation), &mut no_stop)
            .unwrap_or_else(|error| panic!("step {stop}: {error}"));
        assert_eq!(snapshot(&folder), files_of("2.0.0"), "step {stop}");
    }
}

#[test]
fn a_way_back_that_was_stopped_anywhere_leaves_the_new_version_or_one_that_goes_on() {
    let last_step = FILES.len() * 2 - 1;
    // From a complete exchange, and from one that still had to change the program.
    for (complete, stop) in (0..=FILES.len()).flat_map(|stop| [(true, stop), (false, stop)]) {
        let (folder, installation) = installation();
        let lock = store(&installation);
        let exchange = catch_unwind(AssertUnwindSafe(|| {
            let steps = if complete { last_step + 1 } else { last_step };
            lock.install(&stage(&installation), &mut stop_at(steps))
        }));
        assert_eq!(exchange.is_ok(), complete);
        let result = catch_unwind(AssertUnwindSafe(|| lock.put_back(&mut stop_at(stop))));
        assert_eq!(result.is_ok(), stop == FILES.len());
        let stopped = snapshot(&folder);
        if result.is_ok() {
            assert_eq!(stopped, files_of("1.0.0"));
            continue;
        }
        assert!(stopped.contains_key(CLI));
        if stopped[PROGRAM] == contents("1.0.0", PROGRAM) {
            lock.install(&stage(&installation), &mut no_stop)
                .unwrap_or_else(|error| panic!("complete: {complete}, step {stop}: {error}"));
        }
        assert_eq!(snapshot(&folder), files_of("2.0.0"), "complete: {complete}, step {stop}");
    }
}

#[test]
fn only_a_start_restores_files_after_an_interrupted_exchange() {
    let off = Host { auto_update: &|| false, ..ON };
    let (folder, installation) = installation();
    let lock = store(&installation);
    catch_unwind(AssertUnwindSafe(|| {
        lock.install(&stage(&installation), &mut stop_at(FILES.len() * 2 - 1))
    }))
    .unwrap_err();
    let stopped = snapshot(&folder);
    assert_eq!(stopped[CLI], contents("2.0.0", CLI));
    lock.store(&version("2.0.1"), &archive(&entries("2.0.1"))).unwrap_err();
    drop(lock);
    let updates = Updates::new(None);
    updates.forget_if_off(&installation, &off).unwrap_err();
    assert_eq!(snapshot(&folder), stopped);
    let system = System {
        auto_update: &|| false,
        updates_itself: &|| true,
        held: &|| false,
        run: &|| panic!("updates are off"),
    };
    drop(begin_on(&system, &installation, false, false, LOCK_WAIT).unwrap());
    assert_eq!(snapshot(&folder), files_of("1.0.0"));
    updates.forget_if_off(&installation, &off).unwrap();
    assert_eq!(update_folder(&folder), ["lock"]);
}

#[test]
fn an_archive_with_anything_unexpected_is_refused_as_a_whole() {
    let top = top("2.0.0");
    let file = |name: &str| (name.to_string(), EntryType::Regular, b"x".to_vec());
    let other = |name: &str, kind| (format!("{top}/{name}"), kind, Vec::new());
    let with = |entry: Entry| archive(&[entries("2.0.0"), vec![entry]].concat());
    let without = |name: &str| {
        let mut entries = entries("2.0.0");
        entries.retain(|entry| entry.0 != format!("{top}/{name}"));
        archive(&entries)
    };
    let foreign = if cfg!(windows) { "linux-x64" } else { "windows-x64" };
    let mut of_another_system = entries("2.0.0");
    for entry in &mut of_another_system {
        entry.0 = entry.0.replace(SYSTEM, foreign);
    }
    let whole = with(other("licenses", EntryType::Directory));
    let mut wrong_checksum = whole.clone();
    let checksum = whole.len() - 8;
    wrong_checksum[checksum] ^= 1;
    let mut cases = vec![
        #[cfg(windows)]
        ("a drive", with(file(&format!("{top}/C:x")))),
        ("another version", archive(&entries("2.0.1"))),
        ("another system", archive(&of_another_system)),
        ("a file beside the folder", with(file("x"))),
        ("a way out", with(file(&format!("{top}/../x")))),
        ("an absolute path", with(file("/x"))),
        ("a symbolic link", with(other("x", EntryType::Symlink))),
        ("a hard link", with(other("x", EntryType::Link))),
        ("a device", with(other("x", EntryType::Char))),
        ("a file twice", with(file(&format!("{top}/{CLI}")))),
        ("no program", without(PROGRAM)),
        ("no CLI", without(CLI)),
        ("no archive", b"x".to_vec()),
        ("a cut archive", whole[..whole.len() / 2].to_vec()),
        ("a wrong checksum", wrong_checksum),
    ];
    if cfg!(windows) {
        cases.push(("no FFmpeg", without("ffmpeg.exe")));
    } else {
        let mut entries = entries("2.0.0");
        entries[0].2 = b"#!/bin/sh\nexit 1\n".to_vec();
        cases.push(("a program that does not start", archive(&entries)));
    }
    let (folder, installation) = installation();
    let lock = lock(&installation);
    for (name, archive) in cases {
        lock.store(&version("2.0.0"), &archive).unwrap();
        let result = lock.unpack(&version("2.0.0"));
        assert!(matches!(result, Err(Failure::Refused(_))), "{name}: {result:?}");
        assert!(!folder.0.join(".update/new").exists(), "{name}");
        lock.install(&stage(&installation), &mut no_stop).unwrap_err();
        assert!(stage(&installation).given_up(), "{name}");
        assert_eq!(snapshot(&folder), files_of("1.0.0"), "{name}");
    }
    lock.store(&version("2.0.0"), &whole).unwrap();
    lock.unpack(&version("2.0.0")).unwrap();
}

#[test]
fn a_prepared_file_that_has_disappeared_stops_the_exchange() {
    let (folder, installation) = installation();
    let lock = store(&installation);
    lock.unpack(&version("2.0.0")).unwrap();
    fs::remove_file(folder.0.join(".update/new").join(PROGRAM)).unwrap();
    lock.install(&stage(&installation), &mut no_stop).unwrap_err();
    assert_eq!(snapshot(&folder), files_of("1.0.0"));
    lock.install(&stage(&installation), &mut no_stop).unwrap();
    assert_eq!(snapshot(&folder), files_of("2.0.0"));
}

#[cfg(windows)]
#[test]
fn the_file_of_a_running_program_can_be_exchanged_and_is_removed_after_its_end() {
    let (folder, installation) = installation();
    let shell = fs::read(std::env::var_os("ComSpec").unwrap()).unwrap();
    fs::write(&installation.program, &shell).unwrap();
    let mut running = Command::new(&installation.program)
        .args(["/d", "/c", "set /p x=&exit 7"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut entries = entries("2.0.0");
    entries[0].2 = [shell, b"new".to_vec()].concat();
    let lock = lock(&installation);
    lock.store(&version("2.0.0"), &archive(&entries)).unwrap();
    lock.install(&stage(&installation), &mut no_stop).unwrap();
    assert_eq!(fs::read(&installation.program).unwrap(), entries[0].2);
    let new = Command::new(&installation.program).args(["/d", "/c", "exit 9"]).status().unwrap();
    assert_eq!(new.code(), Some(9));

    // The state stays as long as something is left, so the next start tries again.
    lock.clear().unwrap_err();
    assert!(installation.area.stage().is_some());
    assert!(running.try_wait().unwrap().is_none());
    running.stdin.take().unwrap().write_all(b"\r\n").unwrap();
    assert_eq!(running.wait().unwrap().code(), Some(7));
    lock.clear().unwrap();
    assert_eq!(update_folder(&folder), ["lock"]);
}

#[cfg(windows)]
#[test]
fn a_new_version_can_be_taken_back_by_itself() {
    let (folder, installation) = installation();
    let lock = store(&installation);
    lock.install(&stage(&installation), &mut no_stop).unwrap();
    // The only name of a program that runs, as after the exchange.
    fs::remove_file(&installation.program).unwrap();
    fs::copy(std::env::var_os("ComSpec").unwrap(), &installation.program).unwrap();
    let mut running = Command::new(&installation.program)
        .args(["/d", "/c", "set /p x=&exit 7"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let result = lock.put_back(&mut no_stop);
    let still_running = running.try_wait().unwrap().is_none();
    running.stdin.take().unwrap().write_all(b"\r\n").unwrap();
    assert_eq!(running.wait().unwrap().code(), Some(7));
    result.unwrap();
    assert!(still_running);
    assert_eq!(snapshot(&folder), files_of("1.0.0"));
    lock.clear().unwrap();
    assert_eq!(update_folder(&folder), ["lock"]);
}

#[test]
fn a_start_installs_only_a_newer_version_while_nobody_runs() {
    use Decision::*;

    #[derive(Clone, Copy)]
    struct Case {
        // Version, attempts and starts.
        stage: Option<(&'static str, u32, u32)>,
        updated: bool,
        locked: bool,
        exchanged: bool,
        wanted: bool,
        old_program: bool,
        held: bool,
    }
    // The second look, under the lock.
    let second = Case {
        stage: Some(("2.0.0", 0, 0)),
        updated: false,
        locked: true,
        exchanged: false,
        wanted: true,
        old_program: false,
        held: false,
    };
    let first = Case { locked: false, ..second };
    let given_up = Some(("2.0.0", 3, 0));
    // This process is the new version, installed at the third attempt.
    let new = Case { stage: Some(("1.0.0", 3, 2)), exchanged: true, old_program: true, ..second };
    let never_starts = Some(("1.0.0", 1, 3));
    let cases = [
        ("nothing prepared", GoOn, Case { stage: None, ..first }),
        ("prepared, first look", Lock, first),
        ("given up, first look", Lock, Case { stage: given_up, ..first }),
        ("switched off or not an installation", GoOn, Case { wanted: false, ..first }),
        ("first start of the new version", GoOn, Case { updated: true, ..first }),
        ("older version", GoOn, Case { stage: Some(("0.9.0", 0, 0)), ..first }),
        ("prepared", Exchange, second),
        ("third attempt", Exchange, Case { stage: Some(("2.0.0", 2, 0)), ..second }),
        ("given up", PutBack, Case { stage: given_up, ..second }),
        ("put back after three starts", PutBack, Case { stage: Some(("2.0.0", 1, 3)), ..second }),
        ("somebody runs", GoOn, Case { held: true, ..second }),
        ("switched off during the wait", GoOn, Case { wanted: false, ..second }),
        ("another start has exchanged", Run, Case { exchanged: true, ..second }),
        ("at its third attempt", Run, Case { stage: given_up, exchanged: true, ..second }),
        ("the new version has cleaned up", Run, Case { stage: None, ..second }),
        ("and still runs", GoOn, Case { stage: None, held: true, ..second }),
        ("new version, first look", Lock, Case { locked: false, ..new }),
        ("its first start", Lock, Case { locked: false, updated: true, ..new }),
        ("with updates switched off", Lock, Case { locked: false, wanted: false, ..new }),
        ("after its setup", GoOn, Case { locked: false, old_program: false, ..new }),
        ("new version", Count, new),
        ("first start under the lock", Count, Case { updated: true, ..new }),
        ("a second one beside it", GoOn, Case { held: true, ..new }),
        ("three starts have failed", TakeBack, Case { stage: never_starts, ..new }),
        ("but it runs", GoOn, Case { stage: never_starts, held: true, ..new }),
        ("or has run", GoOn, Case { stage: never_starts, old_program: false, ..new }),
    ];
    for (name, expected, case) in cases {
        let stage = case.stage.map(|(text, attempts, starts)| {
            Stage { version: version(text), attempts, starts }
        });
        let decision = decide(
            stage.as_ref(),
            &version("1.0.0"),
            case.updated,
            case.locked.then_some(case.exchanged),
            || case.wanted,
            || case.old_program,
            || {
                assert!(case.locked, "{name}: asked who holds the name without the lock");
                case.held
            },
        );
        assert_eq!(decision, expected, "{name}");
    }
    let ask = || -> bool { panic!("asked although nothing is prepared") };
    assert_eq!(decide(None, &version("1.0.0"), false, None, ask, ask, ask), GoOn);
}

#[cfg(target_os = "linux")]
#[test]
fn only_the_unpacked_archive_updates_itself() {
    let (folder, installation) = installation();
    assert!(!installation.updates_itself());
    let notices = folder.0.join("licenses/application");
    fs::create_dir(&notices).unwrap();
    fs::write(notices.join("Dependencies.txt"), "").unwrap();
    assert!(installation.updates_itself());
    assert!(!is_unpacked_archive(&folder.0.join("renamed")));
    fs::remove_file(folder.0.join(CLI)).unwrap();
    assert!(!installation.updates_itself());
}

#[cfg(windows)]
#[test]
fn only_the_folder_of_the_nsis_installer_updates_itself() {
    use tauri::utils::config::BundleType::{Msi, Nsis};

    let (folder, installation) = installation();
    let copy = Folder::new();
    let program = &installation.program;
    let uninstaller = |folder: &Folder| Some(folder.0.join("uninstall.exe"));
    assert!(is_nsis_installation(program, Some(Nsis), uninstaller(&folder)));
    let upper = PathBuf::from(program.to_str().unwrap().to_uppercase());
    assert!(is_nsis_installation(&upper, Some(Nsis), uninstaller(&folder)));
    assert!(!is_nsis_installation(program, Some(Msi), uninstaller(&folder)));
    assert!(!is_nsis_installation(program, None, uninstaller(&folder)));
    assert!(!is_nsis_installation(program, Some(Nsis), uninstaller(&copy)));
    assert!(!is_nsis_installation(program, Some(Nsis), None));
    assert!(!is_nsis_installation(&folder.0.join(CLI), Some(Nsis), uninstaller(&folder)));
}

#[test]
fn a_build_without_a_public_key_never_looks_for_updates() {
    let shipped = include_str!("../../tauri.conf.json");
    let mut config: tauri::Config = serde_json::from_str(shipped).unwrap();
    for (key, looks) in [("", false), (" \n", false), ("key", true)] {
        config.plugins.0.get_mut("updater").unwrap()["pubkey"] = json!(key);
        assert_eq!(has_public_key(&config), looks);
    }
    config.plugins.0.clear();
    assert!(!has_public_key(&config));
}

const ON: Host = Host {
    installs: true,
    auto_update: &|| true,
    idle: &|| true,
    #[cfg(windows)]
    set_display_version: &|_| Ok(()),
};

fn status(state: Progress, version: &str) -> Option<Status> {
    Some(Status { state, version: version.to_string() })
}

#[test]
fn nothing_is_unpacked_during_a_recording() {
    let (folder, installation) = installation();
    drop(store(&installation));
    let updates = Updates::new(None);
    let idle = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let prepare = scope.spawn(|| {
            updates.prepare(&installation, &Host { idle: &|| idle.load(Ordering::SeqCst), ..ON })
        });
        std::thread::sleep(Duration::from_millis(500));
        let (stored, shown) = (update_folder(&folder), updates.status().clone());
        idle.store(true, Ordering::SeqCst);
        updates.setting_changed();
        prepare.join().unwrap().unwrap();
        assert_eq!(stored, ["archive.tar.gz", "lock", "state.json"]);
        assert_eq!(shown, None);
    });
    assert_eq!(*updates.status(), status(Progress::Ready, "2.0.0"));
}

#[test]
fn switching_updates_off_ends_a_download_and_deletes_what_is_prepared() {
    let (folder, installation) = installation();
    drop(store(&installation));
    let updates = Updates::new(None);
    updates.prepare(&installation, &ON).unwrap();
    updates.forget_if_off(&installation, &ON).unwrap();
    assert_eq!(*updates.status(), status(Progress::Ready, "2.0.0"));

    let on = AtomicBool::new(true);
    let host = Host { auto_update: &|| on.load(Ordering::SeqCst), ..ON };
    let began = AtomicBool::new(false);
    let download = poll_fn(|_| {
        began.store(true, Ordering::SeqCst);
        Poll::<()>::Pending
    });
    std::thread::scope(|scope| {
        scope.spawn(|| {
            wait_until("the download did not begin", || began.load(Ordering::SeqCst));
            on.store(false, Ordering::SeqCst);
            updates.setting_changed();
        });
        assert_eq!(updates.unless_switched_off(&host, download), None);
    });
    updates.forget_if_off(&installation, &host).unwrap();
    assert_eq!(*updates.status(), None);
    assert_eq!(update_folder(&folder), ["lock"]);
}

// Runs the start of whatever program is in the folder. Returns whether that goes on as the version
// it is. Otherwise it starts the other one, and a panic stands for its end.
fn starts(folder: &Folder, updated: bool, held: bool) -> bool {
    let own = String::from_utf8(fs::read(folder.0.join(PROGRAM)).unwrap()).unwrap();
    let own = own.lines().last().unwrap().split(' ').next().unwrap();
    let installation = Installation::at(folder.0.join(PROGRAM), &version(own)).unwrap();
    #[cfg(windows)]
    let installation = {
        let mut installation = installation;
        installation.area.skip_probe = true;
        installation
    };
    let system = System {
        auto_update: &|| true,
        updates_itself: &|| true,
        held: &|| held,
        run: &|| panic!("stopped by the test"),
    };
    catch_unwind(AssertUnwindSafe(|| {
        drop(begin_on(&system, &installation, updated, false, LOCK_WAIT).unwrap())
    }))
    .is_ok()
}

#[test]
fn a_new_version_whose_starts_all_fail_is_taken_back_and_given_up() {
    let (folder, installation) = installation();
    drop(store(&installation));
    assert!(!starts(&folder, false, false));
    assert_eq!(snapshot(&folder), files_of("2.0.0"));
    for start in 1..=3 {
        assert!(starts(&folder, start == 1, false));
        assert!(starts(&folder, false, true), "beside a running one");
        assert_eq!(stage(&installation).starts, start);
    }
    assert_eq!(snapshot(&folder), files_of("2.0.0"));
    assert!(!starts(&folder, false, false));
    assert_eq!(snapshot(&folder), files_of("1.0.0"));
    for updated in [true, false] {
        assert!(starts(&folder, updated, false));
        assert_eq!(snapshot(&folder), files_of("1.0.0"));
    }
    let updates = Updates::new(None);
    updates.prepare(&installation, &ON).unwrap();
    assert_eq!(*updates.status(), status(Progress::Available, "2.0.0"));
}

#[test]
fn a_new_version_that_was_set_up_is_never_taken_back() {
    // The cleaning stops before any of its steps, also when three starts have been counted.
    for stop in 0..=6 {
        let (folder, installation) = installation();
        store(&installation).install(&stage(&installation), &mut no_stop).unwrap();
        for _ in 0..3 {
            assert!(starts(&folder, false, false));
        }
        let lock = lock(&installation);
        let result = catch_unwind(AssertUnwindSafe(|| lock.clear_in_steps(&mut stop_at(stop))));
        assert_eq!(result.is_ok(), stop == 6);
        drop(lock);
        for _ in 0..4 {
            assert!(starts(&folder, false, false), "step {stop}");
        }
        assert_eq!(snapshot(&folder), files_of("2.0.0"), "step {stop}");
        let new = Installation::at(installation.program.clone(), &version("2.0.0")).unwrap();
        Updates::new(None).finish(&new, &ON).unwrap();
        assert_eq!(update_folder(&folder), ["lock"], "step {stop}");
    }
    // A start without the claim cleans nothing, but has been set up as well.
    let (folder, installation) = installation();
    store(&installation).install(&stage(&installation), &mut no_stop).unwrap();
    let new = Installation::at(installation.program.clone(), &version("2.0.0")).unwrap();
    let only_told = Host { installs: false, ..ON };
    Updates::new(None).finish(&new, &only_told).unwrap();
    assert!(!installation.area.has_old_program());
    assert!(folder.0.join(".update/old").join(CLI).exists());
}

#[cfg(windows)]
#[test]
fn only_an_installation_that_updates_itself_changes_the_list_of_installed_apps() {
    for (installs, expected) in [(true, Some(version("2.0.0"))), (false, None)] {
        let (_folder, installation) = installation();
        store(&installation).install(&stage(&installation), &mut no_stop).unwrap();
        let new = Installation::at(installation.program.clone(), &version("2.0.0")).unwrap();
        let shown = Cell::new(None);
        let set_display_version = |version: &Version| {
            shown.set(Some(version.clone()));
            Ok(())
        };
        let host = Host { installs, set_display_version: &set_display_version, ..ON };
        Updates::new(None).finish(&new, &host).unwrap();
        assert_eq!(shown.take(), expected);
    }
}

#[test]
fn a_new_version_that_is_taken_back_leaves_a_program_that_starts_at_any_moment() {
    for stop in 0..=FILES.len() {
        let (folder, installation) = installation();
        let lock = store(&installation);
        lock.install(&stage(&installation), &mut no_stop).unwrap();
        lock.count_start(&Stage { starts: 2, ..stage(&installation) }).unwrap();
        let result = catch_unwind(AssertUnwindSafe(|| lock.put_back(&mut stop_at(stop))));
        assert_eq!(result.is_ok(), stop == FILES.len());
        drop(lock);
        assert!(snapshot(&folder).contains_key(CLI));
        // Stopped before the program, the new one is still there and takes itself back.
        if stop == 0 {
            assert!(!starts(&folder, false, false));
        }
        assert!(starts(&folder, false, false), "step {stop}");
        assert_eq!(snapshot(&folder), files_of("1.0.0"), "step {stop}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_start_that_cannot_be_counted_goes_on() {
    use std::os::unix::fs::PermissionsExt;

    let (folder, installation) = installation();
    store(&installation).install(&stage(&installation), &mut no_stop).unwrap();
    let update = folder.0.join(".update");
    fs::set_permissions(&update, fs::Permissions::from_mode(0o555)).unwrap();
    let goes_on = starts(&folder, true, false);
    fs::set_permissions(&update, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(goes_on);
    assert_eq!(stage(&installation).starts, 0);
}

// Leaves its process id in the folder when it starts.
#[cfg(target_os = "linux")]
fn program_that_hangs(folder: &Folder) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let program = folder.0.join(PROGRAM);
    let script = format!(
        "#!/bin/sh\necho $$ > '{0}/part'\nmv '{0}/part' '{0}/pid'\nexec sleep 60\n",
        folder.0.display()
    );
    fs::write(&program, script).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    program
}

#[cfg(target_os = "linux")]
#[test]
fn a_program_that_hangs_ends_with_the_app() {
    const CHILD: &str = "PXLSPOOL_TEST_PROGRAM_THAT_HANGS";

    if let Some(program) = std::env::var_os(CHILD) {
        let _ = files::check_start(Path::new(&program), Duration::from_secs(60));
        return;
    }
    let folder = Folder::new();
    let mut app = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "update::tests::a_program_that_hangs_ends_with_the_app"])
        .env(CHILD, program_that_hangs(&folder))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_until("the program did not start", || folder.0.join("pid").exists());
    app.kill().unwrap();
    app.wait().unwrap();
    let process = fs::read_to_string(folder.0.join("pid")).unwrap();
    wait_until("the program stayed", || !Path::new("/proc").join(process.trim()).exists());
}

#[cfg(target_os = "linux")]
#[test]
fn a_program_that_hangs_is_ended_and_refused() {
    let folder = Folder::new();
    let program = program_that_hangs(&folder);
    let begin = Instant::now();
    let result = files::check_start(&program, Duration::from_secs(1));
    assert!(matches!(result, Err(Failure::Refused(_))), "{result:?}");
    assert!(begin.elapsed() < Duration::from_secs(30), "waited for its end");
    let process = fs::read_to_string(folder.0.join("pid")).unwrap();
    assert!(!Path::new("/proc").join(process.trim()).exists(), "the process stayed");
}

#[test]
fn a_restart_needs_a_version_that_is_ready() {
    let (_folder, installation) = installation();
    let updates = Updates::new(Some(installation));
    assert!(updates.ready().is_none());
    updates.show(Progress::Available, &version("2.0.0"));
    assert!(updates.ready().is_none());
    updates.show(Progress::Ready, &version("2.0.0"));
    assert!(updates.ready().is_some());
}

fn wait_until(problem: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < end, "{problem}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

const CHILD: &str = "PXLSPOOL_TEST_RESTART";

#[test]
fn a_restart_that_is_refused_leaves_no_process_behind() {
    if let Some(path) = std::env::var_os(CHILD) {
        // The lock lasts as long as this child.
        let file = File::create(path).unwrap();
        file.lock().unwrap();
        handed_over(std::io::stdin(), Duration::from_secs(60));
        return;
    }
    let folder = Folder::new();
    let path = folder.0.join("lock");
    let runs = || File::open(&path).is_ok_and(|file| file.try_lock_shared().is_err());
    for (answer, error) in [
        (Err(RECORDING.to_string()), "Cannot restart while recording"),
        (Ok(false), "Could not start the new version: pxlspool is closing"),
    ] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "update::tests::a_restart_that_is_refused_leaves_no_process_behind"])
            .env(CHILD, &path)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let result = hand_over(command, || {
            wait_until("the child did not start", runs);
            answer
        });
        assert_eq!(result, Err(error.to_string()));
        wait_until("the child stayed", || !runs());
    }
}

#[test]
fn a_restart_that_cannot_start_the_program_does_not_close_the_app() {
    let folder = Folder::new();
    let command = Command::new(folder.0.join("missing"));
    let error = hand_over(command, || panic!("began to close")).unwrap_err();
    assert!(error.starts_with("Could not start the new version: "), "{error}");
}

#[test]
fn a_restarted_app_goes_on_only_after_the_consent_and_the_end_of_the_old_one() {
    let limit = Duration::from_secs(20);
    assert!(handed_over(&[1][..], limit));
    assert!(!handed_over(&[][..], limit));
    // The old process has agreed, but has not ended.
    let (reader, mut writer) = io::pipe().unwrap();
    writer.write_all(&[1]).unwrap();
    assert!(!handed_over(reader, Duration::from_millis(300)));
}

#[test]
fn a_failed_rollback_preserves_the_remaining_backups_until_the_next_launch() {
    let (folder, installation) = installation();
    let lock = store(&installation);
    lock.install(&stage(&installation), &mut no_stop).unwrap();
    lock.count_start(&Stage { starts: 2, ..stage(&installation) }).unwrap();
    // Simulate a failure after restoring the GUI but before the CLI.
    lock.put_back(&mut |file| {
        if file == Path::new(CLI) {
            Err(io::Error::other("busy"))
        } else {
            Ok(())
        }
    })
    .unwrap_err();
    drop(lock);
    assert_eq!(snapshot(&folder)[PROGRAM], contents("1.0.0", PROGRAM));
    let new = Installation::at(installation.program.clone(), &version("2.0.0")).unwrap();
    let updates = Updates::new(None);
    let _ = updates.finish(&new, &ON);
    let off = Host { auto_update: &|| false, ..ON };
    let _ = updates.forget_if_off(&new, &off);
    assert_eq!(snapshot(&folder)[CLI], contents("2.0.0", CLI));
    assert!(installation.area.stage().is_some());
    let system = System {
        auto_update: &|| false,
        updates_itself: &|| true,
        held: &|| false,
        run: &|| panic!("already running the old version"),
    };
    drop(begin_on(&system, &installation, true, false, LOCK_WAIT).unwrap());
    assert_eq!(snapshot(&folder), files_of("1.0.0"));
    updates.forget_if_off(&installation, &off).unwrap();
    assert_eq!(update_folder(&folder), ["lock"]);
}

#[test]
fn recording_may_start_while_preparation_waits_for_the_lock() {
    let (folder, installation) = installation();
    drop(store(&installation));
    let updates = Updates::new(None);
    let checks = AtomicU32::new(0);
    let idle = || checks.fetch_add(1, Ordering::SeqCst) == 0;
    let on = || checks.load(Ordering::SeqCst) < 2;
    updates.prepare(&installation, &Host { idle: &idle, auto_update: &on, ..ON }).unwrap();
    assert_eq!(update_folder(&folder), ["archive.tar.gz", "lock", "state.json"]);
    assert_eq!(*updates.status(), None);
    updates.prepare(&installation, &ON).unwrap();
    assert_eq!(*updates.status(), status(Progress::Ready, "2.0.0"));
}

#[cfg(target_os = "linux")]
#[test]
fn an_update_never_follows_a_redirected_folder() {
    use std::os::unix::fs::symlink;

    let (folder, installation) = installation();
    let other = Folder::new();
    symlink(&other.0, folder.0.join(".update")).unwrap();
    assert!(installation.area.lock(Duration::ZERO).is_err());
    assert_eq!(fs::read_dir(&other.0).unwrap().count(), 0);
    fs::remove_file(folder.0.join(".update")).unwrap();

    let lock = store(&installation);
    symlink(&other.0, folder.0.join("licenses/deep")).unwrap();
    assert!(lock.install(&stage(&installation), &mut no_stop).is_err());
    assert!(!other.0.join("b.txt").exists());
    fs::remove_file(folder.0.join("licenses/deep")).unwrap();
    assert_eq!(snapshot(&folder), files_of("1.0.0"));
}

#[test]
fn even_a_start_without_a_stage_holds_the_lock_until_the_claim() {
    let (_folder, installation) = installation();
    let system = System {
        updates_itself: &|| true,
        auto_update: &|| panic!("no state"),
        held: &|| panic!("probed the name"),
        run: &|| panic!("ran the other version"),
    };
    let start = |restarted| begin_on(&system, &installation, false, restarted, Duration::ZERO);
    let guard = start(false).unwrap().unwrap();
    assert!(matches!(start(false), Err(start::Busy)));
    assert!(matches!(start(true), Err(start::Busy)));
    drop(guard);
    assert!(start(false).unwrap().is_some());
}

#[test]
fn an_interrupted_restore_never_overwrites_a_newer_manual_installation() {
    let (folder, mut installation) = installation();
    let lock = store(&installation);
    lock.install(&stage(&installation), &mut no_stop).unwrap();
    catch_unwind(AssertUnwindSafe(|| lock.put_back(&mut stop_at(1)))).unwrap_err();
    drop(lock);
    for (name, bytes) in files_of("3.0.0") {
        fs::write(folder.0.join(name), bytes).unwrap();
    }
    assert!(starts(&folder, false, false));
    assert_eq!(snapshot(&folder), files_of("3.0.0"));
    installation.version = version("3.0.0");
    Updates::new(None).finish(&installation, &ON).unwrap();
    assert_eq!(update_folder(&folder), ["lock"]);
}

#[test]
fn recording_can_interrupt_extraction_in_the_middle_of_a_file() {
    let (folder, installation) = installation();
    let lock = lock(&installation);
    let mut files = entries("2.0.0");
    files.last_mut().unwrap().2 = vec![42; 512 * 1024];
    let version = version("2.0.0");
    lock.store(&version, &archive(&files)).unwrap();
    let idle = || {
        !folder
            .0
            .join(".update/unpack/licenses/deep/b.txt")
            .metadata()
            .is_ok_and(|file| file.len() > 0)
    };
    assert!(matches!(lock.unpack_while(&version, &idle), Err(Failure::Interrupted)));
    assert_eq!(update_folder(&folder), ["archive.tar.gz", "lock", "state.json"]);
    lock.unpack(&version).unwrap();
    assert!(installation.area.is_prepared());
}

#[cfg(windows)]
#[test]
fn the_launch_probe_can_retry_a_busy_executable_but_refuses_an_invalid_one() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::System::Diagnostics::Debug::GetThreadErrorMode;

    // SAFETY: This function reads only the calling thread's mode.
    let mode = || unsafe { GetThreadErrorMode() };
    let before = mode();
    files::check_start(Path::new("rustc.exe"), Duration::from_secs(10)).unwrap();
    assert_eq!(mode(), before);
    let (_folder, installation) = installation();
    let program = &installation.program;
    let busy = File::options().read(true).share_mode(0).open(program).unwrap();
    assert!(matches!(files::check_start(program, Duration::ZERO), Err(Failure::Io(_))));
    assert_eq!(mode(), before);
    drop(busy);
    assert!(matches!(files::check_start(program, Duration::ZERO), Err(Failure::Refused(_))));
    assert_eq!(mode(), before);
}

#[cfg(target_os = "linux")]
#[test]
fn a_redirected_program_stops_the_exchange_before_the_first_change() {
    let (folder, installation) = installation();
    let other = Folder::new();
    let lock = store(&installation);
    let cli = folder.0.join(CLI);
    fs::rename(&cli, other.0.join(CLI)).unwrap();
    std::os::unix::fs::symlink(other.0.join(CLI), &cli).unwrap();
    let mut steps = 0;
    assert!(lock
        .install(&stage(&installation), &mut |_| {
            steps += 1;
            Ok(())
        })
        .is_err());
    assert_eq!(steps, 0);
    assert!(cli.is_symlink());
    assert_eq!(snapshot(&folder), files_of("1.0.0"));
}
