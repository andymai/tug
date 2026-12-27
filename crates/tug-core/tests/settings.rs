#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use mdm_labserver::{Config, LabServer};
use tug_core::{
    AddOptions, Appearance, DownloadId, DownloadState, Library, LibraryError, Origin, Schedule,
    Settings, SettingsError, SlowHours, Store,
};

async fn finish(library: &Library, id: DownloadId) -> Duration {
    let started = Instant::now();
    while library.get(id).unwrap().state != DownloadState::Done {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{:?}",
            library.get(id)
        );
        library.tick().await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    started.elapsed()
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_survive_a_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tug.db");
    let chosen = Settings {
        download_dir: dir.path().join("downloads"),
        connections: 12,
        speed_limit: Some(3 << 20),
        appearance: Appearance::System,
        excluded_sites: vec!["example.org".into()],
        confirm_captures: true,
        max_active: 3,
        schedule: None,
        slow_hours: None,
        saved_views: Vec::new(),
        columns: Vec::new(),
        sort: None,
        widths: BTreeMap::new(),
    };
    Library::open(Store::open(&db).unwrap())
        .await
        .unwrap()
        .update_settings(chosen.clone())
        .unwrap();

    let reopened = Library::open(Store::open(&db).unwrap()).await.unwrap();
    assert_eq!(reopened.settings().unwrap(), chosen);
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_settings_are_refused_and_not_saved() {
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();
    let before = library.settings().unwrap();
    let result = library.update_settings(Settings {
        connections: 0,
        ..before.clone()
    });
    assert!(matches!(
        result,
        Err(LibraryError::Settings(SettingsError::Connections(0)))
    ));
    assert_eq!(library.settings().unwrap(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_global_speed_limit_holds_downloads_back() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();
    library
        .update_settings(Settings {
            download_dir: dir.path().to_owned(),
            connections: 4,
            speed_limit: Some(1 << 20),
            appearance: Appearance::System,
            excluded_sites: Vec::new(),
            confirm_captures: true,
            max_active: 3,
            schedule: None,
            slow_hours: None,
            saved_views: Vec::new(),
            columns: Vec::new(),
            sort: None,
            widths: BTreeMap::new(),
        })
        .unwrap();

    let url = lab.url("/gen/3M/limited.bin?seed=2").parse().unwrap();
    let id = library.add(url, dir.path()).await.unwrap();
    let took = finish(&library, id).await;
    assert!(
        took >= Duration::from_millis(1500),
        "3 MB at 1 MB/s took {took:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_that_run_at_once_share_the_global_speed_limit() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();
    library
        .update_settings(Settings {
            speed_limit: Some(1 << 20),
            ..library.settings().unwrap()
        })
        .unwrap();

    let started = Instant::now();
    let mut ids = Vec::new();
    for seed in [7, 8] {
        let url = lab
            .url(&format!("/gen/2M/shared{seed}.bin?seed={seed}"))
            .parse()
            .unwrap();
        ids.push(library.add(url, dir.path()).await.unwrap());
    }
    assert_eq!(library.tick().await.unwrap().live.len(), 2);
    for id in ids {
        finish(&library, id).await;
    }
    // The limit lets one second's bytes through at once, so the four take three seconds or
    // more. With a limit for each download they take two.
    let took = started.elapsed();
    assert!(
        took >= Duration::from_millis(2800),
        "2 files of 2 MB at 1 MB/s took {took:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn lifting_the_limit_speeds_up_a_running_download() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();
    let limited = Settings {
        download_dir: PathBuf::from(dir.path()),
        connections: 4,
        speed_limit: Some(256 << 10),
        appearance: Appearance::System,
        excluded_sites: Vec::new(),
        confirm_captures: true,
        max_active: 3,
        schedule: None,
        slow_hours: None,
        saved_views: Vec::new(),
        columns: Vec::new(),
        sort: None,
        widths: BTreeMap::new(),
    };
    library.update_settings(limited.clone()).unwrap();

    let url = lab.url("/gen/4M/lifted.bin?seed=4").parse().unwrap();
    let id = library.add(url, dir.path()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    library
        .update_settings(Settings {
            speed_limit: None,
            ..limited
        })
        .unwrap();

    let took = finish(&library, id).await;
    assert!(
        took < Duration::from_secs(8),
        "4 MB at 256 KB/s would take 16 s; took {took:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_keeps_its_own_limit_and_lifts_it_while_it_runs() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();

    let own = AddOptions {
        speed_limit: Some(1 << 20),
        connections: Some(2),
        ..AddOptions::default()
    };
    let url = lab.url("/gen/3M/own.bin?seed=3").parse().unwrap();
    let started = Instant::now();
    let id = library
        .add_with(url, dir.path(), &Origin::default(), own)
        .await
        .unwrap();
    let added = library.get(id).unwrap();
    assert_eq!(
        (added.connections, added.speed_limit),
        (Some(2), Some(1 << 20))
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let seen = library.inspect(id).await.unwrap().unwrap();
    assert!(
        (1..=2).contains(&seen.connections.len()),
        "{:?}",
        seen.connections
    );
    finish(&library, id).await;
    let took = started.elapsed();
    assert!(
        took >= Duration::from_millis(1500),
        "3 MB at its own 1 MB/s took {took:?}"
    );

    let url = lab.url("/gen/4M/lifted-own.bin?seed=5").parse().unwrap();
    let slow = AddOptions {
        speed_limit: Some(256 << 10),
        ..AddOptions::default()
    };
    let id = library
        .add_with(url, dir.path(), &Origin::default(), slow)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    library.set_options(id, None, None).await.unwrap();
    let took = finish(&library, id).await;
    assert!(
        took < Duration::from_secs(8),
        "4 MB took {took:?} after its limit went"
    );
    assert_eq!(library.get(id).unwrap().speed_limit, None);

    assert!(matches!(
        library.set_options(id, Some(0), None).await,
        Err(LibraryError::Settings(SettingsError::Connections(0)))
    ));
    assert!(matches!(
        library.set_options(id, None, Some(0)).await,
        Err(LibraryError::Settings(SettingsError::ZeroSpeedLimit))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_slow_hours_hold_downloads_back_while_they_last() {
    let lab = LabServer::start(Config::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(Store::open_in_memory().unwrap())
        .await
        .unwrap();
    let (_, minute) = tug_core::local_now();
    let around = |by: i32| {
        u16::try_from((i32::from(minute) + by).rem_euclid(i32::from(tug_core::MINUTES_PER_DAY)))
            .unwrap()
    };
    library
        .update_settings(Settings {
            slow_hours: Some(SlowHours {
                limit: 1 << 20,
                hours: Schedule {
                    days: Schedule::EVERY_DAY,
                    start: around(-60),
                    stop: around(60),
                },
            }),
            ..library.settings().unwrap()
        })
        .unwrap();

    let url = lab.url("/gen/3M/slow.bin?seed=6").parse().unwrap();
    let id = library.add(url, dir.path()).await.unwrap();
    let took = finish(&library, id).await;
    assert!(
        took >= Duration::from_millis(1500),
        "3 MB at 1 MB/s took {took:?}"
    );
}
