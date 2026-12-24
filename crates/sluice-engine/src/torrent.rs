//! Torrent downloads through one shared librqbit Session. Supports magnet links,
//! http(s) .torrent URLs, and local .torrent files, with incomplete folder moving,
//! configurable seeding limits, global/per-torrent rate limits, and live peer counts.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use librqbit::limits::LimitsConfig;
use librqbit::api::TorrentIdOrHash;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ByteBufOwned, ListenerOptions, Session, SessionOptions,
    ValidatedTorrentMetaV1Info,
};
use tokio::sync::mpsc;
use tokio::time::{MissedTickBehavior, interval};

use crate::{Control, EngineError, Event, JobSpec, OnExists, ProbeInfo, ResumeState, Validator, names};

fn to_nz_u32(bps: u64) -> Option<NonZeroU32> {
    let clamped = bps.min(u32::MAX as u64) as u32;
    NonZeroU32::new(clamped)
}

/// The one torrent client every torrent shares, and the port it was opened on.
pub(crate) struct SharedSession {
    session: Arc<Session>,
    port: u16,
}

async fn open_session(inner: &crate::EngineInner, fallback_dir: &Path, port: u16) -> Result<Arc<Session>, String> {
    let mut opts = SessionOptions::default();
    if port > 0 {
        opts.listen = Some(ListenerOptions {
            listen_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port),
            ..ListenerOptions::default()
        });
    }
    // The DHT shares the torrent port, as it does in a classic client. With an automatic
    // port (0) it binds a free one, so several engines in one program never collide.
    if let Some(dht) = opts.dht.as_mut() {
        dht.port = Some(port);
    }
    opts.ratelimits = session_limits(inner);
    opts.fastresume = true;
    Session::new_with_opts(fallback_dir.to_path_buf(), opts).await.map_err(|e| format!("{e:#}"))
}

fn session_limits(inner: &crate::EngineInner) -> LimitsConfig {
    LimitsConfig {
        upload_bps: to_nz_u32(inner.cfg.torrent_upload_limit_bps),
        download_bps: to_nz_u32(inner.cfg.torrent_download_limit_bps),
    }
}

async fn shared_session(inner: &crate::EngineInner, fallback_dir: &Path) -> Result<Arc<Session>, String> {
    let port = inner.cfg.torrent_listen_port;
    let mut guard = inner.torrent_session.lock().await;
    if let Some(shared) = guard.as_ref() {
        // A new port needs a new client, which waits until no torrent uses the old one.
        let busy = shared.session.with_torrents(|t| t.next().is_some());
        if shared.port == port || busy {
            let limits = session_limits(inner);
            shared.session.ratelimits.set_upload_bps(limits.upload_bps);
            shared.session.ratelimits.set_download_bps(limits.download_bps);
            return Ok(shared.session.clone());
        }
        shared.session.stop().await;
        *guard = None;
    }
    let session = match open_session(inner, fallback_dir, port).await {
        Ok(session) => session,
        // Another program holding the port must not stop downloads: only other people
        // reaching in to us needs it.
        Err(e) if port > 0 => {
            tracing::warn!("torrent port {port} could not be opened, carrying on without it: {e}");
            open_session(inner, fallback_dir, 0).await.map_err(|e| format!("the torrent client could not start: {e}"))?
        }
        Err(e) => return Err(format!("the torrent client could not start: {e}")),
    };
    *guard = Some(SharedSession { session: session.clone(), port });
    Ok(session)
}

/// Puts changed speed limits on the running torrent client straight away.
pub(crate) async fn apply_limits(inner: &crate::EngineInner) {
    if let Some(shared) = inner.torrent_session.lock().await.as_ref() {
        let limits = session_limits(inner);
        shared.session.ratelimits.set_upload_bps(limits.upload_bps);
        shared.session.ratelimits.set_download_bps(limits.download_bps);
    }
}

fn is_local_torrent_path(url: &str) -> bool {
    let t = url.trim();
    if t.starts_with("magnet:") || t.starts_with("http://") || t.starts_with("https://") {
        return false;
    }
    Path::new(t).is_file()
}

/// Moves a file or folder, over to another drive if need be. The caller makes sure `to` is
/// free and not inside `from`.
pub fn move_to_final(from: &Path, to: &Path) -> std::io::Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // The client can take a moment to let go of its files, and a scanner may hold them.
    for _ in 0..10 {
        if std::fs::rename(from, to).is_ok() {
            return Ok(());
        }
        let other_drive = from.components().next() != to.components().next();
        if other_drive || !from.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    // Another drive, or still held: copy, and only then clear the original.
    if from.is_dir() {
        copy_dir_all(from, to)?;
        let _ = std::fs::remove_dir_all(from);
    } else {
        std::fs::copy(from, to)?;
        let _ = std::fs::remove_file(from);
    }
    Ok(())
}

fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Where a torrent lives on disk. `own` is the one file or folder that belongs to it,
/// never the download folder it sits in.
#[derive(Clone, Debug, PartialEq)]
struct Place {
    own: PathBuf,
    output: PathBuf,
    /// The torrent's files relative to `own`. One empty path: `own` is the file itself.
    files: Vec<PathBuf>,
}

/// What the torrent holds, from its file list.
struct Contents {
    name: String,
    files: Vec<PathBuf>,
    multi: bool,
}

impl Contents {
    fn read(info: &ValidatedTorrentMetaV1Info<ByteBufOwned>, fallback: &str) -> Result<Self, String> {
        let multi = info.iter_file_details().count() > 1;
        let files: Vec<PathBuf> =
            info.iter_file_details().filter(|f| !f.attrs().padding).map(|f| f.filename.to_pathbuf()).collect();
        if files.iter().any(|f| !is_plain_relative(f)) {
            return Err("that torrent has a file name Windows cannot use".into());
        }
        let name = if multi {
            let name = info.name().map(|n| n.into_owned()).unwrap_or_else(|| fallback.to_string());
            crate::sanitize_file_name(&name)
        } else {
            files.first().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()
        };
        if name.is_empty() {
            return Err("that torrent holds no files".into());
        }
        Ok(Self { name, files, multi })
    }

    /// Carry on where an earlier run left off, if the saved state really is this torrent's.
    fn resumed(&self, resume: &ResumeState) -> Option<Place> {
        let own = &resume.working_path;
        if !own.is_absolute() || own.file_name()?.to_string_lossy() != resume.file_name.as_str() {
            return None;
        }
        if resume.torrent_files == self.files {
            return Some(Place { own: own.clone(), output: own.clone(), files: self.files.clone() });
        }
        if self.multi || resume.torrent_files != [PathBuf::new()] {
            return None;
        }
        let mut own = own.clone();
        if resume.file_name != self.name {
            // Renamed since it finished. The client only knows the torrent's own name, so the
            // file goes back to it for now; it is renamed again at the end.
            let original = own.with_file_name(&self.name);
            if original.exists() || !own.is_file() || std::fs::rename(&own, &original).is_err() {
                return None;
            }
            own = original;
        }
        Some(Place { output: own.parent().unwrap_or(&own).to_path_buf(), own, files: vec![PathBuf::new()] })
    }

    /// A place for a torrent not seen before. Something else already using the name is
    /// left alone: this torrent goes in a numbered folder instead.
    fn fresh(&self, work_dir: &Path, dest_dir: &Path, on_exists: OnExists) -> Result<Place, EngineError> {
        let taken = |name: &str| work_dir.join(name).exists() || dest_dir.join(name).exists();
        if taken(&self.name) && on_exists != OnExists::Overwrite {
            if on_exists == OnExists::Fail {
                return Err(EngineError::Exists);
            }
            let base = if self.multi {
                self.name.clone()
            } else {
                Path::new(&self.name).file_stem().unwrap_or_default().to_string_lossy().into_owned()
            };
            let own = work_dir.join(free_name(&base, taken));
            return Ok(Place { output: own.clone(), own, files: self.files.clone() });
        }
        let own = work_dir.join(&self.name);
        Ok(if self.multi {
            Place { output: own.clone(), own, files: self.files.clone() }
        } else {
            Place { own, output: work_dir.to_path_buf(), files: vec![PathBuf::new()] }
        })
    }
}

fn free_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    (1..).map(|n| names::numbered(name, n)).find(|n| !taken(n)).unwrap_or_else(|| name.to_string())
}

fn is_plain_relative(path: &Path) -> bool {
    path.components().next().is_some() && path.components().all(|c| matches!(c, Component::Normal(_)))
}

/// Deletes the files a torrent wrote, then the folders that leaves empty. Anything else
/// in those folders stays, so this never takes a file the torrent did not bring.
pub fn delete_torrent_files(state: &ResumeState) {
    let own = &state.working_path;
    let named = own.file_name().is_some_and(|n| n.to_string_lossy() == state.file_name.as_str());
    if !own.is_absolute() || !named {
        return;
    }
    let mut folders = std::collections::BTreeSet::new();
    for file in &state.torrent_files {
        if file.as_os_str().is_empty() {
            let _ = std::fs::remove_file(own);
            continue;
        }
        if !is_plain_relative(file) {
            continue;
        }
        let _ = std::fs::remove_file(own.join(file));
        let mut parent = file.parent();
        while let Some(folder) = parent {
            folders.insert(if folder.as_os_str().is_empty() { own.clone() } else { own.join(folder) });
            parent = folder.parent();
        }
    }
    // Deepest first; a folder that still holds something refuses to go.
    for folder in folders.iter().rev() {
        let _ = std::fs::remove_dir(folder);
    }
}

pub(crate) async fn run(
    inner: Arc<crate::EngineInner>,
    spec: JobSpec,
    resume: Option<ResumeState>,
    events: mpsc::UnboundedSender<Event>,
    mut ctrl: mpsc::UnboundedReceiver<Control>,
) {
    let before = || {
        resume.clone().unwrap_or_else(|| ResumeState {
            file_name: spec.file_name.clone().unwrap_or_default(),
            ..ResumeState::default()
        })
    };
    let fail_early = |error: EngineError| {
        let _ = events.send(Event::Failed { error, state: before() });
    };

    // Where it ends up can change at any point before it finishes, even while its file list
    // is still on the way. A Mutex, not a RefCell: the future is spawned and must stay Send.
    let home = std::sync::Mutex::new((spec.dest_dir.clone(), spec.torrent_final_name.clone()));
    let current_home = || home.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let set_home = |dir: PathBuf, name: Option<String>| *home.lock().unwrap_or_else(|e| e.into_inner()) = (dir, name);

    let work_dir: PathBuf = spec
        .torrent_incomplete_dir
        .clone()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| spec.dest_dir.clone());
    if let Err(e) = std::fs::create_dir_all(&work_dir) {
        return fail_early(EngineError::Disk(format!("could not create folder: {e}")));
    }

    let session = match shared_session(&inner, &work_dir).await {
        Ok(s) => s,
        Err(msg) => return fail_early(EngineError::Other(msg)),
    };

    let cached = spec.torrent_cache.as_ref().and_then(|p| std::fs::read(p).ok()).filter(|b| looks_like_torrent(b));
    let add_source = if let Some(bytes) = cached {
        AddTorrent::from_bytes(bytes)
    } else if is_local_torrent_path(&spec.url) {
        match AddTorrent::from_local_filename(spec.url.trim()) {
            Ok(src) => src,
            Err(e) => return fail_early(EngineError::Other(format!("could not read that torrent file: {e}"))),
        }
    } else {
        AddTorrent::from_url(spec.url.as_str())
    };

    // The file list first: where the torrent goes depends on what is in it.
    let listing = {
        let opts = AddTorrentOptions { list_only: true, ..AddTorrentOptions::default() };
        let listing = session.add_torrent(add_source, Some(opts));
        tokio::pin!(listing);
        let wait = Duration::from_secs(spec.torrent_metadata_timeout_secs.max(15));
        let mut deadline = Box::pin(tokio::time::sleep(wait));
        let mut warned = false;
        loop {
            tokio::select! {
                answer = &mut listing => match answer {
                    Ok(AddTorrentResponse::ListOnly(list)) => break list,
                    Ok(_) => return fail_early(EngineError::Other("that torrent is already running".into())),
                    Err(e) => return fail_early(EngineError::Other(format!("the torrent could not be added: {e:#}"))),
                },
                msg = ctrl.recv() => match msg {
                    None | Some(Control::Pause) => {
                        let _ = events.send(Event::Paused(before()));
                        return;
                    }
                    Some(Control::SetHome(dir, name)) => set_home(dir, name),
                    Some(_) => {}
                },
                _ = &mut deadline => {
                    if warned {
                        return fail_early(EngineError::Other(format!(
                            "no one told us what files this torrent holds within {} seconds",
                            wait.as_secs() * 2
                        )));
                    }
                    warned = true;
                    deadline = Box::pin(tokio::time::sleep(wait));
                    let _ = events.send(Event::Retrying {
                        attempt: 1,
                        error: EngineError::Other("still waiting for the torrent's file list".into()),
                    });
                }
            }
        }
    };

    if let Some(cache) = spec.torrent_cache.as_ref().filter(|p| !p.is_file()) {
        if let Err(e) = keep_copy(cache, &listing.torrent_bytes) {
            tracing::warn!("could not keep a copy of the torrent file: {e}");
        }
    }

    let fallback = crate::magnet_display_name(&spec.url)
        .or_else(|| crate::file_name_from_url(&spec.url))
        .unwrap_or_else(|| "torrent download".into());
    let contents = match Contents::read(&listing.info, &fallback) {
        Ok(c) => c,
        Err(msg) => return fail_early(EngineError::Other(msg)),
    };
    let carried_on = resume.as_ref().and_then(|r| contents.resumed(r));
    let overwrite = carried_on.is_some() || spec.on_exists == OnExists::Overwrite;
    let place = match carried_on {
        Some(place) => place,
        None => match contents.fresh(&work_dir, &spec.dest_dir, spec.on_exists) {
            Ok(place) => place,
            Err(e) => return fail_early(e),
        },
    };
    let name = place.own.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let total_bytes: u64 = listing.info.iter_file_lengths().sum();
    let real_files: Vec<usize> =
        listing.info.iter_file_details().enumerate().filter(|(_, f)| !f.attrs().padding).map(|(i, _)| i).collect();
    // Files skipped in an earlier run stay skipped, unless that would leave nothing.
    // A Mutex, not a RefCell: the future is spawned and must stay Send.
    let skipped = std::sync::Mutex::new(
        resume
            .as_ref()
            .map(|r| r.torrent_skip.iter().copied().filter(|i| real_files.contains(i)).collect::<Vec<_>>())
            .filter(|skip| skip.len() < real_files.len())
            .unwrap_or_default(),
    );
    let current_skip = || skipped.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let only_files = if current_skip().is_empty() {
        listing.only_files.clone()
    } else {
        let skip = current_skip();
        Some(real_files.iter().copied().filter(|i| !skip.contains(i)).collect())
    };

    let state_at = |downloaded: u64| ResumeState {
        file_name: name.clone(),
        working_path: place.own.clone(),
        total: (total_bytes > 0).then_some(total_bytes),
        resumable: true,
        // The client checks the files itself; this only keeps the bar where it was.
        parts: if total_bytes > 0 {
            vec![crate::Part { from: 0, to: total_bytes - 1, current: downloaded.min(total_bytes) }]
        } else {
            Vec::new()
        },
        torrent_files: place.files.clone(),
        torrent_skip: current_skip(),
        ..ResumeState::default()
    };
    let fail = |error: EngineError, downloaded: u64| {
        let _ = events.send(Event::Failed { error, state: state_at(downloaded) });
    };

    let opts = AddTorrentOptions {
        output_folder: Some(place.output.to_string_lossy().into_owned()),
        overwrite,
        only_files,
        initial_peers: Some(listing.seen_peers.clone()),
        // The shared client already holds the overall limits.
        ratelimits: LimitsConfig {
            upload_bps: to_nz_u32(spec.torrent_upload_limit),
            download_bps: to_nz_u32(spec.speed_limit),
        },
        ..AddTorrentOptions::default()
    };
    let bytes = if spec.torrent_add_trackers.is_empty() && spec.torrent_drop_trackers.is_empty() {
        listing.torrent_bytes.clone()
    } else {
        with_trackers(&listing.torrent_bytes, &spec.torrent_drop_trackers, &spec.torrent_add_trackers)
            .map(Into::into)
            .unwrap_or_else(|| listing.torrent_bytes.clone())
    };
    let (id, handle) = match session.add_torrent(AddTorrent::from_bytes(bytes), Some(opts)).await {
        Ok(AddTorrentResponse::Added(id, handle)) => (TorrentIdOrHash::Id(id), handle),
        Ok(_) => return fail_early(EngineError::Other("that torrent is already running".into())),
        Err(e) => return fail_early(EngineError::Other(format!("the torrent could not be added: {e:#}"))),
    };
    let kept = resume.as_ref().map(|r| r.downloaded()).unwrap_or(0);
    let _ = events.send(Event::Placed(state_at(kept)));
    let _ = events.send(Event::Probed(ProbeInfo {
        final_url: spec.url.clone(),
        file_name: name.clone(),
        total: (total_bytes > 0).then_some(total_bytes),
        resumable: true,
        content_type: None,
        is_web_page: false,
        needs_auth: false,
        validator: Validator::default(),
    }));

    // Files kept from an earlier run are checked here, which can take minutes on a big one.
    loop {
        tokio::select! {
            ready = handle.wait_until_initialized() => match ready {
                Ok(()) => break,
                Err(e) => {
                    let _ = session.delete(id, false).await;
                    return fail(EngineError::Other(format!("the torrent never got started: {e:#}")), 0);
                }
            },
            msg = ctrl.recv() => match msg {
                None | Some(Control::Pause) => {
                    let _ = session.delete(id, false).await;
                    let _ = events.send(Event::Paused(state_at(kept)));
                    return;
                }
                Some(Control::SetHome(dir, name)) => set_home(dir, name),
                Some(_) => {}
            },
        }
    }

    let finish = async |size: u64| {
        // Out of the client first, so its open files do not block the move.
        let _ = session.delete(id, false).await;
        let (own, (dest, rename), on_exists) = (place.own.clone(), current_home(), spec.on_exists);
        let moved = tokio::task::spawn_blocking(move || move_home(&own, &dest, rename.as_deref(), on_exists)).await;
        let path = moved.unwrap_or_else(|_| place.own.clone());
        let file_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| name.clone());
        let _ = events.send(Event::Completed(crate::Completed { path, file_name, size }));
    };

    let about = About::read(&listing.torrent_bytes);
    let lengths = listing.info.lengths();
    let file_list: Vec<(usize, String, u64)> = listing
        .info
        .iter_file_details()
        .enumerate()
        .filter(|(_, f)| !f.attrs().padding)
        .map(|(i, f)| (i, f.filename.to_pathbuf().to_string_lossy().into_owned(), f.len))
        .collect();
    let base = crate::TorrentDetail {
        info_hash: listing.info_hash.as_string(),
        save_path: spec.dest_dir.clone(),
        total: total_bytes,
        pieces: lengths.total_pieces(),
        piece_size: lengths.default_piece_length(),
        comment: about.comment,
        created_by: about.created_by,
        created_on: about.created_on,
        web_seeds: about.web_seeds,
        ..crate::TorrentDetail::default()
    };
    let detail = |finished_at: Option<Instant>| {
        let stats = handle.stats();
        let mut d = base.clone();
        d.save_path = current_home().0;
        d.downloaded = stats.progress_bytes;
        d.uploaded = stats.uploaded_bytes;
        d.seeding = finished_at.is_some();
        d.seeding_secs = finished_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
        if let Some(live) = stats.live.as_ref() {
            let p = &live.snapshot.peer_stats;
            d.seeds = p.live_seeders;
            d.peers = p.live.saturating_sub(p.live_seeders);
            d.seen = p.seen;
            d.download_speed = (live.download_speed.mbps * 1048576.0) as u64;
            d.upload_speed = (live.upload_speed.mbps * 1048576.0) as u64;
        }
        let wanted = handle.only_files();
        d.files = file_list
            .iter()
            .map(|(i, path, size)| crate::TorrentFile {
                index: *i,
                path: path.clone(),
                size: *size,
                done: stats.file_progress.get(*i).copied().unwrap_or(0).min(*size),
                wanted: wanted.as_ref().is_none_or(|w| w.contains(i)),
            })
            .collect();
        let mut trackers: Vec<String> = handle.shared().trackers.iter().map(|u| u.to_string()).collect();
        trackers.sort();
        d.trackers = trackers;
        if let Some(live) = handle.live() {
            let mut peers: Vec<crate::TorrentPeer> = live
                .per_peer_stats_snapshot(Default::default())
                .peers
                .into_iter()
                .map(|(address, p)| crate::TorrentPeer {
                    address,
                    client: p.client_name.unwrap_or_default(),
                    connection: p.conn_kind.map(|k| k.to_string()).unwrap_or_default(),
                    downloaded: p.counters.fetched_bytes,
                    uploaded: p.counters.uploaded_bytes,
                })
                .collect();
            peers.sort_by(|a, b| b.downloaded.cmp(&a.downloaded).then(a.address.cmp(&b.address)));
            d.peer_list = peers;
        }
        d
    };

    let mut tick = interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut ticks = 0u64;
    let mut last_downloaded = handle.stats().progress_bytes;
    let mut last_speed = 0u64;
    let mut finished_at: Option<Instant> = None;

    loop {
        tokio::select! {
            _ = tick.tick() => {
                let stats = handle.stats();
                let live_peers = stats
                    .live
                    .as_ref()
                    .map(|l| l.snapshot.peer_stats.live as u32)
                    .unwrap_or(0);
                let speed = ((stats.progress_bytes.saturating_sub(last_downloaded)) as f64 / 0.5) as u64;
                last_speed = (last_speed * 2 + speed) / 3;
                last_downloaded = stats.progress_bytes;
                let _ = events.send(Event::Progress(crate::Progress {
                    downloaded: stats.progress_bytes,
                    total: (stats.total_bytes > 0).then_some(stats.total_bytes),
                    speed: last_speed,
                    active_connections: live_peers,
                    parts: state_at(stats.progress_bytes).parts,
                }));
                ticks += 1;
                if ticks % 2 == 1 {
                    let _ = events.send(Event::Torrent(Box::new(detail(finished_at))));
                }

                // If seeding is active after completion, check ratio and time limits.
                if let Some(done_instant) = finished_at {
                    let ratio_hit = spec.torrent_max_ratio > 0.0
                        && stats.total_bytes > 0
                        && (stats.uploaded_bytes as f64 / stats.total_bytes as f64) >= spec.torrent_max_ratio as f64;
                    let time_hit = spec.torrent_max_seed_minutes > 0
                        && done_instant.elapsed() >= Duration::from_secs(spec.torrent_max_seed_minutes as u64 * 60);
                    if ratio_hit || time_hit {
                        return finish(stats.total_bytes).await;
                    }
                }
            }
            msg = ctrl.recv() => match msg {
                None | Some(Control::Pause) => {
                    let downloaded = handle.stats().progress_bytes;
                    let _ = session.delete(id, false).await;
                    let _ = events.send(Event::Paused(state_at(downloaded)));
                    return;
                }
                Some(Control::SetFiles(files)) => {
                    let all: std::collections::HashSet<usize> = file_list.iter().map(|(i, ..)| *i).collect();
                    let mut pick: std::collections::HashSet<usize> = files.into_iter().filter(|i| all.contains(i)).collect();
                    if pick.is_empty() {
                        pick = all;
                    }
                    match session.update_only_files(&handle, &pick).await {
                        Ok(()) => {
                            *skipped.lock().unwrap_or_else(|e| e.into_inner()) =
                                file_list.iter().map(|(i, ..)| *i).filter(|i| !pick.contains(i)).collect();
                            let _ = events.send(Event::Placed(state_at(handle.stats().progress_bytes)));
                        }
                        Err(e) => tracing::warn!("could not change which torrent files download: {e:#}"),
                    }
                    let _ = events.send(Event::Torrent(Box::new(detail(finished_at))));
                }
                Some(Control::Reannounce) => {
                    // Starting it again opens fresh tracker and DHT lookups without a recheck.
                    if let Err(e) = session.pause(&handle).await {
                        tracing::warn!("could not ask the trackers again: {e:#}");
                    }
                    if let Err(e) = session.unpause(&handle).await {
                        tracing::warn!("could not ask the trackers again: {e:#}");
                    }
                }
                Some(Control::SetHome(dest, rename)) => {
                    *home.lock().unwrap_or_else(|e| e.into_inner()) = (dest, rename);
                    let _ = events.send(Event::Torrent(Box::new(detail(finished_at))));
                }
                // The client fixes a torrent's own limit when it is added, so the caller
                // pauses and starts it again to change one.
                Some(Control::SetSpeedLimit(_) | Control::SetThreads(_) | Control::RefreshLink(_)) => {}
            },
            completed = handle.wait_until_completed(), if finished_at.is_none() => {
                match completed {
                    Ok(_) => {
                        let should_seed = spec.torrent_seed_enabled
                            && (spec.torrent_max_ratio > 0.0 || spec.torrent_max_seed_minutes > 0);
                        if !should_seed {
                            return finish(handle.stats().total_bytes).await;
                        }
                        finished_at = Some(Instant::now());
                    }
                    Err(e) => {
                        let downloaded = handle.stats().progress_bytes;
                        let _ = session.delete(id, false).await;
                        return fail(EngineError::Other(format!("the torrent gave up: {e:#}")), downloaded);
                    }
                }
            }
        }
    }
}

/// The parts of a .torrent file outside its file list: who made it, when, and any web seeds.
#[derive(Default, Debug, PartialEq)]
struct About {
    comment: String,
    created_by: String,
    created_on: Option<i64>,
    web_seeds: Vec<String>,
}

impl About {
    fn read(bytes: &[u8]) -> About {
        let mut about = About::default();
        let mut pos = 0usize;
        if bytes.first() != Some(&b'd') {
            return about;
        }
        pos += 1;
        while pos < bytes.len() && bytes[pos] != b'e' {
            let Some(key) = ben_str(bytes, &mut pos) else { break };
            let start = pos;
            if ben_skip(bytes, &mut pos).is_none() {
                break;
            }
            let value = &bytes[start..pos];
            let text = |v: &[u8]| {
                let mut p = 0;
                ben_str(v, &mut p).map(|s| String::from_utf8_lossy(s).into_owned())
            };
            match key {
                b"comment" => about.comment = text(value).unwrap_or_default(),
                b"created by" => about.created_by = text(value).unwrap_or_default(),
                b"creation date" => {
                    about.created_on = std::str::from_utf8(value)
                        .ok()
                        .and_then(|v| v.strip_prefix('i')?.strip_suffix('e')?.parse().ok())
                }
                b"url-list" => {
                    if value.first() == Some(&b'l') {
                        let mut p = 1;
                        while p < value.len() && value[p] != b'e' {
                            match ben_str(value, &mut p) {
                                Some(s) => about.web_seeds.push(String::from_utf8_lossy(s).into_owned()),
                                None => break,
                            }
                        }
                    } else if let Some(one) = text(value).filter(|s| !s.is_empty()) {
                        about.web_seeds.push(one);
                    }
                }
                _ => {}
            }
        }
        about
    }
}

fn ben_str<'a>(b: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let colon = b.get(*pos..)?.iter().position(|&c| c == b':')? + *pos;
    let len: usize = std::str::from_utf8(&b[*pos..colon]).ok()?.parse().ok()?;
    let end = colon.checked_add(1)?.checked_add(len)?;
    let s = b.get(colon + 1..end)?;
    *pos = end;
    Some(s)
}

fn ben_skip(b: &[u8], pos: &mut usize) -> Option<()> {
    match *b.get(*pos)? {
        b'i' => {
            *pos += b.get(*pos..)?.iter().position(|&c| c == b'e')? + 1;
        }
        b'l' | b'd' => {
            *pos += 1;
            while *b.get(*pos)? != b'e' {
                ben_skip(b, pos)?;
            }
            *pos += 1;
        }
        b'0'..=b'9' => {
            ben_str(b, pos)?;
        }
        _ => return None,
    }
    Some(())
}

/// The top-level entries of a torrent file, as raw key and value slices.
fn ben_entries(bytes: &[u8]) -> Option<Vec<(&[u8], &[u8])>> {
    if bytes.first() != Some(&b'd') {
        return None;
    }
    let mut pos = 1;
    let mut out = Vec::new();
    while *bytes.get(pos)? != b'e' {
        let key = ben_str(bytes, &mut pos)?;
        let start = pos;
        ben_skip(bytes, &mut pos)?;
        out.push((key, &bytes[start..pos]));
    }
    Some(out)
}

fn looks_like_torrent(bytes: &[u8]) -> bool {
    ben_entries(bytes).is_some_and(|e| e.iter().any(|(k, _)| *k == b"info"))
}

fn keep_copy(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let part = path.with_extension("part");
    std::fs::write(&part, bytes)?;
    std::fs::rename(part, path)
}

/// Is this something a tracker can be asked at?
pub fn is_tracker_url(text: &str) -> bool {
    url::Url::parse(text.trim()).is_ok_and(|u| matches!(u.scheme(), "http" | "https" | "udp") && u.host_str().is_some())
}

/// The trackers a torrent file names.
pub fn trackers_in(bytes: &[u8]) -> Vec<String> {
    let mut all = Vec::new();
    for (key, value) in ben_entries(bytes).unwrap_or_default() {
        if key == b"announce" || key == b"announce-list" {
            ben_strings(value, &mut all);
        }
    }
    let mut out: Vec<String> = Vec::new();
    for tracker in all {
        if !out.contains(&tracker) {
            out.push(tracker);
        }
    }
    out
}

/// The same torrent with `drop` left out of its trackers and `add` put on the end. The
/// info part is copied byte for byte, so it stays the same torrent. A private torrent
/// gets nothing added: its own tracker is the only one allowed to know about it.
fn with_trackers(bytes: &[u8], drop: &[String], add: &[String]) -> Option<Vec<u8>> {
    let entries = ben_entries(bytes)?;
    let info = entries.iter().find(|(k, _)| *k == b"info")?.1;
    let private = ben_entries(info)?.iter().any(|(k, v)| *k == b"private" && *v == b"i1e");

    // One spelling per tracker, so a trailing slash or capital does not hide a match.
    let same = |s: &str| url::Url::parse(s.trim()).map(|u| u.to_string()).unwrap_or_else(|_| s.trim().to_string());
    let gone: Vec<String> = drop.iter().map(|s| same(s)).collect();
    let mut own = Vec::new();
    for (key, value) in &entries {
        if *key == b"announce" || *key == b"announce-list" {
            ben_strings(value, &mut own);
        }
    }
    let extra = add.iter().filter(|s| !private && is_tracker_url(s)).map(|s| s.trim().to_string());
    let mut keep: Vec<String> = Vec::new();
    for tracker in own.into_iter().filter(|t| !gone.contains(&same(t))).chain(extra) {
        if !keep.iter().any(|k| same(k) == same(&tracker)) {
            keep.push(tracker);
        }
    }

    let text = |s: &str| [format!("{}:", s.len()).as_bytes(), s.as_bytes()].concat();
    let mut out: Vec<(&[u8], Vec<u8>)> = entries
        .iter()
        .filter(|(k, _)| *k != b"announce" && *k != b"announce-list")
        .map(|(k, v)| (*k, v.to_vec()))
        .collect();
    if let Some(first) = keep.first() {
        out.push((b"announce", text(first)));
        let tiers: Vec<u8> = keep.iter().flat_map(|t| [b"l".as_slice(), &text(t), b"e"].concat()).collect();
        out.push((b"announce-list", [b"l".as_slice(), &tiers, b"e"].concat()));
    }
    out.sort_by(|a, b| a.0.cmp(b.0));
    let mut done = vec![b'd'];
    for (key, value) in out {
        done.extend_from_slice(format!("{}:", key.len()).as_bytes());
        done.extend_from_slice(key);
        done.extend(value);
    }
    done.push(b'e');
    Some(done)
}

/// Every piece of text in a value, however deep its lists go.
fn ben_strings(value: &[u8], out: &mut Vec<String>) {
    let mut pos = 0;
    while pos < value.len() {
        if value[pos].is_ascii_digit() {
            let Some(text) = ben_str(value, &mut pos) else { return };
            out.push(String::from_utf8_lossy(text).into_owned());
        } else {
            pos += 1;
        }
    }
}

/// Moves a finished torrent into its download folder, under `rename` if it has one, and
/// says where it ended up. If the move cannot be done it stays, whole, where it was.
fn move_home(own: &Path, dest_dir: &Path, rename: Option<&str>, on_exists: OnExists) -> PathBuf {
    let Some(own_name) = own.file_name().map(|n| n.to_string_lossy().into_owned()) else { return own.to_path_buf() };
    let name = rename.map(crate::sanitize_file_name).filter(|n| !n.is_empty()).unwrap_or_else(|| own_name.clone());
    if own.parent() == Some(dest_dir) && name == own_name {
        return own.to_path_buf();
    }
    let taken = |n: &str| dest_dir.join(n).exists();
    let name = if on_exists != OnExists::Overwrite && taken(&name) { free_name(&name, taken) } else { name };
    let target = dest_dir.join(name);
    match move_to_final(own, &target) {
        Ok(()) => target,
        Err(e) => {
            tracing::warn!("could not move a finished torrent to its folder: {e}");
            own.to_path_buf()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack() -> Contents {
        Contents { name: "Pack".into(), files: vec!["a.txt".into(), "sub/b.txt".into()], multi: true }
    }

    fn one() -> Contents {
        Contents { name: "one.iso".into(), files: vec!["one.iso".into()], multi: false }
    }

    fn state(place: &Place) -> ResumeState {
        ResumeState {
            file_name: place.own.file_name().unwrap().to_string_lossy().into_owned(),
            working_path: place.own.clone(),
            torrent_files: place.files.clone(),
            ..ResumeState::default()
        }
    }

    #[test]
    fn several_files_get_their_own_folder_and_one_file_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let place = pack().fresh(dir.path(), dir.path(), OnExists::Number).unwrap();
        assert_eq!(place.output, dir.path().join("Pack"));
        let place = one().fresh(dir.path(), dir.path(), OnExists::Number).unwrap();
        assert_eq!((place.own, place.output), (dir.path().join("one.iso"), dir.path().to_path_buf()));
    }

    #[test]
    fn a_name_in_use_is_left_alone_and_the_numbered_place_resumes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("one.iso"), b"mine").unwrap();
        std::fs::create_dir(dir.path().join("Pack")).unwrap();
        for contents in [pack(), one()] {
            let place = contents.fresh(dir.path(), dir.path(), OnExists::Number).unwrap();
            assert!(!place.own.exists());
            assert_eq!(place.own, place.output);
            assert_eq!(contents.resumed(&state(&place)), Some(place));
            assert!(matches!(contents.fresh(dir.path(), dir.path(), OnExists::Fail), Err(EngineError::Exists)));
        }
    }

    #[test]
    fn a_renamed_single_file_goes_back_to_its_own_name_to_be_checked() {
        let dir = tempfile::tempdir().unwrap();
        let one = Contents { name: "film.mkv".into(), files: vec!["film.mkv".into()], multi: false };
        let renamed = dir.path().join("My film.mkv");
        std::fs::write(&renamed, b"film").unwrap();
        let state = ResumeState {
            file_name: "My film.mkv".into(),
            working_path: renamed.clone(),
            torrent_files: vec![PathBuf::new()],
            ..ResumeState::default()
        };
        let place = one.resumed(&state).unwrap();
        assert_eq!(place.own, dir.path().join("film.mkv"));
        assert!(place.own.is_file() && !renamed.exists());

        // Something else has the name now: neither file is touched.
        std::fs::write(&renamed, b"film").unwrap();
        assert_eq!(one.resumed(&state), None);
        assert!(renamed.is_file());
    }

    #[test]
    fn a_saved_state_that_names_the_shared_folder_is_not_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let old = ResumeState { file_name: "Pack".into(), working_path: dir.path().into(), ..ResumeState::default() };
        assert_eq!(pack().resumed(&old), None);
        std::fs::write(dir.path().join("keep.txt"), b"keep").unwrap();
        delete_torrent_files(&old);
        assert!(dir.path().join("keep.txt").exists());
    }

    #[test]
    fn deleting_takes_only_the_torrents_own_files() {
        let dir = tempfile::tempdir().unwrap();
        let place = pack().fresh(dir.path(), dir.path(), OnExists::Number).unwrap();
        let write_all = || {
            std::fs::create_dir_all(place.own.join("sub")).unwrap();
            std::fs::write(place.own.join("a.txt"), b"a").unwrap();
            std::fs::write(place.own.join("sub/b.txt"), b"b").unwrap();
        };
        write_all();
        std::fs::write(place.own.join("notes.txt"), b"added by hand").unwrap();
        std::fs::write(dir.path().join("other.txt"), b"other").unwrap();
        delete_torrent_files(&state(&place));
        assert!(place.own.join("notes.txt").exists() && !place.own.join("sub").exists());
        std::fs::remove_file(place.own.join("notes.txt")).unwrap();
        write_all();
        let mut crooked = state(&place);
        crooked.torrent_files.push("../other.txt".into());
        delete_torrent_files(&crooked);
        assert!(!place.own.exists() && dir.path().join("other.txt").exists());
    }

    #[test]
    fn the_about_part_of_a_torrent_file_is_read() {
        let raw = b"d8:announce3:abc7:comment5:hello10:created by4:sdm113:creation datei1700000000e4:infod4:name1:xe8:url-listl11:http://a/x/11:http://b/y/ee";
        let about = About::read(raw);
        assert_eq!(about.comment, "hello");
        assert_eq!(about.created_by, "sdm1");
        assert_eq!(about.created_on, Some(1_700_000_000));
        assert_eq!(about.web_seeds, vec!["http://a/x/".to_string(), "http://b/y/".to_string()]);
        assert_eq!(About::read(b"not a torrent"), About::default());
        assert_eq!(About::read(b"d7:comment99:short"), About::default());
    }

    #[test]
    fn a_finished_torrent_never_lands_on_something_else() {
        let (work, dest) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let own = work.path().join("one.iso");
        std::fs::write(&own, b"new").unwrap();
        std::fs::write(dest.path().join("one.iso"), b"old").unwrap();
        let landed = move_home(&own, dest.path(), None, OnExists::Number);
        assert_ne!(landed, dest.path().join("one.iso"));
        assert_eq!(std::fs::read(landed).unwrap(), b"new");
        assert_eq!(std::fs::read(dest.path().join("one.iso")).unwrap(), b"old");
        assert!(!own.exists());
    }

    #[test]
    fn a_finished_torrent_takes_its_new_name_even_in_the_same_folder() {
        let dir = tempfile::tempdir().unwrap();
        let own = dir.path().join("one.iso");
        std::fs::write(&own, b"x").unwrap();
        let landed = move_home(&own, dir.path(), Some("better.iso"), OnExists::Number);
        assert_eq!(landed, dir.path().join("better.iso"));
        assert!(landed.exists() && !own.exists());
        assert_eq!(move_home(&landed, dir.path(), Some("better.iso"), OnExists::Number), landed);
    }

    fn trackers(bytes: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        let entries = ben_entries(bytes).unwrap();
        ben_strings(entries.iter().find(|(k, _)| *k == b"announce-list").map(|e| e.1).unwrap_or(b""), &mut out);
        out
    }

    #[test]
    fn trackers_come_and_go_and_the_torrent_stays_the_same() {
        let raw = b"d8:announce10:http://a/x13:announce-listll10:http://a/xel10:http://b/yee4:infod4:name1:x12:piece lengthi1eee";
        let info = |b: &[u8]| ben_entries(b).unwrap().iter().find(|(k, _)| *k == b"info").unwrap().1.to_vec();
        let add = ["udp://c:80/announce".to_string(), "HTTP://B/y".into(), "not a tracker".into()];
        let out = with_trackers(raw, &["http://A/x".into()], &add).unwrap();
        assert_eq!(trackers(&out), ["http://b/y", "udp://c:80/announce"]);
        assert_eq!(info(&out), info(raw));
        let none = with_trackers(raw, &["http://a/x".into(), "http://b/y".into()], &[]).unwrap();
        assert!(trackers(&none).is_empty() && looks_like_torrent(&none));
        assert_eq!(with_trackers(b"junk", &[], &add), None);
    }

    #[test]
    fn a_private_torrent_never_gets_other_trackers() {
        let raw = b"d8:announce10:http://a/x4:infod4:name1:x7:privatei1eee";
        let out = with_trackers(raw, &[], &["udp://c:80/announce".into()]).unwrap();
        assert_eq!(trackers(&out), ["http://a/x"]);
    }
}
