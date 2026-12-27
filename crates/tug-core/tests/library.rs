#![allow(clippy::unwrap_used)]

use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use mdm_engine::state::{ResumeState, state_path};
use mdm_labserver::{Config, LabServer, content};
use tug_core::{
    AddOptions, ConnectionStatus, Cookies, Download, DownloadId, DownloadState, EventKind, Library,
    LibraryError, MINUTES_PER_DAY, Origin, Place, Schedule, Settings, Store,
};

fn assert_intact(path: &Path, seed: u64, len: usize) {
    let mut want = vec![0; len];
    content::fill(seed, 0, &mut want);
    let got = std::fs::read(path).unwrap();
    assert_eq!(got.len(), len, "size of {}", path.display());
    assert!(got == want, "content of {}", path.display());
}

async fn tick_until(library: &Library, done: impl Fn(&Library) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        library.tick().await.unwrap();
        if done(library) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out: {:?}", library.list());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn kinds(library: &Library, id: DownloadId) -> Vec<EventKind> {
    library
        .events(id)
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect()
}

fn state_of(library: &Library, id: DownloadId) -> DownloadState {
    library.get(id).unwrap().state
}

async fn received_at_least(library: &Library, id: DownloadId, bytes: u64) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let live = library.tick().await.unwrap().live;
        if live.iter().any(|(i, p)| *i == id && p.received >= bytes) {
            return;
        }
        assert!(Instant::now() < deadline, "never reached {bytes} bytes");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn adds_and_completes_a_download() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();

    let url = lab.url("/gen/3M/fedora.iso?seed=3").parse().unwrap();
    let id = library.add(url, dir.path()).await.unwrap();
    tick_until(&library, |l| state_of(l, id) == DownloadState::Done).await;

    let done: Download = library.get(id).unwrap();
    let file = done.file.clone().unwrap();
    assert_eq!(file, dir.path().join("fedora.iso"));
    assert_intact(&file, 3, 3 << 20);
    assert_eq!((done.received, done.size), (3 << 20, Some(3 << 20)));
    assert!(done.finished.is_some() && done.error.is_none());

    let events = library.events(id).unwrap();
    assert_eq!(
        kinds(&library, id),
        [EventKind::Added, EventKind::Started, EventKind::Finished]
    );
    assert_eq!(events[2].bytes, Some(3 << 20));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_download_resumes_to_an_intact_file() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();

    let url = lab.url("/gen/6M/talk.mp4?seed=11&rate=1M").parse().unwrap();
    let id = library.add(url, dir.path()).await.unwrap();
    received_at_least(&library, id, 1 << 20).await;
    library.pause(id).await.unwrap();

    let paused = library.get(id).unwrap();
    assert_eq!(paused.state, DownloadState::Paused);
    assert!(paused.received > 0 && paused.error.is_none());
    assert!(
        !paused.file.clone().unwrap().exists(),
        "no final file while paused"
    );

    library.resume(id).await.unwrap();
    tick_until(&library, |l| state_of(l, id) == DownloadState::Done).await;
    assert_intact(&library.get(id).unwrap().file.unwrap(), 11, 6 << 20);

    assert_eq!(
        kinds(&library, id),
        [
            EventKind::Added,
            EventKind::Started,
            EventKind::Paused,
            EventKind::Resumed,
            EventKind::Finished
        ]
    );
    let events = library.events(id).unwrap();
    assert_eq!(events[2].bytes, Some(paused.received));
    assert_eq!(events[3].bytes, Some(paused.received));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_shows_its_segments_connections_server_and_log_and_keeps_them_when_paused() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();

    let url = lab
        .url("/gen/8M/fedora.iso?seed=5&rate=2M")
        .parse()
        .unwrap();
    let id = library.add(url, dir.path()).await.unwrap();
    received_at_least(&library, id, 1 << 20).await;

    let seen = library.inspect(id).await.unwrap().unwrap();
    let segments = &seen.segments;
    assert_eq!(segments.first().map(|s| s.start), Some(0), "{segments:?}");
    assert_eq!(
        segments.last().map(|s| s.end),
        Some(8 << 20),
        "{segments:?}"
    );
    assert!(
        segments.windows(2).all(|w| w[0].end == w[1].start),
        "{segments:?}"
    );
    let on_disk: u64 = segments.iter().map(|s| s.cursor - s.start).sum();
    assert!(on_disk > 0, "{segments:?}");
    assert!(
        seen.connections
            .iter()
            .any(|c| c.status == ConnectionStatus::Receiving && c.received > 0),
        "{:?}",
        seen.connections
    );
    let server = seen.server.unwrap();
    assert!(server.ip.is_some_and(|ip| ip.is_loopback()), "{server:?}");
    assert!(!server.proxied && server.cdn.is_none(), "{server:?}");
    assert!(!seen.log.is_empty());
    assert!(seen.log.windows(2).all(|w| w[0].seq < w[1].seq));

    library.pause(id).await.unwrap();
    let kept = library.inspect(id).await.unwrap().unwrap();
    assert_eq!(kept.segments.last().map(|s| s.end), Some(8 << 20));
    assert!(kept.log.len() >= seen.log.len(), "{:?}", kept.log);

    library.remove(id, true).await.unwrap();
    assert!(matches!(
        library.inspect(id).await,
        Err(LibraryError::Unknown(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_running_at_shutdown_resume_when_the_library_opens() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tug.db");
    let downloads = dir.path().join("downloads");
    std::fs::create_dir(&downloads).unwrap();

    let id = {
        let library = Library::open(Store::open(&db).unwrap()).await.unwrap();
        let url = lab
            .url("/gen/6M/backup.tar?seed=17&rate=1M")
            .parse()
            .unwrap();
        let id = library.add(url, &downloads).await.unwrap();
        received_at_least(&library, id, 1 << 20).await;
        library.pause(id).await.unwrap();
        id
    };
    Store::open(&db)
        .unwrap()
        .set_state(
            id,
            DownloadState::Downloading,
            None,
            std::time::SystemTime::now(),
        )
        .unwrap();

    let library = Library::open(Store::open(&db).unwrap()).await.unwrap();
    assert_eq!(state_of(&library, id), DownloadState::Downloading);
    tick_until(&library, |l| state_of(l, id) == DownloadState::Done).await;
    assert_intact(&library.get(id).unwrap().file.unwrap(), 17, 6 << 20);
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ended = self.0.kill().and_then(|()| self.0.wait());
    }
}

// Runs in a process of its own, which ends only by a kill or, when the test is gone, by the clock.
async fn download_until_killed(link: &str, home: &Path) {
    let library = Library::open(Store::open(&home.join("tug.db")).unwrap())
        .await
        .unwrap();
    let slow = AddOptions {
        speed_limit: Some(1 << 20),
        ..AddOptions::default()
    };
    let url = link.parse().unwrap();
    library
        .add_with(url, home, &Origin::default(), slow)
        .await
        .unwrap();
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(60) {
        library.tick().await.unwrap();
        library.record_progress().await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_whose_process_was_killed_goes_on_to_an_intact_file() {
    const LINK: &str = "TUG_TEST_KILLED_LINK";
    const HOME: &str = "TUG_TEST_KILLED_HOME";
    if let (Ok(link), Some(home)) = (std::env::var(LINK), std::env::var_os(HOME)) {
        return download_until_killed(&link, Path::new(&home)).await;
    }

    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut process = Process(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_download_whose_process_was_killed_goes_on_to_an_intact_file",
            ])
            .env(LINK, lab.url("/gen/16M/killed.iso?seed=59"))
            .env(HOME, dir.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let file = dir.path().join("killed.iso");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ResumeState::load(&state_path(&file)).is_ok_and(|saved| saved.downloaded() > 0) {
        assert!(Instant::now() < deadline, "no progress was saved");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(process.0.try_wait().unwrap().is_none(), "it still runs");
    drop(process);

    let store = Store::open(&dir.path().join("tug.db")).unwrap();
    let killed = store.list().unwrap().remove(0);
    assert_eq!(killed.state, DownloadState::Downloading);
    assert!(!file.exists() && killed.received > 0);

    let library = Library::open(store).await.unwrap();
    library.set_options(killed.id, None, None).await.unwrap();
    tick_until(&library, |l| state_of(l, killed.id) == DownloadState::Done).await;
    assert_intact(&file, 59, 16 << 20);
    assert_eq!(
        kinds(&library, killed.id),
        [
            EventKind::Added,
            EventKind::Started,
            EventKind::Resumed,
            EventKind::Finished
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_origin_survives_a_restart_and_is_forgotten_when_done() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tug.db");
    let downloads = dir.path().join("downloads");
    std::fs::create_dir(&downloads).unwrap();
    let origin = Origin::new(None, Some("token=xyz"), Some("Mozilla/5.0 Firefox/150.0")).unwrap();

    let id = {
        let library = Library::open(Store::open(&db).unwrap()).await.unwrap();
        let url = lab
            .url("/gen/4M/private.zip?seed=31&rate=1M")
            .parse()
            .unwrap();
        let id = library.add_from(url, &downloads, &origin).await.unwrap();
        received_at_least(&library, id, 1 << 20).await;
        library.pause(id).await.unwrap();
        id
    };
    assert_eq!(Store::open(&db).unwrap().origin(id).unwrap(), origin);
    let before = lab.log().len();

    let library = Library::open(Store::open(&db).unwrap()).await.unwrap();
    library.resume(id).await.unwrap();
    tick_until(&library, |l| state_of(l, id) == DownloadState::Done).await;
    assert_intact(&library.get(id).unwrap().file.unwrap(), 31, 4 << 20);

    let log = lab.log();
    assert!(log.len() > before);
    assert!(
        log[before..]
            .iter()
            .all(|e| e.cookie.as_deref() == Some("token=xyz")
                && e.user_agent.as_deref() == Some("Mozilla/5.0 Firefox/150.0")),
        "{:?}",
        &log[before..]
    );
    assert_eq!(
        Store::open(&db).unwrap().origin(id).unwrap(),
        Origin::default()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_add_waits_for_resume_then_downloads_with_its_origin() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();
    let origin = Origin::new(None, Some("session=wait"), None).unwrap();

    let url = lab.url("/gen/2M/held.bin?seed=37").parse().unwrap();
    let id = library.add_paused(url, dir.path(), &origin).unwrap();
    assert_eq!(state_of(&library, id), DownloadState::Paused);
    assert_eq!(kinds(&library, id), vec![EventKind::Added]);
    library.tick().await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(lab.log().is_empty(), "a paused add sent {:?}", lab.log());

    library.resume(id).await.unwrap();
    tick_until(&library, |l| state_of(l, id) == DownloadState::Done).await;
    assert_intact(&library.get(id).unwrap().file.unwrap(), 37, 2 << 20);
    assert!(
        lab.log()
            .iter()
            .all(|e| e.cookie.as_deref() == Some("session=wait"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_paused_download_goes_when_removed_if_paused() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();
    let origin = Origin::default();
    let waiting = library
        .add_paused(
            lab.url("/gen/1M/w.bin?seed=41").parse().unwrap(),
            dir.path(),
            &origin,
        )
        .unwrap();
    let running = library
        .add_paused(
            lab.url("/gen/8M/r.bin?seed=43&rate=1M").parse().unwrap(),
            dir.path(),
            &origin,
        )
        .unwrap();
    library.resume(running).await.unwrap();

    assert!(!library.remove_if_paused(running).await.unwrap());
    assert_eq!(state_of(&library, running), DownloadState::Downloading);
    assert!(library.remove_if_paused(waiting).await.unwrap());
    assert!(matches!(
        library.get(waiting),
        Err(LibraryError::Unknown(_))
    ));
    assert!(matches!(
        library.resume(waiting).await,
        Err(LibraryError::Unknown(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_download_whose_files_cannot_go_stays_in_the_list() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();
    let url = lab.url("/gen/6M/kept.bin?seed=47&rate=1M").parse().unwrap();
    let id = library.add(url, dir.path()).await.unwrap();
    received_at_least(&library, id, 1 << 20).await;
    library.pause(id).await.unwrap();

    let writable = |mode| std::fs::set_permissions(dir.path(), Permissions::from_mode(mode));
    writable(0o555).unwrap();
    let refused = library.remove_if_paused(id).await;
    writable(0o755).unwrap();
    assert!(
        matches!(refused, Err(LibraryError::Delete { .. })),
        "{refused:?}"
    );
    assert_eq!(library.get(id).unwrap().state, DownloadState::Paused);

    assert!(library.remove_if_paused(id).await.unwrap());
    assert!(library.list().unwrap().is_empty());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

async fn limited(max_active: u32) -> Library {
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();
    library
        .update_settings(Settings {
            max_active,
            ..library.settings().unwrap()
        })
        .unwrap();
    library
}

// Hours that hold the present local minute, or that start two hours from now.
fn hours(open: bool) -> Schedule {
    let now = jiff::ZonedDateTime::now();
    let minute = i32::from(now.hour()) * 60 + i32::from(now.minute());
    let shift =
        |by: i32| u16::try_from((minute + by).rem_euclid(i32::from(MINUTES_PER_DAY))).unwrap();
    let (start, stop) = if open { (-60, 60) } else { (120, 180) };
    Schedule {
        days: Schedule::EVERY_DAY,
        start: shift(start),
        stop: shift(stop),
    }
}

fn schedule(library: &Library, schedule: Schedule) {
    library
        .update_settings(Settings {
            schedule: Some(schedule),
            ..library.settings().unwrap()
        })
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_wait_for_the_scheduled_hours_and_go_back_to_the_queue_after_them() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = limited(3).await;
    schedule(&library, hours(false));
    let url = lab
        .url("/gen/4M/night.bin?seed=91&rate=1M")
        .parse()
        .unwrap();
    let id = library.add(url, dir.path()).await.unwrap();
    library.tick().await.unwrap();
    assert_eq!(state_of(&library, id), DownloadState::Queued);
    assert!(lab.log().is_empty(), "it sent {:?}", lab.log());

    schedule(&library, hours(true));
    library.tick().await.unwrap();
    assert_eq!(state_of(&library, id), DownloadState::Downloading);
    received_at_least(&library, id, 256 << 10).await;

    schedule(&library, hours(false));
    let tick = library.tick().await.unwrap();
    assert_eq!(state_of(&library, id), DownloadState::Queued);
    assert_eq!(tick.changed, vec![id]);
    assert_eq!(
        kinds(&library, id),
        [EventKind::Added, EventKind::Started, EventKind::Paused]
    );
    assert!(library.get(id).unwrap().received >= 256 << 10);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_queue_starts_downloads_in_order_up_to_the_limit() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = limited(1).await;
    let link = |name: &str, seed: u32| {
        lab.url(&format!("/gen/2M/{name}?seed={seed}&rate=4M"))
            .parse()
            .unwrap()
    };
    let a = library.add(link("a.bin", 51), dir.path()).await.unwrap();
    let b = library.add(link("b.bin", 52), dir.path()).await.unwrap();
    let c = library.add(link("c.bin", 53), dir.path()).await.unwrap();
    assert_eq!(
        [a, b, c].map(|id| state_of(&library, id)),
        [
            DownloadState::Downloading,
            DownloadState::Queued,
            DownloadState::Queued
        ]
    );

    assert!(library.place(c, Place::First).unwrap());
    library.pause(a).await.unwrap();
    assert_eq!(state_of(&library, c), DownloadState::Downloading);
    assert_eq!(state_of(&library, b), DownloadState::Queued);

    library.resume(a).await.unwrap();
    assert_eq!(
        state_of(&library, a),
        DownloadState::Queued,
        "the limit holds"
    );
    tick_until(&library, |l| state_of(l, c) == DownloadState::Done).await;
    tick_until(&library, |l| state_of(l, a) != DownloadState::Queued).await;
    assert_eq!(
        state_of(&library, b),
        DownloadState::Queued,
        "a keeps its place ahead of b"
    );
    tick_until(&library, |l| {
        [a, b]
            .iter()
            .all(|&id| state_of(l, id) == DownloadState::Done)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_next_tick_reports_what_changed_outside_a_tick() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = limited(1).await;
    let link = |name: &str| {
        lab.url(&format!("/gen/4M/{name}?seed=81&rate=1M"))
            .parse()
            .unwrap()
    };
    let a = library.add(link("a.bin"), dir.path()).await.unwrap();
    let b = library.add(link("b.bin"), dir.path()).await.unwrap();
    assert_eq!(library.tick().await.unwrap().changed, vec![a, b]);
    let deadline = Instant::now() + Duration::from_secs(20);
    while library.get(a).unwrap().file.is_none() {
        assert!(Instant::now() < deadline, "a never got its file name");
        library.tick().await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(library.tick().await.unwrap().changed.is_empty());

    library.pause_all().await.unwrap();
    assert_eq!(library.tick().await.unwrap().changed, vec![a, b]);
    library.resume_all().await.unwrap();
    let tick = library.tick().await.unwrap();
    assert_eq!(tick.changed, vec![a, b]);
    assert_eq!(state_of(&library, b), DownloadState::Queued);
    assert!(tick.settled.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_that_cannot_start_settles_as_failed_on_the_next_tick() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = limited(1).await;
    let url = lab
        .url("/gen/4M/broken.bin?seed=83&rate=1M")
        .parse()
        .unwrap();
    let id = library.add(url, dir.path()).await.unwrap();
    received_at_least(&library, id, 256 << 10).await;
    library.pause(id).await.unwrap();
    let file = library.get(id).unwrap().file.unwrap();
    std::fs::write(mdm_engine::state::state_path(&file), "not a state file").unwrap();
    library.tick().await.unwrap();

    library.resume(id).await.unwrap();
    let failed = library.get(id).unwrap();
    assert_eq!(failed.state, DownloadState::Failed);
    assert!(failed.error.is_some_and(|e| !e.is_empty()));
    assert_eq!(library.tick().await.unwrap().settled, vec![id]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_raised_limit_starts_the_waiting_on_the_next_tick_and_a_paused_wait_leaves_the_queue() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = limited(1).await;
    let link = |name: &str| {
        lab.url(&format!("/gen/4M/{name}?seed=61&rate=1M"))
            .parse()
            .unwrap()
    };
    let a = library.add(link("a.bin"), dir.path()).await.unwrap();
    let b = library.add(link("b.bin"), dir.path()).await.unwrap();
    let c = library.add(link("c.bin"), dir.path()).await.unwrap();

    library.pause(c).await.unwrap();
    assert_eq!(state_of(&library, c), DownloadState::Paused);
    assert_eq!(
        kinds(&library, c),
        vec![EventKind::Added, EventKind::Paused]
    );

    library
        .update_settings(Settings {
            max_active: 3,
            ..library.settings().unwrap()
        })
        .unwrap();
    library.tick().await.unwrap();
    assert_eq!(
        [a, b, c].map(|id| state_of(&library, id)),
        [
            DownloadState::Downloading,
            DownloadState::Downloading,
            DownloadState::Paused
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_all_holds_the_queue_too_and_resume_all_refills_it_in_order() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = limited(1).await;
    let link = |name: &str| {
        lab.url(&format!("/gen/4M/{name}?seed=71&rate=1M"))
            .parse()
            .unwrap()
    };
    let a = library.add(link("a.bin"), dir.path()).await.unwrap();
    let b = library.add(link("b.bin"), dir.path()).await.unwrap();
    let c = library.add(link("c.bin"), dir.path()).await.unwrap();
    received_at_least(&library, a, 256 << 10).await;

    library.pause_all().await.unwrap();
    library.tick().await.unwrap();
    assert_eq!(
        [a, b, c].map(|id| state_of(&library, id)),
        [DownloadState::Paused; 3],
        "nothing took the freed place"
    );
    assert_eq!(
        kinds(&library, b),
        vec![EventKind::Added, EventKind::Paused]
    );

    let mut queued = library.resume_all().await.unwrap();
    queued.sort();
    assert_eq!(queued, vec![a, b, c]);
    assert_eq!(
        [a, b, c].map(|id| state_of(&library, id)),
        [
            DownloadState::Downloading,
            DownloadState::Queued,
            DownloadState::Queued
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_with_delete_clears_the_partial_files() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();

    let url = lab
        .url("/gen/6M/dataset.bin?seed=5&rate=1M")
        .parse()
        .unwrap();
    let id = library.add(url, dir.path()).await.unwrap();
    received_at_least(&library, id, 1 << 20).await;
    library.pause(id).await.unwrap();
    assert!(
        std::fs::read_dir(dir.path()).unwrap().count() > 0,
        "the paused download left its part and state files"
    );

    library.remove(id, true).await.unwrap();
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        0,
        "files left behind"
    );
    assert!(matches!(library.get(id), Err(LibraryError::Unknown(_))));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_download_that_fails_to_go_stays_paused_with_its_inspection() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();

    let url = lab
        .url("/gen/64M/stuck.bin?seed=6&rate=256K")
        .parse()
        .unwrap();
    let id = library.add(url, dir.path()).await.unwrap();
    received_at_least(&library, id, 1 << 20).await;
    // A folder at the finished file's path can't be deleted as a file.
    let file = library.get(id).unwrap().file.unwrap();
    std::fs::create_dir(&file).unwrap();

    assert!(matches!(
        library.remove(id, true).await,
        Err(LibraryError::Delete { .. })
    ));
    assert_eq!(state_of(&library, id), DownloadState::Paused);
    assert!(library.inspect(id).await.unwrap().is_some());

    std::fs::remove_dir(&file).unwrap();
    library.remove(id, true).await.unwrap();
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        0,
        "files left behind"
    );
    assert!(matches!(
        library.inspect(id).await,
        Err(LibraryError::Unknown(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_add_can_wait_paused_or_go_first_in_the_queue() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let library = limited(1).await;
    let dir = tempfile::tempdir().unwrap();
    let link = |name: &str| format!("https://example.invalid/{name}").parse().unwrap();
    let slow = lab.url("/gen/8M/busy.bin?seed=8&rate=64K").parse().unwrap();
    let busy = library.add(slow, dir.path()).await.unwrap();
    let later = library.add(link("later.bin"), dir.path()).await.unwrap();
    let first = library
        .add_with(
            link("first.bin"),
            dir.path(),
            &Origin::default(),
            AddOptions {
                first: true,
                ..AddOptions::default()
            },
        )
        .await
        .unwrap();
    let held = library
        .add_with(
            link("held.bin"),
            dir.path(),
            &Origin::default(),
            AddOptions {
                paused: true,
                first: true,
                ..AddOptions::default()
            },
        )
        .await
        .unwrap();

    let waiting: Vec<DownloadId> = library
        .list()
        .unwrap()
        .into_iter()
        .filter(|d| d.state == DownloadState::Queued)
        .map(|d| d.id)
        .collect();
    assert!(
        waiting.contains(&first) && waiting.contains(&later),
        "{waiting:?}"
    );
    assert_eq!(state_of(&library, held), DownloadState::Paused);
    assert_eq!(kinds(&library, held), [EventKind::Added]);
    let first_place = library.get(first).unwrap().position;
    assert!(first_place < library.get(later).unwrap().position);
    assert!(
        library.get(held).unwrap().position < first_place,
        "a held download waits at the top"
    );
    assert_eq!(state_of(&library, busy), DownloadState::Downloading);
    assert!(matches!(
        library
            .add_with(
                link("bad.bin"),
                dir.path(),
                &Origin::default(),
                AddOptions {
                    connections: Some(0),
                    ..AddOptions::default()
                },
            )
            .await,
        Err(LibraryError::Settings(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_takes_a_name_before_it_starts_and_its_file_one_after_it_finishes() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();

    let url = lab.url("/gen/1M/server-name.bin?seed=9").parse().unwrap();
    let id = library
        .add_with(
            url,
            dir.path(),
            &Origin::default(),
            AddOptions {
                paused: true,
                name: Some(" first-name.bin ".into()),
                ..AddOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(library.get(id).unwrap().name(), "first-name.bin");
    library.rename(id, "my-name.bin").await.unwrap();
    assert_eq!(library.search("my name").unwrap(), [id]);
    library.resume(id).await.unwrap();
    tick_until(&library, |l| state_of(l, id) == DownloadState::Done).await;
    let done = library.get(id).unwrap().file.unwrap();
    assert_eq!(done, dir.path().join("my-name.bin"));
    assert_intact(&done, 9, 1 << 20);

    std::fs::write(dir.path().join("taken.bin"), b"mine").unwrap();
    assert!(matches!(
        library.rename(id, "taken.bin").await,
        Err(LibraryError::NameTaken(_))
    ));
    assert_eq!(
        std::fs::read(dir.path().join("taken.bin")).unwrap(),
        b"mine"
    );
    for bad in ["", " ", "..", "a/b.bin"] {
        assert!(
            matches!(library.rename(id, bad).await, Err(LibraryError::BadName(_))),
            "{bad:?}"
        );
    }
    library.rename(id, "final.bin").await.unwrap();
    let renamed = library.get(id).unwrap();
    assert_eq!(
        renamed.file.as_deref(),
        Some(dir.path().join("final.bin").as_path())
    );
    assert_eq!(renamed.name(), "final.bin");
    assert_intact(&dir.path().join("final.bin"), 9, 1 << 20);
    assert!(!done.exists());

    let url = lab
        .url("/gen/8M/busy.bin?seed=10&rate=64K")
        .parse()
        .unwrap();
    let busy = library.add(url, dir.path()).await.unwrap();
    received_at_least(&library, busy, 64 << 10).await;
    assert!(matches!(
        library.rename(busy, "other.bin").await,
        Err(LibraryError::CantRename)
    ));
    library.pause(busy).await.unwrap();
    assert!(matches!(
        library.rename(busy, "other.bin").await,
        Err(LibraryError::CantRename)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn new_headers_go_with_the_next_start_and_a_finished_download_takes_none() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();
    let old = Origin::new(Some("https://old.example/"), Some("old=1"), None).unwrap();
    let url = lab.url("/gen/2M/headers.bin?seed=12").parse().unwrap();
    let id = library.add_paused(url, dir.path(), &old).unwrap();

    let new = library
        .set_origin(
            id,
            Some("https://example.org/page"),
            Cookies::Set("session=xyz"),
            Some("Mozilla/5.0 (X11; Linux x86_64) Test"),
        )
        .unwrap();
    assert_eq!(library.origin(id).unwrap(), new);
    assert_eq!(new.cookies(), Some("session=xyz"));
    let kept = library
        .set_origin(
            id,
            Some("https://example.org/page"),
            Cookies::Keep,
            Some("Mozilla/5.0 (X11; Linux x86_64) Test"),
        )
        .unwrap();
    assert_eq!(
        kept.cookies(),
        Some("session=xyz"),
        "Keep keeps the stored cookies"
    );
    assert!(matches!(
        library.set_origin(id, Some("ftp://nope"), Cookies::Keep, None),
        Err(LibraryError::Origin(_))
    ));
    library.resume(id).await.unwrap();
    tick_until(&library, |l| state_of(l, id) == DownloadState::Done).await;
    let log = lab.log();
    assert!(!log.is_empty());
    for entry in &log {
        assert_eq!(entry.cookie.as_deref(), Some("session=xyz"), "{entry:?}");
        assert_eq!(
            entry.user_agent.as_deref(),
            Some("Mozilla/5.0 (X11; Linux x86_64) Test")
        );
    }
    assert!(
        library.origin(id).unwrap().is_empty(),
        "a finished download keeps no origin"
    );
    assert!(matches!(
        library.set_origin(id, None, Cookies::Set("again=1"), None),
        Err(LibraryError::NoHeaders)
    ));

    let url = lab.url("/gen/1M/cleared.bin?seed=13").parse().unwrap();
    let other = library.add_paused(url, dir.path(), &old).unwrap();
    library
        .set_origin(other, None, Cookies::Clear, None)
        .unwrap();
    assert!(library.origin(other).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_file_fails_with_the_reason() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();

    let url = lab.url("/files/missing.bin").parse().unwrap();
    let id = library.add(url, dir.path()).await.unwrap();
    tick_until(&library, |l| state_of(l, id) == DownloadState::Failed).await;

    let failed = library.get(id).unwrap();
    assert!(
        failed.error.is_some_and(|e| !e.is_empty()),
        "no reason recorded"
    );
    assert!(failed.finished.is_none());

    let events = library.events(id).unwrap();
    assert_eq!(
        kinds(&library, id),
        [EventKind::Added, EventKind::Started, EventKind::Failed]
    );
    assert_eq!(events[2].detail, library.get(id).unwrap().error);
}

#[tokio::test(flavor = "multi_thread")]
async fn actions_on_a_removed_download_report_it_unknown() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();

    let url = lab.url("/gen/1M/a.bin?seed=1").parse().unwrap();
    let id = library.add(url, dir.path()).await.unwrap();
    library.remove(id, true).await.unwrap();

    assert!(matches!(
        library.pause(id).await,
        Err(LibraryError::Unknown(_))
    ));
    assert!(matches!(
        library.resume(id).await,
        Err(LibraryError::Unknown(_))
    ));
    assert!(matches!(
        library.remove(id, false).await,
        Err(LibraryError::Unknown(_))
    ));
    assert!(matches!(library.events(id), Err(LibraryError::Unknown(_))));
}
