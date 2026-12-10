//! Torrent engine boundary: the `Backend` trait wraps a concrete BitTorrent library,
//! `Engine` adds behaviour that must not depend on the library (the download queue).

mod demo;
mod rqbit;

use crate::settings::{Settings, app_dir};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The piece map has one cell per piece up to this many (two rows); bigger torrents group pieces.
pub const PIECE_CELLS: usize = 128;
/// Cell value for pieces nobody asked for (they belong to deselected files).
pub const SKIPPED: f32 = -1.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Checking,
    /// A magnet link whose metadata is still being looked up; only `Engine` produces it.
    Fetching,
    Downloading,
    Seeding,
    Completed,
    Queued,
    Paused,
    Error,
}

#[derive(Clone, Debug)]
pub struct TorrentInfo {
    pub id: usize,
    /// Position in the queue, 0 is the highest priority.
    pub priority: usize,
    pub info_hash: String,
    pub name: String,
    pub folder: String,
    pub total: u64,
    pub progress: u64,
    pub uploaded: u64,
    pub state: State,
    pub finished: bool,
    pub error: Option<String>,
    pub down_bps: u64,
    pub up_bps: u64,
    pub eta: Option<u64>,
    pub peers: usize,
    pub pieces: u32,
}

#[derive(Clone, Debug)]
pub struct FileInfo {
    pub components: Vec<String>,
    pub length: u64,
    pub included: bool,
    pub progress: u64,
}

#[derive(Clone, Debug)]
pub struct PeerInfo {
    pub addr: String,
    pub client: String,
    pub state: String,
    pub downloaded: u64,
    pub uploaded: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Detail {
    pub id: usize,
    pub files: Vec<FileInfo>,
    pub peers: Vec<PeerInfo>,
    /// Share of wanted pieces downloaded for each cell of the piece map (0..=1, or `SKIPPED`).
    pub cells: Vec<f32>,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub torrents: Vec<TorrentInfo>,
    pub down_bps: u64,
    pub up_bps: u64,
    pub dht_nodes: Option<usize>,
    pub port: Option<u16>,
    pub detail: Option<Detail>,
}

/// File list of a .torrent before adding it.
#[derive(Clone, Debug)]
pub struct Preview {
    pub name: String,
    pub files: Vec<(Vec<String>, u64)>,
}

pub struct AddOpts {
    pub folder: String,
    pub start: bool,
    pub only_files: Option<Vec<usize>>,
    /// Extra trackers, e.g. the ones from a magnet link whose metadata was fetched separately.
    pub trackers: Vec<String>,
}

/// The result of resolving a magnet link: its file list and the .torrent to add it by.
#[derive(Clone, Debug)]
pub struct MagnetPreview {
    pub preview: Preview,
    pub bytes: Vec<u8>,
    pub trackers: Vec<String>,
}

#[async_trait]
pub trait Backend: Send + Sync {
    fn set_limits(&self, down_mb: u32, up_mb: u32);
    fn snapshot(&self, selected: Option<usize>, want_peers: bool) -> Snapshot;
    async fn pause(&self, id: usize) -> Result<(), String>;
    async fn resume(&self, id: usize) -> Result<(), String>;
    /// Hashes all the files again; with `resume_after` the torrent is started once the check is done.
    async fn recheck(&self, id: usize, resume_after: bool) -> Result<(), String>;
    async fn remove(&self, id: usize, delete_files: bool) -> Result<(), String>;
    async fn set_only_files(&self, id: usize, files: Vec<usize>) -> Result<(), String>;
    async fn preview(&self, bytes: Vec<u8>) -> Result<Preview, String>;
    /// Fetches the metadata of a magnet link from the network without adding the torrent.
    async fn preview_magnet(&self, link: String) -> Result<MagnetPreview, String>;
    /// Both add methods return the info hash of the (possibly already known) torrent.
    async fn add_bytes(&self, bytes: Vec<u8>, o: AddOpts) -> Result<String, String>;
    async fn add_magnet(&self, link: String, o: AddOpts) -> Result<String, String>;
    /// Moves the data to `base` (a download folder, not the torrent's own sub-folder).
    async fn move_torrent(&self, id: usize, base: PathBuf) -> Result<(), String>;
    /// Returns the .torrent bytes and the folder that holds the data.
    async fn create(
        &self,
        path: PathBuf,
        trackers: Vec<String>,
        piece_length: Option<u32>,
    ) -> Result<(Vec<u8>, PathBuf), String>;
    async fn shutdown(&self);
}

pub type Shared = Arc<Engine>;

pub struct Engine {
    backend: Box<dyn Backend>,
    queue: Mutex<Queue>,
    /// The folder the backend puts magnet downloads into until their metadata is known.
    default_dir: PathBuf,
    /// Magnet torrents that should be moved to this folder once their metadata is known.
    pending_moves: Mutex<HashMap<String, PathBuf>>,
    /// Smoothed download speed per torrent, for an ETA that doesn't jump with every spike.
    speeds: Mutex<HashMap<usize, (f64, Instant)>>,
    /// Magnets whose metadata is being fetched (or failed to be). Kept in memory only.
    magnets: Mutex<Vec<PendingMagnet>>,
    /// Counts down from `usize::MAX` so placeholder ids never collide with the backend's.
    magnet_seq: AtomicUsize,
    magnet_timeout: Duration,
}

/// How long a magnet may wait for its metadata before it is reported as failed.
const MAGNET_TIMEOUT: Duration = Duration::from_secs(5 * 60);

struct PendingMagnet {
    id: usize,
    info_hash: String,
    name: String,
    folder: String,
    /// `None` while resolving, the reason once it has failed.
    error: Option<String>,
    task: tokio::task::AbortHandle,
}

/// How long (seconds) a speed sample keeps weighing on the average.
const ETA_WINDOW: f64 = 30.0;

/// Torrents are queued by pausing the lowest-priority ones above the limits; the ids paused by
/// the queue (as opposed to by the user) are remembered so they can be resumed automatically.
struct Queue {
    max_downloads: usize,
    max_seeds: usize,
    queued: HashSet<usize>,
    /// Started manually by the user: never paused by the queue.
    forced: HashSet<usize>,
    /// Ids that were still downloading at the previous rebalance; tells a download that has just
    /// finished from a finished torrent the user resumed by hand.
    unfinished: HashSet<usize>,
    /// Torrent ids from the highest to the lowest priority.
    order: Vec<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PriorityMove {
    Top,
    Up,
    Down,
    Bottom,
}

#[derive(Serialize, Deserialize, Default)]
struct QueueFile {
    queued: Vec<usize>,
    order: Vec<usize>,
}

fn queue_file() -> PathBuf {
    app_dir().join("queue.json")
}

impl Queue {
    fn load() -> (HashSet<usize>, Vec<usize>) {
        let text = std::fs::read_to_string(queue_file()).unwrap_or_default();
        if let Ok(f) = serde_json::from_str::<QueueFile>(&text) {
            return (f.queued.into_iter().collect(), f.order);
        }
        // Older format: just the list of queued ids.
        let queued: Vec<usize> = serde_json::from_str(&text).unwrap_or_default();
        (queued.into_iter().collect(), Vec::new())
    }

    fn save(&self) {
        let file = QueueFile {
            queued: self.queued.iter().copied().collect(),
            order: self.order.clone(),
        };
        if let Ok(json) = serde_json::to_string(&file) {
            let _ = std::fs::create_dir_all(app_dir());
            let _ = std::fs::write(queue_file(), json);
        }
    }

    /// Keeps `order` in sync with the existing torrents: drops removed ones, appends new ones.
    fn sync_order(&mut self, ids: &[usize]) {
        self.order.retain(|id| ids.contains(id));
        let mut fresh: Vec<usize> = ids.iter().copied().filter(|id| !self.order.contains(id)).collect();
        fresh.sort_unstable();
        self.order.extend(fresh);
    }

    fn rank(&self, id: usize) -> usize {
        self.order.iter().position(|&x| x == id).unwrap_or(usize::MAX)
    }

    fn apply_move(&mut self, ids: &[usize], mv: PriorityMove) {
        let selected = |id: &usize| ids.contains(id);
        match mv {
            PriorityMove::Top => {
                let (mut first, rest): (Vec<usize>, Vec<usize>) = self.order.iter().partition(|id| selected(id));
                first.extend(rest);
                self.order = first;
            }
            PriorityMove::Bottom => {
                let (picked, mut rest): (Vec<usize>, Vec<usize>) = self.order.iter().partition(|id| selected(id));
                rest.extend(picked);
                self.order = rest;
            }
            PriorityMove::Up => {
                for i in 1..self.order.len() {
                    if selected(&self.order[i]) && !selected(&self.order[i - 1]) {
                        self.order.swap(i - 1, i);
                    }
                }
            }
            PriorityMove::Down => {
                for i in (0..self.order.len().saturating_sub(1)).rev() {
                    if selected(&self.order[i]) && !selected(&self.order[i + 1]) {
                        self.order.swap(i, i + 1);
                    }
                }
            }
        }
    }
}

fn is_active(t: &TorrentInfo) -> bool {
    match t.state {
        State::Downloading | State::Checking => !t.finished,
        State::Seeding => true,
        _ => false,
    }
}

impl Engine {
    pub async fn start(s: &Settings) -> Result<Shared, String> {
        let backend: Box<dyn Backend> = if std::env::var_os("PITORRENT_DEMO").is_some() {
            Box::new(demo::DemoBackend::new())
        } else {
            Box::new(rqbit::RqbitBackend::start(s).await?)
        };
        let (queued, order) = Queue::load();
        Ok(Arc::new(Engine {
            backend,
            default_dir: PathBuf::from(&s.download_dir),
            pending_moves: Mutex::new(HashMap::new()),
            speeds: Mutex::new(HashMap::new()),
            magnets: Mutex::new(Vec::new()),
            magnet_seq: AtomicUsize::new(0),
            magnet_timeout: MAGNET_TIMEOUT,
            queue: Mutex::new(Queue {
                max_downloads: s.max_downloads as usize,
                max_seeds: s.max_seeds as usize,
                queued,
                forced: HashSet::new(),
                unfinished: HashSet::new(),
                order,
            }),
        }))
    }

    pub fn set_limits(&self, down_mb: u32, up_mb: u32) {
        self.backend.set_limits(down_mb, up_mb);
    }

    /// 0 means unlimited.
    pub fn set_queue_limits(&self, downloads: u32, seeds: u32) {
        let mut q = self.queue.lock().unwrap();
        q.max_downloads = downloads as usize;
        q.max_seeds = seeds as usize;
    }

    pub async fn snapshot(self: &Arc<Self>, selected: Option<usize>, want_peers: bool) -> Snapshot {
        // Read before the backend: a magnet that resolves in between then shows up twice
        // (dropped below) rather than not at all.
        let placeholders = self.magnet_rows();
        let selected = selected.filter(|&id| !self.is_magnet(id));
        let mut snap = self.backend.snapshot(selected, want_peers);
        self.start_pending_moves(&snap);
        self.rebalance(&mut snap).await;
        self.smooth_eta(&mut snap);
        // After the queue logic: placeholders are not the backend's and must never be paused or resumed.
        let known: HashSet<String> = snap.torrents.iter().map(|t| t.info_hash.to_lowercase()).collect();
        snap.torrents.extend(placeholders.into_iter().filter(|t| !known.contains(&t.info_hash)));
        snap
    }

    /// Replaces the instantaneous ETA with one based on an exponential moving average of the speed.
    fn smooth_eta(&self, snap: &mut Snapshot) {
        let now = Instant::now();
        let mut speeds = self.speeds.lock().unwrap();
        speeds.retain(|id, _| snap.torrents.iter().any(|t| t.id == *id && t.state == State::Downloading));
        for t in snap.torrents.iter_mut().filter(|t| t.state == State::Downloading) {
            let cur = t.down_bps as f64;
            let avg = match speeds.get(&t.id) {
                Some(&(avg, at)) => {
                    let k = 1.0 - (-now.duration_since(at).as_secs_f64() / ETA_WINDOW).exp();
                    avg + (cur - avg) * k
                }
                // Don't start from zero: the first sample is all there is.
                None if cur > 0.0 => cur,
                None => continue,
            };
            speeds.insert(t.id, (avg, now));
            let left = t.total.saturating_sub(t.progress);
            t.eta = (avg >= 1.0 && left > 0).then(|| (left as f64 / avg) as u64);
        }
    }

    fn start_pending_moves(self: &Arc<Self>, snap: &Snapshot) {
        let ready: Vec<(usize, PathBuf)> = {
            let mut pending = self.pending_moves.lock().unwrap();
            if pending.is_empty() {
                return;
            }
            snap.torrents
                .iter()
                .filter(|t| t.pieces > 0)
                .filter_map(|t| pending.remove(&t.info_hash).map(|dest| (t.id, dest)))
                .collect()
        };
        for (id, dest) in ready {
            let engine = self.clone();
            tokio::spawn(async move {
                let _ = engine.backend.move_torrent(id, dest).await;
            });
        }
    }

    fn is_magnet(&self, id: usize) -> bool {
        self.magnets.lock().unwrap().iter().any(|m| m.id == id)
    }

    fn magnet_rows(&self) -> Vec<TorrentInfo> {
        let magnets = self.magnets.lock().unwrap();
        magnets
            .iter()
            .map(|m| TorrentInfo {
                id: m.id,
                priority: usize::MAX,
                info_hash: m.info_hash.clone(),
                name: match m.error {
                    Some(_) => m.name.clone(),
                    None => crate::i18n::trf("torrent.fetching", std::slice::from_ref(&m.name)),
                },
                folder: m.folder.clone(),
                total: 0,
                progress: 0,
                uploaded: 0,
                state: if m.error.is_some() { State::Error } else { State::Fetching },
                finished: false,
                error: m.error.clone(),
                down_bps: 0,
                up_bps: 0,
                eta: None,
                peers: 0,
                pieces: 0,
            })
            .collect()
    }

    pub async fn move_torrent(&self, id: usize, base: PathBuf) -> Result<(), String> {
        if self.is_magnet(id) {
            return Ok(());
        }
        self.backend.move_torrent(id, base).await
    }

    async fn rebalance(&self, snap: &mut Snapshot) {
        let (to_pause, to_resume) = {
            let mut q = self.queue.lock().unwrap();
            let (queued_before, order_before) = (q.queued.clone(), q.order.clone());

            let ids: Vec<usize> = snap.torrents.iter().map(|t| t.id).collect();
            q.sync_order(&ids);
            let find = |id: usize| snap.torrents.iter().find(|t| t.id == id);
            q.queued
                .retain(|&id| find(id).is_some_and(|t| matches!(t.state, State::Paused | State::Completed)));
            // A download forced past max_downloads leaves the override once it finishes, or it would
            // seed past max_seeds. A finished torrent the user resumed by hand keeps it.
            let Queue { forced, unfinished, .. } = &mut *q;
            forced.retain(|id| find(*id).is_some_and(|t| !(t.finished && unfinished.contains(id))));
            *unfinished = snap.torrents.iter().filter(|t| !t.finished).map(|t| t.id).collect();

            let (mut to_pause, mut to_resume) = (Vec::new(), Vec::new());
            for (finished, max) in [(false, q.max_downloads), (true, q.max_seeds)] {
                let in_group = |t: &&TorrentInfo| t.finished == finished;
                let active: Vec<usize> = snap.torrents.iter().filter(in_group).filter(|t| is_active(t)).map(|t| t.id).collect();
                let waiting: Vec<usize> = snap
                    .torrents
                    .iter()
                    .filter(in_group)
                    .map(|t| t.id)
                    .filter(|id| q.queued.contains(id))
                    .collect();

                // Manually started torrents always run and use up slots; the remaining slots
                // go to the highest-priority candidates, running or waiting.
                let forced_running = active.iter().filter(|id| q.forced.contains(id)).count();
                let slots = if max == 0 { usize::MAX } else { max.saturating_sub(forced_running) };
                let mut candidates: Vec<usize> = active
                    .iter()
                    .chain(&waiting)
                    .copied()
                    .filter(|id| !q.forced.contains(id))
                    .collect();
                candidates.sort_by_key(|&id| q.rank(id));
                candidates.truncate(slots);

                to_pause.extend(active.iter().copied().filter(|id| !q.forced.contains(id) && !candidates.contains(id)));
                to_resume.extend(waiting.iter().copied().filter(|id| candidates.contains(id)));
            }

            for id in &to_pause {
                q.queued.insert(*id);
            }
            for id in &to_resume {
                q.queued.remove(id);
            }
            if q.queued != queued_before || q.order != order_before {
                q.save();
            }
            (to_pause, to_resume)
        };

        for id in &to_pause {
            let _ = self.backend.pause(*id).await;
        }
        for id in &to_resume {
            let _ = self.backend.resume(*id).await;
        }

        let q = self.queue.lock().unwrap();
        for t in &mut snap.torrents {
            t.priority = q.rank(t.id);
            if to_resume.contains(&t.id) {
                t.state = if t.finished { State::Seeding } else { State::Downloading };
            } else if q.queued.contains(&t.id) {
                t.state = State::Queued;
                t.down_bps = 0;
                t.up_bps = 0;
                t.eta = None;
            }
        }
    }

    /// Changes the priority of the given torrents; the queue applies it on the next snapshot.
    pub fn move_priority(&self, ids: &[usize], mv: PriorityMove) {
        let mut q = self.queue.lock().unwrap();
        q.apply_move(ids, mv);
        q.save();
    }

    pub async fn pause(&self, id: usize) -> Result<(), String> {
        if self.is_magnet(id) {
            return Ok(());
        }
        {
            let mut q = self.queue.lock().unwrap();
            q.queued.remove(&id);
            q.forced.remove(&id);
        }
        self.backend.pause(id).await
    }

    /// A manual resume ignores the queue limits for this torrent.
    pub async fn resume(&self, id: usize) -> Result<(), String> {
        if self.is_magnet(id) {
            return Ok(());
        }
        {
            let mut q = self.queue.lock().unwrap();
            q.queued.remove(&id);
            q.forced.insert(id);
        }
        self.backend.resume(id).await
    }

    pub async fn recheck(&self, id: usize, resume_after: bool) -> Result<(), String> {
        if self.is_magnet(id) {
            return Ok(());
        }
        {
            let mut q = self.queue.lock().unwrap();
            q.queued.remove(&id);
        }
        self.backend.recheck(id, resume_after).await
    }

    pub async fn remove(&self, id: usize, delete_files: bool) -> Result<(), String> {
        let dropped = {
            let mut magnets = self.magnets.lock().unwrap();
            magnets.iter().position(|m| m.id == id).map(|i| magnets.remove(i))
        };
        if let Some(m) = dropped {
            m.task.abort();
            self.pending_moves.lock().unwrap().remove(&m.info_hash);
            return Ok(());
        }
        {
            let mut q = self.queue.lock().unwrap();
            q.queued.remove(&id);
            q.forced.remove(&id);
        }
        self.backend.remove(id, delete_files).await
    }

    pub async fn set_only_files(&self, id: usize, files: Vec<usize>) -> Result<(), String> {
        if self.is_magnet(id) {
            return Ok(());
        }
        self.backend.set_only_files(id, files).await
    }

    pub async fn preview(&self, bytes: Vec<u8>) -> Result<Preview, String> {
        self.backend.preview(bytes).await
    }

    pub async fn preview_magnet(&self, link: String) -> Result<MagnetPreview, String> {
        self.backend.preview_magnet(link).await
    }

    pub async fn add_bytes(&self, bytes: Vec<u8>, o: AddOpts) -> Result<String, String> {
        self.backend.add_bytes(bytes, o).await
    }

    /// Returns right away: `librqbit` only adds a magnet once its metadata is resolved, which can
    /// take forever, so the add runs in a task and the list shows a placeholder meanwhile.
    pub async fn add_magnet(self: &Arc<Self>, link: String, o: AddOpts) -> Result<String, String> {
        let base = PathBuf::from(&o.folder);
        let Some((hash, dn)) = parse_magnet(&link) else {
            // Not something we can track (e.g. a plain URL): let the backend deal with it.
            let hash = self.backend.add_magnet(link, o).await?;
            if base != self.default_dir {
                self.pending_moves.lock().unwrap().insert(hash.clone(), base);
            }
            return Ok(hash);
        };
        let mut magnets = self.magnets.lock().unwrap();
        if magnets.iter().any(|m| m.info_hash == hash && m.error.is_none()) {
            return Ok(hash);
        }
        // A retry replaces the failed row.
        magnets.retain(|m| m.info_hash != hash);
        let id = usize::MAX - self.magnet_seq.fetch_add(1, Ordering::Relaxed);
        let engine = self.clone();
        let (name, folder) = (dn.unwrap_or_else(|| hash.clone()), o.folder.clone());
        let task = tokio::spawn({
            let hash = hash.clone();
            async move {
                let res = match tokio::time::timeout(engine.magnet_timeout, engine.backend.add_magnet(link, o)).await {
                    Ok(r) => r,
                    Err(_) => Err(crate::i18n::tr("err.magnet_timeout")),
                };
                let mut magnets = engine.magnets.lock().unwrap();
                match res {
                    Ok(_) => {
                        if base != engine.default_dir {
                            engine.pending_moves.lock().unwrap().insert(hash, base);
                        }
                        magnets.retain(|m| m.id != id);
                    }
                    Err(e) => {
                        if let Some(m) = magnets.iter_mut().find(|m| m.id == id) {
                            m.error = Some(e);
                        }
                    }
                }
            }
        })
        .abort_handle();
        magnets.push(PendingMagnet { id, info_hash: hash.clone(), name, folder, error: None, task });
        Ok(hash)
    }

    pub async fn create(
        &self,
        path: PathBuf,
        trackers: Vec<String>,
        piece_length: Option<u32>,
    ) -> Result<(Vec<u8>, PathBuf), String> {
        self.backend.create(path, trackers, piece_length).await
    }

    pub async fn shutdown(&self) {
        self.backend.shutdown().await;
    }
}

/// Extracts the lowercase hex info hash and the display name (`dn`) from a magnet link.
fn parse_magnet(link: &str) -> Option<(String, Option<String>)> {
    let query = link.trim().strip_prefix("magnet:?")?;
    let (mut hash, mut name) = (None, None);
    for (k, v) in query.split('&').filter_map(|kv| kv.split_once('=')) {
        match k {
            "xt" => {
                if let Some(h) = v.strip_prefix("urn:btih:") {
                    hash = btih_hex(h);
                }
            }
            "dn" => name = Some(percent_decode(v)).filter(|n| !n.is_empty()),
            _ => {}
        }
    }
    Some((hash?, name))
}

/// Accepts the 40-digit hex and the 32-character base32 spellings of an info hash.
fn btih_hex(h: &str) -> Option<String> {
    if h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(h.to_ascii_lowercase());
    }
    if h.len() != 32 {
        return None;
    }
    let (mut bits, mut have, mut out) = (0u32, 0, String::with_capacity(40));
    for b in h.bytes() {
        let v = match b.to_ascii_uppercase() {
            c @ b'A'..=b'Z' => c - b'A',
            c @ b'2'..=b'7' => c - b'2' + 26,
            _ => return None,
        };
        bits = (bits << 5) | v as u32;
        have += 5;
        if have >= 8 {
            have -= 8;
            out.push_str(&format!("{:02x}", (bits >> have) & 0xff));
        }
    }
    Some(out)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() && hex(b[i + 1]).is_some() && hex(b[i + 2]).is_some() => {
                out.push((hex(b[i + 1]).unwrap() * 16 + hex(b[i + 2]).unwrap()) as u8);
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn dir_size(p: &Path) -> u64 {
    if p.is_file() {
        return std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    }
    std::fs::read_dir(p)
        .map(|rd| rd.flatten().map(|e| dir_size(&e.path())).sum())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        torrents: Mutex<Vec<TorrentInfo>>,
        /// While set, `add_magnet` waits for `release` instead of finishing at once.
        hold_magnets: std::sync::atomic::AtomicBool,
        release: tokio::sync::Notify,
        magnet_adds: AtomicUsize,
    }

    impl Fake {
        fn set_state(&self, id: usize, state: State) {
            let mut v = self.torrents.lock().unwrap();
            v.iter_mut().find(|t| t.id == id).unwrap().state = state;
        }
    }

    #[async_trait]
    impl Backend for Arc<Fake> {
        fn set_limits(&self, _: u32, _: u32) {}
        fn snapshot(&self, _: Option<usize>, _: bool) -> Snapshot {
            Snapshot { torrents: self.torrents.lock().unwrap().clone(), ..Default::default() }
        }
        async fn pause(&self, id: usize) -> Result<(), String> {
            let finished = self.torrents.lock().unwrap().iter().find(|t| t.id == id).unwrap().finished;
            self.set_state(id, if finished { State::Completed } else { State::Paused });
            Ok(())
        }
        async fn resume(&self, id: usize) -> Result<(), String> {
            let finished = self.torrents.lock().unwrap().iter().find(|t| t.id == id).unwrap().finished;
            self.set_state(id, if finished { State::Seeding } else { State::Downloading });
            Ok(())
        }
        async fn recheck(&self, _: usize, _: bool) -> Result<(), String> { Ok(()) }
        async fn remove(&self, id: usize, _: bool) -> Result<(), String> {
            self.torrents.lock().unwrap().retain(|t| t.id != id);
            Ok(())
        }
        async fn set_only_files(&self, _: usize, _: Vec<usize>) -> Result<(), String> { Ok(()) }
        async fn preview(&self, _: Vec<u8>) -> Result<Preview, String> { unimplemented!() }
        async fn preview_magnet(&self, _: String) -> Result<MagnetPreview, String> { unimplemented!() }
        async fn add_bytes(&self, _: Vec<u8>, _: AddOpts) -> Result<String, String> { Ok(String::new()) }
        async fn add_magnet(&self, _: String, _: AddOpts) -> Result<String, String> {
            self.magnet_adds.fetch_add(1, Ordering::SeqCst);
            if self.hold_magnets.load(Ordering::SeqCst) {
                self.release.notified().await;
            }
            let mut t = torrent(1, State::Downloading, false);
            t.info_hash = HASH.into();
            self.torrents.lock().unwrap().push(t);
            Ok(HASH.into())
        }
        async fn move_torrent(&self, _: usize, _: PathBuf) -> Result<(), String> { Ok(()) }
        async fn create(&self, _: PathBuf, _: Vec<String>, _: Option<u32>) -> Result<(Vec<u8>, PathBuf), String> {
            unimplemented!()
        }
        async fn shutdown(&self) {}
    }

    fn torrent(id: usize, state: State, finished: bool) -> TorrentInfo {
        TorrentInfo {
            id, priority: 0, info_hash: String::new(), name: format!("t{id}"), folder: String::new(), total: 100, progress: 0, uploaded: 0,
            state, finished, error: None, down_bps: 1, up_bps: 1, eta: None, peers: 0, pieces: 1,
        }
    }

    const HASH: &str = "0000000000000000000000000000000000000001";
    const MAGNET: &str = "magnet:?xt=urn:btih:0000000000000000000000000000000000000001&dn=dead+test%21";

    fn opts() -> AddOpts {
        AddOpts { folder: String::new(), start: true, only_files: None, trackers: Vec::new() }
    }

    fn engine(fake: &Arc<Fake>, downloads: usize, seeds: usize) -> Arc<Engine> {
        Arc::new(Engine {
            backend: Box::new(fake.clone()),
            default_dir: PathBuf::new(),
            pending_moves: Mutex::new(HashMap::new()),
            speeds: Mutex::new(HashMap::new()),
            magnets: Mutex::new(Vec::new()),
            magnet_seq: AtomicUsize::new(0),
            magnet_timeout: Duration::from_millis(100),
            queue: Mutex::new(Queue {
                max_downloads: downloads,
                max_seeds: seeds,
                queued: HashSet::new(),
                forced: HashSet::new(),
                unfinished: HashSet::new(),
                order: Vec::new(),
            }),
        })
    }

    fn states(s: &Snapshot) -> Vec<State> {
        s.torrents.iter().map(|t| t.state).collect()
    }

    #[tokio::test]
    async fn pauses_newest_over_limit_and_resumes_when_slot_frees() {
        let fake = Arc::new(Fake::default());
        *fake.torrents.lock().unwrap() = (1..=5).map(|i| torrent(i, State::Downloading, false)).collect();
        let e = engine(&fake, 3, 0);

        let s = e.snapshot(None, false).await;
        assert_eq!(
            states(&s),
            [State::Downloading, State::Downloading, State::Downloading, State::Queued, State::Queued]
        );

        // Stays stable on the next tick.
        let s = e.snapshot(None, false).await;
        assert_eq!(states(&s)[3..], [State::Queued, State::Queued]);

        // Torrent 1 finishes (becomes a seed): the oldest queued one takes the slot.
        {
            let mut v = fake.torrents.lock().unwrap();
            v[0].state = State::Seeding;
            v[0].finished = true;
        }
        let s = e.snapshot(None, false).await;
        assert_eq!(s.torrents[3].state, State::Downloading);
        assert_eq!(s.torrents[4].state, State::Queued);
    }

    #[tokio::test]
    async fn user_paused_torrents_are_not_resumed_by_queue() {
        let fake = Arc::new(Fake::default());
        *fake.torrents.lock().unwrap() =
            vec![torrent(1, State::Downloading, false), torrent(2, State::Paused, false)];
        let e = engine(&fake, 3, 0);
        let s = e.snapshot(None, false).await;
        assert_eq!(states(&s), [State::Downloading, State::Paused]);
    }

    #[tokio::test]
    async fn manual_resume_is_never_queued() {
        let fake = Arc::new(Fake::default());
        *fake.torrents.lock().unwrap() = (1..=3).map(|i| torrent(i, State::Downloading, false)).collect();
        let e = engine(&fake, 2, 0);
        let s = e.snapshot(None, false).await;
        assert_eq!(s.torrents[2].state, State::Queued);

        e.resume(3).await.unwrap();
        let s = e.snapshot(None, false).await;
        assert_eq!(s.torrents[2].state, State::Downloading);
        // A forced torrent counts as active, so another (newer-than-limit) one is queued instead.
        assert_eq!(states(&s).iter().filter(|&&x| x == State::Queued).count(), 1);
    }

    #[tokio::test]
    async fn manual_resume_of_a_finished_torrent_ignores_max_seeds() {
        let fake = Arc::new(Fake::default());
        *fake.torrents.lock().unwrap() = vec![torrent(1, State::Seeding, true), torrent(2, State::Completed, true)];
        let e = engine(&fake, 3, 1);
        e.snapshot(None, false).await;

        e.resume(2).await.unwrap();
        // A forced torrent takes the slot, so the other seed is queued instead. The override
        // must survive the following ticks, not just the first one.
        for _ in 0..3 {
            let s = e.snapshot(None, false).await;
            assert_eq!(states(&s), [State::Queued, State::Seeding]);
        }
    }

    #[tokio::test]
    async fn forced_download_falls_under_max_seeds_once_it_finishes() {
        let fake = Arc::new(Fake::default());
        *fake.torrents.lock().unwrap() = vec![
            torrent(1, State::Seeding, true),
            torrent(2, State::Downloading, false),
            torrent(3, State::Downloading, false),
        ];
        let e = engine(&fake, 1, 1);
        e.snapshot(None, false).await;
        e.resume(3).await.unwrap();
        assert_eq!(e.snapshot(None, false).await.torrents[2].state, State::Downloading);

        {
            let mut v = fake.torrents.lock().unwrap();
            v[2].state = State::Seeding;
            v[2].finished = true;
        }
        let s = e.snapshot(None, false).await;
        assert_eq!((s.torrents[0].state, s.torrents[2].state), (State::Seeding, State::Queued));
    }

    #[tokio::test]
    async fn seeds_have_their_own_limit() {
        let fake = Arc::new(Fake::default());
        *fake.torrents.lock().unwrap() = vec![
            torrent(1, State::Seeding, true),
            torrent(2, State::Seeding, true),
            torrent(3, State::Downloading, false),
        ];
        let e = engine(&fake, 3, 1);
        let s = e.snapshot(None, false).await;
        assert_eq!(states(&s), [State::Seeding, State::Queued, State::Downloading]);
    }

    #[tokio::test]
    async fn zero_means_unlimited() {
        let fake = Arc::new(Fake::default());
        *fake.torrents.lock().unwrap() = (1..=6).map(|i| torrent(i, State::Downloading, false)).collect();
        let e = engine(&fake, 0, 0);
        let s = e.snapshot(None, false).await;
        assert!(states(&s).iter().all(|&x| x == State::Downloading));
    }

    #[tokio::test]
    async fn moving_to_top_pushes_out_the_lowest_priority() {
        let fake = Arc::new(Fake::default());
        *fake.torrents.lock().unwrap() = (1..=4).map(|i| torrent(i, State::Downloading, false)).collect();
        let e = engine(&fake, 2, 0);
        let s = e.snapshot(None, false).await;
        assert_eq!(states(&s), [State::Downloading, State::Downloading, State::Queued, State::Queued]);

        e.move_priority(&[4], PriorityMove::Top);
        let s = e.snapshot(None, false).await;
        assert_eq!(states(&s), [State::Downloading, State::Queued, State::Queued, State::Downloading]);
        assert_eq!(s.torrents[3].priority, 0);
    }

    #[test]
    fn parses_magnet_hashes_and_names() {
        assert_eq!(parse_magnet(MAGNET), Some((HASH.into(), Some("dead test!".into()))));
        // The same hash spelled in base32.
        let b32 = "magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAB";
        assert_eq!(parse_magnet(b32), Some((HASH.into(), None)));
        assert_eq!(parse_magnet("https://example.com/a.torrent"), None);
        assert_eq!(parse_magnet("magnet:?dn=x"), None);
    }

    #[tokio::test]
    async fn unresolved_magnet_shows_a_placeholder_until_the_backend_adds_it() {
        let fake = Arc::new(Fake::default());
        fake.hold_magnets.store(true, Ordering::SeqCst);
        let e = engine(&fake, 0, 0);

        assert_eq!(e.add_magnet(MAGNET.into(), opts()).await.unwrap(), HASH);
        let s = e.snapshot(None, false).await;
        assert_eq!(s.torrents.len(), 1);
        let t = &s.torrents[0];
        assert_eq!((t.state, t.info_hash.as_str()), (State::Fetching, HASH));
        assert!(t.id > usize::MAX / 2 && t.name.contains("dead test!"));

        // Actions on the placeholder never reach the backend (the Fake would panic on its id).
        e.pause(t.id).await.unwrap();
        e.resume(t.id).await.unwrap();
        e.recheck(t.id, true).await.unwrap();
        e.move_torrent(t.id, PathBuf::new()).await.unwrap();
        e.move_priority(&[t.id], PriorityMove::Top);

        fake.release.notify_one();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let s = e.snapshot(None, false).await;
        assert_eq!(s.torrents.len(), 1);
        assert_eq!(s.torrents[0].state, State::Downloading);
    }

    #[tokio::test]
    async fn magnet_without_metadata_turns_into_a_deletable_error() {
        let fake = Arc::new(Fake::default());
        fake.hold_magnets.store(true, Ordering::SeqCst);
        let e = engine(&fake, 0, 0);
        e.add_magnet(MAGNET.into(), opts()).await.unwrap();

        tokio::time::sleep(Duration::from_millis(300)).await;
        let s = e.snapshot(None, false).await;
        assert_eq!(s.torrents.len(), 1);
        assert_eq!(s.torrents[0].state, State::Error);
        assert!(s.torrents[0].error.is_some());

        e.remove(s.torrents[0].id, false).await.unwrap();
        assert!(e.snapshot(None, false).await.torrents.is_empty());
    }

    #[tokio::test]
    async fn removing_a_placeholder_aborts_the_add() {
        let fake = Arc::new(Fake::default());
        fake.hold_magnets.store(true, Ordering::SeqCst);
        let e = engine(&fake, 0, 0);
        e.add_magnet(MAGNET.into(), opts()).await.unwrap();
        let id = e.snapshot(None, false).await.torrents[0].id;

        e.remove(id, true).await.unwrap();
        assert!(e.snapshot(None, false).await.torrents.is_empty());
        // Even if the metadata would have arrived, nothing gets added.
        fake.release.notify_one();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(fake.torrents.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn adding_a_pending_magnet_again_starts_no_second_resolve() {
        let fake = Arc::new(Fake::default());
        fake.hold_magnets.store(true, Ordering::SeqCst);
        let e = engine(&fake, 0, 0);
        e.add_magnet(MAGNET.into(), opts()).await.unwrap();
        e.add_magnet(MAGNET.into(), opts()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(fake.magnet_adds.load(Ordering::SeqCst), 1);
        assert_eq!(e.snapshot(None, false).await.torrents.len(), 1);
    }

    #[test]
    fn priority_moves_keep_relative_order() {
        let mut q = Queue {
            max_downloads: 0,
            max_seeds: 0,
            queued: HashSet::new(),
            forced: HashSet::new(),
            unfinished: HashSet::new(),
            order: vec![1, 2, 3, 4, 5],
        };
        q.apply_move(&[3, 5], PriorityMove::Top);
        assert_eq!(q.order, [3, 5, 1, 2, 4]);
        q.apply_move(&[3, 5], PriorityMove::Bottom);
        assert_eq!(q.order, [1, 2, 4, 3, 5]);
        q.apply_move(&[4, 5], PriorityMove::Up);
        assert_eq!(q.order, [1, 4, 2, 5, 3]);
        q.apply_move(&[1, 4], PriorityMove::Up);
        assert_eq!(q.order, [1, 4, 2, 5, 3]);
        q.apply_move(&[1], PriorityMove::Down);
        assert_eq!(q.order, [4, 1, 2, 5, 3]);
    }
}
