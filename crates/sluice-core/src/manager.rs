use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{Datelike, Local, NaiveDateTime, NaiveTime};
use sluice_engine::{Completed, Engine, EngineConfig, Event, JobHandle, JobSpec, OnExists, SpeedLimiter};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use windows::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};

use crate::checksum;
use crate::model::{Category, DownloadItem, MAIN_QUEUE_ID, PowerAction, Queue, ResumeState, SourceKind, Status, Weekday, default_categories};
use crate::settings::{Settings, WindowRect};
use crate::store::Store;
use crate::util::{name_from_url, now_ms, sanitize_name};

pub use sluice_engine::ProbeInfo;

const DUPLICATE_WINDOW: Duration = Duration::from_secs(15);
const SAVE_EVERY: Duration = Duration::from_secs(2);

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AddRequest {
    pub url: String,
    pub kind: SourceKind,
    pub headers: Vec<(String, String)>,
    pub referrer: Option<String>,
    pub suggested_name: Option<String>,
    pub folder: Option<String>,
    pub name: Option<String>,
    pub queue_id: Option<i64>,
    pub category_id: Option<i64>,
    pub start: bool,
    pub start_queue: bool,
    /// Sign-in name and password for this link.
    #[serde(default)]
    pub basic_auth: Option<(String, String)>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub threads: Option<u32>,
    /// Bytes per second, 0 = none.
    #[serde(default)]
    pub speed_limit: u64,
    /// Download it even when the same link already finished and its file is still there.
    #[serde(default)]
    pub again: bool,
    /// Other links that serve the same file.
    #[serde(default)]
    pub mirrors: Vec<String>,
    /// The digest the finished file must match; wrong bytes fail the download.
    #[serde(default)]
    pub checksum: Option<String>,
    /// Video pages: the yt-dlp format the picker chose, `None` = best available.
    #[serde(default)]
    pub video_format: Option<String>,
    /// Video pages: keep only the sound, as MP3.
    #[serde(default)]
    pub audio_only: bool,
}

impl fmt::Debug for AddRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AddRequest")
            .field("url", &self.url)
            .field("headers", &self.headers.len())
            .field("start", &self.start)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct DownloadView {
    pub id: i64,
    pub name: String,
    pub folder: String,
    pub url: String,
    pub size: Option<u64>,
    pub downloaded: u64,
    pub status: Status,
    pub error: Option<String>,
    pub speed: u64,
    pub eta_secs: Option<u64>,
    pub date_added: i64,
    pub date_finished: Option<i64>,
    pub queue_id: Option<i64>,
    pub category_id: Option<i64>,
    pub connections: u32,
    /// This download's own limit in bytes per second, 0 when it has none.
    pub speed_limit: u64,
    /// Torrents only: its own upload limit, 0 when it has none.
    pub upload_limit: u64,
    /// False while its files cannot be moved or renamed.
    pub movable: bool,
    /// Torrents only: connected seeds and other peers, upload speed and total sent.
    pub seeds: u32,
    pub peers: u32,
    pub upload_speed: u64,
    pub uploaded: u64,
    /// Torrents only: true while it is sharing after finishing.
    pub seeding: bool,
    /// True for a magnet link or a .torrent file.
    pub torrent: bool,
}

#[derive(Clone, Debug)]
pub enum ManagerEvent {
    Added(i64),
    Changed(i64),
    Removed(i64),
    Progress { id: i64, downloaded: u64, total: Option<u64>, speed: u64 },
    SettingsChanged,
    QueuesChanged,
    /// The browser asked for the add dialog (`silentAdd` false).
    AddRequested(Box<AddRequest>),
    /// A second launch asked the running window to come forward.
    ShowRequested,
    /// Show the window without taking the keyboard from what the user is doing.
    QuietShowRequested,
    /// The command line asked the app to close.
    ExitRequested,
    /// A download finished (true) or failed (false), for sounds.
    Done { id: i64, ok: bool },
    /// A started queue ran out of work with nothing failed, and has a power action.
    QueueFinished { id: i64, name: String, action: PowerAction },
    /// Something the person should see in a pop-up: a finished, failed, skipped, unpacked or
    /// flagged download. `path` is the file or folder the pop-up's buttons open.
    Notice(Notice),
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Notice {
    pub id: i64,
    /// done, unpacked, failed, already, threat or nospace.
    pub kind: &'static str,
    pub name: String,
    pub path: String,
    pub text: String,
}

const MB: u64 = 1024 * 1024;
const DAY_MS: i64 = 86_400_000;
const CLEANUP_EVERY: Duration = Duration::from_secs(3600);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// What gets a Windows Security scan when it finishes.
const SCAN_EXTS: &[&str] = &[
    "exe", "msi", "msix", "msixbundle", "appx", "appxbundle", "bat", "cmd", "ps1", "vbs", "js", "jse", "wsf", "scr",
    "com", "dll", "jar", "iso", "img", "zip", "7z", "rar", "tar", "gz", "tgz", "xz", "bz2", "zst", "cab",
];
/// What Windows' own tar can unpack.
const ARCHIVE_EXTS: &[&str] = &["zip", "7z", "rar", "tar", "tgz", "tbz2", "txz", "gz", "bz2", "xz", "zst"];

fn ext_of(name: &str) -> String {
    Path::new(name).extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

pub(crate) fn is_archive(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ARCHIVE_EXTS.contains(&ext_of(&lower).as_str())
        // A lone .gz or .xz is one compressed file, not an archive, unless it is a tarball.
        && (!matches!(ext_of(&lower).as_str(), "gz" | "bz2" | "xz" | "zst") || lower.contains(".tar."))
}

pub(crate) fn wants_scan(name: &str) -> bool {
    SCAN_EXTS.contains(&ext_of(name).as_str())
}

/// The folder an archive unpacks into: its name without the archive ending, made unique.
pub(crate) fn unpack_folder(archive: &Path) -> PathBuf {
    let name = archive.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "unpacked".into());
    let lower = name.to_ascii_lowercase();
    let cut = [".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst"]
        .iter()
        .find(|e| lower.ends_with(*e))
        .map(|e| name.len() - e.len())
        .or_else(|| name.rfind('.'))
        .filter(|&i| i > 0)
        .unwrap_or(name.len());
    let stem = name[..cut].trim_end_matches(['.', ' ']).to_string();
    let parent = archive.parent().unwrap_or(Path::new("."));
    let mut dest = parent.join(&stem);
    let mut n = 2;
    while dest.exists() {
        dest = parent.join(format!("{stem} ({n})"));
        n += 1;
    }
    dest
}

fn free_bytes(folder: &str) -> Option<u64> {
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows::core::HSTRING;
    // The folder may not exist yet; its drive does.
    let mut probe = Path::new(folder);
    while !probe.exists() {
        probe = probe.parent()?;
    }
    let mut free = 0u64;
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(probe.as_os_str()), Some(&mut free), None, None).ok()? };
    Some(free)
}

pub(crate) fn human_size(bytes: u64) -> String {
    let gb = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    if gb >= 1.0 { format!("{gb:.1} GB") } else { format!("{} MB", bytes / MB) }
}

fn hidden(program: &str) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    cmd
}

/// True when Windows Security says the file holds a threat. Any other outcome (no scanner,
/// scanner off, timeout) counts as clean, because the file was already checked on write.
fn defender_flags(path: &Path) -> bool {
    let scanner = Path::new(r"C:\Program Files\Windows Defender\MpCmdRun.exe");
    if !scanner.is_file() {
        return false;
    }
    let Ok(mut child) = hidden(&scanner.to_string_lossy()).args(["-Scan", "-ScanType", "3", "-File"]).arg(path).spawn() else {
        return false;
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code() == Some(2),
            Ok(None) if started.elapsed() < Duration::from_secs(180) => std::thread::sleep(Duration::from_millis(200)),
            _ => {
                let _ = child.kill();
                return false;
            }
        }
    }
}

fn unpack(archive: &Path) -> Result<PathBuf> {
    let dest = unpack_folder(archive);
    std::fs::create_dir_all(&dest).context("could not make the folder to unpack into")?;
    let tar = Path::new(r"C:\Windows\System32\tar.exe");
    let ok = hidden(&tar.to_string_lossy()).arg("-xf").arg(archive).arg("-C").arg(&dest).status().is_ok_and(|s| s.success());
    if !ok {
        let _ = std::fs::remove_dir_all(&dest);
        bail!("Windows could not unpack it");
    }
    Ok(dest)
}

/// Sends a file to the Recycle Bin, so turning on "delete the archive" never loses data.
fn recycle(path: &Path) -> bool {
    use windows::Win32::UI::Shell::{FO_DELETE, FOF_ALLOWUNDO, FOF_NO_UI, SHFILEOPSTRUCTW, SHFileOperationW};
    use std::os::windows::ffi::OsStrExt;
    // SHFileOperation takes a list that ends in two nulls.
    let mut from: Vec<u16> = path.as_os_str().encode_wide().chain([0, 0]).collect();
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: windows::core::PCWSTR(from.as_mut_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NO_UI).0 as u16,
        ..Default::default()
    };
    unsafe { SHFileOperationW(&mut op) == 0 && !op.fAnyOperationsAborted.as_bool() }
}

enum RunCmd {
    SetFiles(Vec<usize>),
    Pause,
    SetSpeedLimit(u64),
    RefreshLink(String),
    Reannounce,
    SetHome(PathBuf, Option<String>),
}

struct Running {
    cmd: mpsc::UnboundedSender<RunCmd>,
    /// Unique to this attempt, including a stop requested just before Completed.
    stopped: Arc<AtomicBool>,
    speed: u64,
    connections: u32,
    torrent: Option<Box<sluice_engine::TorrentDetail>>,
    join: Option<JoinHandle<Option<ResumeState>>>,
}

impl Running {
    fn pause(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        let _ = self.cmd.send(RunCmd::Pause);
    }
}

struct Recent {
    key: (String, String),
    at: Instant,
    id: i64,
}

struct State {
    items: BTreeMap<i64, DownloadItem>,
    queues: Vec<Queue>,
    categories: Vec<Category>,
    settings: Settings,
    running: HashMap<i64, Running>,
    manual: HashSet<i64>,
    active_queues: HashSet<i64>,
    recent: Vec<Recent>,
    engine: Option<Engine>,
    /// Settings changed since `engine` was built; the next use builds a new one from it.
    engine_outdated: bool,
    last_tick: Option<NaiveDateTime>,
    /// Downloads being stopped because their drive is too full, with the reason to show.
    no_space: HashMap<i64, String>,
    /// Torrents being stopped only to start again with something changed.
    restart: HashSet<i64>,
    /// Downloads whose files are being moved right now.
    busy: HashSet<i64>,
    last_cleanup: Option<Instant>,
    last_feed_check: Option<Instant>,
}

struct KeepAwake {
    tx: std_mpsc::Sender<bool>,
    on: AtomicBool,
}

impl KeepAwake {
    fn new() -> KeepAwake {
        let (tx, rx) = std_mpsc::channel::<bool>();
        std::thread::Builder::new()
            .name("sluice-keep-awake".into())
            .spawn(move || {
                for on in rx {
                    let flags = if on { ES_CONTINUOUS | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS };
                    unsafe {
                        SetThreadExecutionState(flags);
                    }
                }
            })
            .ok();
        KeepAwake { tx, on: AtomicBool::new(false) }
    }

    fn set(&self, on: bool) {
        if self.on.swap(on, Ordering::SeqCst) != on {
            let _ = self.tx.send(on);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScheduleAction {
    Start,
    Stop,
}

fn parse_hhmm(text: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(text.trim(), "%H:%M").ok()
}

/// Queue schedule moments that fall in the window (`last`, `now`].
pub(crate) fn schedule_actions(queues: &[Queue], last: NaiveDateTime, now: NaiveDateTime) -> Vec<(i64, ScheduleAction)> {
    let today = Weekday::from_chrono(now.date().weekday());
    let mut actions = Vec::new();
    for queue in queues {
        if !queue.schedule.days.contains(&today) {
            continue;
        }
        let due = |text: &Option<String>| {
            text.as_deref()
                .and_then(parse_hhmm)
                .map(|t| now.date().and_time(t))
                .is_some_and(|moment| moment > last && moment <= now)
        };
        if queue.schedule.enabled_start && due(&queue.schedule.start) {
            actions.push((queue.id, ScheduleAction::Start));
        }
        if queue.schedule.enabled_end && due(&queue.schedule.end) {
            actions.push((queue.id, ScheduleAction::Stop));
        }
    }
    actions
}

pub struct Manager {
    data_dir: PathBuf,
    store: Store,
    state: Mutex<State>,
    events: broadcast::Sender<ManagerEvent>,
    rt: tokio::runtime::Handle,
    limiter: Arc<SpeedLimiter>,
    awake: KeepAwake,
    /// Browser add requests not taken yet, kept once a window asked for them
    /// (`keep_add_requests`). The event channel holds only 1024 events and
    /// none from before a listener subscribed, so it only wakes the window.
    add_requests: Mutex<Option<VecDeque<AddRequest>>>,
}

impl Manager {
    /// Must be called inside a tokio runtime.
    pub fn open(data_dir: PathBuf) -> Result<Arc<Manager>> {
        let rt = tokio::runtime::Handle::try_current().context("Manager::open must run inside a tokio runtime")?;
        std::fs::create_dir_all(&data_dir)?;
        let settings = Settings::load(&data_dir.join("settings.json"))?;
        let store = Store::open(&data_dir.join("sluice.db"))?;

        if store.load_categories()?.is_empty() {
            for category in default_categories(&settings.default_folder()) {
                store.save_category(&category)?;
            }
        }
        if !store.load_queues()?.iter().any(|q| q.id == MAIN_QUEUE_ID) {
            store.save_queue(&Queue::main())?;
        }

        let categories = store.load_categories()?;
        let mut items = BTreeMap::new();
        for mut item in store.load_downloads()? {
            let mut changed = false;
            if matches!(item.status, Status::Downloading | Status::Retrying | Status::Queued) {
                item.status = Status::Paused;
                changed = true;
            }
            // Older versions could accept a different algorithm than the label promised.
            if item.status == Status::Completed
                && let Some(expected) = &item.checksum
                && let Err(error) = checksum::parse(expected)
            {
                item.status = Status::Failed;
                item.error = Some(format!("{error} File unverified."));
                changed = true;
            }
            // Imports from AB only carry categories AB filed the item under, so fill the gaps
            // with the same rule new downloads get.
            if item.category_id.is_none() {
                item.category_id = categories.iter().find(|c| c.matches(&item.name, &item.url)).map(|c| c.id);
                changed |= item.category_id.is_some();
            }
            if changed {
                store.update_download(&item)?;
            }
            items.insert(item.id, item);
        }

        let (events, _) = broadcast::channel(1024);
        let limiter = Arc::new(SpeedLimiter::new(settings.effective_speed_limit()));
        let state = State {
            items,
            queues: store.load_queues()?,
            categories,
            settings,
            running: HashMap::new(),
            manual: HashSet::new(),
            active_queues: HashSet::new(),
            recent: Vec::new(),
            engine: None,
            engine_outdated: false,
            last_tick: None,
            no_space: HashMap::new(),
            restart: HashSet::new(),
            busy: HashSet::new(),
            last_cleanup: None,
            last_feed_check: None,
        };
        let manager = Arc::new(Manager {
            data_dir,
            store,
            state: Mutex::new(state),
            events,
            rt,
            limiter,
            awake: KeepAwake::new(),
            add_requests: Mutex::new(None),
        });
        Self::spawn_ticker(&manager);
        Ok(manager)
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ManagerEvent> {
        self.events.subscribe()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn emit(&self, event: ManagerEvent) {
        let _ = self.events.send(event);
    }

    fn persist(&self, item: &DownloadItem) {
        if let Err(e) = self.store.update_download(item) {
            tracing::warn!("could not save download {}: {e}", item.id);
        }
    }

    fn persist_queue(&self, queue: &Queue) {
        if let Err(e) = self.store.save_queue(queue) {
            tracing::warn!("could not save queue {}: {e}", queue.id);
        }
    }

    fn spawn_ticker(this: &Arc<Manager>) {
        let weak = Arc::downgrade(this);
        this.rt.spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let Some(manager) = weak.upgrade() else { break };
                manager.schedule_tick(Local::now().naive_local());
                manager.clear_old_finished(now_ms(), false);
                manager.check_feeds_if_due();
            }
        });
    }

    fn check_feeds_if_due(self: &Arc<Self>) {
        {
            let mut st = self.lock();
            let torrent = &st.settings.torrent;
            let every = Duration::from_secs(u64::from(torrent.rss_poll_minutes.max(5)) * 60);
            if !torrent.rss_enabled || st.last_feed_check.is_some_and(|at| at.elapsed() < every) {
                return;
            }
            st.last_feed_check = Some(Instant::now());
        }
        let manager = self.clone();
        self.rt.spawn(async move {
            if let Err(e) = crate::rss::check(&manager).await {
                tracing::warn!("the feeds could not be checked: {e}");
            }
        });
    }

    /// Takes finished entries older than the setting off the list. Their files stay. Runs at
    /// most once an hour unless `force`. Returns how many went.
    pub fn clear_old_finished(self: &Arc<Self>, now: i64, force: bool) -> usize {
        let doomed: Vec<i64> = {
            let mut st = self.lock();
            if !force && st.last_cleanup.is_some_and(|at| at.elapsed() < CLEANUP_EVERY) {
                return 0;
            }
            st.last_cleanup = Some(Instant::now());
            let days = st.settings.clear_finished_after_days;
            if days == 0 {
                return 0;
            }
            let cutoff = now - days as i64 * DAY_MS;
            st.items
                .values()
                .filter(|i| i.status == Status::Completed && i.date_finished.is_some_and(|d| d < cutoff))
                .map(|i| i.id)
                .collect()
        };
        doomed.iter().filter(|id| self.remove(**id, false).is_ok()).count()
    }

    fn notice(&self, id: i64, kind: &'static str, name: &str, path: &Path, text: impl Into<String>) {
        self.emit(ManagerEvent::Notice(Notice {
            id,
            kind,
            name: name.to_string(),
            path: path.to_string_lossy().into_owned(),
            text: text.into(),
        }));
    }

    /// Scans and unpacks a finished file off the async threads, then shows one pop-up.
    /// Called with the state lock held, so it takes the settings rather than locking again.
    fn after_finish(self: &Arc<Self>, id: i64, path: PathBuf, s: Settings) {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let scan = s.scan_downloads && wants_scan(&name);
        let extract = s.extract_archives && is_archive(&name);
        let me = self.clone();
        self.rt.spawn_blocking(move || {
            if scan && defender_flags(&path) {
                let text = "Windows Security found a threat in this file and dealt with it.";
                let mut st = me.lock();
                if let Some(item) = st.items.get_mut(&id) {
                    item.error = Some(text.into());
                    let item = item.clone();
                    me.persist(&item);
                }
                drop(st);
                me.emit(ManagerEvent::Changed(id));
                return me.notice(id, "threat", &name, &path, text);
            }
            if extract && path.is_file() {
                match unpack(&path) {
                    Ok(dest) => {
                        let gone = s.delete_archive_after_extract && recycle(&path);
                        let text = if gone { "Unpacked. The archive went to the Recycle Bin." } else { "Unpacked next to the archive." };
                        return me.notice(id, "unpacked", &name, &dest, text);
                    }
                    Err(e) => return me.notice(id, "done", &name, &path, format!("{e}.")),
                }
            }
            me.notice(id, "done", &name, &path, "");
        });
    }

    /// Stops a download whose drive would drop under the free-space floor.
    fn check_space_locked(&self, st: &mut State, id: i64) {
        let floor = st.settings.min_free_space_mb.saturating_mul(MB);
        if floor == 0 || st.no_space.contains_key(&id) {
            return;
        }
        let Some(item) = st.items.get(&id) else { return };
        let left = item.size.map(|s| s.saturating_sub(item.downloaded)).unwrap_or(0);
        let Some(free) = free_bytes(&item.folder) else { return };
        if free >= left.saturating_add(floor) {
            return;
        }
        let reason = format!(
            "Not enough free space. It needs {} and the drive has {}, with {} kept free.",
            human_size(left),
            human_size(free),
            human_size(floor)
        );
        if let Some(run) = st.running.get(&id) {
            run.pause();
            st.no_space.insert(id, reason);
        }
    }

    fn schedule_tick(self: &Arc<Self>, now: NaiveDateTime) {
        let mut st = self.lock();
        let last = st.last_tick.replace(now).unwrap_or(now - chrono::Duration::minutes(1));
        let actions = schedule_actions(&st.queues, last, now);
        if actions.is_empty() {
            return;
        }
        for (qid, action) in actions {
            match action {
                ScheduleAction::Start => self.start_queue_locked(&mut st, qid),
                ScheduleAction::Stop => self.stop_queue_locked(&mut st, qid),
            }
        }
        self.pump(&mut st);
    }

    fn view(st: &State, item: &DownloadItem) -> DownloadView {
        let run = st.running.get(&item.id);
        let torrent = run.and_then(|r| r.torrent.as_deref());
        let speed = run.map(|r| r.speed).unwrap_or(0);
        let eta_secs = match (item.size, speed) {
            (Some(size), s) if s > 0 && item.status.is_running() => Some(size.saturating_sub(item.downloaded) / s),
            _ => None,
        };
        DownloadView {
            id: item.id,
            name: item.name.clone(),
            folder: item.folder.clone(),
            url: item.url.clone(),
            size: item.size,
            downloaded: item.downloaded,
            status: item.status,
            error: item.error.clone(),
            speed,
            eta_secs,
            date_added: item.date_added,
            date_finished: item.date_finished,
            queue_id: item.queue_id,
            category_id: item.category_id,
            connections: run.map(|r| r.connections).unwrap_or(0),
            speed_limit: item.speed_limit,
            upload_limit: item.torrent.upload_limit,
            movable: !st.busy.contains(&item.id)
                && !(item.status.is_running() && saved_for_check(item))
                && (item.kind == SourceKind::Torrent
                    || item.status == Status::Completed
                    || (item.resume.is_none() && !st.running.contains_key(&item.id))),
            seeds: torrent.map(|t| t.seeds).unwrap_or(0),
            peers: torrent.map(|t| t.peers).unwrap_or(0),
            upload_speed: torrent.map(|t| t.upload_speed).unwrap_or(0),
            uploaded: torrent.map(|t| t.uploaded).unwrap_or(0),
            seeding: torrent.is_some_and(|t| t.seeding),
            torrent: item.kind == SourceKind::Torrent,
        }
    }

    pub fn list(&self) -> Vec<DownloadView> {
        let st = self.lock();
        st.items.values().map(|item| Self::view(&st, item)).collect()
    }

    pub fn get(&self, id: i64) -> Option<DownloadView> {
        let st = self.lock();
        st.items.get(&id).map(|item| Self::view(&st, item))
    }

    /// The stored record, for the checksum dialog and tests.
    pub fn item(&self, id: i64) -> Option<DownloadItem> {
        self.lock().items.get(&id).cloned()
    }

    pub async fn probe(&self, url: &str, headers: Vec<(String, String)>) -> Result<ProbeInfo> {
        // A magnet has nothing to ask a server about; answer from the link itself.
        if url.trim_start().starts_with("magnet:?") {
            let name = sluice_engine::magnet_display_name(url).unwrap_or_else(|| "torrent download".into());
            return Ok(ProbeInfo {
                final_url: url.to_string(),
                file_name: name,
                total: None,
                resumable: true,
                content_type: None,
                is_web_page: false,
                needs_auth: false,
                validator: Default::default(),
            });
        }
        let (engine, folder) = {
            let mut st = self.lock();
            (self.engine(&mut st)?, st.settings.default_folder())
        };
        let mut spec = JobSpec::new(url, folder);
        spec.headers = headers;
        engine.probe(&spec).await.map_err(|e| anyhow!("{e}"))
    }

    fn engine(&self, st: &mut State) -> Result<Engine> {
        if let Some(engine) = st.engine.as_ref().filter(|_| !st.engine_outdated) {
            return Ok(engine.clone());
        }
        let defaults = EngineConfig::default();
        let s = &st.settings;
        let cfg = EngineConfig {
            user_agent: if s.user_agent.trim().is_empty() { defaults.user_agent } else { s.user_agent.clone() },
            ignore_tls_errors: s.ignore_ssl_certificates,
            proxy: s.proxy.clone(),
            doh_url: s.doh_url(),
            global_limit: self.limiter.clone(),
            torrent_listen_port: s.torrent.listen_port,
            torrent_upload_limit_bps: s.torrent.upload_limit_kbs.saturating_mul(1024),
            torrent_download_limit_bps: s.torrent.download_limit_kbs.saturating_mul(1024),
            ..defaults
        };
        // Built from the old one, so torrents already running keep their client.
        let engine = match &st.engine {
            Some(old) => old.reconfigured(cfg),
            None => Engine::new(cfg),
        }
        .map_err(|e| anyhow!("{e}"))?;
        st.engine = Some(engine.clone());
        st.engine_outdated = false;
        Ok(engine)
    }

    pub fn add(self: &Arc<Self>, req: AddRequest) -> Result<i64> {
        // Check before either duplicate shortcut. A prior download without this
        // digest cannot satisfy a request to verify it.
        let expected = req.checksum.as_deref().map(checksum::parse).transpose()?;
        let compatible = |item: &DownloadItem| {
            expected.as_ref().is_none_or(|value| item.checksum.as_deref().and_then(|s| checksum::parse(s).ok()).as_ref() == Some(value))
        };
        let url = req.url.trim().to_string();
        let is_magnet = url.starts_with("magnet:?");
        let is_local_torrent = !is_magnet
            && !url.starts_with("http://")
            && !url.starts_with("https://")
            && url.to_ascii_lowercase().ends_with(".torrent")
            && Path::new(&url).is_file();
        let effective_kind = if is_magnet || is_local_torrent {
            SourceKind::Torrent
        } else {
            req.kind
        };
        if !is_magnet && !is_local_torrent {
            let parsed = url::Url::parse(&url).map_err(|_| anyhow!("that link is not valid"))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                bail!("only http, https, magnet links, and .torrent files can be downloaded");
            }
        }
        let referrer = req.referrer.clone().filter(|r| !r.trim().is_empty());
        let key = (url.clone(), referrer.clone().unwrap_or_default());

        let (id, queue_to_start) = {
            let mut st = self.lock();
            let now = Instant::now();
            st.recent.retain(|r| now.duration_since(r.at) < DUPLICATE_WINDOW);
            if let Some(found) = st.recent.iter().find(|r| r.key == key && st.items.get(&r.id).is_some_and(compatible)) {
                return Ok(found.id);
            }
            if st.settings.skip_already_downloaded && !req.again {
                let done = st.items.values().rev().find(|i| {
                    i.status == Status::Completed && i.url == url && compatible(i) && Path::new(&i.folder).join(&i.name).exists()
                });
                if let Some(done) = done {
                    let path = Path::new(&done.folder).join(&done.name);
                    self.notice(done.id, "already", &done.name, &path, "You already downloaded this, and the file is still there.");
                    return Ok(done.id);
                }
            }

            let explicit_name = req.name.as_deref().or(req.suggested_name.as_deref()).map(str::trim).filter(|n| !n.is_empty());
            let name_locked = explicit_name.is_some();
            let name = explicit_name
                .map(sanitize_name)
                .or_else(|| if is_magnet { sluice_engine::magnet_display_name(&url).map(|n| sanitize_name(&n)) } else { None })
                .or_else(|| if is_local_torrent { Path::new(&url).file_stem().map(|s| sanitize_name(&s.to_string_lossy())) } else { None })
                .or_else(|| name_from_url(&url))
                .unwrap_or_else(|| "download".into());

            let by_id = req.category_id.and_then(|cid| st.categories.iter().find(|c| c.id == cid));
            let matched = by_id.or_else(|| {
                if st.settings.use_category_by_default { st.categories.iter().find(|c| c.matches(&name, &url)) } else { None }
            });
            let torrent_default = if effective_kind == SourceKind::Torrent && !st.settings.torrent.default_save_path.trim().is_empty() {
                Some(st.settings.torrent.default_save_path.clone())
            } else {
                None
            };
            let folder = req
                .folder
                .clone()
                .filter(|f| !f.trim().is_empty())
                .or(torrent_default)
                .or_else(|| matched.filter(|c| c.use_folder && !c.folder.is_empty()).map(|c| c.folder.clone()))
                .unwrap_or_else(|| st.settings.default_download_folder.clone());

            let queue_id = if req.start_queue { Some(req.queue_id.unwrap_or(MAIN_QUEUE_ID)) } else { req.queue_id }
                .filter(|q| st.queues.iter().any(|queue| queue.id == *q));

            let mut item = DownloadItem::new(url, folder, name);
            item.kind = effective_kind;
            item.headers = req.headers;
            item.referrer = referrer;
            item.name_locked = name_locked;
            item.category_id = matched.map(|c| c.id);
            item.queue_id = queue_id;
            let rule = st.settings.rule_for(&item.url).cloned().unwrap_or_default();
            let text = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
            item.basic_auth = req
                .basic_auth
                .clone()
                .filter(|(user, _)| !user.trim().is_empty())
                .or_else(|| text(&rule.username).map(|user| (user, rule.password.clone())));
            item.user_agent = req.user_agent.as_deref().and_then(text).or_else(|| text(&rule.user_agent));
            item.threads = req.threads.filter(|t| *t > 0).or((rule.threads > 0).then_some(rule.threads));
            item.speed_limit = if req.speed_limit > 0 { req.speed_limit } else { rule.speed_limit };
            item.mirrors = req.mirrors.iter().filter(|m| !m.trim().is_empty()).cloned().collect();
            item.checksum = req.checksum.map(|s| s.trim().to_string());
            item.video_format = req.video_format.as_deref().map(str::trim).filter(|f| !f.is_empty()).map(str::to_string);
            item.audio_only = req.audio_only;
            if item.kind == SourceKind::Torrent {
                item.torrent.add_trackers = st.settings.torrent.extra_tracker_list();
            }
            let id = self.store.insert_download(&item)?;
            item.id = id;
            st.items.insert(id, item);

            if let Some(qid) = queue_id
                && let Some(queue) = st.queues.iter_mut().find(|q| q.id == qid)
            {
                queue.items.push(id);
                let queue = queue.clone();
                self.persist_queue(&queue);
            }
            st.recent.push(Recent { key, at: now, id });
            if effective_kind == SourceKind::Torrent && !st.settings.torrent.discord_webhook.trim().is_empty() {
                let webhook = st.settings.torrent.discord_webhook.clone();
                let (name, folder) = (st.items[&id].name.clone(), st.items[&id].folder.clone());
                self.rt.spawn(async move {
                    if let Err(e) = crate::notice::torrent_added(&webhook, &name, &folder).await {
                        tracing::warn!("the Discord message about a new torrent did not go out: {e}");
                    }
                });
            }
            (id, if req.start_queue { queue_id } else { None })
        };
        self.emit(ManagerEvent::Added(id));
        if queue_to_start.is_some() {
            self.emit(ManagerEvent::QueuesChanged);
        }
        match queue_to_start {
            Some(qid) => self.start_queue(qid),
            None if req.start => self.start(id),
            None => {}
        }
        Ok(id)
    }

    pub fn request_show(&self) {
        self.emit(ManagerEvent::ShowRequested);
    }

    pub fn request_quiet_show(&self) {
        self.emit(ManagerEvent::QuietShowRequested);
    }

    pub fn request_exit(&self) {
        self.emit(ManagerEvent::ExitRequested);
    }

    pub fn request_add(&self, req: AddRequest) {
        if let Some(kept) = self.add_requests.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            kept.push_back(req.clone());
        }
        self.emit(ManagerEvent::AddRequested(Box::new(req)));
    }

    /// Keep every add request from now on until `take_add_requests` takes it,
    /// so none is lost before the window listens or when a burst outruns the
    /// event channel. Only for a front end that takes them.
    pub fn keep_add_requests(&self) {
        self.add_requests.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(VecDeque::new);
    }

    /// The add requests kept so far, oldest first. Each is taken once.
    pub fn take_add_requests(&self) -> Vec<AddRequest> {
        match self.add_requests.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            Some(kept) => kept.drain(..).collect(),
            None => Vec::new(),
        }
    }

    /// Records a file the browser already finished, without downloading it again.
    pub fn adopt_file(self: &Arc<Self>, path: &Path, url: Option<String>, referrer: Option<String>) -> Result<i64> {
        let meta = std::fs::metadata(path).map_err(|_| anyhow!("that file does not exist"))?;
        if !meta.is_file() {
            bail!("that path is not a file");
        }
        let folder = path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).ok_or_else(|| anyhow!("that file has no name"))?;
        let id = {
            let mut st = self.lock();
            let same_path = |i: &DownloadItem| i.name.eq_ignore_ascii_case(&name) && i.folder.eq_ignore_ascii_case(&folder);
            if st.items.values().any(|i| saved_for_check(i) && same_path(i)) {
                bail!("This file has not passed its checksum check.");
            }
            if let Some(existing) = st.items.values().find(|i| i.status == Status::Completed && same_path(i)) {
                return Ok(existing.id);
            }
            let url = url
                .filter(|u| !u.trim().is_empty())
                .or_else(|| url::Url::from_file_path(path).ok().map(|u| u.to_string()))
                .unwrap_or_default();
            let mut item = DownloadItem::new(url, folder, name.clone());
            item.referrer = referrer.filter(|r| !r.trim().is_empty());
            item.name_locked = true;
            item.status = Status::Completed;
            item.size = Some(meta.len());
            item.downloaded = meta.len();
            item.date_finished = Some(now_ms());
            item.date_started = item.date_finished;
            item.category_id = st.categories.iter().find(|c| c.matches(&name, &item.url)).map(|c| c.id);
            let id = self.store.insert_download(&item)?;
            item.id = id;
            st.items.insert(id, item);
            id
        };
        self.emit(ManagerEvent::Added(id));
        Ok(id)
    }

    pub fn start(self: &Arc<Self>, id: i64) {
        let mut st = self.lock();
        if self.queue_item_locked(&mut st, id) {
            st.manual.insert(id);
        }
        self.pump(&mut st);
    }

    pub fn resume(self: &Arc<Self>, id: i64) {
        self.start(id);
    }

    /// Marks a startable item as waiting for a slot. False when it cannot start.
    fn queue_item_locked(&self, st: &mut State, id: i64) -> bool {
        if st.busy.contains(&id) {
            return false;
        }
        let Some(item) = st.items.get_mut(&id) else { return false };
        match item.status {
            Status::Added | Status::Paused | Status::Failed => {
                if let Some(expected) = &item.checksum
                    && let Err(error) = checksum::parse(expected)
                {
                    self.fail_locked(st, id, format!("{error} File unverified."));
                    return false;
                }
                item.status = Status::Queued;
                item.error = None;
                let item = item.clone();
                self.persist(&item);
                self.emit(ManagerEvent::Changed(id));
                true
            }
            Status::Queued => true,
            _ => false,
        }
    }

    pub fn pause(self: &Arc<Self>, id: i64) {
        let mut st = self.lock();
        self.pause_locked(&mut st, id);
        self.pump(&mut st);
    }

    /// Marks one saved transfer as running so tests can reach the checksum
    /// check without opening a connection.
    #[doc(hidden)]
    pub fn arm_saved_transfer_for_checks(&self, id: i64) {
        let (cmd, _rx) = mpsc::unbounded_channel();
        let mut st = self.lock();
        st.running.insert(
            id,
            Running { cmd, stopped: Arc::default(), speed: 1, connections: 1, torrent: None, join: None },
        );
        if let Some(item) = st.items.get_mut(&id) {
            item.status = Status::Downloading;
            item.error = None;
        }
    }

    /// Delivers one finished transfer on this runtime, including its checksum check.
    #[doc(hidden)]
    pub async fn deliver_finished_transfer_for_checks(self: &Arc<Self>, id: i64, done: Completed) {
        let _ = self.on_event(id, Event::Completed(done), &mut Instant::now()).await;
    }

    /// Hands a running download a fresh link after its old one expired.
    /// Returns false when the download is not running or not waiting.
    pub fn refresh_link(self: &Arc<Self>, id: i64, url: &str) -> bool {
        let url = url.trim().to_string();
        if url.is_empty() {
            return false;
        }
        let st = self.lock();
        if !st.items.get(&id).is_some_and(|i| i.status == Status::Retrying) {
            return false;
        }
        st.running
            .get(&id)
            .is_some_and(|run| run.cmd.send(RunCmd::RefreshLink(url)).is_ok())
    }

    fn pause_locked(&self, st: &mut State, id: i64) {
        st.restart.remove(&id);
        if let Some(run) = st.running.get(&id) {
            run.pause();
            // The engine has already exited during verification. There will
            // be no Paused event, so retire this attempt here.
            if !st.items.get(&id).is_some_and(saved_for_check) {
                return;
            }
            st.no_space.remove(&id);
            st.running.remove(&id);
        }
        st.manual.remove(&id);
        if let Some(item) = st.items.get_mut(&id)
            && (item.status == Status::Queued || item.status.is_running())
        {
            item.status = Status::Paused;
            if saved_for_check(item) {
                item.error = Some("Checksum check stopped. File unverified.".into());
            }
            let item = item.clone();
            self.persist(&item);
            self.emit(ManagerEvent::Changed(id));
        }
    }

    pub fn remove(self: &Arc<Self>, id: i64, delete_file: bool) -> Result<()> {
        let (item, join, delete_partial) = {
            let mut st = self.lock();
            if st.busy.contains(&id) {
                bail!("its files are still being moved; try again in a moment");
            }
            let Some(item) = st.items.remove(&id) else { return Ok(()) };
            st.restart.remove(&id);
            st.no_space.remove(&id);
            self.store.delete_download(id)?;
            st.manual.remove(&id);
            let mut changed = Vec::new();
            for queue in st.queues.iter_mut().filter(|q| q.items.contains(&id)) {
                queue.items.retain(|i| *i != id);
                changed.push(queue.clone());
            }
            for queue in &changed {
                if saved_for_check(&item) && queue.items.is_empty() {
                    st.active_queues.remove(&queue.id);
                }
                self.persist_queue(queue);
            }
            let join = st.running.remove(&id).and_then(|run| {
                run.pause();
                run.join
            });
            let delete_partial = st.settings.delete_partial_file_on_cancellation;
            self.pump(&mut st);
            if !changed.is_empty() {
                self.emit(ManagerEvent::QueuesChanged);
            }
            (item, join, delete_partial)
        };
        self.emit(ManagerEvent::Removed(id));

        let suffix = self.lock().settings.temp_suffix.clone();
        let cached = torrent_cache(&self.data_dir, id);
        self.rt.spawn(async move {
            let mut doomed: Vec<PathBuf> = Vec::new();
            if item.kind == SourceKind::Torrent {
                let _ = tokio::fs::remove_file(cached).await;
            }
            // Finished before and only being checked again: never a partial download.
            let delete_partial = delete_partial && !item.torrent.finished_once;
            if item.status == Status::Completed || saved_for_check(&item) {
                if delete_file {
                    if let Some(state) = item.resume.clone().filter(|r| !r.torrent_files.is_empty()) {
                        let _ = tokio::task::spawn_blocking(move || sluice_engine::delete_torrent_files(&state)).await;
                        return;
                    }
                    doomed.push(Path::new(&item.folder).join(&item.name));
                }
            } else if delete_file || delete_partial {
                let live_state = match join {
                    Some(join) => match join.await {
                        Ok(Some(state)) => Some(state),
                        // Completion can race removal before we see the final
                        // name. The old working path might now be a full file.
                        _ if !delete_file => return,
                        _ => None,
                    },
                    None => None,
                };
                let state = live_state.or(item.resume.clone());
                if item.kind == SourceKind::Torrent {
                    // A torrent that has everything and is only seeding is not a partial file.
                    if let Some(state) = state
                        && (delete_file || state.total.is_none_or(|total| state.downloaded() < total))
                    {
                        let _ = tokio::task::spawn_blocking(move || sluice_engine::delete_torrent_files(&state)).await;
                    }
                    return;
                }
                if let Some(state) = state {
                    doomed.push(state.working_path);
                }
                doomed.push(Path::new(&item.folder).join(format!("{}{}", item.name, suffix)));
                if delete_file {
                    doomed.push(Path::new(&item.folder).join(&item.name));
                }
            }
            for path in doomed {
                let _ = tokio::fs::remove_file(path).await;
            }
        });
        Ok(())
    }

    pub fn start_queue(self: &Arc<Self>, qid: i64) {
        let mut st = self.lock();
        self.start_queue_locked(&mut st, qid);
        self.pump(&mut st);
    }

    fn start_queue_locked(&self, st: &mut State, qid: i64) {
        let Some(queue) = st.queues.iter().find(|q| q.id == qid) else { return };
        let ids = queue.items.clone();
        st.active_queues.insert(qid);
        for id in &ids {
            self.queue_item_locked(st, *id);
        }
        // Starting a queue with nothing left to do must not fire its power action.
        let has_work =
            ids.iter().any(|id| st.items.get(id).is_some_and(|i| matches!(i.status, Status::Queued | Status::Downloading | Status::Retrying)));
        if !has_work {
            st.active_queues.remove(&qid);
        }
    }

    pub fn stop_queue(self: &Arc<Self>, qid: i64) {
        let mut st = self.lock();
        self.stop_queue_locked(&mut st, qid);
        self.pump(&mut st);
    }

    fn stop_queue_locked(&self, st: &mut State, qid: i64) {
        st.active_queues.remove(&qid);
        let ids = st.queues.iter().find(|q| q.id == qid).map(|q| q.items.clone()).unwrap_or_default();
        for id in ids {
            if !st.manual.contains(&id) || st.items.get(&id).is_some_and(|i| i.status == Status::Queued) {
                self.pause_locked(st, id);
            }
        }
    }

    pub fn stop_all(self: &Arc<Self>) {
        self.pause_all();
    }

    pub fn pause_all(self: &Arc<Self>) {
        let mut st = self.lock();
        st.active_queues.clear();
        st.manual.clear();
        let ids: Vec<i64> = st.items.values().filter(|i| matches!(i.status, Status::Queued | Status::Downloading | Status::Retrying)).map(|i| i.id).collect();
        for id in ids {
            self.pause_locked(&mut st, id);
        }
        self.pump(&mut st);
    }

    pub fn resume_all(self: &Arc<Self>) {
        let mut st = self.lock();
        let ids: Vec<i64> = st.items.values().filter(|i| i.status == Status::Paused).map(|i| i.id).collect();
        for id in ids {
            if self.queue_item_locked(&mut st, id) {
                st.manual.insert(id);
            }
        }
        self.pump(&mut st);
    }

    fn next_startable(st: &State) -> Option<i64> {
        let queued = |id: &i64| st.items.get(id).is_some_and(|i| i.status == Status::Queued);
        let mut manual: Vec<i64> = st.manual.iter().copied().filter(queued).collect();
        manual.sort_unstable();
        if let Some(id) = manual.first() {
            return Some(*id);
        }
        for queue in st.queues.iter().filter(|q| st.active_queues.contains(&q.id)) {
            let running = st.running.keys().filter(|id| st.items.get(id).and_then(|i| i.queue_id) == Some(queue.id)).count();
            if queue.max_concurrent != 0 && running >= queue.max_concurrent as usize {
                continue;
            }
            if let Some(id) = queue.items.iter().copied().find(queued) {
                return Some(id);
            }
        }
        None
    }

    fn pump(self: &Arc<Self>, st: &mut State) {
        loop {
            let max = st.settings.max_concurrent_downloads as usize;
            if max != 0 && st.running.len() >= max {
                break;
            }
            let Some(id) = Self::next_startable(st) else { break };
            self.launch(st, id);
        }
        let busy: Vec<i64> = st
            .active_queues
            .iter()
            .copied()
            .filter(|qid| {
                st.queues.iter().find(|q| q.id == *qid).is_some_and(|q| {
                    q.items.iter().any(|id| st.items.get(id).is_some_and(|i| matches!(i.status, Status::Queued | Status::Downloading | Status::Retrying)))
                })
            })
            .collect();
        let emptied: Vec<i64> = st.active_queues.iter().copied().filter(|qid| !busy.contains(qid)).collect();
        st.active_queues.retain(|qid| busy.contains(qid));
        for qid in emptied {
            let Some(queue) = st.queues.iter().find(|q| q.id == qid) else { continue };
            let failed = queue.items.iter().any(|id| st.items.get(id).is_some_and(|i| i.status == Status::Failed || saved_for_check(i)));
            if queue.power_action != PowerAction::None && !failed {
                self.emit(ManagerEvent::QueueFinished { id: qid, name: queue.name.clone(), action: queue.power_action });
            }
        }
        self.awake.set(!st.running.is_empty());
    }

    fn fail_locked(&self, st: &mut State, id: i64, message: String) {
        st.manual.remove(&id);
        if let Some(item) = st.items.get_mut(&id) {
            item.status = Status::Failed;
            item.error = Some(message);
            let item = item.clone();
            self.persist(&item);
            self.emit(ManagerEvent::Changed(id));
        }
    }

    fn launch(self: &Arc<Self>, st: &mut State, id: i64) {
        st.manual.remove(&id);
        let Some(item) = st.items.get(&id).cloned() else { return };
        let engine = match self.engine(st) {
            Ok(engine) => engine,
            Err(e) => return self.fail_locked(st, id, e.to_string()),
        };
        if let Err(e) = std::fs::create_dir_all(&item.folder) {
            return self.fail_locked(st, id, format!("could not create the folder: {e}"));
        }
        let spec = job_spec(&item, &st.settings, &self.data_dir);
        let _guard = self.rt.enter();
        let handle = engine.start(spec, item.resume.clone());
        let (cmd, cmd_rx) = mpsc::unbounded_channel();
        let join = self.rt.spawn(run_job(self.clone(), id, handle, cmd_rx));
        st.running.insert(id, Running { cmd, stopped: Arc::default(), speed: 0, connections: 0, torrent: None, join: Some(join) });
        if let Some(item) = st.items.get_mut(&id) {
            item.status = Status::Downloading;
            item.error = None;
            item.date_finished = None;
            item.date_started = Some(now_ms());
            let item = item.clone();
            self.persist(&item);
        }
        self.emit(ManagerEvent::Changed(id));
    }

    async fn on_event(self: &Arc<Self>, id: i64, event: Event, last_save: &mut Instant) -> Option<Option<ResumeState>> {
        let pending = if let Event::Completed(done) = &event {
            let mut st = self.lock();
            let State { items, running, .. } = &mut *st;
            let Some(item) = items.get_mut(&id) else { return Some(None) };
            if let Some(expected) = item.checksum.clone() {
                let Some(run) = running.get_mut(&id) else { return Some(None) };
                // The engine has already renamed the file. Save its real location
                // before yielding, without publishing a successful completion.
                record_file(item, done);
                self.persist(item);
                run.speed = 0;
                run.connections = 0;
                run.torrent = None;
                self.emit(ManagerEvent::Changed(id));
                Some((run.stopped.clone(), done.path.clone(), expected))
            } else {
                None
            }
        } else {
            None
        };
        let checked = if let Some((attempt, path, expected)) = pending {
            let stopped = attempt.clone();
            let result = self.rt
                .spawn_blocking(move || checksum::verify_file_while(&path, &expected, || !stopped.load(Ordering::Relaxed)))
                .await
                .unwrap_or_else(|e| Err(anyhow!("Checksum check failed to run. {e}")));
            Some((attempt, result))
        } else {
            None
        };
        let mut st = self.lock();
        let st = &mut *st;
        if !st.items.contains_key(&id) {
            return match event {
                Event::Paused(state) | Event::Failed { state, .. } => Some(Some(state)),
                Event::Completed(_) => Some(None),
                _ => None,
            };
        }
        match event {
            Event::Placed(state) => {
                let item = st.items.get_mut(&id)?;
                item.resume = Some(state);
                let item = item.clone();
                self.persist(&item);
                None
            }
            Event::Probed(info) => {
                let suffix = st.settings.append_extension_to_incomplete_downloads.then(|| st.settings.temp_suffix.clone());
                let item = st.items.get_mut(&id)?;
                if !item.name_locked {
                    item.name = info.file_name.clone();
                }
                if info.total.is_some() {
                    item.size = info.total;
                }
                let working = Path::new(&item.folder).join(format!("{}{}", info.file_name, suffix.unwrap_or_default()));
                let resume = item.resume.get_or_insert_with(|| ResumeState { working_path: working, ..Default::default() });
                resume.file_name = info.file_name;
                resume.total = info.total;
                resume.resumable = info.resumable;
                resume.validator = info.validator;
                let item = item.clone();
                self.persist(&item);
                self.emit(ManagerEvent::Changed(id));
                self.check_space_locked(st, id);
                None
            }
            Event::Progress(p) => {
                let item = st.items.get_mut(&id)?;
                let was_retrying = item.status == Status::Retrying;
                item.downloaded = p.downloaded;
                if p.total.is_some() {
                    item.size = p.total;
                }
                if was_retrying {
                    item.status = Status::Downloading;
                    item.error = None;
                }
                if let Some(resume) = item.resume.as_mut() {
                    resume.parts = p.parts;
                }
                let (downloaded, size) = (item.downloaded, item.size);
                if last_save.elapsed() >= SAVE_EVERY {
                    *last_save = Instant::now();
                    let item = item.clone();
                    self.persist(&item);
                }
                if let Some(run) = st.running.get_mut(&id) {
                    run.speed = p.speed;
                    run.connections = p.active_connections;
                }
                if was_retrying {
                    self.emit(ManagerEvent::Changed(id));
                }
                self.emit(ManagerEvent::Progress { id, downloaded, total: size, speed: p.speed });
                None
            }
            Event::Torrent(detail) => {
                if let Some(run) = st.running.get_mut(&id) {
                    run.torrent = Some(detail);
                }
                self.emit(ManagerEvent::Changed(id));
                None
            }
            Event::Retrying { error, .. } => {
                let item = st.items.get_mut(&id)?;
                item.status = Status::Retrying;
                item.error = Some(error.to_string());
                let item = item.clone();
                self.persist(&item);
                self.emit(ManagerEvent::Changed(id));
                None
            }
            Event::LinkExpired { state } => {
                let item = st.items.get_mut(&id)?;
                item.status = Status::Retrying;
                item.error = Some("the link expired; waiting for a fresh one".into());
                apply_state(item, state);
                let item = item.clone();
                self.persist(&item);
                self.emit(ManagerEvent::Changed(id));
                None
            }
            Event::Paused(state) => {
                if let Some(reason) = st.no_space.remove(&id) {
                    st.manual.remove(&id);
                    st.restart.remove(&id);
                    let item = st.items.get(&id)?;
                    let (name, folder) = (item.name.clone(), item.folder.clone());
                    self.emit(ManagerEvent::Done { id, ok: false });
                    self.notice(id, "nospace", &name, Path::new(&folder), reason.clone());
                    self.finish_locked(st, id, |item| {
                        item.status = Status::Failed;
                        item.error = Some(reason);
                        apply_state(item, state);
                    });
                    return Some(None);
                }
                if st.restart.remove(&id) {
                    st.manual.insert(id);
                    self.finish_locked(st, id, |item| {
                        item.status = Status::Queued;
                        apply_state(item, state);
                    });
                    return Some(None);
                }
                self.finish_locked(st, id, |item| {
                    item.status = Status::Paused;
                    apply_state(item, state);
                });
                Some(None)
            }
            Event::Failed { error, state } => {
                self.emit(ManagerEvent::Done { id, ok: false });
                st.no_space.remove(&id);
                st.restart.remove(&id);
                if let Some(item) = st.items.get(&id) {
                    self.notice(id, "failed", &item.name, Path::new(&item.folder), error.to_string());
                }
                self.finish_locked(st, id, |item| {
                    item.status = Status::Failed;
                    item.error = Some(error.to_string());
                    apply_state(item, state);
                });
                Some(None)
            }
            Event::Completed(done) => {
                if let Some((attempt, result)) = checked {
                    // A stop followed by a retry may already own this same id.
                    if !st.running.get(&id).is_some_and(|run| Arc::ptr_eq(&run.stopped, &attempt)) {
                        return Some(None);
                    }
                    if attempt.load(Ordering::Relaxed) && !st.no_space.contains_key(&id) {
                        if st.restart.remove(&id) {
                            st.manual.insert(id);
                            self.finish_locked(st, id, |item| item.status = Status::Queued);
                        } else {
                            self.pause_locked(st, id);
                            self.pump(st);
                        }
                        return Some(None);
                    }
                    st.restart.remove(&id);
                    let error = st.no_space.remove(&id).or_else(|| result.err().map(|e| e.to_string()));
                    if let Some(error) = error {
                        let message = format!("{error} Sluice left the file untouched. Do not open it.");
                        self.finish_locked(st, id, |item| {
                            item.status = Status::Failed;
                            item.error = Some(message.clone());
                        });
                        self.emit(ManagerEvent::Done { id, ok: false });
                        if let Some(folder) = done.path.parent() {
                            self.notice(id, "failed", &done.file_name, folder, message);
                        }
                        return Some(None);
                    }
                }
                st.no_space.remove(&id);
                st.restart.remove(&id);
                let mut queues_changed = Vec::new();
                for queue in st.queues.iter_mut().filter(|q| q.items.contains(&id)) {
                    queue.items.retain(|i| *i != id);
                    queues_changed.push(queue.clone());
                }
                for queue in &queues_changed {
                    self.persist_queue(queue);
                }
                self.finish_locked(st, id, |item| {
                    if item.checksum.is_none() {
                        record_file(item, &done);
                    }
                    item.status = Status::Completed;
                    item.error = None;
                });
                self.emit(ManagerEvent::Done { id, ok: true });
                self.after_finish(id, done.path.clone(), st.settings.clone());
                let torrent = &st.settings.torrent;
                if torrent.remove_on_limit
                    && torrent.seed_enabled
                    && (torrent.max_ratio > 0.0 || torrent.max_seed_minutes > 0)
                    && st.items.get(&id).is_some_and(|i| i.kind == SourceKind::Torrent)
                {
                    let manager = self.clone();
                    self.rt.spawn(async move {
                        if let Err(e) = manager.remove(id, false) {
                            tracing::warn!("a torrent that finished seeding stayed on the list: {e}");
                        }
                    });
                }
                if !queues_changed.is_empty() {
                    self.emit(ManagerEvent::QueuesChanged);
                }
                Some(None)
            }
        }
    }

    fn finish_locked(self: &Arc<Self>, st: &mut State, id: i64, change: impl FnOnce(&mut DownloadItem)) {
        st.running.remove(&id);
        if let Some(item) = st.items.get_mut(&id) {
            change(item);
            let item = item.clone();
            self.persist(&item);
            self.emit(ManagerEvent::Changed(id));
        }
        self.pump(st);
    }

    pub fn settings(&self) -> Settings {
        self.lock().settings.clone()
    }

    /// Saves only where the main window was. Quiet on purpose: a failed write must not
    /// nag over an app that otherwise runs, and the next close tries again.
    pub fn save_window_rect(&self, rect: WindowRect) {
        // Mutate the live settings under the lock, like save_sidebar: saving a clone
        // taken earlier would silently revert anything saved in between.
        let mut st = self.lock();
        if st.settings.window == Some(rect) {
            return;
        }
        st.settings.window = Some(rect);
        let _ = st.settings.save(&self.data_dir.join("settings.json"));
    }

    /// Saves only the sidebar's open state and width. Quiet like `save_window_rect`.
    pub fn save_sidebar(&self, open: bool, width: u32) {
        let width = width.clamp(180, 420);
        let mut st = self.lock();
        if st.settings.sidebar_open == open && st.settings.sidebar_width == width {
            return;
        }
        st.settings.sidebar_open = open;
        st.settings.sidebar_width = width;
        let _ = st.settings.save(&self.data_dir.join("settings.json"));
    }

    pub fn save_columns(&self, columns: crate::settings::ColumnSettings) {
        let mut st = self.lock();
        if st.settings.columns != columns {
            st.settings.columns = columns;
            let _ = st.settings.save(&self.data_dir.join("settings.json"));
        }
    }

    pub fn save_details(&self, open: bool, height: u32) {
        let height = height.clamp(120, 700);
        let mut st = self.lock();
        if st.settings.details_open == open && st.settings.details_height == height {
            return;
        }
        st.settings.details_open = open;
        st.settings.details_height = height;
        let _ = st.settings.save(&self.data_dir.join("settings.json"));
    }

    pub fn update_settings(self: &Arc<Self>, new: Settings) -> Result<()> {
        if new.thread_count == 0 {
            bail!("the number of connections must be at least 1");
        }
        if new.api_key.trim().is_empty() {
            bail!("the api key cannot be empty");
        }
        new.save(&self.data_dir.join("settings.json"))?;
        {
            let mut st = self.lock();
            let old = std::mem::replace(&mut st.settings, new.clone());
            if old.proxy != new.proxy
                || old.user_agent != new.user_agent
                || old.ignore_ssl_certificates != new.ignore_ssl_certificates
                || old.dns_over_https != new.dns_over_https
            {
                st.engine_outdated = true;
            }
            let (was, now) = (&old.torrent, &new.torrent);
            if was.listen_port != now.listen_port
                || was.upload_limit_kbs != now.upload_limit_kbs
                || was.download_limit_kbs != now.download_limit_kbs
            {
                st.engine_outdated = true;
                if st.engine.is_some() {
                    let engine = self.engine(&mut st)?;
                    self.rt.spawn(async move { engine.apply_torrent_limits().await });
                }
            }
            self.limiter.set_rate(new.effective_speed_limit());
            self.pump(&mut st);
        }
        self.emit(ManagerEvent::SettingsChanged);
        Ok(())
    }

    pub fn queues(&self) -> Vec<Queue> {
        self.lock().queues.clone()
    }

    /// Queues that are started and still have work.
    pub fn active_queue_ids(&self) -> Vec<i64> {
        self.lock().active_queues.iter().copied().collect()
    }

    /// A negative id creates a new queue. Returns the saved id.
    pub fn save_queue(self: &Arc<Self>, mut queue: Queue) -> Result<i64> {
        let mut st = self.lock();
        if queue.id < 0 {
            queue.id = self.store.next_queue_id()?;
        }
        if queue.name.trim().is_empty() {
            bail!("a queue needs a name");
        }
        let old_items = st.queues.iter().find(|q| q.id == queue.id).map(|q| q.items.clone()).unwrap_or_default();
        let mut touched = Vec::new();
        for id in old_items.iter().filter(|i| !queue.items.contains(i)) {
            if let Some(item) = st.items.get_mut(id).filter(|i| i.queue_id == Some(queue.id)) {
                item.queue_id = None;
                touched.push(item.clone());
            }
        }
        for id in &queue.items {
            if let Some(item) = st.items.get_mut(id).filter(|i| i.queue_id != Some(queue.id)) {
                item.queue_id = Some(queue.id);
                touched.push(item.clone());
            }
        }
        self.store.save_queue(&queue)?;
        let qid = queue.id;
        match st.queues.iter_mut().find(|q| q.id == qid) {
            Some(slot) => *slot = queue,
            None => st.queues.push(queue),
        }
        for item in &touched {
            self.persist(item);
            self.emit(ManagerEvent::Changed(item.id));
        }
        self.pump(&mut st);
        drop(st);
        self.emit(ManagerEvent::QueuesChanged);
        Ok(qid)
    }

    pub fn delete_queue(self: &Arc<Self>, id: i64) -> Result<()> {
        if id == MAIN_QUEUE_ID {
            bail!("the Main queue cannot be deleted");
        }
        let mut st = self.lock();
        self.store.delete_queue(id)?;
        st.queues.retain(|q| q.id != id);
        st.active_queues.remove(&id);
        let mut touched = Vec::new();
        for item in st.items.values_mut().filter(|i| i.queue_id == Some(id)) {
            item.queue_id = None;
            touched.push(item.clone());
        }
        for item in &touched {
            self.persist(item);
            self.emit(ManagerEvent::Changed(item.id));
        }
        drop(st);
        self.emit(ManagerEvent::QueuesChanged);
        Ok(())
    }

    /// Sets one download's own speed limit (bytes per second, 0 = none). A running download
    /// picks it up at once.
    pub fn set_speed_limit(self: &Arc<Self>, id: i64, rate: u64) {
        let mut st = self.lock();
        let Some(item) = st.items.get_mut(&id) else { return };
        if item.kind == SourceKind::Torrent {
            let up = item.torrent.upload_limit;
            drop(st);
            return self.set_limits(id, rate, up);
        }
        item.speed_limit = rate;
        let item = item.clone();
        self.persist(&item);
        if let Some(run) = st.running.get(&id) {
            let _ = run.cmd.send(RunCmd::SetSpeedLimit(rate));
        }
        drop(st);
        self.emit(ManagerEvent::Changed(id));
    }

    /// Sets one torrent's own download and upload limits (bytes per second, 0 = none). The
    /// client fixes them when it takes a torrent on, so a running one starts again.
    pub fn set_limits(self: &Arc<Self>, id: i64, down: u64, up: u64) {
        let mut st = self.lock();
        let Some(item) = st.items.get_mut(&id).filter(|i| i.kind == SourceKind::Torrent) else { return };
        if (item.speed_limit, item.torrent.upload_limit) == (down, up) {
            return;
        }
        item.speed_limit = down;
        item.torrent.upload_limit = up;
        let item = item.clone();
        self.persist(&item);
        self.restart_locked(&mut st, id);
        self.emit(ManagerEvent::Changed(id));
    }

    /// Stops a running torrent and starts it again. False when it is not running.
    fn restart_locked(&self, st: &mut State, id: i64) -> bool {
        let Some(run) = st.running.get(&id) else { return false };
        if st.restart.insert(id) {
            run.pause();
        }
        true
    }

    /// Asks a running torrent's trackers for peers now instead of at their next turn.
    pub fn reannounce(&self, id: i64) -> bool {
        self.lock().running.get(&id).is_some_and(|run| run.torrent.is_some() && run.cmd.send(RunCmd::Reannounce).is_ok())
    }

    /// Reads a torrent's files again, and downloads whatever turns out missing or damaged.
    pub fn recheck(self: &Arc<Self>, id: i64) -> Result<()> {
        let mut st = self.lock();
        if st.busy.contains(&id) {
            bail!("its files are still being moved; try again in a moment");
        }
        let Some(item) = st.items.get_mut(&id).filter(|i| i.kind == SourceKind::Torrent) else {
            bail!("only a torrent can be checked again");
        };
        if item.status == Status::Completed {
            item.status = Status::Queued;
            item.date_finished = None;
            item.torrent.finished_once = true;
            // It ends up where it is now, under the name it has now.
            item.name_locked = true;
            item.torrent.rename = Some(item.name.clone());
            let item = item.clone();
            self.persist(&item);
            st.manual.insert(id);
            self.emit(ManagerEvent::Changed(id));
        } else if self.restart_locked(&mut st, id) {
            return Ok(());
        } else if self.queue_item_locked(&mut st, id) {
            st.manual.insert(id);
        }
        self.pump(&mut st);
        Ok(())
    }

    /// The trackers a torrent asks: live ones while it runs, else what its file, its link and
    /// the changes made here add up to.
    pub fn trackers(&self, id: i64) -> Vec<String> {
        let st = self.lock();
        let Some(item) = st.items.get(&id).filter(|i| i.kind == SourceKind::Torrent) else { return Vec::new() };
        let restarting = st.restart.contains(&id);
        if let Some(live) = st.running.get(&id).and_then(|r| r.torrent.as_deref()).filter(|_| !restarting) {
            return live.trackers.clone();
        }
        let item = item.clone();
        drop(st);
        let bytes = std::fs::read(torrent_cache(&self.data_dir, id)).or_else(|_| std::fs::read(&item.url)).unwrap_or_default();
        let mut all = sluice_engine::trackers_in(&bytes);
        if let Ok(link) = url::Url::parse(&item.url)
            && link.scheme() == "magnet"
        {
            all.extend(link.query_pairs().filter(|(k, _)| k == "tr" || k.starts_with("tr.")).map(|(_, v)| v.into_owned()));
        }
        let dropped: Vec<String> = item.torrent.drop_trackers.iter().map(|t| tracker_key(t)).collect();
        all.retain(|t| !dropped.contains(&tracker_key(t)));
        all.extend(item.torrent.add_trackers);
        let mut seen = HashSet::new();
        all.retain(|t| seen.insert(tracker_key(t)));
        all
    }

    /// Adds and removes trackers on one torrent; a running one starts again to use them.
    pub fn edit_trackers(self: &Arc<Self>, id: i64, add: &[String], remove: &[String]) -> Result<()> {
        let clean = |list: &[String]| -> Vec<String> { list.iter().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect() };
        let (add, remove) = (clean(add), clean(remove));
        if let Some(bad) = add.iter().find(|t| !sluice_engine::is_tracker_url(t)) {
            bail!("\"{bad}\" is not a tracker address; it should start with udp://, http:// or https://");
        }
        let mut st = self.lock();
        let Some(item) = st.items.get_mut(&id).filter(|i| i.kind == SourceKind::Torrent) else {
            bail!("only a torrent has trackers");
        };
        let before = item.torrent.clone();
        let options = &mut item.torrent;
        for tracker in remove {
            options.add_trackers.retain(|t| tracker_key(t) != tracker_key(&tracker));
            if !options.drop_trackers.iter().any(|t| tracker_key(t) == tracker_key(&tracker)) {
                options.drop_trackers.push(tracker);
            }
        }
        for tracker in add {
            options.drop_trackers.retain(|t| tracker_key(t) != tracker_key(&tracker));
            if !options.add_trackers.iter().any(|t| tracker_key(t) == tracker_key(&tracker)) {
                options.add_trackers.push(tracker);
            }
        }
        if *options == before {
            return Ok(());
        }
        let item = item.clone();
        self.persist(&item);
        self.restart_locked(&mut st, id);
        self.emit(ManagerEvent::Changed(id));
        Ok(())
    }

    /// Files downloads under a category, or under none. Their files stay where they are.
    pub fn set_category(&self, ids: &[i64], category: Option<i64>) -> Result<()> {
        let mut st = self.lock();
        if category.is_some_and(|c| !st.categories.iter().any(|k| k.id == c)) {
            bail!("that category does not exist");
        }
        for id in ids {
            let Some(item) = st.items.get_mut(id).filter(|i| i.category_id != category) else { continue };
            item.category_id = category;
            let item = item.clone();
            self.persist(&item);
            self.emit(ManagerEvent::Changed(*id));
        }
        Ok(())
    }

    /// Moves a download to another folder, renames it, or both. A torrent still under way
    /// goes there once it finishes; a finished download's files move now.
    pub async fn relocate(self: &Arc<Self>, id: i64, folder: Option<String>, name: Option<String>) -> Result<()> {
        let folder = folder.map(|f| f.trim().to_string()).filter(|f| !f.is_empty());
        let name = name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).map(|n| sanitize_name(&n));
        if folder.as_ref().is_some_and(|f| !Path::new(f).is_absolute()) {
            bail!("give the full folder path, such as D:\\Downloads");
        }
        let (from, to) = {
            let mut st = self.lock();
            if st.busy.contains(&id) {
                bail!("its files are still being moved; try again in a moment");
            }
            let running = st.running.contains_key(&id);
            let Some(item) = st.items.get_mut(&id) else { bail!("that download is no longer on the list") };
            let new_folder = folder.unwrap_or_else(|| item.folder.clone());
            let new_name = name.unwrap_or_else(|| item.name.clone());
            if new_folder == item.folder && new_name == item.name {
                return Ok(());
            }
            if running && saved_for_check(item) {
                bail!("Wait for the checksum check to finish before moving this file.");
            }
            if item.status != Status::Completed && !saved_for_check(item) {
                let torrent = item.kind == SourceKind::Torrent;
                if !torrent && (running || item.resume.is_some()) {
                    bail!("this can be moved or renamed once it has finished");
                }
                if new_name != item.name {
                    item.name = new_name.clone();
                    item.name_locked = true;
                    if torrent {
                        item.torrent.rename = Some(new_name);
                    }
                }
                item.folder = new_folder;
                let item = item.clone();
                self.persist(&item);
                if let Some(run) = st.running.get(&id) {
                    let _ = run.cmd.send(RunCmd::SetHome(PathBuf::from(&item.folder), item.torrent.rename.clone()));
                }
                self.emit(ManagerEvent::Changed(id));
                return Ok(());
            }
            let from = match &item.resume {
                Some(state) if !state.torrent_files.is_empty() => state.working_path.clone(),
                _ => Path::new(&item.folder).join(&item.name),
            };
            let to = Path::new(&new_folder).join(&new_name);
            st.busy.insert(id);
            (from, to)
        };
        self.emit(ManagerEvent::Changed(id));
        // On its own task, so a caller that gives up half way cannot leave it marked busy.
        let manager = self.clone();
        let work = self.rt.spawn(async move {
            let (source, target) = (from, to.clone());
            let moved = tokio::task::spawn_blocking(move || move_finished(&source, &target)).await;
            let moved = moved.unwrap_or_else(|e| Err(anyhow!("the move stopped: {e}")));
            let mut st = manager.lock();
            st.busy.remove(&id);
            if moved.is_ok()
                && let Some(item) = st.items.get_mut(&id)
            {
                item.folder = to.parent().unwrap_or(&to).to_string_lossy().into_owned();
                item.name = to.file_name().unwrap_or_default().to_string_lossy().into_owned();
                item.name_locked = true;
                if let Some(state) = item.resume.as_mut() {
                    state.file_name = item.name.clone();
                    state.working_path = to;
                }
                let item = item.clone();
                manager.persist(&item);
            }
            manager.emit(ManagerEvent::Changed(id));
            moved
        });
        work.await.context("the move stopped")?
    }

    /// A running torrent's seeds, peers, files and trackers, as last reported.
    pub fn torrent_detail(&self, id: i64) -> Option<sluice_engine::TorrentDetail> {
        self.lock().running.get(&id).and_then(|r| r.torrent.as_deref().cloned())
    }

    /// Which of a running torrent's files to download, by file number; remembered for the
    /// next start. An empty list means every file. False when it is not running.
    pub fn set_torrent_files(&self, id: i64, wanted: Vec<usize>) -> bool {
        self.lock().running.get(&id).is_some_and(|run| run.cmd.send(RunCmd::SetFiles(wanted)).is_ok())
    }

    /// Moves downloads to the end of a queue. Finished downloads are left alone.
    pub fn move_to_queue(self: &Arc<Self>, ids: &[i64], qid: i64) -> Result<()> {
        let mut st = self.lock();
        if !st.queues.iter().any(|q| q.id == qid) {
            bail!("that queue does not exist");
        }
        let mut touched_queues: HashSet<i64> = HashSet::new();
        for id in ids {
            let Some(item) = st.items.get(id).filter(|i| i.status != Status::Completed) else { continue };
            let previous = item.queue_id;
            if let Some(prev) = previous
                && let Some(queue) = st.queues.iter_mut().find(|q| q.id == prev)
            {
                queue.items.retain(|i| i != id);
                touched_queues.insert(prev);
            }
            if let Some(queue) = st.queues.iter_mut().find(|q| q.id == qid) {
                queue.items.retain(|i| i != id);
                queue.items.push(*id);
                touched_queues.insert(qid);
            }
            if let Some(item) = st.items.get_mut(id) {
                item.queue_id = Some(qid);
                let item = item.clone();
                self.persist(&item);
                self.emit(ManagerEvent::Changed(*id));
            }
        }
        for queue in st.queues.iter().filter(|q| touched_queues.contains(&q.id)) {
            self.persist_queue(queue);
        }
        self.pump(&mut st);
        drop(st);
        self.emit(ManagerEvent::QueuesChanged);
        Ok(())
    }

    pub fn categories(&self) -> Vec<Category> {
        self.lock().categories.clone()
    }

    /// A negative id creates a new category. Returns the saved id.
    pub fn save_category(&self, mut category: Category) -> Result<i64> {
        if category.id < 0 {
            category.id = self.store.next_category_id()?;
        }
        if category.name.trim().is_empty() {
            bail!("a category needs a name");
        }
        self.store.save_category(&category)?;
        let id = category.id;
        let mut st = self.lock();
        match st.categories.iter_mut().find(|c| c.id == id) {
            Some(slot) => *slot = category,
            None => st.categories.push(category),
        }
        st.categories.sort_by_key(|c| c.id);
        Ok(id)
    }

    pub fn delete_category(&self, id: i64) -> Result<()> {
        self.store.delete_category(id)?;
        let mut st = self.lock();
        st.categories.retain(|c| c.id != id);
        let mut touched = Vec::new();
        for item in st.items.values_mut().filter(|i| i.category_id == Some(id)) {
            item.category_id = None;
            touched.push(item.clone());
        }
        for item in &touched {
            self.persist(item);
            self.emit(ManagerEvent::Changed(item.id));
        }
        Ok(())
    }

}

/// Where a torrent's own file is kept, so a magnet link need not ask for it twice.
fn torrent_cache(data_dir: &Path, id: i64) -> PathBuf {
    data_dir.join("torrents").join(format!("{id}.torrent"))
}

/// One spelling per tracker, so a trailing slash or a capital does not hide a match.
fn tracker_key(text: &str) -> String {
    url::Url::parse(text.trim()).map(|u| u.to_string()).unwrap_or_else(|_| text.trim().to_string())
}

/// Moves a finished file or folder, never over something else and never into itself.
fn move_finished(from: &Path, to: &Path) -> Result<()> {
    let low = |p: &Path| PathBuf::from(p.to_string_lossy().replace('/', "\\").to_lowercase());
    let (source, target) = (low(from), low(to));
    if from == to {
        return Ok(());
    }
    if !from.exists() {
        bail!("its files are no longer at {}", from.display());
    }
    if source != target {
        if target.starts_with(&source) {
            bail!("it cannot be moved into its own folder");
        }
        if to.exists() {
            bail!("something called \"{}\" is already in that folder", to.file_name().unwrap_or_default().to_string_lossy());
        }
    }
    let moved = if source == target {
        // Only the capitals change, so there is nothing to copy across.
        std::fs::rename(from, to)
    } else {
        sluice_engine::move_to_final(from, to).inspect_err(|_| {
            // The original is only cleared after a full copy, so a half-made one can go.
            if from.exists() {
                let _ = if to.is_dir() { std::fs::remove_dir_all(to) } else { std::fs::remove_file(to) };
            }
        })
    };
    moved.with_context(|| format!("could not move it to {}", to.display()))
}

/// A transferred file can still be awaiting verification or have failed it.
/// Its path is never a partial file, even after restarting the manager.
fn saved_for_check(item: &DownloadItem) -> bool {
    // Older failures recorded zero bytes even when deletion was unsuccessful.
    item.status != Status::Completed && item.checksum.is_some() && item.date_finished.is_some()
}

fn record_file(item: &mut DownloadItem, done: &Completed) {
    item.torrent.rename = None;
    if item.kind == SourceKind::Torrent && item.checksum.is_some() {
        item.torrent.finished_once = true;
    }
    // A torrent keeps its file list, so deleting it later takes its files only.
    item.resume = item.resume.take().filter(|r| !r.torrent_files.is_empty()).map(|r| ResumeState {
        working_path: done.path.clone(),
        file_name: done.file_name.clone(),
        ..r
    });
    item.size = Some(done.size);
    item.downloaded = done.size;
    item.name = done.file_name.clone();
    if let Some(parent) = done.path.parent() {
        item.folder = parent.to_string_lossy().into_owned();
    }
    item.date_finished = Some(now_ms());
}

fn apply_state(item: &mut DownloadItem, state: ResumeState) {
    item.downloaded = state.downloaded();
    if state.total.is_some() {
        item.size = state.total;
    }
    item.resume = Some(state);
}

fn job_spec(item: &DownloadItem, s: &Settings, data_dir: &Path) -> JobSpec {
    let mut spec = JobSpec::new(&item.url, &item.folder);
    spec.kind = item.kind;
    spec.headers = item.headers.clone();
    spec.referrer = item.referrer.clone();
    spec.user_agent = item.user_agent.clone();
    spec.basic_auth = item.basic_auth.clone();
    spec.file_name = match &item.resume {
        Some(resume) if !resume.file_name.is_empty() => Some(resume.file_name.clone()),
        _ if item.name_locked => Some(item.name.clone()),
        _ => None,
    };
    spec.threads = item.threads.unwrap_or(s.thread_count).max(1);
    spec.mirrors = item.mirrors.clone();
    spec.link_wait_secs = s.wait_for_fresh_links.then(|| s.link_wait_secs).unwrap_or(0);
    spec.min_part_size = s.min_part_size;
    spec.dynamic_parts = s.dynamic_part_creation;
    spec.max_retries = s.max_retry_count;
    spec.speed_limit = item.speed_limit;
    spec.sparse = s.use_sparse_file_allocation;
    spec.temp_suffix = s.append_extension_to_incomplete_downloads.then(|| s.temp_suffix.clone());
    spec.apply_server_mtime = s.use_server_last_modified_time;
    spec.on_exists = if s.replace_same_name && !saved_for_check(item) { OnExists::Overwrite } else { OnExists::Number };
    if item.kind == SourceKind::Video {
        spec.video_format = item.video_format.clone();
        spec.audio_only = item.audio_only;
        spec.tools_dir = Some(crate::tools::tools_dir(data_dir));
    }
    if item.kind == SourceKind::Torrent {
        if s.torrent.incomplete_enabled && !s.torrent.incomplete_path.trim().is_empty() {
            spec.torrent_incomplete_dir = Some(PathBuf::from(s.torrent.incomplete_path.trim()));
        }
        spec.torrent_upload_limit = item.torrent.upload_limit;
        spec.torrent_add_trackers = item.torrent.add_trackers.clone();
        spec.torrent_drop_trackers = item.torrent.drop_trackers.clone();
        spec.torrent_final_name = item.torrent.rename.clone();
        spec.torrent_cache = Some(torrent_cache(data_dir, item.id));
        spec.torrent_seed_enabled = s.torrent.seed_enabled;
        spec.torrent_max_ratio = s.torrent.max_ratio;
        spec.torrent_max_seed_minutes = s.torrent.max_seed_minutes;
        spec.torrent_metadata_timeout_secs = s.torrent.metadata_timeout_secs;
    }
    spec
}

async fn run_job(
    manager: Arc<Manager>,
    id: i64,
    mut handle: JobHandle,
    mut commands: mpsc::UnboundedReceiver<RunCmd>,
) -> Option<ResumeState> {
    let mut last_save = Instant::now();
    let mut commands_open = true;
    loop {
        tokio::select! {
            event = handle.events.recv() => {
                match event {
                    Some(event) => {
                        if let Some(state) = manager.on_event(id, event, &mut last_save).await {
                            return state_of(&manager, id, state);
                        }
                    }
                    None => {
                        let mut st = manager.lock();
                        if st.running.contains_key(&id) {
                            manager.finish_locked(&mut st, id, |item| {
                                item.status = Status::Failed;
                                item.error = Some("the download stopped unexpectedly".into());
                            });
                        }
                        return None;
                    }
                }
            }
            command = commands.recv(), if commands_open => {
                match command {
                    Some(RunCmd::Pause) => handle.pause(),
                    Some(RunCmd::SetFiles(files)) => handle.set_files(files),
                    Some(RunCmd::SetSpeedLimit(rate)) => handle.set_speed_limit(rate),
                    Some(RunCmd::RefreshLink(url)) => handle.refresh_link(url),
                    Some(RunCmd::Reannounce) => handle.reannounce(),
                    Some(RunCmd::SetHome(folder, name)) => handle.set_home(folder, name),
                    None => commands_open = false,
                }
            }
        }
    }
}

fn state_of(_manager: &Arc<Manager>, _id: i64, state: Option<ResumeState>) -> Option<ResumeState> {
    state
}

impl Drop for Manager {
    fn drop(&mut self) {
        self.awake.set(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn at(h: u32, m: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 11, 23).unwrap().and_hms_opt(h, m, 0).unwrap()
    }

    async fn open() -> (tempfile::TempDir, Arc<Manager>) {
        let dir = tempfile::tempdir().unwrap();
        let manager = Manager::open(dir.path().to_path_buf()).unwrap();
        (dir, manager)
    }

    fn req(url: &str) -> AddRequest {
        AddRequest { url: url.into(), ..Default::default() }
    }

    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[tokio::test]
    async fn completion_rejects_invalid_checksums_before_admission_or_deduplication() {
        let (dir, m) = open().await;
        let request = |sum| AddRequest {
            checksum: sum,
            folder: Some(dir.path().to_string_lossy().into_owned()),
            queue_id: Some(MAIN_QUEUE_ID),
            ..req("https://example.invalid/a.bin")
        };
        let original = m.add(request(None)).unwrap();
        let mut events = m.subscribe();
        for bad in [" ".into(), "xyz".into(), format!("sha512:{ABC}"), format!("!{ABC}")] {
            let err = m.add(request(Some(bad))).unwrap_err();
            assert!(err.to_string().contains("Invalid checksum"));
        }
        assert_eq!(m.store.load_downloads().unwrap().len(), 1);
        assert_eq!(m.queues()[0].items, [original]);
        assert!(events.try_recv().is_err());
        let checked = m.add(request(Some(format!("SHA-256 = {ABC}")))).unwrap();
        assert_ne!(checked, original);
        assert_eq!(m.add(request(Some(ABC.into()))).unwrap(), checked);
    }

    fn running_fixture(m: &Manager, id: i64) {
        let (cmd, _rx) = mpsc::unbounded_channel();
        let mut st = m.lock();
        st.running.insert(id, Running { cmd, stopped: Arc::default(), speed: 1, connections: 1, torrent: None, join: None });
        st.items.get_mut(&id).unwrap().status = Status::Downloading;
        st.active_queues.insert(MAIN_QUEUE_ID);
        st.queues[0].power_action = PowerAction::Sleep;
        st.settings.temp_suffix.clear();
        st.settings.delete_partial_file_on_cancellation = true;
        st.settings.replace_same_name = true;
    }

    // Start at the engine boundary, without a listener or a live profile.
    // The engine may have numbered a name and changed the target folder.
    fn completion_fixture(dir: &Path, expected: &str) -> (Arc<Manager>, i64, Completed) {
        let m = Manager::open(dir.to_path_buf()).unwrap();
        let id = m.add(AddRequest {
            folder: Some(dir.to_string_lossy().into_owned()),
            queue_id: Some(MAIN_QUEUE_ID),
            checksum: checksum::parse(expected).is_ok().then(|| expected.to_string()),
            ..req("https://example.invalid/file.bin")
        }).unwrap();
        let path = dir.join("final").join("file_1.bin");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"abc").unwrap();
        let mut old = m.item(id).unwrap();
        // Simulate a saved request from before admission checks existed.
        old.checksum.get_or_insert_with(|| expected.into());
        old.resume = Some(ResumeState { working_path: path.clone(), ..Default::default() });
        m.store.update_download(&old).unwrap();
        drop(m);
        let m = Manager::open(dir.to_path_buf()).unwrap();
        running_fixture(&m, id);
        (m, id, Completed { path, file_name: "file_1.bin".into(), size: 3 })
    }

    async fn check_failed_completion(expected: &str, deny_read: bool, reason: &str) {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
        let dir = tempfile::tempdir().unwrap();
        let (m, id, done) = completion_fixture(dir.path(), expected);
        // Deny reads, but allow deletion so the old bug would still lose the file.
        let held = deny_read.then(|| std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_DELETE.0).open(&done.path).unwrap());
        let mut events = m.subscribe();
        assert!(matches!(m.on_event(id, Event::Completed(done.clone()), &mut Instant::now()).await, Some(None)));
        drop(held);
        assert_eq!(std::fs::read(&done.path).unwrap(), b"abc");
        assert!(!m.lock().running.contains_key(&id));
        let mut failed = 0;
        let mut notices = 0;
        while let Ok(event) = events.try_recv() {
            match event {
                ManagerEvent::Done { id: got, ok: false } if got == id => failed += 1,
                ManagerEvent::Notice(n) if n.kind == "failed" && n.id == id => {
                    assert_eq!(Path::new(&n.path), done.path.parent().unwrap());
                    assert!(n.text.contains(reason), "{}", n.text);
                    notices += 1;
                }
                ManagerEvent::Changed(_) => {}
                other => panic!("unexpected action on failed verification: {other:?}"),
            }
        }
        assert_eq!((failed, notices), (1, 1));
        let item = m.item(id).unwrap();
        assert_eq!(job_spec(&item, &m.settings(), dir.path()).on_exists, OnExists::Number);
        drop(m);
        let m = Manager::open(dir.path().to_path_buf()).unwrap();
        let item = m.item(id).unwrap();
        assert_eq!(item.status, Status::Failed);
        assert!(item.error.unwrap().contains(reason));
        assert_eq!(item.checksum.as_deref(), Some(expected));
        assert_eq!(item.downloaded, 3);
        assert_eq!(item.size, Some(3));
        assert!(item.date_finished.is_some() && item.resume.is_none());
        assert_eq!(Path::new(&item.folder).join(&item.name), done.path);
        assert_eq!(m.queues()[0].items, [id]);
        assert!(m.adopt_file(&done.path, None, None).is_err());
        m.lock().settings.temp_suffix.clear();
        m.remove(id, false).unwrap();
        tokio::task::yield_now().await;
        assert_eq!(std::fs::read(&done.path).unwrap(), b"abc");
    }

    #[tokio::test]
    async fn completion_keeps_file_and_history_on_malformed_saved_input() {
        check_failed_completion(&format!("MD5: {ABC}"), false, "Invalid checksum").await;
    }

    #[tokio::test]
    async fn completion_reopens_mislabelled_history_as_unverified() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.bin");
        std::fs::write(&path, b"abc").unwrap();
        let mut old = DownloadItem::new("https://example.invalid/old.bin", dir.path().to_string_lossy(), "old.bin");
        old.status = Status::Completed;
        old.size = Some(3);
        old.downloaded = 3;
        old.date_finished = Some(100);
        old.checksum = Some(format!("SHA-1: {ABC}"));
        let m = saved(dir.path(), &old);
        let id = m.list()[0].id;
        assert_eq!(m.get(id).unwrap().status, Status::Failed);
        assert!(!m.queue_item_locked(&mut m.lock(), id));
        assert!(m.lock().running.is_empty());
        let history = m.store.load_downloads().unwrap().pop().unwrap();
        assert_eq!(history.status, Status::Failed);
        assert_eq!(history.date_finished, old.date_finished);
        assert_eq!(history.downloaded, old.downloaded);
        assert!(history.error.unwrap().contains("Invalid checksum"));
        assert_eq!(std::fs::read(path).unwrap(), b"abc");
    }

    #[tokio::test]
    async fn completion_keeps_file_and_history_on_read_error() {
        check_failed_completion(ABC, true, "Could not read").await;
    }

    #[tokio::test]
    async fn completion_keeps_file_and_history_on_mismatch() {
        check_failed_completion(&"0".repeat(64), false, "checksum does not match").await;
    }

    #[tokio::test]
    async fn completion_only_publishes_success_after_a_match() {
        let dir = tempfile::tempdir().unwrap();
        let (m, id, done) = completion_fixture(dir.path(), &format!("SHA-256 = {}", ABC.to_uppercase()));
        let mut events = m.subscribe();
        m.on_event(id, Event::Completed(done.clone()), &mut Instant::now()).await;
        let mut success = false;
        loop {
            match tokio::time::timeout(Duration::from_secs(3), events.recv()).await.unwrap().unwrap() {
                ManagerEvent::Done { id: got, ok } => {
                    assert!(ok && got == id && !success);
                    success = true;
                }
                ManagerEvent::Notice(n) => {
                    assert!(success && n.id == id && n.kind == "done");
                    assert_eq!(Path::new(&n.path), done.path);
                    break;
                }
                _ => {}
            }
        }
        assert!(m.queues()[0].items.is_empty());
        let item = m.store.load_downloads().unwrap().pop().unwrap();
        assert_eq!(item.status, Status::Completed);
        assert!(item.error.is_none());
        assert_eq!(item.downloaded, 3);
        assert_eq!(std::fs::read(&done.path).unwrap(), b"abc");
    }

    #[test]
    fn completion_leaves_worker_and_manager_free_and_discards_stale_results() {
        // Occupy the sole blocking thread. A synchronous check on the sole
        // async thread would finish immediately instead of waiting its turn.
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().max_blocking_threads(1).build().unwrap();
        rt.block_on(async {
            for action in ["remove", "stop", "retry"] {
                let dir = tempfile::tempdir().unwrap();
                let (m, id, done) = completion_fixture(dir.path(), ABC);
                let (release, wait) = std_mpsc::channel();
                let (ready, started) = tokio::sync::oneshot::channel();
                let hold = rt.spawn_blocking(move || {
                    ready.send(()).unwrap();
                    wait.recv_timeout(Duration::from_secs(5)).unwrap();
                });
                started.await.unwrap();
                let mut events = m.subscribe();
                let pending = m.clone();
                let event = Event::Completed(done.clone());
                let job = rt.spawn(async move { pending.on_event(id, event, &mut Instant::now()).await });
                let changed = tokio::time::timeout(Duration::from_secs(2), events.recv()).await.unwrap().unwrap();
                assert!(matches!(changed, ManagerEvent::Changed(got) if got == id));
                assert!(!job.is_finished());
                assert!(m.state.try_lock().is_ok());
                assert_eq!(m.get(id).unwrap().status, Status::Downloading);
                assert_eq!(m.list()[0].speed, 0);
                if action == "remove" {
                    m.remove(id, false).unwrap();
                } else {
                    m.stop_all();
                    assert_eq!(m.get(id).unwrap().status, Status::Paused);
                    if action == "retry" {
                        running_fixture(&m, id);
                    }
                }
                release.send(()).unwrap();
                hold.await.unwrap();
                job.await.unwrap();
                while let Ok(event) = events.try_recv() {
                    assert!(!matches!(event, ManagerEvent::Done { .. } | ManagerEvent::Notice(_) | ManagerEvent::QueueFinished { .. }));
                }
                match action {
                    "remove" => assert!(m.item(id).is_none() && m.store.load_downloads().unwrap().is_empty()),
                    "stop" => assert_eq!(m.item(id).unwrap().status, Status::Paused),
                    _ => {
                        assert!(m.lock().running.contains_key(&id));
                        assert_eq!(m.item(id).unwrap().status, Status::Downloading);
                    }
                }
                assert_eq!(std::fs::read(&done.path).unwrap(), b"abc");
            }
        });
    }

    #[tokio::test]
    async fn kept_add_requests_outlast_the_event_channel() {
        let (_dir, m) = open().await;
        // Not asked for: nothing is kept, the event alone goes out.
        m.request_add(req("https://example.com/0.zip"));
        assert!(m.take_add_requests().is_empty());
        // Asked for, with nobody listening yet and more than the channel holds.
        m.keep_add_requests();
        for n in 1..=1500 {
            m.request_add(req(&format!("https://example.com/{n}.zip")));
        }
        let urls: Vec<String> = m.take_add_requests().into_iter().map(|r| r.url).collect();
        assert_eq!(urls.len(), 1500);
        assert_eq!(urls[0], "https://example.com/1.zip");
        assert_eq!(urls[1499], "https://example.com/1500.zip");
        assert!(m.take_add_requests().is_empty(), "each request is taken once");
        // A listener still gets the wake-up event with the request in it.
        let mut rx = m.subscribe();
        m.request_add(req("https://example.com/late.zip"));
        assert!(matches!(rx.try_recv(), Ok(ManagerEvent::AddRequested(r)) if r.url.ends_with("late.zip")));
        assert_eq!(m.take_add_requests().len(), 1);
    }

    #[tokio::test]
    async fn open_creates_defaults() {
        let (_dir, m) = open().await;
        assert_eq!(m.categories().len(), 6);
        assert_eq!(m.queues().len(), 1);
        assert_eq!(m.queues()[0].name, "Main");
        assert_eq!(m.queues()[0].max_concurrent, 2);
        assert_eq!(m.settings().api_key.len(), 32);
    }

    #[tokio::test]
    async fn add_uses_category_folder_and_name() {
        let (_dir, m) = open().await;
        let mut rx = m.subscribe();
        let id = m.add(req("https://example.com/files/Movie%20One.mkv?token=1")).unwrap();
        let view = m.get(id).unwrap();
        assert_eq!(view.name, "Movie One.mkv");
        assert!(view.folder.ends_with("Videos"), "{}", view.folder);
        assert_eq!(view.category_id, Some(2));
        assert_eq!(view.status, Status::Added);
        assert!(matches!(rx.try_recv(), Ok(ManagerEvent::Added(i)) if i == id));
    }

    #[tokio::test]
    async fn explicit_folder_and_name_win() {
        let (_dir, m) = open().await;
        let id = m
            .add(AddRequest { url: "https://example.com/a.zip".into(), folder: Some("D:\\Elsewhere".into()), name: Some("x:y.zip".into()), ..Default::default() })
            .unwrap();
        let view = m.get(id).unwrap();
        assert_eq!(view.folder, "D:\\Elsewhere");
        assert_eq!(view.name, "x_y.zip");
    }

    #[tokio::test]
    async fn duplicate_guard_returns_earlier_id() {
        let (_dir, m) = open().await;
        let a = m.add(req("https://example.com/a.zip")).unwrap();
        let b = m.add(req("https://example.com/a.zip")).unwrap();
        assert_eq!(a, b);
        let other_referrer = m.add(AddRequest { referrer: Some("https://example.com/page".into()), ..req("https://example.com/a.zip") }).unwrap();
        assert_ne!(a, other_referrer);
        assert_eq!(m.list().len(), 2);
    }

    #[tokio::test]
    async fn rejects_bad_links() {
        let (_dir, m) = open().await;
        assert!(m.add(req("not a link")).is_err());
        assert!(m.add(req("ftp://example.com/a")).is_err());
    }

    #[tokio::test]
    async fn queue_assignment_and_moves() {
        let (_dir, m) = open().await;
        let a = m.add(AddRequest { queue_id: Some(0), ..req("https://example.com/a.zip") }).unwrap();
        let b = m.add(req("https://example.com/b.zip")).unwrap();
        let qid = m.save_queue(Queue { id: -1, name: "Night".into(), ..Queue::main() }).unwrap();
        assert!(qid > 10);
        m.move_to_queue(&[a, b], qid).unwrap();
        assert_eq!(m.get(a).unwrap().queue_id, Some(qid));
        assert!(m.queues().iter().find(|q| q.id == 0).unwrap().items.is_empty());
        assert_eq!(m.queues().iter().find(|q| q.id == qid).unwrap().items, vec![a, b]);
        m.delete_queue(qid).unwrap();
        assert_eq!(m.get(b).unwrap().queue_id, None);
        assert!(m.delete_queue(0).is_err());
    }

    #[tokio::test]
    async fn downloading_items_come_back_paused() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = Store::open(&dir.path().join("sluice.db")).unwrap();
            let mut item = DownloadItem::new("https://example.com/a.zip", "D:\\Dl", "a.zip");
            item.status = Status::Downloading;
            store.insert_download(&item).unwrap();
        }
        let m = Manager::open(dir.path().to_path_buf()).unwrap();
        assert_eq!(m.list()[0].status, Status::Paused);
    }

    #[tokio::test]
    async fn uncategorised_items_get_a_category_on_open() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = Store::open(&dir.path().join("sluice.db")).unwrap();
            for name in ["setup.exe", "notes.xyz"] {
                let item = DownloadItem::new(format!("https://example.com/{name}"), "D:\\Dl", name);
                store.insert_download(&item).unwrap();
            }
        }
        let m = Manager::open(dir.path().to_path_buf()).unwrap();
        let by_name = |n: &str| m.list().into_iter().find(|v| v.name == n).unwrap().category_id;
        assert_eq!(by_name("setup.exe"), Some(1));
        assert_eq!(by_name("notes.xyz"), None);
        drop(m);
        let saved = Store::open(&dir.path().join("sluice.db")).unwrap().load_downloads().unwrap();
        assert!(saved.iter().any(|i| i.name == "setup.exe" && i.category_id == Some(1)));
    }

    #[tokio::test]
    async fn adopt_file_is_idempotent_and_remove_deletes() {
        let (dir, m) = open().await;
        let file = dir.path().join("report.pdf");
        std::fs::write(&file, b"12345").unwrap();
        let id = m.adopt_file(&file, Some("https://example.com/report.pdf".into()), None).unwrap();
        assert_eq!(m.adopt_file(&file, None, None).unwrap(), id);
        let view = m.get(id).unwrap();
        assert_eq!((view.status, view.size, view.downloaded), (Status::Completed, Some(5), 5));
        assert_eq!(view.category_id, Some(5));
        assert!(m.adopt_file(&dir.path().join("missing.bin"), None, None).is_err());
        m.remove(id, true).unwrap();
        assert!(m.get(id).is_none());
        for _ in 0..50 {
            if !file.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!file.exists());
    }

    /// A folder torrent on disk: two files of its own, plus `keep.txt` the owner put there.
    fn torrent_on_disk(dir: &Path) -> (DownloadItem, PathBuf) {
        let pack = dir.join("Pack");
        std::fs::create_dir_all(pack.join("sub")).unwrap();
        for file in ["a.bin", "sub/b.bin", "keep.txt"] {
            std::fs::write(pack.join(file), b"12345").unwrap();
        }
        let mut item = DownloadItem::new("magnet:?xt=urn:btih:00", dir.to_string_lossy(), "Pack");
        item.kind = SourceKind::Torrent;
        item.resume = Some(ResumeState {
            file_name: "Pack".into(),
            working_path: pack.clone(),
            total: Some(10),
            torrent_files: vec!["a.bin".into(), "sub/b.bin".into()],
            ..ResumeState::default()
        });
        (item, pack)
    }

    fn saved(dir: &Path, item: &DownloadItem) -> Arc<Manager> {
        Store::open(&dir.join("sluice.db")).unwrap().insert_download(item).unwrap();
        Manager::open(dir.to_path_buf()).unwrap()
    }

    async fn gone(path: &Path) -> bool {
        for _ in 0..50 {
            if !path.exists() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    #[tokio::test]
    async fn a_finished_torrent_moves_and_is_renamed_whole() {
        let dir = tempfile::tempdir().unwrap();
        let (mut item, pack) = torrent_on_disk(dir.path());
        item.status = Status::Completed;
        let m = saved(dir.path(), &item);
        let id = m.list()[0].id;
        assert!(m.list()[0].movable);
        let there = dir.path().join("there");
        let folder = Some(there.to_string_lossy().into_owned());

        assert!(m.relocate(id, Some("relative".into()), None).await.is_err());
        assert!(m.relocate(id, Some(pack.to_string_lossy().into_owned()), None).await.is_err(), "not into itself");
        std::fs::create_dir_all(there.join("Taken")).unwrap();
        assert!(m.relocate(id, folder.clone(), Some("Taken".into())).await.is_err(), "not over something else");
        assert!(pack.join("sub/b.bin").exists());

        m.relocate(id, folder, Some("New: name".into())).await.unwrap();
        let moved = there.join("New_ name");
        assert!(moved.join("sub/b.bin").exists() && !pack.exists());
        let item = m.item(id).unwrap();
        assert_eq!((item.name.as_str(), Path::new(&item.folder)), ("New_ name", there.as_path()));
        assert_eq!(item.resume.unwrap().working_path, moved);

        m.relocate(id, None, Some("new_ NAME".into())).await.unwrap();
        assert_eq!(m.item(id).unwrap().name, "new_ NAME");
        assert!(m.lock().busy.is_empty());

        // Deleting afterwards still finds them, and leaves the file that is not the torrent's.
        m.remove(id, true).unwrap();
        assert!(gone(&moved.join("a.bin")).await);
        assert!(moved.join("keep.txt").exists());
    }

    #[tokio::test]
    async fn an_unfinished_torrent_only_changes_where_it_will_go() {
        let dir = tempfile::tempdir().unwrap();
        let (mut item, pack) = torrent_on_disk(dir.path());
        item.status = Status::Paused;
        let m = saved(dir.path(), &item);
        let id = m.list()[0].id;
        m.relocate(id, Some("D:\\Else".into()), Some("Mine".into())).await.unwrap();
        assert!(pack.join("a.bin").exists());
        let item = m.item(id).unwrap();
        assert_eq!((item.folder.as_str(), item.name.as_str()), ("D:\\Else", "Mine"));
        let spec = job_spec(&item, &m.settings(), dir.path());
        assert_eq!(spec.torrent_final_name.as_deref(), Some("Mine"));
        assert_eq!(spec.dest_dir, Path::new("D:\\Else"));
    }

    #[tokio::test]
    async fn a_half_downloaded_web_file_stays_put() {
        let (dir, m) = open().await;
        let id = m.add(req("https://example.com/a.zip")).unwrap();
        m.relocate(id, None, Some("b.zip".into())).await.unwrap();
        assert_eq!(m.item(id).unwrap().name, "b.zip");
        m.lock().items.get_mut(&id).unwrap().resume = Some(ResumeState::default());
        assert!(!m.get(id).unwrap().movable);
        assert!(m.relocate(id, Some(dir.path().to_string_lossy().into_owned()), None).await.is_err());
    }

    #[tokio::test]
    async fn trackers_can_be_added_and_taken_off() {
        let (_dir, m) = open().await;
        let mut s = m.settings();
        s.torrent.extra_trackers = "udp://extra:1/announce, junk".into();
        m.update_settings(s).unwrap();
        let link = "magnet:?xt=urn:btih:c12fe1c06bba254a9dc9f519b335aa7c1367a88a&dn=x&tr=http%3A%2F%2FOne%2Fa&tr=udp%3A%2F%2Ftwo%3A2";
        let id = m.add(req(link)).unwrap();
        assert_eq!(m.trackers(id), ["http://One/a", "udp://two:2", "udp://extra:1/announce"]);
        assert!(m.edit_trackers(id, &["not one".into()], &[]).is_err());
        m.edit_trackers(id, &["https://three/x".into()], &["http://one/a".into(), "udp://extra:1/announce".into()]).unwrap();
        assert_eq!(m.trackers(id), ["udp://two:2", "https://three/x"]);
        m.edit_trackers(id, &["http://one/a".into()], &[]).unwrap();
        assert_eq!(m.trackers(id).len(), 3);
        let web = m.add(req("https://example.com/a.zip")).unwrap();
        assert!(m.edit_trackers(web, &["https://three/x".into()], &[]).is_err());
        assert!(m.recheck(web).is_err());
    }

    #[tokio::test]
    async fn checking_a_finished_torrent_again_never_wipes_it() {
        let dir = tempfile::tempdir().unwrap();
        let (mut item, pack) = torrent_on_disk(dir.path());
        item.status = Status::Completed;
        let m = saved(dir.path(), &item);
        let mut s = m.settings();
        s.delete_partial_file_on_cancellation = true;
        m.update_settings(s).unwrap();
        let id = m.list()[0].id;
        m.recheck(id).unwrap();
        let item = m.item(id).unwrap();
        assert!(item.status.is_running() || item.status == Status::Queued, "{:?}", item.status);
        assert!(item.torrent.finished_once);
        assert_eq!(item.torrent.rename.as_deref(), Some("Pack"));
        m.remove(id, false).unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(pack.join("a.bin").exists());
    }

    #[tokio::test]
    async fn a_stop_made_to_restart_goes_back_in_line_unless_the_person_pauses() {
        let dir = tempfile::tempdir().unwrap();
        let (item, _) = torrent_on_disk(dir.path());
        let m = saved(dir.path(), &item);
        let id = m.list()[0].id;
        let mut s = m.settings();
        s.max_concurrent_downloads = 1;
        m.update_settings(s).unwrap();
        // Something else holds the only slot, so nothing really starts.
        let run = || {
            let (cmd, rx) = mpsc::unbounded_channel();
            (Running { cmd, stopped: Arc::default(), speed: 0, connections: 0, torrent: None, join: None }, rx)
        };
        let (other, _other_rx) = run();
        m.lock().running.insert(-1, other);
        for by_hand in [false, true] {
            let (fake, mut rx) = run();
            {
                let mut st = m.lock();
                st.running.insert(id, fake);
                st.items.get_mut(&id).unwrap().status = Status::Downloading;
            }
            m.set_limits(id, 1000, if by_hand { 1 } else { 2 });
            assert!(matches!(rx.try_recv(), Ok(RunCmd::Pause)));
            if by_hand {
                m.pause(id);
            }
            m.on_event(id, Event::Paused(ResumeState::default()), &mut Instant::now()).await;
            let want = if by_hand { Status::Paused } else { Status::Queued };
            assert_eq!(m.item(id).unwrap().status, want);
            m.pause(id);
        }
    }

    #[tokio::test]
    async fn a_category_is_only_a_label() {
        let (_dir, m) = open().await;
        let id = m.add(req("https://example.com/a.zip")).unwrap();
        let folder = m.item(id).unwrap().folder;
        let other = m.categories().last().unwrap().id;
        m.set_category(&[id], Some(other)).unwrap();
        assert_eq!((m.item(id).unwrap().category_id, m.item(id).unwrap().folder), (Some(other), folder));
        assert!(m.set_category(&[id], Some(9999)).is_err());
    }

    #[tokio::test]
    async fn removing_a_finished_torrent_takes_only_its_own_files() {
        for delete in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (mut item, pack) = torrent_on_disk(dir.path());
            item.status = Status::Completed;
            let m = saved(dir.path(), &item);
            m.remove(m.list()[0].id, delete).unwrap();
            if delete {
                assert!(gone(&pack.join("sub")).await);
                assert!(!pack.join("a.bin").exists());
            } else {
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert!(pack.join("a.bin").exists() && pack.join("sub/b.bin").exists());
            }
            assert!(pack.join("keep.txt").exists(), "someone else's file was deleted");
        }
    }

    #[tokio::test]
    async fn removing_an_unfinished_torrent_keeps_one_that_has_everything() {
        for (have, stays) in [(4, false), (10, true)] {
            let dir = tempfile::tempdir().unwrap();
            let (mut item, pack) = torrent_on_disk(dir.path());
            item.status = Status::Paused;
            item.resume.as_mut().unwrap().parts = vec![sluice_engine::Part { from: 0, to: 9, current: have }];
            let m = saved(dir.path(), &item);
            let mut s = m.settings();
            s.delete_partial_file_on_cancellation = true;
            m.update_settings(s).unwrap();
            m.remove(m.list()[0].id, false).unwrap();
            if stays {
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert!(pack.join("a.bin").exists(), "a seeding torrent lost its files");
            } else {
                assert!(gone(&pack.join("a.bin")).await);
            }
            assert!(pack.join("keep.txt").exists());
        }
    }

    #[tokio::test]
    async fn a_torrent_leaves_the_list_once_its_sharing_limit_is_met() {
        for leaves in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (mut item, pack) = torrent_on_disk(dir.path());
            let state = item.resume.take().unwrap();
            item.status = Status::Paused;
            let m = saved(dir.path(), &item);
            let mut s = m.settings();
            s.torrent.seed_enabled = true;
            s.torrent.max_ratio = 1.0;
            s.torrent.remove_on_limit = leaves;
            m.update_settings(s).unwrap();
            let id = m.list()[0].id;
            let mut last = Instant::now();
            m.on_event(id, Event::Placed(state), &mut last).await;
            let done = sluice_engine::Completed { path: pack.clone(), file_name: "Pack".into(), size: 10 };
            m.on_event(id, Event::Completed(done), &mut last).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(m.get(id).is_none(), leaves);
            assert!(pack.join("a.bin").exists());
            if !leaves {
                let kept = m.lock().items[&id].resume.clone().unwrap();
                assert_eq!(kept.torrent_files.len(), 2, "the file list is what makes a later delete safe");
            }
        }
    }

    #[tokio::test]
    async fn settings_update_persists_and_notifies() {
        let (dir, m) = open().await;
        let mut rx = m.subscribe();
        let mut s = m.settings();
        s.thread_count = 3;
        m.update_settings(s.clone()).unwrap();
        assert!(matches!(rx.try_recv(), Ok(ManagerEvent::SettingsChanged)));
        assert_eq!(Settings::load(&dir.path().join("settings.json")).unwrap().thread_count, 3);
        s.thread_count = 0;
        assert!(m.update_settings(s).is_err());
    }

    #[test]
    fn schedule_window() {
        let mut queue = Queue::main();
        queue.schedule.enabled_start = true;
        queue.schedule.enabled_end = true;
        queue.schedule.start = Some("02:30".into());
        queue.schedule.end = Some("07:30".into());
        let queues = [queue.clone()];
        assert_eq!(schedule_actions(&queues, at(2, 29), at(2, 30)), vec![(0, ScheduleAction::Start)]);
        assert!(schedule_actions(&queues, at(2, 30), at(2, 31)).is_empty());
        assert_eq!(schedule_actions(&queues, at(7, 0), at(8, 0)), vec![(0, ScheduleAction::Stop)]);
        queue.schedule.days = vec![Weekday::Friday];
        assert!(schedule_actions(&[queue], at(2, 29), at(2, 30)).is_empty());
    }

    #[test]
    fn archive_and_scan_types() {
        assert!(is_archive("a.zip") && is_archive("B.RAR") && is_archive("c.7z") && is_archive("d.tar.gz"));
        assert!(!is_archive("log.gz") && !is_archive("movie.mkv"));
        assert!(wants_scan("setup.exe") && wants_scan("x.zip") && !wants_scan("song.flac"));
    }

    #[test]
    fn unpack_folder_is_unique() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(unpack_folder(&dir.path().join("pack.tar.gz")), dir.path().join("pack"));
        std::fs::create_dir(dir.path().join("pack")).unwrap();
        assert_eq!(unpack_folder(&dir.path().join("pack.zip")), dir.path().join("pack (2)"));
        assert_eq!(unpack_folder(&dir.path().join(".zip")), dir.path().join(".zip"));
    }

    #[test]
    fn unpacks_with_windows_tar() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("inside.txt"), b"hi").unwrap();
        let archive = dir.path().join("box.zip");
        let made = hidden(r"C:\Windows\System32\tar.exe")
            .args(["-a", "-cf"])
            .arg(&archive)
            .arg("-C")
            .arg(dir.path())
            .arg("inside.txt")
            .status()
            .unwrap();
        assert!(made.success());
        let dest = unpack(&archive).unwrap();
        assert_eq!(dest, dir.path().join("box"));
        assert_eq!(std::fs::read(dest.join("inside.txt")).unwrap(), b"hi");
        std::fs::write(dir.path().join("broken.zip"), b"not a zip").unwrap();
        assert!(unpack(&dir.path().join("broken.zip")).is_err());
        assert!(!dir.path().join("broken").exists());
    }

    #[tokio::test]
    async fn already_downloaded_link_is_skipped() {
        let (dir, m) = open().await;
        let file = dir.path().join("tool.zip");
        std::fs::write(&file, b"1").unwrap();
        let first = m.adopt_file(&file, Some("https://example.com/tool.zip".into()), None).unwrap();
        let mut rx = m.subscribe();
        assert_eq!(m.add(req("https://example.com/tool.zip")).unwrap(), first);
        assert!(matches!(rx.try_recv(), Ok(ManagerEvent::Notice(n)) if n.kind == "already" && n.id == first));
        let again = m.add(AddRequest { again: true, ..req("https://example.com/tool.zip") }).unwrap();
        assert_ne!(again, first);
        std::fs::remove_file(&file).unwrap();
        assert_ne!(m.add(AddRequest { referrer: Some("https://example.com/".into()), ..req("https://example.com/tool.zip") }).unwrap(), first);
    }

    #[tokio::test]
    async fn old_finished_entries_leave_the_list_but_files_stay() {
        let (dir, m) = open().await;
        let file = dir.path().join("old.pdf");
        std::fs::write(&file, b"1").unwrap();
        let id = m.adopt_file(&file, None, None).unwrap();
        assert_eq!(m.clear_old_finished(now_ms(), true), 0);
        assert_eq!(m.clear_old_finished(now_ms() + 31 * DAY_MS, false), 0, "runs at most once an hour");
        assert_eq!(m.clear_old_finished(now_ms() + 31 * DAY_MS, true), 1);
        assert!(m.get(id).is_none());
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(file.exists());
    }

    #[test]
    fn replace_setting_picks_overwrite() {
        let item = DownloadItem::new("https://e.com/a.zip", "D:\\Dl", "a.zip");
        assert_eq!(job_spec(&item, &Settings::default(), Path::new(".")).on_exists, OnExists::Number);
        let s = Settings { replace_same_name: true, ..Settings::default() };
        assert_eq!(job_spec(&item, &s, Path::new(".")).on_exists, OnExists::Overwrite);
    }

    #[test]
    fn free_space_reads_a_missing_folder() {
        assert!(free_bytes(r"C:\definitely\not\here\sluice").is_some_and(|f| f > 0));
        assert_eq!(human_size(3 * 1024 * MB / 2), "1.5 GB");
        assert_eq!(human_size(5 * MB), "5 MB");
    }

    #[test]
    fn debug_hides_headers() {
        let r = AddRequest { headers: vec![("Cookie".into(), "secret-cookie".into())], ..req("https://e.com/a") };
        assert!(!format!("{r:?}").contains("secret-cookie"));
    }

    /// Needs the real engine bodies from sluice-engine.
    #[tokio::test]
    #[ignore = "needs a working sluice-engine"]
    async fn downloads_from_a_local_server() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let body = vec![7u8; 10_000];
                let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(&body);
            }
        });
        let (dir, m) = open().await;
        let id = m
            .add(AddRequest {
                url: format!("http://127.0.0.1:{port}/data.bin"),
                folder: Some(dir.path().join("out").to_string_lossy().into_owned()),
                start: true,
                ..Default::default()
            })
            .unwrap();
        for _ in 0..100 {
            if m.get(id).unwrap().status == Status::Completed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(m.get(id).unwrap().status, Status::Completed);
    }
}
