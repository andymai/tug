use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use mdm_engine::limiter::Limiter;
use mdm_engine::naming::part_path;
use mdm_engine::state::state_path;
use url::Url;

use crate::inspect::Inspection;
use crate::origin::{Origin, OriginError};
use crate::schedule::Schedule;
use crate::settings::{Settings, SettingsError, check_own};
use crate::store::{
    Download, DownloadId, DownloadState, Event, EventKind, NewDownload, Place, Store, StoreError,
};
use crate::torrent::{Swarm, TorrentOptions, TorrentSource, TorrentView};

const LIST_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
use crate::transfer::{
    Finished, Phase, Progress, TorrentJob, Transfer, TransferError, TransferOptions,
};

#[derive(Debug, thiserror::Error)]
pub enum LibraryError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Engine(#[from] mdm_engine::Error),
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error("there is no download {0}")]
    Unknown(i64),
    #[error("could not delete {}: {source}", path.display())]
    Delete { path: PathBuf, source: io::Error },
    #[error("a panic left the download list unusable")]
    Poisoned,
    #[error("this is not a magnet link or a .torrent file")]
    NotATorrent,
    #[error("this Tug has no folder for torrents")]
    NoTorrents,
    #[error("{0} is in the list already")]
    DuplicateTorrent(String),
    #[error(transparent)]
    Torrent(#[from] mdm_torrent::TorrentError),
    #[error("{0:?} can't be a file name")]
    BadName(String),
    #[error("Tug renames a download before it starts or after it finishes")]
    CantRename,
    #[error("{0} is in that folder already")]
    NameTaken(String),
    #[error("could not rename {}: {source}", path.display())]
    Rename { path: PathBuf, source: io::Error },
    #[error("a finished download or a torrent sends no headers")]
    NoHeaders,
    #[error(transparent)]
    Origin(#[from] OriginError),
    #[error("Tug knows this torrent's files once its peers send them")]
    NoFileList,
    #[error("choose at least one of the torrent's files")]
    BadFiles,
    #[error("a finished torrent's files are there already")]
    TorrentDone,
    #[error(
        "Tug can change the files while the torrent runs or waits, not while it starts or ends"
    )]
    TorrentBusy,
}

impl LibraryError {
    fn is_locked(&self) -> bool {
        matches!(self, Self::Store(e) if e.is_locked())
    }

    fn is_refused(&self) -> bool {
        matches!(self, Self::Store(e) if e.is_refused())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cookies<'a> {
    Keep,
    Clear,
    Set(&'a str),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddOptions {
    pub paused: bool,
    // First in the queue rather than last.
    pub first: bool,
    pub connections: Option<u32>,
    pub speed_limit: Option<u64>,
    // The file's name, in place of the one the server gives.
    pub name: Option<String>,
}

pub fn check_name(name: &str) -> Result<&str, LibraryError> {
    let name = name.trim();
    let plain = !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name.contains(['/', '\0']);
    if plain {
        Ok(name)
    } else {
        Err(LibraryError::BadName(name.to_owned()))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Tick {
    pub live: Vec<(DownloadId, Progress)>,
    pub settled: Vec<DownloadId>,
    pub changed: Vec<DownloadId>,
    pub error: Option<String>,
    pub locked: bool,
}

// Each write waits up to 5 seconds for a locked database, so the first one that finds
// it locked ends the writes of its round. A later tick makes the rest.
#[derive(Default)]
struct Writes {
    locked: bool,
    error: Option<LibraryError>,
}

impl Writes {
    fn make(&mut self, write: impl FnOnce() -> Result<(), LibraryError>) {
        if !self.locked {
            self.note(write());
        }
    }

    fn note(&mut self, done: Result<(), LibraryError>) {
        if let Err(e) = done {
            if e.is_locked() {
                self.locked = true;
            }
            self.error.get_or_insert(e);
        }
    }

    fn finish(self) -> Result<(), LibraryError> {
        self.error.map_or(Ok(()), Err)
    }
}

// What changed outside a tick: the next tick reports it, so every reader of
// the progress stream learns of a download that waits, stops or fails to start.
#[derive(Default)]
struct News {
    settled: Vec<DownloadId>,
    changed: Vec<DownloadId>,
}

struct Ended {
    at: SystemTime,
    last: Progress,
    outcome: Result<Finished, TransferError>,
    learned: Option<(String, Vec<u8>)>,
}

// A download out of the run whose row hasn't settled yet. Dropped before it settles
// (its task cancelled), it leaves `stopping`, so the download isn't busy for good.
struct Settling<'a> {
    library: &'a Library,
    id: DownloadId,
    settled: bool,
}

impl Drop for Settling<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.library.stopping().remove(&self.id);
            self.library.settled.notify_waiters();
        }
    }
}

struct Running {
    transfer: Transfer,
    file_recorded: bool,
}

pub struct Library {
    store: Mutex<Store>,
    running: tokio::sync::Mutex<HashMap<DownloadId, Running>>,
    settings: Mutex<Settings>,
    limiter: Arc<Limiter>,
    news: Mutex<News>,
    // Downloads whose transfer is ending while their row still says downloading,
    // with the state each settles as. Pause and resume change it under the run lock
    // in that time, and the other calls treat these downloads as busy.
    stopping: Mutex<HashMap<DownloadId, DownloadState>>,
    // Ends that the database refused. Their downloads stay in `stopping`, and each
    // tick tries again.
    unsaved: Mutex<BTreeMap<DownloadId, Ended>>,
    // Wakes a call that waits for a download to settle.
    settled: tokio::sync::Notify,
    swarm: Option<Arc<Swarm>>,
    // The last inspection of each transfer that ended in this session, newest last.
    ended: Mutex<VecDeque<(DownloadId, Inspection)>>,
    #[cfg(feature = "test-points")]
    points: crate::points::Points,
}

const KEPT_INSPECTIONS: usize = 64;

impl Library {
    pub async fn open(store: Store) -> Result<Self, LibraryError> {
        Self::open_with(store, None).await
    }

    // Holds every task that gets to the named point until the hold is released or dropped.
    #[cfg(feature = "test-points")]
    pub fn hold_at(&self, name: &'static str) -> crate::points::Hold {
        self.points.arm(name)
    }

    pub async fn open_with(
        store: Store,
        torrents: Option<TorrentOptions>,
    ) -> Result<Self, LibraryError> {
        let settings = Settings::load(&store)?;
        let library = Self {
            limiter: Arc::new(Limiter::new(settings.speed_limit_now())),
            settings: Mutex::new(settings),
            store: Mutex::new(store),
            running: tokio::sync::Mutex::default(),
            news: Mutex::default(),
            stopping: Mutex::default(),
            unsaved: Mutex::default(),
            settled: tokio::sync::Notify::new(),
            swarm: torrents.map(|options| Arc::new(Swarm::new(options))),
            ended: Mutex::default(),
            #[cfg(feature = "test-points")]
            points: crate::points::Points::default(),
        };
        {
            let store = library.store()?;
            let now = SystemTime::now();
            for download in store.list()? {
                if download.state == DownloadState::Downloading {
                    store.set_state(download.id, DownloadState::Queued, None, now)?;
                }
            }
        }
        library.start_queued().await;
        Ok(library)
    }

    pub async fn add(&self, url: Url, dir: &Path) -> Result<DownloadId, LibraryError> {
        self.add_from(url, dir, &Origin::default()).await
    }

    pub async fn add_from(
        &self,
        url: Url,
        dir: &Path,
        origin: &Origin,
    ) -> Result<DownloadId, LibraryError> {
        self.add_with(url, dir, origin, AddOptions::default()).await
    }

    pub async fn add_with(
        &self,
        url: Url,
        dir: &Path,
        origin: &Origin,
        options: AddOptions,
    ) -> Result<DownloadId, LibraryError> {
        let id = self.insert(url, dir, origin, &options, None)?;
        if !options.paused {
            self.start_queued().await;
        }
        Ok(id)
    }

    // The downloads are in the queue already, so an error here must not look like an add
    // or an opening that failed. The next tick tries again and tells the reason.
    async fn start_queued(&self) {
        let _ = self.pump().await;
    }

    // Before the download starts, Tug saves it under the name; after it finishes,
    // Tug renames the file. In between, the engine's state file holds the path.
    pub async fn rename(&self, id: DownloadId, name: &str) -> Result<(), LibraryError> {
        let name = check_name(name)?;
        let running = self.lock_settled(id).await?;
        let download = self.get(id)?;
        if download.is_torrent() {
            return Err(LibraryError::CantRename);
        }
        match (&download.file, download.state) {
            (Some(file), DownloadState::Done) => {
                let to = file.with_file_name(name);
                if to != *file {
                    rename_new(file, &to).map_err(|e| match e.kind() {
                        io::ErrorKind::AlreadyExists => LibraryError::NameTaken(name.to_owned()),
                        _ => LibraryError::Rename {
                            path: file.clone(),
                            source: e,
                        },
                    })?;
                    // The file moved; it goes back if its new place can't be saved.
                    if let Err(e) = self.store().and_then(|store| Ok(store.set_file(id, &to)?)) {
                        let _back = rename_new(&to, file);
                        return Err(e);
                    }
                }
            }
            (None, _) if !running.contains_key(&id) => self.store()?.set_name(id, name)?,
            _ => return Err(LibraryError::CantRename),
        }
        drop(running);
        self.changed(id);
        Ok(())
    }

    pub fn origin(&self, id: DownloadId) -> Result<Origin, LibraryError> {
        self.get(id)?;
        Ok(self.store()?.origin(id)?)
    }

    // A running download keeps the headers it started with until its next start.
    // Under one store lock from the check to the write: a download that finishes
    // in between would get its cookies back, and a second edit could undo them.
    pub fn set_origin(
        &self,
        id: DownloadId,
        referrer: Option<&str>,
        cookies: Cookies<'_>,
        user_agent: Option<&str>,
    ) -> Result<Origin, LibraryError> {
        let store = self.store()?;
        let download = store.get(id)?.ok_or(LibraryError::Unknown(id.get()))?;
        if download.state == DownloadState::Done || download.is_torrent() {
            return Err(LibraryError::NoHeaders);
        }
        let current = store.origin(id)?;
        let cookies = match cookies {
            Cookies::Keep => current.cookies(),
            Cookies::Clear => None,
            Cookies::Set(value) => Some(value),
        };
        let origin = Origin::new(referrer, cookies, user_agent)?;
        store.set_origin(id, &origin)?;
        drop(store);
        self.changed(id);
        Ok(origin)
    }

    // From the session while it holds the torrent (running or paused), else from
    // the .torrent Tug keeps; a magnet link has nothing until its peers answer.
    pub async fn torrent_view(&self, id: DownloadId) -> Result<Option<TorrentView>, LibraryError> {
        let download = self.get(id)?;
        let (Some(swarm), true) = (&self.swarm, download.is_torrent()) else {
            return Ok(None);
        };
        let Some((hash, bytes)) = self.store()?.torrent(id)? else {
            return Ok(None);
        };
        let chosen = self.store()?.torrent_files(id)?;
        let session = swarm.session().await?;
        if let Some((entries, only, _)) = session.files(&hash) {
            let stats = session.stats(&hash).ok();
            let done = |index: usize| {
                stats
                    .as_ref()
                    .and_then(|s| s.file_done.get(index).copied())
                    .unwrap_or(0)
            };
            return Ok(Some(TorrentView {
                files: crate::torrent::files_of(&entries, only.as_deref(), done),
                peers: session
                    .peers(&hash)
                    .into_iter()
                    .map(crate::torrent::peer_of)
                    .collect(),
                uploaded: stats.as_ref().map_or(0, |s| s.uploaded),
                peers_live: stats.as_ref().map_or(0, |s| s.peers_live),
                peers_seen: stats.as_ref().map_or(0, |s| s.peers_seen),
            }));
        }
        let meta = session
            .metadata(&mdm_torrent::Source::File(bytes), LIST_WAIT, None)
            .await?;
        let finished = download.state == DownloadState::Done;
        let sizes: Vec<u64> = meta.files.iter().map(|f| f.size).collect();
        let done = |index: usize| {
            if finished {
                sizes.get(index).copied().unwrap_or(0)
            } else {
                0
            }
        };
        Ok(Some(TorrentView {
            files: crate::torrent::files_of(&meta.files, chosen.as_deref(), done),
            peers: Vec::new(),
            uploaded: 0,
            peers_live: 0,
            peers_seen: 0,
        }))
    }

    // Live while the session holds it, and for its next start.
    pub async fn choose_files(&self, id: DownloadId, files: &[usize]) -> Result<(), LibraryError> {
        let running = self.running.lock().await;
        let download = self.get(id)?;
        if !download.is_torrent() {
            return Err(LibraryError::NotATorrent);
        }
        if download.state == DownloadState::Done {
            return Err(LibraryError::TorrentDone);
        }
        let swarm = self.swarm.as_ref().ok_or(LibraryError::NoTorrents)?;
        let (hash, bytes) = self.store()?.torrent(id)?.ok_or(LibraryError::NoFileList)?;
        let session = swarm.session().await?;
        let changes = swarm.changes.lock().await;
        // A running transfer outside the session is still adding the torrent, with
        // the choice it began with, or has finished it; a stopping one is settling.
        // A new choice would be lost.
        let settling = self.stopping().contains_key(&id);
        if settling || (running.contains_key(&id) && !session.has(&hash)) {
            return Err(LibraryError::TorrentBusy);
        }
        let entries = match session.files(&hash) {
            Some((entries, _, _)) => entries,
            None => {
                session
                    .metadata(&mdm_torrent::Source::File(bytes), LIST_WAIT, None)
                    .await?
                    .files
            }
        };
        let mut chosen: Vec<usize> = files.to_vec();
        chosen.sort_unstable();
        chosen.dedup();
        let real = |index: &usize| entries.get(*index).is_some_and(|e| !e.padding);
        if chosen.is_empty() || !chosen.iter().all(real) {
            return Err(LibraryError::BadFiles);
        }
        let all = entries.iter().filter(|e| !e.padding).count() == chosen.len();
        // The session takes it first, so a refusal there leaves the saved choice
        // as it was. The list and the window show the chosen files' size at once.
        let (received, total) = if session.has(&hash) {
            session
                .choose(&hash, &chosen.iter().copied().collect())
                .await?;
            let stats = session.stats(&hash)?;
            (stats.done, stats.total)
        } else {
            let total = chosen
                .iter()
                .filter_map(|i| entries.get(*i))
                .map(|e| e.size)
                .sum();
            (download.received.min(total), total)
        };
        let store = self.store()?;
        store.set_torrent_files(id, (!all).then_some(chosen.as_slice()))?;
        store.set_progress(id, received, Some(total))?;
        drop(store);
        drop(changes);
        drop(running);
        self.changed(id);
        Ok(())
    }

    // The connections take effect at the next start; the speed limit at once.
    pub async fn set_options(
        &self,
        id: DownloadId,
        connections: Option<u32>,
        speed_limit: Option<u64>,
    ) -> Result<(), LibraryError> {
        check_own(connections, speed_limit)?;
        let running = self.running.lock().await;
        self.get(id)?;
        self.store()?.set_options(id, connections, speed_limit)?;
        if let Some(entry) = running.get(&id) {
            entry.transfer.set_speed_limit(speed_limit);
        }
        drop(running);
        self.changed(id);
        Ok(())
    }

    pub async fn add_torrent(
        &self,
        source: TorrentSource,
        dir: &Path,
    ) -> Result<DownloadId, LibraryError> {
        let id = self.insert_torrent(source, dir, false).await?;
        self.start_queued().await;
        Ok(id)
    }

    pub async fn add_torrent_paused(
        &self,
        source: TorrentSource,
        dir: &Path,
    ) -> Result<DownloadId, LibraryError> {
        self.insert_torrent(source, dir, true).await
    }

    async fn insert_torrent(
        &self,
        source: TorrentSource,
        dir: &Path,
        paused: bool,
    ) -> Result<DownloadId, LibraryError> {
        if self.swarm.is_none() {
            return Err(LibraryError::NoTorrents);
        }
        let link = source.link().ok_or(LibraryError::NotATorrent)?;
        let url = Url::parse(&link).map_err(|_| LibraryError::NotATorrent)?;
        let hash = crate::store::info_hash(&link).ok_or(LibraryError::NotATorrent)?;
        // Under the run lock, so no tick can launch the row before its .torrent is there.
        let running = self.running.lock().await;
        if let Some(twin) = self.unfinished_torrent(&hash)? {
            return Err(LibraryError::DuplicateTorrent(twin.name()));
        }
        let options = AddOptions {
            paused,
            ..AddOptions::default()
        };
        let torrent = match &source {
            TorrentSource::File(bytes) => Some((hash.as_str(), bytes.as_slice())),
            TorrentSource::Magnet(_) => None,
        };
        let id = self.insert(url, dir, &Origin::default(), &options, torrent)?;
        drop(running);
        Ok(id)
    }

    // librqbit's session holds one entry for each hash, so two downloads can't share one.
    fn unfinished_torrent(&self, hash: &str) -> Result<Option<Download>, LibraryError> {
        let store = self.store()?;
        let mut torrents = Vec::new();
        for download in store.list()? {
            if download.is_torrent() && download.state != DownloadState::Done {
                let known = store
                    .torrent(download.id)?
                    .map(|(stored, _)| stored)
                    .or_else(|| crate::store::info_hash(download.url.as_str()));
                torrents.push((download, known));
            }
        }
        drop(store);
        Ok(torrents
            .into_iter()
            .find(|(_, known)| known.as_deref() == Some(hash))
            .map(|(download, _)| download))
    }

    pub fn add_paused(
        &self,
        url: Url,
        dir: &Path,
        origin: &Origin,
    ) -> Result<DownloadId, LibraryError> {
        let options = AddOptions {
            paused: true,
            ..AddOptions::default()
        };
        self.insert(url, dir, origin, &options, None)
    }

    // All under the store's lock, so no tick starts the download before its
    // options and its place are there, and all in one write, so an add that
    // fails leaves nothing behind.
    fn insert(
        &self,
        url: Url,
        dir: &Path,
        origin: &Origin,
        options: &AddOptions,
        torrent: Option<(&str, &[u8])>,
    ) -> Result<DownloadId, LibraryError> {
        check_own(options.connections, options.speed_limit)?;
        let name = options.name.as_deref().map(check_name).transpose()?;
        let added = SystemTime::now();
        let new = NewDownload {
            url,
            dir: dir.to_owned(),
            added,
        };
        let store = self.store()?;
        let id = store.atomically(|| {
            let id = store.insert_as(&new, origin, DownloadState::Queued)?;
            if options.connections.is_some() || options.speed_limit.is_some() {
                store.set_options(id, options.connections, options.speed_limit)?;
            }
            if let Some(name) = name {
                store.set_name(id, name)?;
            }
            if options.first {
                store.place(id, Place::First)?;
            }
            if options.paused {
                store.set_state(id, DownloadState::Paused, None, added)?;
            }
            if let Some((hash, bytes)) = torrent {
                store.set_torrent(id, hash, bytes)?;
            }
            store.add_event(id, &event(EventKind::Added, added, None, None))?;
            Ok(id)
        })?;
        drop(store);
        self.changed(id);
        Ok(id)
    }

    pub fn settings(&self) -> Result<Settings, LibraryError> {
        Ok(self
            .settings
            .lock()
            .map_err(|_| LibraryError::Poisoned)?
            .clone())
    }

    pub fn update_settings(&self, settings: Settings) -> Result<(), LibraryError> {
        settings.validate()?;
        // The store lock puts the saves in order. `settings` is locked only for the
        // swap, because the window's thread reads it.
        let store = self.store()?;
        store.atomically(|| settings.save(&store))?;
        let mut in_use = self.settings.lock().map_err(|_| LibraryError::Poisoned)?;
        self.limiter.set(settings.speed_limit_now());
        *in_use = settings;
        drop(in_use);
        drop(store);
        Ok(())
    }

    pub fn get(&self, id: DownloadId) -> Result<Download, LibraryError> {
        self.store()?
            .get(id)?
            .ok_or_else(|| LibraryError::Unknown(id.get()))
    }

    pub fn list(&self) -> Result<Vec<Download>, LibraryError> {
        Ok(self.store()?.list()?)
    }

    pub fn search(&self, query: &str) -> Result<Vec<DownloadId>, LibraryError> {
        Ok(self.store()?.search(query)?)
    }

    pub fn events(&self, id: DownloadId) -> Result<Vec<Event>, LibraryError> {
        self.get(id)?;
        Ok(self.store()?.events(id)?)
    }

    // A running HTTP download's, else the last one its transfer had in this session.
    pub async fn inspect(&self, id: DownloadId) -> Result<Option<Inspection>, LibraryError> {
        self.get(id)?;
        let running = self.running.lock().await;
        if let Some(entry) = running.get(&id) {
            return Ok(entry.transfer.inspect());
        }
        drop(running);
        Ok(self
            .ended()
            .iter()
            .find(|(other, _)| *other == id)
            .map(|(_, seen)| seen.clone()))
    }

    // A waiting download is held under the run lock, so a tick can't start it
    // between the check and the write.
    pub async fn pause(&self, id: DownloadId) -> Result<(), LibraryError> {
        let mut running = self.running.lock().await;
        let download = self.get(id)?;
        let Some((entry, settling)) = self.take(&mut running, id, DownloadState::Paused) else {
            if download.state == DownloadState::Queued {
                self.hold(&download)?;
            } else {
                self.retarget(id, DownloadState::Paused);
            }
            drop(running);
            return Ok(());
        };
        drop(running);
        entry.transfer.stop();
        let mut writes = Writes::default();
        self.settle(settling, entry.transfer, &mut writes).await;
        self.changed(id);
        writes.finish()?;
        self.pump().await
    }

    pub async fn pause_all(&self) -> Result<(), LibraryError> {
        let mut running = self.running.lock().await;
        let mut writes = Writes::default();
        writes.note(self.hold_queue());
        for target in self.stopping().values_mut() {
            if *target != DownloadState::Failed {
                *target = DownloadState::Paused;
            }
        }
        let stopped: Vec<(Running, Settling<'_>)> = running
            .drain()
            .map(|(id, entry)| (entry, self.settling(id, DownloadState::Paused)))
            .collect();
        drop(running);
        for (entry, _) in &stopped {
            entry.transfer.stop();
        }
        self.end_stop(stopped, &mut writes).await;
        // A resume while the transfers ended queued its download again.
        self.pump_in(&mut writes).await;
        writes.finish()
    }

    pub async fn resume_all(&self) -> Result<Vec<DownloadId>, LibraryError> {
        let mut running = self.running.lock().await;
        let now = SystemTime::now();
        let mut queued = Vec::new();
        let store = self.store()?;
        for download in store.list()? {
            if download.state == DownloadState::Paused {
                store.set_state(download.id, DownloadState::Queued, None, now)?;
                queued.push(download.id);
            }
        }
        drop(store);
        for (id, target) in self.stopping().iter_mut() {
            if *target == DownloadState::Paused {
                *target = DownloadState::Queued;
                queued.push(*id);
            }
        }
        self.news().changed.extend(&queued);
        let filled = self.fill(&mut running);
        drop(running);
        filled.map(|()| queued)
    }

    pub fn place(&self, id: DownloadId, place: Place) -> Result<bool, LibraryError> {
        self.get(id)?;
        Ok(self.store()?.place(id, place)?)
    }

    pub async fn resume(&self, id: DownloadId) -> Result<(), LibraryError> {
        let mut running = self.running.lock().await;
        // A failure keeps its outcome, so it has to be saved before its retry.
        let failed = self.stopping().get(&id) == Some(&DownloadState::Failed);
        if failed {
            self.save_unsaved(id)?;
        }
        let download = self.get(id)?;
        if download.state == DownloadState::Done || running.contains_key(&id) {
            return Ok(());
        }
        if self.retarget(id, DownloadState::Queued) {
            return Ok(());
        }
        if download.state != DownloadState::Queued {
            self.store()?
                .set_state(id, DownloadState::Queued, None, SystemTime::now())?;
            // An alert for the end before this retry would show the state of the new run.
            self.news().settled.retain(|&other| other != id);
            self.changed(id);
        }
        let filled = self.fill(&mut running);
        drop(running);
        filled
    }

    // Under the run lock to the end, so no tick, resume or Resume all can start
    // the download while its files go.
    pub async fn remove(&self, id: DownloadId, delete_file: bool) -> Result<(), LibraryError> {
        let mut running = self.lock_settled(id).await?;
        let download = self.get(id)?;
        // Without its session Tug can't tell a torrent's files, so it keeps the
        // download, unchanged, rather than say they went.
        if delete_file && download.is_torrent() && self.swarm.is_none() {
            return Err(LibraryError::NoTorrents);
        }
        // Settled as paused, so a removal that fails below leaves a true state,
        // and the file that the run learned is known to the delete.
        if let Some((entry, settling)) = self.take(&mut running, id, DownloadState::Paused) {
            entry.transfer.stop();
            let ended = self.end(id, entry.transfer).await;
            let mut writes = Writes::default();
            self.record_end(settling, ended, &mut writes);
            self.changed(id);
            writes.finish()?;
        }
        let download = self.get(id)?;
        if download.is_torrent() {
            let torrent = self.store()?.torrent(id)?;
            self.forget_torrent(&download, torrent, delete_file).await?;
        } else if delete_file {
            delete_files(&download)?;
        }
        self.store()?.remove(id)?;
        drop(running);
        self.keep_inspection(id, None);
        self.changed(id);
        self.pump().await
    }

    // Under the same lock as resume, so nothing can start the download between
    // the check and the removal.
    pub async fn remove_if_paused(&self, id: DownloadId) -> Result<bool, LibraryError> {
        let running = self.running.lock().await;
        let download = self.get(id)?;
        if download.state != DownloadState::Paused || running.contains_key(&id) {
            return Ok(false);
        }
        self.store()?.remove(id)?;
        drop(running);
        self.keep_inspection(id, None);
        self.changed(id);
        delete_files(&download)?;
        Ok(true)
    }

    pub async fn tick(&self) -> Result<Tick, LibraryError> {
        let mut live = Vec::new();
        let mut ended = Vec::new();
        let mut writes = Writes::default();
        let mut running = self.running.lock().await;
        self.save_all_unsaved(&mut writes);
        for (&id, entry) in running.iter_mut() {
            let progress = entry.transfer.progress();
            self.keep_learned(id, entry, progress.file.as_deref(), &mut writes);
            if matches!(progress.phase, Phase::Done | Phase::Failed | Phase::Stopped) {
                ended.push(id);
            } else {
                live.push((id, progress));
            }
        }
        let finished: Vec<(Running, Settling<'_>)> = ended
            .iter()
            .filter_map(|&id| self.take(&mut running, id, DownloadState::Failed))
            .collect();
        drop(running);
        for (entry, settling) in finished {
            let id = settling.id;
            let end = self.end(id, entry.transfer).await;
            let running = self.running.lock().await;
            self.record_end(settling, end, &mut writes);
            // Under the run lock, or a rename that saves this end at the same time
            // could report it too.
            if !self.stopping().contains_key(&id) {
                self.report(id);
            }
            drop(running);
        }
        let settings = {
            let in_use = self.settings.lock().map_err(|_| LibraryError::Poisoned)?;
            self.limiter.set(in_use.speed_limit_now());
            in_use.clone()
        };
        self.close_hours(&settings, &mut writes).await;
        // Also picks up a raised limit and a download that a failed start left behind.
        self.pump_in(&mut writes).await;
        let news = std::mem::take(&mut *self.news());
        let mut changed = news.changed;
        changed.sort_unstable();
        changed.dedup();
        Ok(Tick {
            live,
            settled: news.settled,
            changed,
            error: writes.error.map(|e| e.to_string()),
            locked: writes.locked,
        })
    }

    // Reads the numbers under the run lock. The numbers of an earlier tick can be
    // older than the ones that a pause saved.
    pub async fn record_progress(&self) -> Result<(), LibraryError> {
        let running = self.running.lock().await;
        let store = self.store()?;
        for (&id, entry) in running.iter() {
            let progress = entry.transfer.progress();
            store.set_progress(id, progress.received, progress.total)?;
        }
        drop(store);
        drop(running);
        Ok(())
    }

    async fn pump(&self) -> Result<(), LibraryError> {
        let mut running = self.running.lock().await;
        let filled = self.fill(&mut running);
        drop(running);
        filled
    }

    async fn pump_in(&self, writes: &mut Writes) {
        if !writes.locked {
            writes.note(self.pump().await);
        }
    }

    // Starts waiting downloads in queue order while fewer than the limit run.
    // A download that can't start fails on its own and doesn't hold up the rest.
    // When the database refuses a start, the download keeps its place, and the
    // next tick tries again.
    fn fill(&self, running: &mut HashMap<DownloadId, Running>) -> Result<(), LibraryError> {
        let settings = self.settings()?;
        let limit = usize::try_from(settings.max_active).unwrap_or(usize::MAX);
        if running.len() >= limit || !within_hours(&settings) {
            return Ok(());
        }
        let waiting = self.store()?.queued()?;
        for id in waiting {
            if running.len() >= limit {
                break;
            }
            if running.contains_key(&id) {
                continue;
            }
            let download = self.get(id)?;
            if let Err(e) = self.launch_into(&download, running) {
                if e.is_refused() {
                    return Err(e);
                }
                let now = SystemTime::now();
                let reason = e.to_string();
                let store = self.store()?;
                store.set_state(id, DownloadState::Failed, Some(&reason), now)?;
                self.report(id);
                store.add_event(
                    id,
                    &event(
                        EventKind::Failed,
                        now,
                        Some(download.received),
                        Some(reason),
                    ),
                )?;
                drop(store);
            }
        }
        Ok(())
    }

    // Outside the schedule's hours, running downloads go back to the queue and
    // keep their place, so they go on when the hours come again.
    async fn close_hours(&self, settings: &Settings, writes: &mut Writes) {
        if within_hours(settings) {
            return;
        }
        let stopped = self.begin_stop().await;
        self.end_stop(stopped, writes).await;
    }

    async fn begin_stop(&self) -> Vec<(Running, Settling<'_>)> {
        let mut running = self.running.lock().await;
        let stopped: Vec<(Running, Settling<'_>)> = running
            .drain()
            .map(|(id, entry)| (entry, self.settling(id, DownloadState::Queued)))
            .collect();
        drop(running);
        for (entry, _) in &stopped {
            entry.transfer.stop();
        }
        stopped
    }

    async fn end_stop(&self, stopped: Vec<(Running, Settling<'_>)>, writes: &mut Writes) {
        for (entry, settling) in stopped {
            let id = settling.id;
            self.settle(settling, entry.transfer, writes).await;
            self.changed(id);
        }
    }

    fn hold(&self, download: &Download) -> Result<(), LibraryError> {
        let now = SystemTime::now();
        let store = self.store()?;
        store.set_state(download.id, DownloadState::Paused, None, now)?;
        store.add_event(
            download.id,
            &event(EventKind::Paused, now, Some(download.received), None),
        )?;
        drop(store);
        self.changed(download.id);
        Ok(())
    }

    fn stopping(&self) -> MutexGuard<'_, HashMap<DownloadId, DownloadState>> {
        self.stopping.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn unsaved(&self) -> MutexGuard<'_, BTreeMap<DownloadId, Ended>> {
        self.unsaved.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn news(&self) -> MutexGuard<'_, News> {
        self.news.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn changed(&self, id: DownloadId) {
        self.news().changed.push(id);
    }

    // Once in a tick: an alert shows the state that the download has by then.
    fn report(&self, id: DownloadId) {
        let mut news = self.news();
        if !news.settled.contains(&id) {
            news.settled.push(id);
        }
    }

    fn hold_queue(&self) -> Result<(), LibraryError> {
        let waiting = self.store()?.queued()?;
        for id in waiting {
            self.hold(&self.get(id)?)?;
        }
        Ok(())
    }

    fn launch_into(
        &self,
        download: &Download,
        running: &mut HashMap<DownloadId, Running>,
    ) -> Result<(), LibraryError> {
        if download.is_torrent() {
            return self.launch_torrent(download, running);
        }
        let resumable = download
            .file
            .as_deref()
            .filter(|file| state_path(file).exists());
        let options = TransferOptions {
            connections: download.connections.unwrap_or(self.settings()?.connections),
            speed_limit: download.speed_limit,
            limiter: Some(Arc::clone(&self.limiter)),
            origin: self.store()?.origin(download.id)?,
        };
        let now = SystemTime::now();
        let started = match resumable {
            Some(_) => event(EventKind::Resumed, now, Some(download.received), None),
            None => event(EventKind::Started, now, None, None),
        };
        self.launch(download, &started, running, || {
            let transfer = match (resumable, &download.own_name) {
                (Some(file), _) => Transfer::resume(file, &options)?,
                (None, Some(name)) => {
                    Transfer::start_as(download.url.clone(), &download.dir.join(name), &options)
                }
                (None, None) => Transfer::start(download.url.clone(), &download.dir, &options),
            };
            Ok(Running {
                transfer,
                file_recorded: resumable.is_some(),
            })
        })
    }

    // The row changes first, so a download that the database refuses never starts. A
    // start that fails settles like any other end. An event that can't be saved is
    // lost, but the download runs.
    fn launch(
        &self,
        download: &Download,
        started: &Event,
        running: &mut HashMap<DownloadId, Running>,
        start: impl FnOnce() -> Result<Running, TransferError>,
    ) -> Result<(), LibraryError> {
        let id = download.id;
        self.store()?
            .set_state(id, DownloadState::Downloading, None, started.at)?;
        match start() {
            Ok(entry) => {
                running.insert(id, entry);
                Ok(self.store()?.add_event(id, started)?)
            }
            Err(error) => {
                self.stopping().insert(id, DownloadState::Failed);
                let last = Progress {
                    received: download.received,
                    total: download.size,
                    ..Progress::starting()
                };
                let saved = self.save_end(
                    id,
                    Ended {
                        at: started.at,
                        last,
                        outcome: Err(error),
                        learned: None,
                    },
                );
                if !self.stopping().contains_key(&id) {
                    self.report(id);
                }
                saved
            }
        }
    }

    fn launch_torrent(
        &self,
        download: &Download,
        running: &mut HashMap<DownloadId, Running>,
    ) -> Result<(), LibraryError> {
        let swarm = self.swarm.as_ref().ok_or(LibraryError::NoTorrents)?;
        let torrent = self.store()?.torrent(download.id)?;
        let now = SystemTime::now();
        let started = if download.received > 0 {
            event(EventKind::Resumed, now, Some(download.received), None)
        } else {
            event(EventKind::Started, now, None, None)
        };
        let job = TorrentJob {
            magnet: download.url.to_string(),
            torrent,
            dir: download.dir.clone(),
            files: self.store()?.torrent_files(download.id)?,
        };
        self.launch(download, &started, running, || {
            Ok(Running {
                transfer: Transfer::torrent(Arc::clone(swarm), job, Arc::clone(&self.limiter)),
                file_recorded: false,
            })
        })
    }

    // A torrent leaves librqbit's session with its download; one that finished
    // has left it already, so its files go from here.
    async fn forget_torrent(
        &self,
        download: &Download,
        torrent: Option<(String, Vec<u8>)>,
        delete_file: bool,
    ) -> Result<(), LibraryError> {
        let (Some(swarm), Some((hash, bytes))) = (&self.swarm, torrent) else {
            return Ok(());
        };
        let session = swarm.session().await?;
        if session.has(&hash) {
            session.remove(&hash, delete_file).await?;
            return Ok(());
        }
        if !delete_file {
            return Ok(());
        }
        // Only the torrent's own files go, and then the folders they leave empty:
        // the person may keep other files beside them.
        let meta = session
            .metadata(&mdm_torrent::Source::File(bytes), LIST_WAIT, None)
            .await?;
        // mdm-torrent refuses unsafe names before it lists them; deleting stays
        // inside the download folder whatever a list says.
        let folder = meta.folder_in(&download.dir);
        if !folder.starts_with(&download.dir) {
            return Ok(());
        }
        let plain = |path: &Path| {
            path.components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
        };
        let mut folders = Vec::new();
        for file in meta.files.iter().filter(|f| !f.padding && plain(&f.path)) {
            let path = folder.join(&file.path);
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    return Err(LibraryError::Delete { path, source: e });
                }
                _ => {}
            }
            folders.extend(
                path.ancestors()
                    .skip(1)
                    .take_while(|dir| dir.starts_with(&folder) && *dir != download.dir)
                    .map(Path::to_path_buf),
            );
        }
        folders.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
        folders.dedup();
        for dir in folders {
            let _kept_when_not_empty = std::fs::remove_dir(dir);
        }
        Ok(())
    }

    // Saves what a run learned since it started: the torrent of a magnet link, and the file.
    fn keep_learned(
        &self,
        id: DownloadId,
        entry: &mut Running,
        file: Option<&Path>,
        writes: &mut Writes,
    ) {
        writes.make(|| {
            entry
                .transfer
                .keep_torrent(|hash, torrent| Ok(self.store()?.set_torrent(id, hash, torrent)?))
        });
        if let Some(file) = file.filter(|_| !entry.file_recorded) {
            writes.make(|| {
                self.store()?.set_file(id, file)?;
                entry.file_recorded = true;
                self.changed(id);
                Ok(())
            });
        }
    }

    // Under the run lock: the download settles as `target`, unless a pause or resume
    // changes that before its transfer ends.
    fn settling(&self, id: DownloadId, target: DownloadState) -> Settling<'_> {
        self.stopping().insert(id, target);
        Settling {
            library: self,
            id,
            settled: false,
        }
    }

    fn take(
        &self,
        running: &mut HashMap<DownloadId, Running>,
        id: DownloadId,
        target: DownloadState,
    ) -> Option<(Running, Settling<'_>)> {
        let entry = running.remove(&id)?;
        Some((entry, self.settling(id, target)))
    }

    // A stop's target follows a later pause or resume, but a transfer that failed on
    // its own keeps that outcome and its reason. False when the download isn't stopping.
    fn retarget(&self, id: DownloadId, to: DownloadState) -> bool {
        let mut stopping = self.stopping();
        let Some(target) = stopping.get_mut(&id) else {
            return false;
        };
        if *target != DownloadState::Failed {
            *target = to;
        }
        drop(stopping);
        true
    }

    async fn settle(&self, settling: Settling<'_>, transfer: Transfer, writes: &mut Writes) {
        let ended = self.end(settling.id, transfer).await;
        let running = self.running.lock().await;
        self.record_end(settling, ended, writes);
        drop(running);
    }

    // Can take a while, and the row still says downloading in that time.
    async fn end(&self, id: DownloadId, transfer: Transfer) -> Ended {
        point!(self, "settle");
        let last = transfer.progress();
        self.keep_inspection(id, transfer.inspect());
        let (outcome, learned) = transfer.end().await;
        Ended {
            at: SystemTime::now(),
            last,
            outcome,
            learned,
        }
    }

    // Under the run lock, so a pause or resume can't change the state in between.
    fn record_end(&self, mut settling: Settling<'_>, ended: Ended, writes: &mut Writes) {
        settling.settled = true;
        if writes.locked {
            self.keep_end(settling.id, ended);
        } else {
            writes.note(self.save_end(settling.id, ended));
        }
    }

    fn keep_end(&self, id: DownloadId, ended: Ended) {
        self.unsaved().insert(id, ended);
        self.settled.notify_waiters();
    }

    // Under the run lock too. An event that can't be saved is lost, but the end
    // itself waits in `unsaved`.
    fn save_end(&self, id: DownloadId, ended: Ended) -> Result<(), LibraryError> {
        let target = self
            .stopping()
            .get(&id)
            .copied()
            .unwrap_or(DownloadState::Paused);
        let saved = self
            .store()
            .and_then(|store| Ok(record(&store, id, &ended, target)?));
        let event = match saved {
            Ok(event) => event,
            Err(e) => {
                self.keep_end(id, ended);
                return Err(e);
            }
        };
        self.stopping().remove(&id);
        self.settled.notify_waiters();
        Ok(self.store()?.add_event(id, &event)?)
    }

    // Under the run lock.
    fn save_all_unsaved(&self, writes: &mut Writes) {
        let waiting: Vec<DownloadId> = self.unsaved().keys().copied().collect();
        for id in waiting {
            if writes.locked {
                break;
            }
            let unsaved = self.unsaved().remove(&id);
            let Some(end) = unsaved else { continue };
            writes.note(self.save_end(id, end));
            if !self.stopping().contains_key(&id) {
                self.report(id);
            }
        }
    }

    // Tries again to save an end that the database refused. False when none waits.
    fn save_unsaved(&self, id: DownloadId) -> Result<bool, LibraryError> {
        let unsaved = self.unsaved().remove(&id);
        let Some(end) = unsaved else {
            return Ok(false);
        };
        if let Err(e) = self.save_end(id, end)
            && self.stopping().contains_key(&id)
        {
            return Err(e);
        }
        self.report(id);
        Ok(true)
    }

    // The run lock, once the download isn't settling: a call that changes its row
    // or its files waits for the end of its transfer.
    async fn lock_settled(
        &self,
        id: DownloadId,
    ) -> Result<tokio::sync::MutexGuard<'_, HashMap<DownloadId, Running>>, LibraryError> {
        loop {
            // Made before the check: a dropped Settling leaves `stopping` without the
            // run lock, and its wake-up reaches only a waiter that exists by then.
            let settled = self.settled.notified();
            let running = self.running.lock().await;
            if !self.stopping().contains_key(&id) {
                return Ok(running);
            }
            if self.save_unsaved(id)? {
                return Ok(running);
            }
            drop(running);
            point!(self, "waits");
            settled.await;
        }
    }

    fn ended(&self) -> MutexGuard<'_, VecDeque<(DownloadId, Inspection)>> {
        self.ended.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn keep_inspection(&self, id: DownloadId, seen: Option<Inspection>) {
        let mut ended = self.ended();
        ended.retain(|(other, _)| *other != id);
        if let Some(seen) = seen {
            if ended.len() >= KEPT_INSPECTIONS {
                ended.pop_front();
            }
            ended.push_back((id, seen));
        }
    }

    fn store(&self) -> Result<MutexGuard<'_, Store>, LibraryError> {
        self.store.lock().map_err(|_| LibraryError::Poisoned)
    }
}

// Never over a file that is there already.
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(io::Error::from)
}

fn within_hours(settings: &Settings) -> bool {
    settings.schedule.is_none_or(Schedule::is_open_now)
}

fn delete_files(download: &Download) -> Result<(), LibraryError> {
    let Some(file) = &download.file else {
        return Ok(());
    };
    for path in [file.clone(), part_path(file), state_path(file)] {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(LibraryError::Delete { path, source: e });
            }
            _ => {}
        }
    }
    Ok(())
}

// The end's own writes, in one; its event is the caller's to add.
fn record(
    store: &Store,
    id: DownloadId,
    ended: &Ended,
    unfinished: DownloadState,
) -> Result<Event, StoreError> {
    let Ended {
        at,
        last,
        outcome,
        learned,
    } = ended;
    store.atomically(|| {
        if let Some((hash, torrent)) = learned {
            store.set_torrent(id, hash, torrent)?;
        }
        if let Some(file) = &last.file {
            store.set_file(id, file)?;
        }
        match outcome {
            Ok(done) => {
                store.set_file(id, &done.path)?;
                store.set_progress(id, done.size, Some(done.size))?;
                store.set_state(id, DownloadState::Done, None, *at)?;
                Ok(event(EventKind::Finished, *at, Some(done.size), None))
            }
            Err(error) => {
                store.set_progress(id, last.received, last.total)?;
                let reason = (unfinished == DownloadState::Failed).then(|| error.to_string());
                store.set_state(id, unfinished, reason.as_deref(), *at)?;
                let kind = match unfinished {
                    DownloadState::Failed => EventKind::Failed,
                    _ => EventKind::Paused,
                };
                Ok(event(kind, *at, Some(last.received), reason))
            }
        }
    })
}

const fn event(
    kind: EventKind,
    at: SystemTime,
    bytes: Option<u64>,
    detail: Option<String>,
) -> Event {
    Event {
        kind,
        at,
        bytes,
        detail,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    use mdm_labserver::{Config, LabServer};

    use super::*;
    use crate::progress::{ProgressStream, StreamOptions};

    #[tokio::test(flavor = "multi_thread")]
    async fn a_download_still_settles_when_its_history_cannot_be_written() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let url = lab.url("/gen/256K/a.bin?seed=5").parse().unwrap();
        let id = library.add(url, dir.path()).await.unwrap();
        library.store().unwrap().break_events();

        let deadline = Instant::now() + Duration::from_secs(20);
        let tick = loop {
            let tick = library.tick().await.unwrap();
            if !tick.settled.is_empty() {
                break tick;
            }
            assert!(Instant::now() < deadline, "the download never settled");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(tick.settled, [id]);
        assert!(tick.error.is_some_and(|e| e.contains("events")));
        assert_eq!(library.get(id).unwrap().state, DownloadState::Done);
    }

    async fn paused_with_a_broken_state_file(
        lab: &LabServer,
        dir: &Path,
        library: &Library,
    ) -> DownloadId {
        let url = lab.url("/gen/4M/b.bin?seed=7&rate=1M").parse().unwrap();
        let id = library.add(url, dir).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let file = loop {
            let tick = library.tick().await.unwrap();
            let file = library.get(id).unwrap().file;
            if let Some(file) = file.filter(|f| state_path(f).exists())
                && tick.live.iter().any(|(_, p)| p.received > 0)
            {
                break file;
            }
            assert!(Instant::now() < deadline, "the download never started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        library.pause(id).await.unwrap();
        std::fs::write(state_path(&file), "not a state file").unwrap();
        library.tick().await.unwrap();
        id
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_start_that_fails_still_settles_when_its_history_cannot_be_written() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let id = paused_with_a_broken_state_file(&lab, dir.path(), &library).await;
        library.store().unwrap().break_events();

        assert!(
            library.resume(id).await.is_err(),
            "the Failed event can't be saved"
        );
        assert_eq!(library.get(id).unwrap().state, DownloadState::Failed);
        assert_eq!(library.tick().await.unwrap().settled, [id]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_start_that_the_database_refuses_is_saved_on_a_later_tick() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let id = paused_with_a_broken_state_file(&lab, dir.path(), &library).await;
        let refuse = |on| {
            let store = library.store().unwrap();
            store.refuse_state(DownloadState::Failed, on);
        };
        refuse(true);

        assert!(library.resume(id).await.is_err(), "the end can't be saved");
        let tick = library.tick().await.unwrap();
        assert!(tick.error.is_some_and(|e| e.contains("refused")));
        assert_eq!(tick.settled, []);

        refuse(false);
        assert_eq!(library.tick().await.unwrap().settled, [id]);
        let failed = library.get(id).unwrap();
        assert_eq!(failed.state, DownloadState::Failed);
        assert!(failed.received > 0 && failed.error.is_some());
        assert_eq!(failed.size, Some(4 << 20), "the size stays known");
    }

    async fn running(lab: &LabServer, dir: &Path, library: &Library, seed: u32) -> DownloadId {
        running_at(lab, dir, library, seed, "1M").await
    }

    async fn running_at(
        lab: &LabServer,
        dir: &Path,
        library: &Library,
        seed: u32,
        rate: &str,
    ) -> DownloadId {
        let url = lab
            .url(&format!("/gen/4M/{seed}.bin?seed={seed}&rate={rate}"))
            .parse()
            .unwrap();
        let id = library.add(url, dir).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !library
            .tick()
            .await
            .unwrap()
            .live
            .iter()
            .any(|(live, p)| *live == id && p.received > 0)
        {
            assert!(Instant::now() < deadline, "the download never started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        id
    }

    async fn end_stop(library: &Library, stopped: Vec<(Running, Settling<'_>)>) {
        let mut writes = Writes::default();
        library.end_stop(stopped, &mut writes).await;
        writes.finish().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pause_or_resume_while_the_hours_stop_a_download_decides_how_it_settles() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let state = |id| library.get(id).unwrap().state;

        let id = running(&lab, dir.path(), &library, 1).await;
        let stopping = library.begin_stop().await;
        library.pause(id).await.unwrap();
        end_stop(&library, stopping).await;
        assert_eq!(state(id), DownloadState::Paused, "a pause holds");

        library.resume(id).await.unwrap();
        let stopping = library.begin_stop().await;
        library.pause(id).await.unwrap();
        library.resume(id).await.unwrap();
        end_stop(&library, stopping).await;
        assert_eq!(state(id), DownloadState::Queued, "a later resume wins");

        library.resume(id).await.unwrap();
        let stopping = library.begin_stop().await;
        library.pause_all().await.unwrap();
        end_stop(&library, stopping).await;
        assert_eq!(state(id), DownloadState::Paused, "pause all reaches it");

        library.resume(id).await.unwrap();
        let stopping = library.begin_stop().await;
        library.pause(id).await.unwrap();
        assert!(library.resume_all().await.unwrap().contains(&id));
        end_stop(&library, stopping).await;
        assert_eq!(state(id), DownloadState::Queued, "resume all reaches it");
    }

    async fn tick_until_it_fails(library: &Library) -> Tick {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let tick = library.tick().await.unwrap();
            if tick.error.is_some() {
                return tick;
            }
            assert!(Instant::now() < deadline, "the download never ended");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_end_that_cannot_be_saved_is_saved_by_a_later_tick() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let id = running(&lab, dir.path(), &library, 11).await;
        library.store().unwrap().refuse_writes(true);
        let failed = tick_until_it_fails(&library).await;
        assert!(failed.settled.is_empty(), "nothing is saved yet");
        library.pause(id).await.unwrap();
        assert!(library.tick().await.unwrap().error.is_some());

        library.store().unwrap().refuse_writes(false);
        assert_eq!(library.tick().await.unwrap().settled, [id]);
        let done = library.get(id).unwrap();
        assert_eq!(
            (done.state, done.received),
            (DownloadState::Done, 4 << 20),
            "the pause came after its end"
        );
        assert_eq!(library.tick().await.unwrap().settled, []);
        let kinds: Vec<EventKind> = library
            .events(id)
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert_eq!(
            kinds,
            [EventKind::Added, EventKind::Started, EventKind::Finished]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_resume_reaches_a_pause_that_could_not_be_saved() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let id = running(&lab, dir.path(), &library, 12).await;
        library.store().unwrap().refuse_writes(true);
        assert!(library.pause(id).await.is_err());
        library.resume(id).await.unwrap();
        library.store().unwrap().refuse_writes(false);
        library.tick().await.unwrap();
        assert_eq!(library.get(id).unwrap().state, DownloadState::Downloading);
        assert_eq!(library.tick().await.unwrap().live.len(), 1, "it runs again");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_removal_saves_an_end_first_and_fails_when_it_cannot() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let id = running(&lab, dir.path(), &library, 13).await;
        library.store().unwrap().refuse_writes(true);
        assert!(library.pause(id).await.is_err());
        let removed = tokio::time::timeout(Duration::from_secs(5), library.remove(id, true)).await;
        assert!(removed.expect("a removal must not wait for good").is_err());

        library.store().unwrap().refuse_writes(false);
        library.remove(id, true).await.unwrap();
        assert!(library.list().unwrap().is_empty());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_removal_that_waits_for_an_end_fails_when_it_cannot_be_saved() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let id = running(&lab, dir.path(), &library, 19).await;
        let settle = library.hold_at("settle");
        let waits = library.hold_at("waits");
        let race = async {
            tokio::join!(
                library.pause(id),
                async {
                    settle.reached().await;
                    library.remove(id, true).await
                },
                async {
                    waits.reached().await;
                    library.store().unwrap().refuse_writes(true);
                    waits.release();
                    settle.release();
                },
            )
        };
        let (paused, removed, ()) = tokio::time::timeout(Duration::from_secs(10), race)
            .await
            .expect("the removal must not wait for good");
        assert!(paused.is_err());
        assert!(removed.is_err());

        library.store().unwrap().refuse_writes(false);
        library.remove(id, true).await.unwrap();
        assert!(library.list().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_retry_of_a_failure_that_was_not_saved_starts_the_download_again() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let id = running(&lab, dir.path(), &library, 20).await;
        library.store().unwrap().refuse_writes(true);
        library.running.lock().await[&id].transfer.stop();
        tick_until_it_fails(&library).await;
        assert!(library.resume(id).await.is_err(), "the retry has no effect");

        library.store().unwrap().refuse_writes(false);
        library.resume(id).await.unwrap();
        assert_eq!(library.get(id).unwrap().state, DownloadState::Downloading);
        let settled = library.tick().await.unwrap().settled;
        assert_eq!(settled, [], "the retry took the place of the failure");
        let events = library.events(id).unwrap();
        assert!(events.iter().any(|e| e.kind == EventKind::Failed));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_download_runs_when_the_event_of_its_start_cannot_be_saved() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let id = running(&lab, dir.path(), &library, 21).await;
        library.pause(id).await.unwrap();
        library.store().unwrap().break_events();
        assert!(library.resume(id).await.is_err(), "the event is lost");
        assert_eq!(library.get(id).unwrap().state, DownloadState::Downloading);
        let tick = library.tick().await.unwrap();
        assert_eq!((tick.error, tick.live.len()), (None, 1));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_download_with_an_unreadable_row_does_not_hold_up_the_next_one() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        library
            .store()
            .unwrap()
            .refuse_state(DownloadState::Downloading, true);
        let add = |seed: u32| {
            let link = lab.url(&format!("/gen/4M/{seed}.bin?seed={seed}&rate=1M"));
            library.add(link.parse().unwrap(), dir.path())
        };
        let (unreadable, next) = (add(22).await.unwrap(), add(23).await.unwrap());
        library.store().unwrap().break_origin(unreadable);
        library
            .store()
            .unwrap()
            .refuse_state(DownloadState::Downloading, false);

        let tick = library.tick().await.unwrap();
        assert_eq!((tick.error, tick.settled), (None, vec![unreadable]));
        assert_eq!(
            [unreadable, next].map(|id| library.get(id).unwrap().state),
            [DownloadState::Failed, DownloadState::Downloading]
        );
    }

    fn insert(store: &Store, url: Url) -> DownloadId {
        let new = NewDownload {
            url,
            dir: "/d".into(),
            added: SystemTime::now(),
        };
        store.insert(&new).unwrap()
    }

    fn with_unsaved_end(library: &Library, id: i64) -> DownloadId {
        let url: Url = format!("https://example.org/{id}.bin").parse().unwrap();
        let store = library.store().unwrap();
        let id = insert(&store, url);
        store
            .set_state(id, DownloadState::Downloading, None, SystemTime::now())
            .unwrap();
        drop(store);
        library.stopping().insert(id, DownloadState::Failed);
        let end = Ended {
            at: SystemTime::now(),
            last: Progress {
                file: Some(format!("/d/{}.bin", id.get()).into()),
                ..Progress::starting()
            },
            outcome: Err(TransferError::Stopped),
            learned: None,
        };
        library.unsaved().insert(id, end);
        id
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tick_tries_one_unsaved_end_while_the_database_is_locked() {
        static TRIES: AtomicU32 = AtomicU32::new(0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tug.db");
        let library = Library::open(Store::open(&path).unwrap()).await.unwrap();
        let ids = [1, 2].map(|id| with_unsaved_end(&library, id));
        library.store().unwrap().when_locked(|_| {
            TRIES.fetch_add(1, Ordering::Relaxed);
            false
        });

        let other = Store::open(&path).unwrap();
        let mut tick = Tick::default();
        other
            .atomically(|| {
                other.set_setting("held", "yes")?;
                tick = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(library.tick())
                })
                .unwrap();
                Ok(())
            })
            .unwrap();
        assert_eq!(TRIES.load(Ordering::Relaxed), 1);
        assert!(tick.settled.is_empty() && tick.error.is_some());

        assert_eq!(library.tick().await.unwrap().settled, ids);
    }

    fn locked(path: &Path) -> rusqlite::Connection {
        let other = rusqlite::Connection::open(path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        other
    }

    async fn all_done(library: &Library) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let mut running = library.running.lock().await;
            if running
                .values()
                .all(|entry| entry.transfer.progress().phase == Phase::Done)
            {
                for entry in running.values_mut() {
                    entry.file_recorded = true;
                }
                return;
            }
            drop(running);
            assert!(Instant::now() < deadline, "the downloads never ended");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tick_waits_once_for_a_locked_database_when_downloads_end() {
        static TRIES: AtomicU32 = AtomicU32::new(0);
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tug.db");
        let library = Library::open(Store::open(&path).unwrap()).await.unwrap();
        let two = Settings {
            max_active: 2,
            ..library.settings().unwrap()
        };
        library.update_settings(two).unwrap();
        let add = |seed: u32| {
            let link = lab.url(&format!("/gen/64K/{seed}.bin?seed={seed}"));
            library.add(link.parse().unwrap(), dir.path())
        };
        let ended = [add(31).await.unwrap(), add(32).await.unwrap()];
        let waiting = add(33).await.unwrap();
        all_done(&library).await;
        library.store().unwrap().when_locked(|_| {
            TRIES.fetch_add(1, Ordering::Relaxed);
            false
        });

        let other = locked(&path);
        let tick = library.tick().await.unwrap();
        assert_eq!(TRIES.load(Ordering::Relaxed), 1);
        assert!(tick.settled.is_empty() && tick.error.is_some());

        drop(other);
        let tick = library.tick().await.unwrap();
        assert_eq!((tick.settled.as_slice(), tick.error), (&ended[..], None));
        assert_eq!(
            [ended[0], ended[1], waiting].map(|id| library.get(id).unwrap().state),
            [
                DownloadState::Done,
                DownloadState::Done,
                DownloadState::Downloading
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pause_all_waits_once_for_a_locked_database() {
        static TRIES: AtomicU32 = AtomicU32::new(0);
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tug.db");
        let library = Library::open(Store::open(&path).unwrap()).await.unwrap();
        let ids = [
            running_at(&lab, dir.path(), &library, 34, "100K").await,
            running_at(&lab, dir.path(), &library, 35, "100K").await,
        ];
        library.store().unwrap().when_locked(|_| {
            TRIES.fetch_add(1, Ordering::Relaxed);
            false
        });

        let other = locked(&path);
        assert!(library.pause_all().await.is_err());
        assert_eq!(TRIES.load(Ordering::Relaxed), 1);
        drop(other);
        assert_eq!(library.tick().await.unwrap().error, None);
        for id in ids {
            assert_eq!(library.get(id).unwrap().state, DownloadState::Paused);
        }
    }

    #[tokio::test]
    async fn a_locked_database_ends_the_writes_of_a_tick_also_after_another_error() {
        static TRIES: AtomicU32 = AtomicU32::new(0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tug.db");
        let library = Library::open(Store::open(&path).unwrap()).await.unwrap();
        let [unfit, _, learned] = [1, 2, 3].map(|id| with_unsaved_end(&library, id));
        library.stopping().remove(&learned);
        library.unsaved().remove(&learned);
        let entry = Running {
            transfer: Transfer::torrent_that_learned("00", b"meta"),
            file_recorded: false,
        };
        library.running.lock().await.insert(learned, entry);
        library.unsaved().get_mut(&unfit).unwrap().last = Progress {
            received: u64::MAX,
            ..Progress::starting()
        };
        library.store().unwrap().when_locked(|_| {
            TRIES.fetch_add(1, Ordering::Relaxed);
            false
        });

        let _other = locked(&path);
        let tick = library.tick().await.unwrap();
        assert!(tick.error.is_some_and(|e| e.contains("does not fit")));
        assert_eq!(TRIES.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn a_batch_waits_once_for_a_locked_database() {
        static TRIES: AtomicU32 = AtomicU32::new(0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tug.db");
        let library = Arc::new(Library::open(Store::open(&path).unwrap()).await.unwrap());
        let url: Url = "magnet:?xt=urn:btih:00".parse().unwrap();
        let id = insert(&library.store().unwrap(), url);
        let entry = Running {
            transfer: Transfer::torrent_that_learned("00", b"meta"),
            file_recorded: false,
        };
        library.running.lock().await.insert(id, entry);
        library.store().unwrap().when_locked(|_| {
            TRIES.fetch_add(1, Ordering::Relaxed);
            false
        });

        let _other = locked(&path);
        let options = StreamOptions {
            interval: Duration::from_secs(60),
            persist_every: 1,
        };
        let stream = ProgressStream::spawn(Arc::clone(&library), options);
        let mut batches = stream.subscribe();
        batches.changed().await.unwrap();
        assert!(batches.borrow().error.is_some());
        assert_eq!(TRIES.load(Ordering::Relaxed), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pause_saved_late_and_a_start_that_fails_are_reported_once() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let id = running(&lab, dir.path(), &library, 36).await;
        library.store().unwrap().refuse_writes(true);
        assert!(library.pause(id).await.is_err());
        library.resume(id).await.unwrap();
        library.store().unwrap().refuse_writes(false);
        let file = library.get(id).unwrap().file.unwrap();
        std::fs::write(state_path(&file), "not a state file").unwrap();

        assert_eq!(library.tick().await.unwrap().settled, [id]);
        assert_eq!(library.get(id).unwrap().state, DownloadState::Failed);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_library_opens_when_the_database_refuses_a_start() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let store = Store::open_in_memory().unwrap();
        let url = lab.url("/gen/4M/a.bin?seed=37&rate=1M").parse().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let new = NewDownload {
            url,
            dir: dir.path().to_owned(),
            added: SystemTime::now(),
        };
        let id = store.insert(&new).unwrap();
        store.refuse_state(DownloadState::Downloading, true);

        let library = Library::open(store).await.unwrap();
        let tick = library.tick().await.unwrap();
        assert!(tick.error.is_some_and(|e| e.contains("refused")));
        assert_eq!(library.get(id).unwrap().state, DownloadState::Queued);
        library
            .store()
            .unwrap()
            .refuse_state(DownloadState::Downloading, false);
        library.tick().await.unwrap();
        assert_eq!(library.get(id).unwrap().state, DownloadState::Downloading);
    }

    #[tokio::test]
    async fn a_tick_goes_on_past_an_end_that_the_database_refuses() {
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let [refused, saved] = [1, 2].map(|id| with_unsaved_end(&library, id));
        library.store().unwrap().refuse_file(refused);
        let tick = library.tick().await.unwrap();
        assert_eq!(tick.settled, [saved]);
        assert!(tick.error.is_some_and(|e| e.contains("refused")));
    }

    #[tokio::test]
    async fn a_torrent_that_a_run_learned_waits_for_a_tick_that_can_save_it() {
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let url: Url = "magnet:?xt=urn:btih:00".parse().unwrap();
        let id = insert(&library.store().unwrap(), url);
        let entry = Running {
            transfer: Transfer::torrent_that_learned("00", b"meta"),
            file_recorded: false,
        };
        library.running.lock().await.insert(id, entry);

        library.store().unwrap().refuse_writes(true);
        assert!(library.tick().await.unwrap().error.is_some());
        library.store().unwrap().refuse_writes(false);
        assert_eq!(library.tick().await.unwrap().error, None);
        let kept = library.store().unwrap().torrent(id).unwrap();
        assert_eq!(kept, Some(("00".to_owned(), b"meta".to_vec())));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tick_waits_once_for_a_locked_database() {
        static TRIES: AtomicU32 = AtomicU32::new(0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tug.db");
        let library = Library::open(Store::open(&path).unwrap()).await.unwrap();
        let ids = ["00", "01"].map(|hash| {
            let url: Url = format!("magnet:?xt=urn:btih:{hash}").parse().unwrap();
            insert(&library.store().unwrap(), url)
        });
        for id in ids {
            let entry = Running {
                transfer: Transfer::torrent_that_learned("00", b"meta"),
                file_recorded: false,
            };
            library.running.lock().await.insert(id, entry);
        }
        library.store().unwrap().when_locked(|_| {
            TRIES.fetch_add(1, Ordering::Relaxed);
            false
        });

        let other = Store::open(&path).unwrap();
        other
            .atomically(|| {
                other.set_setting("held", "yes")?;
                let tick = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(library.tick())
                });
                assert!(tick.unwrap().error.is_some());
                Ok(())
            })
            .unwrap();
        assert_eq!(TRIES.load(Ordering::Relaxed), 1);

        assert_eq!(library.tick().await.unwrap().error, None);
        for id in ids {
            assert!(library.store().unwrap().torrent(id).unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn settings_that_cannot_be_saved_whole_leave_the_old_ones() {
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let old = library.settings().unwrap();
        library.store().unwrap().refuse_setting("columns");
        let new = Settings {
            connections: old.connections + 1,
            columns: vec!["size".into()],
            ..old.clone()
        };
        assert!(library.update_settings(new).is_err());
        assert_eq!(library.settings().unwrap(), old);
        assert_eq!(Settings::load(&library.store().unwrap()).unwrap(), old);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_retry_leaves_a_download_whose_finish_was_not_saved() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let id = running(&lab, dir.path(), &library, 21).await;
        library.store().unwrap().refuse_writes(true);
        tick_until_it_fails(&library).await;
        library.store().unwrap().refuse_writes(false);
        library.resume(id).await.unwrap();
        assert_eq!(library.get(id).unwrap().state, DownloadState::Done);
        assert_eq!(library.tick().await.unwrap().settled, [id]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rename_that_saves_an_end_reports_it() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let id = running(&lab, dir.path(), &library, 14).await;
        library.store().unwrap().refuse_writes(true);
        tick_until_it_fails(&library).await;
        library.store().unwrap().refuse_writes(false);
        library.rename(id, "renamed.bin").await.unwrap();
        assert!(dir.path().join("renamed.bin").exists());
        assert_eq!(library.tick().await.unwrap().settled, [id]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rename_goes_on_when_only_the_history_of_an_end_is_refused() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let id = running(&lab, dir.path(), &library, 16).await;
        library.store().unwrap().refuse_writes(true);
        tick_until_it_fails(&library).await;
        library.store().unwrap().refuse_writes(false);
        library.store().unwrap().break_events();
        library.rename(id, "renamed.bin").await.unwrap();
        assert!(dir.path().join("renamed.bin").exists());
        assert_eq!(library.tick().await.unwrap().settled, [id]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tick_reports_an_end_that_it_saved_when_another_write_is_refused() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let slow = running_at(&lab, dir.path(), &library, 17, "100K").await;
        let ended = running(&lab, dir.path(), &library, 18).await;
        library.store().unwrap().refuse_writes(true);
        tick_until_it_fails(&library).await;
        library.store().unwrap().refuse_writes(false);
        library.store().unwrap().refuse_file(slow);
        library
            .running
            .lock()
            .await
            .get_mut(&slow)
            .unwrap()
            .file_recorded = false;
        let tick = library.tick().await.unwrap();
        assert_eq!(tick.settled, [ended]);
        assert!(tick.error.is_some(), "the file name was refused");
        assert_eq!(tick.live.len(), 1, "the slow one still runs");
    }

    #[tokio::test]
    async fn an_add_that_cannot_be_saved_whole_leaves_no_download() {
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        library.store().unwrap().break_events();
        let url: Url = "https://example.org/a.bin".parse().unwrap();
        let options = AddOptions {
            paused: true,
            first: true,
            ..AddOptions::default()
        };
        let added = library
            .add_with(url, Path::new("/d"), &Origin::default(), options)
            .await;
        assert!(added.is_err());
        assert!(library.list().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_add_that_cannot_start_stays_in_the_queue_for_a_later_tick() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        library
            .store()
            .unwrap()
            .refuse_state(DownloadState::Downloading, true);
        let url = lab.url("/gen/4M/a.bin?seed=24&rate=1M").parse().unwrap();
        let id = library.add(url, dir.path()).await.unwrap();
        let state = || library.get(id).unwrap().state;
        assert_eq!(state(), DownloadState::Queued);
        let tick = library.tick().await.unwrap();
        assert!(tick.error.is_some_and(|e| e.contains("refused")));
        assert_eq!((tick.settled, state()), (vec![], DownloadState::Queued));

        library
            .store()
            .unwrap()
            .refuse_state(DownloadState::Downloading, false);
        assert_eq!(library.tick().await.unwrap().error, None);
        assert_eq!(state(), DownloadState::Downloading);
        assert_eq!(library.tick().await.unwrap().live.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_start_whose_commit_fails_sends_no_request_and_stays_in_the_queue() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        library
            .store()
            .unwrap()
            .refuse_commit(DownloadState::Downloading);
        let url = lab.url("/gen/64K/a.bin?seed=25").parse().unwrap();
        let id = library.add(url, dir.path()).await.unwrap();
        let tick = library.tick().await.unwrap();
        assert!(tick.error.is_some_and(|e| e.contains("FOREIGN KEY")));
        assert_eq!(library.get(id).unwrap().state, DownloadState::Queued);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(lab.log().is_empty(), "{:?}", lab.log());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn progress_is_saved_only_while_a_download_runs() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let id = running(&lab, dir.path(), &library, 15).await;
        library.store().unwrap().set_progress(id, 1, None).unwrap();
        library.record_progress().await.unwrap();
        let saved = library.get(id).unwrap();
        assert!(saved.received > 1);
        assert_eq!(saved.size, Some(4 << 20));

        library.pause(id).await.unwrap();
        library.store().unwrap().set_progress(id, 1, None).unwrap();
        library.record_progress().await.unwrap();
        assert_eq!(library.get(id).unwrap().received, 1);
    }

    #[tokio::test]
    async fn an_add_keeps_one_limit_of_its_own() {
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let limits = [(Some(3), None), (None, Some(5000))];
        for (connections, speed_limit) in limits {
            let options = AddOptions {
                paused: true,
                connections,
                speed_limit,
                ..AddOptions::default()
            };
            let id = library
                .add_with(
                    "https://example.org/a.bin".parse().unwrap(),
                    Path::new("/d"),
                    &Origin::default(),
                    options,
                )
                .await
                .unwrap();
            let added = library.get(id).unwrap();
            assert_eq!(
                (added.connections, added.speed_limit),
                (connections, speed_limit)
            );
        }
    }

    #[tokio::test]
    async fn settings_are_saved_and_put_in_use_as_one_step() {
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let limited = Settings {
            speed_limit: Some(5000),
            ..Settings::default()
        };
        std::thread::scope(|scope| {
            let in_use = library.settings.lock().unwrap();
            let update = scope.spawn(|| library.update_settings(limited.clone()));
            let started = std::time::Instant::now();
            while library.store.try_lock().is_ok() && started.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(100));
            assert!(
                library.store.try_lock().is_err(),
                "another save could come between the two"
            );
            drop(in_use);
            update.join().unwrap().unwrap();
        });
        let saved = Settings::load(&library.store().unwrap()).unwrap();
        assert_eq!(saved, limited);
        assert_eq!(library.settings().unwrap(), limited);
    }

    #[tokio::test]
    async fn settings_can_be_read_while_a_save_waits_for_the_store() {
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        std::thread::scope(|scope| {
            let store = library.store().unwrap();
            let update = scope.spawn(|| library.update_settings(Settings::default()));
            std::thread::sleep(Duration::from_millis(100));
            assert!(library.settings.try_lock().is_ok());
            drop(store);
            update.join().unwrap().unwrap();
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_tick_that_records_a_file_name_reports_the_change() {
        let lab = LabServer::start(Config::default()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(Store::open_in_memory().unwrap())
            .await
            .unwrap();
        let id = running(&lab, dir.path(), &library, 5).await;
        library
            .running
            .lock()
            .await
            .get_mut(&id)
            .unwrap()
            .file_recorded = false;
        assert_eq!(library.tick().await.unwrap().changed, [id]);
        assert!(library.tick().await.unwrap().changed.is_empty());
    }
}
