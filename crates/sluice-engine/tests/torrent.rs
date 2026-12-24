//! Torrents end to end on this computer only: one client sharing, a tiny tracker, and the
//! engine downloading from it.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{Router, routing::get};
use librqbit::spawn_utils::BlockingSpawner;
use librqbit::{AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerOptions, Session, SessionOptions, create_torrent};
use sluice_engine::{Engine, EngineConfig, Event, JobHandle, JobSpec, ProxyConfig, ResumeState, SourceKind};

const BIG: usize = 3 * 1024 * 1024;

struct Seeder {
    _dir: tempfile::TempDir,
    _session: Arc<Session>,
    torrent: PathBuf,
    magnet: String,
    tracker: String,
}

fn body(len: usize, salt: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 31 + i / 251 + salt) % 256) as u8).collect()
}

/// Shares a two-file torrent called Pack, or the single file one.bin.
async fn seeder(multi: bool) -> Seeder {
    let dir = tempfile::tempdir().unwrap();
    let source = if multi {
        let pack = dir.path().join("Pack");
        std::fs::create_dir_all(pack.join("sub")).unwrap();
        std::fs::write(pack.join("a.bin"), body(BIG, 1)).unwrap();
        std::fs::write(pack.join("sub/b.bin"), body(40_000, 2)).unwrap();
        pack
    } else {
        std::fs::write(dir.path().join("one.bin"), body(BIG, 3)).unwrap();
        dir.path().join("one.bin")
    };
    let session = Session::new_with_opts(
        dir.path().to_path_buf(),
        SessionOptions {
            dht: None,
            disable_local_service_discovery: true,
            listen: Some(ListenerOptions { listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)), ..Default::default() }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let port = session.listen_addr().unwrap().port();

    let mut reply = b"d8:intervali2e5:peers6:\x7f\x00\x00\x01".to_vec();
    reply.extend(port.to_be_bytes());
    reply.push(b'e');
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tracker = format!("http://{}/announce", listener.local_addr().unwrap());
    let app = Router::new().route("/announce", get(move || async move { reply }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let made = create_torrent(
        &source,
        CreateTorrentOptions { name: None, trackers: vec![tracker.clone()], piece_length: Some(65_536) },
        &BlockingSpawner::new(2),
    )
    .await
    .unwrap();
    let bytes = made.as_bytes().unwrap();
    let torrent = dir.path().join("share.torrent");
    std::fs::write(&torrent, &bytes).unwrap();
    let folder = if multi { source.clone() } else { dir.path().to_path_buf() };
    let shared = session
        .add_torrent(
            AddTorrent::from_bytes(bytes),
            Some(AddTorrentOptions {
                output_folder: Some(folder.to_string_lossy().into_owned()),
                overwrite: true,
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    shared.wait_until_completed().await.unwrap();
    Seeder { _dir: dir, _session: session, torrent, magnet: made.as_magnet().to_string(), tracker }
}

fn engine(down_bps: u64) -> Engine {
    Engine::new(EngineConfig {
        proxy: ProxyConfig::Direct,
        torrent_listen_port: 0,
        torrent_download_limit_bps: down_bps,
        ..EngineConfig::default()
    })
    .unwrap()
}

fn spec(url: &str, dest: &Path) -> JobSpec {
    let mut s = JobSpec::new(url, dest);
    s.kind = SourceKind::Torrent;
    s.torrent_metadata_timeout_secs = 30;
    s
}

async fn until(job: &mut JobHandle, stop: impl Fn(&Event) -> bool) -> Event {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let event = tokio::time::timeout(left, job.events.recv()).await.expect("took over 90 s").expect("ended early");
        if stop(&event) {
            return event;
        }
        if let Event::Failed { error, .. } = &event {
            panic!("the torrent failed: {error}");
        }
    }
}

async fn finished(job: &mut JobHandle) -> sluice_engine::Completed {
    match until(job, |e| matches!(e, Event::Completed(_))).await {
        Event::Completed(done) => done,
        _ => unreachable!(),
    }
}

fn check_pack(own: &Path) {
    assert!(std::fs::read(own.join("a.bin")).unwrap() == body(BIG, 1));
    assert!(std::fs::read(own.join("sub/b.bin")).unwrap() == body(40_000, 2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn several_files_finish_in_their_own_folder_out_of_the_incomplete_one() {
    let seed = seeder(true).await;
    let (dest, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut s = spec(&seed.torrent.to_string_lossy(), dest.path());
    s.torrent_incomplete_dir = Some(work.path().to_path_buf());
    let done = finished(&mut engine(0).start(s, None)).await;
    assert_eq!(done.path, dest.path().join("Pack"));
    check_pack(&done.path);
    assert_eq!(std::fs::read_dir(work.path()).unwrap().count(), 0, "nothing stays in the incomplete folder");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_magnet_link_brings_one_file_and_leaves_a_file_of_that_name_alone() {
    let seed = seeder(false).await;
    let dest = tempfile::tempdir().unwrap();
    std::fs::write(dest.path().join("one.bin"), b"mine").unwrap();
    let done = finished(&mut engine(0).start(spec(&seed.magnet, dest.path()), None)).await;
    assert_eq!(std::fs::read(dest.path().join("one.bin")).unwrap(), b"mine");
    assert!(std::fs::read(done.path.join("one.bin")).unwrap() == body(BIG, 3));
}

async fn pause_part_way(engine: &Engine, s: JobSpec) -> ResumeState {
    let mut job = engine.start(s, None);
    until(&mut job, |e| matches!(e, Event::Progress(p) if p.downloaded > 0)).await;
    job.pause();
    match until(&mut job, |e| matches!(e, Event::Paused(_))).await {
        Event::Paused(state) => state,
        _ => unreachable!(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_torrent_carries_on_in_the_same_run_and_after_a_restart() {
    let seed = seeder(true).await;
    for restart in [false, true] {
        let dest = tempfile::tempdir().unwrap();
        let slow = engine(512 * 1024);
        let s = spec(&seed.torrent.to_string_lossy(), dest.path());
        let state = pause_part_way(&slow, s.clone()).await;
        assert_eq!(state.working_path, dest.path().join("Pack"));
        assert!(state.downloaded() > 0 && state.downloaded() < state.total.unwrap());
        let next = if restart { engine(0) } else { slow };
        let done = finished(&mut next.start(s, Some(state))).await;
        assert_eq!(done.path, dest.path().join("Pack"));
        check_pack(&done.path);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_torrent_can_be_deleted_without_touching_its_neighbours() {
    let seed = seeder(true).await;
    let dest = tempfile::tempdir().unwrap();
    std::fs::write(dest.path().join("neighbour.txt"), b"keep").unwrap();
    let state = pause_part_way(&engine(512 * 1024), spec(&seed.torrent.to_string_lossy(), dest.path())).await;
    sluice_engine::delete_torrent_files(&state);
    assert!(!dest.path().join("Pack").exists());
    assert!(dest.path().join("neighbour.txt").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_works_while_waiting_for_a_magnets_file_list() {
    let dest = tempfile::tempdir().unwrap();
    let magnet = "magnet:?xt=urn:btih:00000000000000000000000000000000000000aa&tr=http://127.0.0.1:9/announce";
    let mut job = engine(0).start(spec(magnet, dest.path()), None);
    tokio::time::sleep(Duration::from_secs(1)).await;
    job.pause();
    let asked = Instant::now();
    until(&mut job, |e| matches!(e, Event::Paused(_))).await;
    assert!(asked.elapsed() < Duration::from_secs(5));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn new_settings_keep_the_running_torrents() {
    let seed = seeder(true).await;
    let dest = tempfile::tempdir().unwrap();
    let slow = engine(256 * 1024);
    let mut job = slow.start(spec(&seed.torrent.to_string_lossy(), dest.path()), None);
    until(&mut job, |e| matches!(e, Event::Progress(p) if p.downloaded > 0)).await;
    // At 256 KB/s the rest needs about 10 s; with the limit gone it is nearly instant.
    let fast = slow
        .reconfigured(EngineConfig { proxy: ProxyConfig::Direct, torrent_listen_port: 0, ..EngineConfig::default() })
        .unwrap();
    fast.apply_torrent_limits().await;
    let asked = Instant::now();
    check_pack(&finished(&mut job).await.path);
    assert!(asked.elapsed() < Duration::from_secs(8), "the old limit was still on");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kept_copy_carries_on_without_the_original_link() {
    let seed = seeder(true).await;
    let (dest, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut s = spec(&seed.magnet, dest.path());
    s.torrent_cache = Some(cache.path().join("kept/7.torrent"));
    let state = pause_part_way(&engine(512 * 1024), s.clone()).await;
    assert!(cache.path().join("kept/7.torrent").is_file());
    s.url = "http://127.0.0.1:9/gone.torrent".into();
    let done = finished(&mut engine(0).start(s, Some(state))).await;
    check_pack(&done.path);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_torrent_takes_a_new_folder_and_name_and_asks_its_trackers_again() {
    let seed = seeder(true).await;
    let (dest, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut job = engine(1024 * 1024).start(spec(&seed.torrent.to_string_lossy(), dest.path()), None);
    until(&mut job, |e| matches!(e, Event::Progress(p) if p.downloaded > 0)).await;
    job.set_home(other.path().to_path_buf(), Some("Renamed".into()));
    job.reannounce();
    let done = finished(&mut job).await;
    assert_eq!(done.path, other.path().join("Renamed"));
    check_pack(&done.path);
    assert!(!dest.path().join("Pack").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tracker_can_be_swapped_for_another() {
    let seed = seeder(true).await;
    let dest = tempfile::tempdir().unwrap();
    let swapped = seed.tracker.replace("127.0.0.1", "localhost");
    let mut s = spec(&seed.torrent.to_string_lossy(), dest.path());
    s.torrent_drop_trackers = vec![seed.tracker.clone()];
    s.torrent_add_trackers = vec![swapped.clone()];
    let mut job = engine(1024 * 1024).start(s, None);
    let detail = until(&mut job, |e| matches!(e, Event::Torrent(_))).await;
    assert!(matches!(detail, Event::Torrent(d) if d.trackers == [swapped]));
    check_pack(&finished(&mut job).await.path);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrents_own_speed_limit_is_kept_to() {
    let seed = seeder(true).await;
    let dest = tempfile::tempdir().unwrap();
    let mut s = spec(&seed.torrent.to_string_lossy(), dest.path());
    s.speed_limit = 512 * 1024;
    let began = Instant::now();
    check_pack(&finished(&mut engine(0).start(s, None)).await.path);
    assert!(began.elapsed() > Duration::from_secs(3), "3 MB at 512 KB/s took only {:?}", began.elapsed());
}
