// The requests of the updater plugin, which needs an app. Linux only: with an app, the test program
// imports dialog functions that Windows provides only to programs with a manifest for them.

use std::cell::Cell;
use std::io::{BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::sync::{mpsc, Arc, OnceLock};

use super::*;

// All tests share one app without a window, because GTK stays with one thread.
fn app() -> &'static AppHandle {
    static APP: OnceLock<AppHandle> = OnceLock::new();
    APP.get_or_init(|| {
        let (started, wait) = mpsc::channel();
        std::thread::spawn(move || {
            let mut context = tauri::generate_context!();
            context.package_info_mut().version = version("1.0.0");
            let config = context.config_mut().plugins.0.get_mut("updater").unwrap();
            config["pubkey"] = json!("");
            config["dangerousInsecureTransportProtocol"] = json!(true);
            let app = tauri::Builder::default()
                .any_thread()
                .plugin(tauri_plugin_updater::Builder::new().build())
                .build(context)
                .unwrap();
            started.send(app.handle().clone()).unwrap();
            app.run(|_, _| {});
        });
        wait.recv().expect("the app did not start with an empty public key")
    })
}

// The secret half of the key was not kept. A new archive needs a new key and new signatures.
const SIGNED: &str = "9.9.9";
const SIGNED_ARCHIVE: &[u8] = include_bytes!("../testdata/pxlspool-9.9.9-linux-x64.tar.gz");
const SIGNATURE: &str = include_str!("../testdata/pxlspool-9.9.9-linux-x64.sig");

fn updater_for(address: &str) -> Updater {
    updater(app())
        .pubkey(include_str!("../testdata/key.pub"))
        .endpoints(vec![format!("{address}/latest.json").parse().unwrap()])
        .unwrap()
        .build()
        .unwrap()
}

// Serves /latest.json and /archive on 127.0.0.1 and counts the requests.
struct Server {
    requests: Arc<AtomicU32>,
    updater: Updater,
}

impl Server {
    // An archive is sent only if `on_download` returns true.
    fn start(
        latest: impl Fn(&str) -> String + Send + 'static,
        archive: Vec<u8>,
        on_download: impl Fn() -> bool + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let updater = updater_for(&address);
        let requests = Arc::new(AtomicU32::new(0));
        let count = requests.clone();
        std::thread::spawn(move || {
            // Requests without an answer stay open.
            let mut unanswered = Vec::new();
            for stream in listener.incoming().flatten() {
                count.fetch_add(1, Ordering::SeqCst);
                if request_path(&stream) == "/latest.json" {
                    answer(stream, latest(&address).as_bytes());
                } else if on_download() {
                    answer(stream, &archive);
                } else {
                    unanswered.push(stream);
                }
            }
        });
        Self { requests, updater }
    }

    fn signed() -> Self {
        Self::start(latest(SIGNED), SIGNED_ARCHIVE.to_vec(), || true)
    }

    fn requests(&self) -> u32 {
        self.requests.load(Ordering::SeqCst)
    }
}

fn request_path(stream: &TcpStream) -> String {
    let mut lines = BufReader::new(stream).lines().map_while(Result::ok);
    let request = lines.next().unwrap_or_default();
    lines.take_while(|line| !line.is_empty()).for_each(drop);
    request.split(' ').nth(1).unwrap_or_default().to_string()
}

fn answer(mut stream: TcpStream, body: &[u8]) {
    let length = body.len();
    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
    let _ = stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(body));
}

fn latest(version: &str) -> impl Fn(&str) -> String {
    let version = version.to_string();
    move |address| {
        let platform = json!({ "url": format!("{address}/archive"), "signature": SIGNATURE });
        let platforms = json!({ "windows-x86_64": platform, "linux-x86_64": platform });
        json!({ "version": version, "platforms": platforms }).to_string()
    }
}

#[test]
#[ignore = "needs its own Xvfb display"]
fn a_newer_version_is_downloaded_once_and_prepared_and_removed_after_its_first_start() {
    let (folder, installation) = installation();
    let server = Server::signed();
    let updates = Updates::new(None);
    assert_eq!(updates.round(&installation, &ON, &server.updater), CHECK_INTERVAL);
    assert_eq!(
        serde_json::to_value(updates.status().clone()).unwrap(),
        json!({ "state": "ready", "version": "9.9.9" })
    );
    assert!(installation.area.is_prepared());
    assert_eq!(snapshot(&folder), files_of("1.0.0"));
    assert_eq!(server.requests(), 2);

    updates.round(&installation, &ON, &server.updater);
    assert_eq!(server.requests(), 3);
    lock(&installation).give_up(&version(SIGNED)).unwrap();
    updates.round(&installation, &ON, &server.updater);
    assert_eq!(server.requests(), 4);
    assert_eq!(*updates.status(), status(Progress::Available, SIGNED));

    let new = Installation::at(installation.program.clone(), &version(SIGNED)).unwrap();
    Updates::new(None).finish(&new, &ON).unwrap();
    assert_eq!(update_folder(&folder), ["lock"]);
}

#[test]
#[ignore = "needs its own Xvfb display"]
fn a_newer_release_replaces_a_prepared_one() {
    let (_folder, installation) = installation();
    store(&installation).unpack(&version("2.0.0")).unwrap();
    let server = Server::signed();
    let updates = Updates::new(None);
    updates.round(&installation, &ON, &server.updater);
    assert_eq!(stage(&installation).version, version(SIGNED));
    assert_eq!(*updates.status(), status(Progress::Ready, SIGNED));
}

#[test]
#[ignore = "needs its own Xvfb display"]
fn a_version_that_is_not_newer_is_ignored() {
    for offered in ["1.0.0", "0.9.0"] {
        let (folder, installation) = installation();
        let server = Server::start(latest(offered), SIGNED_ARCHIVE.to_vec(), || true);
        let updates = Updates::new(None);
        assert_eq!(updates.round(&installation, &ON, &server.updater), CHECK_INTERVAL);
        assert_eq!(*updates.status(), None);
        assert_eq!(server.requests(), 1, "{offered}");
        assert!(!folder.0.join(".update").exists());
    }
}

#[test]
#[ignore = "needs its own Xvfb display"]
fn an_archive_with_a_wrong_signature_is_only_announced() {
    let (folder, installation) = installation();
    let changed = [SIGNED_ARCHIVE, b"x"].concat();
    let server = Server::start(latest(SIGNED), changed, || true);
    let updates = Updates::new(None);
    assert_eq!(updates.round(&installation, &ON, &server.updater), CHECK_INTERVAL);
    assert_eq!(*updates.status(), status(Progress::Available, SIGNED));
    assert_eq!(server.requests(), 2);
    assert_eq!(update_folder(&folder), ["lock"]);
}

#[test]
#[ignore = "needs its own Xvfb display"]
fn a_bad_answer_and_a_missing_server_show_nothing_and_are_tried_again_sooner() {
    let (_folder, installation) = installation();
    let updates = Updates::new(None);
    for bad in ["", "<html>", "{}", r#"{"version":"x","platforms":{}}"#] {
        let server = Server::start(move |_| bad.to_string(), Vec::new(), || true);
        assert_eq!(updates.round(&installation, &ON, &server.updater), RETRY_INTERVAL, "{bad}");
        assert_eq!(*updates.status(), None);
    }
    let unused = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let updater = updater_for(&format!("http://{unused}"));
    assert_eq!(updates.round(&installation, &ON, &updater), RETRY_INTERVAL);
    assert_eq!(*updates.status(), None);
}

#[test]
#[ignore = "needs its own Xvfb display"]
fn what_cannot_update_itself_is_told_about_a_new_version_and_stays_as_it_is() {
    let server = Server::signed();
    let (folder, installation) = installation();
    let updates = Updates::new(None);
    let only_told = Host { installs: false, ..ON };
    assert_eq!(updates.round(&installation, &only_told, &server.updater), CHECK_INTERVAL);
    assert_eq!(*updates.status(), status(Progress::Available, SIGNED));
    assert!(!folder.0.join(".update").exists());

    // A file in the place of the folder stands for a folder without write access.
    fs::write(folder.0.join(".update"), "").unwrap();
    let updates = Updates::new(None);
    assert_eq!(updates.round(&installation, &ON, &server.updater), CHECK_INTERVAL);
    assert_eq!(*updates.status(), status(Progress::Available, SIGNED));
    assert_eq!(server.requests(), 2, "an archive was downloaded for nothing");
}

#[test]
#[ignore = "needs its own Xvfb display"]
fn during_a_recording_the_archive_is_stored_but_not_unpacked() {
    let (folder, installation) = installation();
    let server = Server::signed();
    let updates = Updates::new(None);
    let idle = AtomicBool::new(false);
    let updater = &server.updater;
    std::thread::scope(|scope| {
        let round = scope.spawn(|| {
            let host = Host { idle: &|| idle.load(Ordering::SeqCst), ..ON };
            updates.round(&installation, &host, updater)
        });
        wait_until("nothing was stored", || installation.area.stage().is_some());
        std::thread::sleep(Duration::from_millis(500));
        let stored = update_folder(&folder);
        let shown = updates.status().clone();
        idle.store(true, Ordering::SeqCst);
        updates.setting_changed();
        round.join().unwrap();
        assert_eq!(stored, ["archive.tar.gz", "lock", "state.json"]);
        assert_eq!(shown, None);
    });
    assert_eq!(*updates.status(), status(Progress::Ready, SIGNED));
}

#[test]
#[ignore = "needs its own Xvfb display"]
fn switching_updates_off_deletes_a_prepared_one_and_switching_them_on_prepares_it_again() {
    let (folder, installation) = installation();
    let server = Server::signed();
    let updates = Updates::new(None);
    let on = Cell::new(true);
    let host = Host { auto_update: &|| on.get(), ..ON };
    updates.round(&installation, &host, &server.updater);
    assert_eq!(*updates.status(), status(Progress::Ready, SIGNED));

    on.set(false);
    updates.setting_changed();
    let begin = Instant::now();
    updates.wait(Duration::from_secs(60));
    assert!(begin.elapsed() < Duration::from_secs(30), "the change did not end the wait");
    let requests = server.requests();
    updates.round(&installation, &host, &server.updater);
    assert_eq!(update_folder(&folder), ["lock"]);
    assert_eq!(*updates.status(), None);
    assert_eq!(server.requests(), requests);

    on.set(true);
    updates.round(&installation, &host, &server.updater);
    assert_eq!(*updates.status(), status(Progress::Ready, SIGNED));
    assert!(installation.area.is_prepared());
}

#[test]
#[ignore = "needs its own Xvfb display"]
fn switching_updates_off_during_a_download_ends_it_and_deletes_an_older_prepared_one() {
    // The server never answers, or the archive is there before the thread hears of the change.
    for answers in [false, true] {
        let (folder, installation) = installation();
        drop(store(&installation));
        let updates = Arc::new(Updates::new(None));
        let on = Arc::new(AtomicBool::new(true));
        let (changed, switch) = (updates.clone(), on.clone());
        let server = Server::start(latest(SIGNED), SIGNED_ARCHIVE.to_vec(), move || {
            switch.store(false, Ordering::SeqCst);
            if !answers {
                changed.setting_changed();
            }
            answers
        });
        let host = Host { auto_update: &|| on.load(Ordering::SeqCst), ..ON };
        updates.round(&installation, &host, &server.updater);
        assert_eq!(server.requests(), 2);
        assert_eq!(update_folder(&folder), ["lock"], "answers: {answers}");
        assert_eq!(*updates.status(), None);
    }
}
