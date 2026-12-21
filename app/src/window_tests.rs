//! Long lists must stay cheap: only rows on screen may exist, or the window stops responding.

use std::rc::Rc;
use std::time::{Duration, Instant};

use i_slint_backend_testing::{ElementHandle, init_no_event_loop, mock_elapsed_time};
use slint::platform::WindowEvent;
use slint::{ComponentHandle, LogicalPosition, LogicalSize, ModelRc, VecModel};

use crate::{AppWindow, Row, TorrentBox, TorrentHit, Ui};

const MANY: usize = 5000;
const HEIGHT: f32 = 700.0;

fn window(page: &str) -> AppWindow {
    init_no_event_loop();
    let app = AppWindow::new().unwrap();
    app.window().set_size(LogicalSize::new(1120.0, HEIGHT));
    app.global::<Ui>().set_page(page.into());
    app.show().unwrap();
    app
}

fn hits(n: usize) -> ModelRc<TorrentHit> {
    let rows = (0..n).map(|i| TorrentHit { name: format!("hit {i}").into(), site: "site".into(), ..Default::default() });
    Rc::new(VecModel::from(rows.collect::<Vec<_>>())).into()
}

fn downloads(n: usize) -> ModelRc<Row> {
    let rows = (0..n).map(|i| Row { name: format!("file {i}").into(), status: "done".into(), ..Default::default() });
    Rc::new(VecModel::from(rows.collect::<Vec<_>>())).into()
}

/// Labels and tops of the list rows that exist right now.
fn rows(app: &AppWindow, kind: &str) -> Vec<(String, f32)> {
    ElementHandle::find_by_element_type_name(app, kind)
        .map(|e| (e.accessible_label().unwrap_or_default().to_string(), e.absolute_position().y))
        .collect()
}

fn scroll(app: &AppWindow, by: f32) {
    let position = LogicalPosition::new(700.0, 500.0);
    app.window().dispatch_event(WindowEvent::PointerMoved { position });
    app.window().dispatch_event(WindowEvent::PointerScrolled { position, delta_x: 0.0, delta_y: by });
    mock_elapsed_time(Duration::from_secs(2));
}

#[test]
fn a_full_search_only_builds_the_rows_on_screen() {
    let app = window("torrents");
    let t = app.global::<TorrentBox>();
    let began = Instant::now();
    t.set_hits(hits(MANY));
    let seen = rows(&app, "TorrentRow");
    println!("{MANY} results: {} rows built in {:?}", seen.len(), began.elapsed());
    assert!((5..=20).contains(&seen.len()), "{} rows built", seen.len());
    assert_eq!(seen[0].0, "hit 0, site");

    scroll(&app, -10_000_000.0);
    let seen = rows(&app, "TorrentRow");
    let last = seen.iter().find(|r| r.0 == "hit 4999, site").expect("the end of the list is reachable");
    assert!(last.1 > 0.0 && last.1 < HEIGHT, "last row at {}", last.1);

    // A filter that leaves three rows must show them, not an empty scrolled-away list.
    t.set_hits(hits(3));
    mock_elapsed_time(Duration::from_millis(50));
    let seen = rows(&app, "TorrentRow");
    assert_eq!(seen.len(), 3);
    assert!(seen.iter().all(|r| r.1 > 0.0 && r.1 < HEIGHT), "{seen:?}");
}

#[test]
fn a_long_downloads_list_only_builds_the_rows_on_screen() {
    let app = window("list");
    let ui = app.global::<Ui>();
    let began = Instant::now();
    ui.set_rows(downloads(MANY));
    let seen = rows(&app, "DownloadRow");
    println!("{MANY} downloads: {} rows built in {:?}", seen.len(), began.elapsed());
    assert!((5..=20).contains(&seen.len()), "{} rows built", seen.len());

    scroll(&app, -10_000_000.0);
    assert!(rows(&app, "DownloadRow").iter().any(|r| r.0 == "file 4999, done" && r.1 > 0.0 && r.1 < HEIGHT));

    ui.set_rows(downloads(0));
    mock_elapsed_time(Duration::from_millis(50));
    assert!(rows(&app, "DownloadRow").is_empty());
}

#[test]
fn typing_searches_once_and_stop_cancels_pending_input() {
    use std::sync::{Arc, Mutex, atomic::{AtomicU64, Ordering}};
    let app = window("torrents");
    let t = app.global::<TorrentBox>();
    let generation = Arc::new(AtomicU64::new(0));
    crate::wire_live_search(&app, Arc::new(Mutex::new(Vec::new())), generation.clone());
    t.on_stop(move || { generation.fetch_add(1, Ordering::SeqCst); });
    let calls = Rc::new(std::cell::Cell::new(0));
    let count = calls.clone();
    t.on_search(move || count.set(count.get() + 1));
    for text in ["lin", "linux"] {
        t.set_query(text.into());
        t.invoke_query_edited();
        mock_elapsed_time(Duration::from_millis(350));
    }
    assert_eq!(calls.get(), 0);
    mock_elapsed_time(Duration::from_millis(300));
    assert_eq!(calls.get(), 1);
    t.invoke_query_edited();
    t.invoke_stop();
    mock_elapsed_time(Duration::from_secs(1));
    t.set_query("  ".into());
    t.invoke_query_edited();
    mock_elapsed_time(Duration::from_secs(1));
    assert_eq!(calls.get(), 1);
}

#[test]
fn clicking_a_torrent_heading_sorts_that_column() {
    use slint::platform::PointerEventButton;
    let app = window("list");
    let ui = app.global::<Ui>();
    ui.set_torrent_mode(true);
    assert_eq!(ui.get_list_sort(), 9);
    let name = ElementHandle::find_by_element_type_name(&app, "SortHead")
        .find(|item| item.accessible_label().as_deref() == Some("Name"))
        .expect("name heading");
    let at = name.absolute_position();
    let size = name.size();
    println!("name heading at {at:?}, size {size:?}");
    let position = LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0);
    let button = PointerEventButton::Left;
    app.window().dispatch_event(WindowEvent::PointerMoved { position });
    app.window().dispatch_event(WindowEvent::PointerPressed { position, button });
    app.window().dispatch_event(WindowEvent::PointerReleased { position, button });
    mock_elapsed_time(Duration::from_millis(50));
    assert_eq!(ui.get_list_sort(), 0);
    assert!(ui.get_list_sort_asc());
}

#[test]
fn dragging_a_search_divider_left_expands_the_column_on_its_right() {
    use slint::platform::PointerEventButton;
    let app = window("torrents");
    let grip = || ElementHandle::find_by_element_type_name(&app, "ColGrip")
        .map(|item| item.absolute_position())
        .min_by(|a, b| a.x.total_cmp(&b.x)).expect("size divider");
    let start = grip();
    let position = LogicalPosition::new(start.x + 0.5, start.y + 12.0);
    let button = PointerEventButton::Left;
    app.window().dispatch_event(WindowEvent::PointerMoved { position });
    app.window().dispatch_event(WindowEvent::PointerPressed { position, button });
    let position = LogicalPosition::new(position.x - 24.0, position.y);
    app.window().dispatch_event(WindowEvent::PointerMoved { position });
    app.window().dispatch_event(WindowEvent::PointerReleased { position, button });
    mock_elapsed_time(Duration::from_millis(50));
    let shift = start.x - grip().x;
    assert!((shift - 24.0).abs() < 1.5, "divider moved left by {shift}");
}
