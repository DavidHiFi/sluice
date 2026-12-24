//! Long lists must stay cheap: only rows on screen may exist, or the window stops responding.

use std::rc::Rc;
use std::time::{Duration, Instant};

use i_slint_backend_testing::{ElementHandle, init_no_event_loop, mock_elapsed_time};
use slint::platform::WindowEvent;
use slint::{ComponentHandle, LogicalPosition, LogicalSize, Model, ModelRc, VecModel};

use crate::{AppWindow, CatBox, Cols, Limit, MoveBox, Row, TorrentBox, TorrentHit, TrackBox, Ui};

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
fn search_results_start_right_under_the_boxes() {
    let app = window("torrents");
    app.global::<TorrentBox>().set_hits(hits(20));
    for (width, height) in [(629.0, 632.0), (1120.0, HEIGHT)] {
        app.window().set_size(LogicalSize::new(width, height));
        mock_elapsed_time(Duration::from_millis(50));
        let first = rows(&app, "TorrentRow")[0].1;
        assert!(first < 300.0, "first result starts at {first} in a {width} wide window");
    }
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

/// Elements of one kind that stick out past the right edge of the window.
fn sticking_out(app: &AppWindow, kinds: &[&str], width: f32) -> Vec<String> {
    let mut out = Vec::new();
    for kind in kinds {
        for e in ElementHandle::find_by_element_type_name(app, kind) {
            let (left, size) = (e.absolute_position().x, e.size());
            if size.height > 0.0 && size.width > 0.0 && (left < -0.5 || left + size.width > width + 0.5) {
                out.push(format!("{kind} {:?} {left}..{}", e.accessible_label().unwrap_or_default(), left + size.width));
            }
        }
    }
    out
}

#[test]
fn the_torrents_view_fits_at_every_width() {
    let app = window("list");
    app.global::<Ui>().set_torrent_mode(true);
    app.global::<Ui>().set_rows(downloads(30));
    let mut wrong = Vec::new();
    for sidebar in [true, false] {
        app.global::<Ui>().set_sidebar_open(sidebar);
        for width in [380.0, 520.0, 700.0, 860.0, 900.0, 960.0, 1040.0, 1136.0, 1200.0, 1400.0, 1900.0] {
            app.window().set_size(LogicalSize::new(width, HEIGHT));
            mock_elapsed_time(Duration::from_millis(600));
            let out = sticking_out(&app, &["Toolbar", "Button", "Field", "ListPage", "DetailPane", "DownloadRow"], width);
            if !out.is_empty() {
                wrong.push(format!("at {width} wide, sidebar {sidebar}: {out:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn the_scroll_thumb_stays_under_the_mouse() {
    use slint::platform::PointerEventButton;
    let app = window("list");
    app.global::<Ui>().set_rows(downloads(200));
    mock_elapsed_time(Duration::from_millis(300));
    let first = || rows(&app, "DownloadRow").into_iter().map(|r| r.0).next().unwrap();
    let bar = ElementHandle::find_by_element_type_name(&app, "ScrollThumb")
        .find(|e| e.size().height > 100.0)
        .expect("list scroll bar");
    let (at, before) = (bar.absolute_position(), first());
    let button = PointerEventButton::Left;
    let (x, y) = (at.x + 3.0, at.y + 10.0);
    app.window().dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(x, y) });
    app.window().dispatch_event(WindowEvent::PointerPressed { position: LogicalPosition::new(x, y), button });
    // Far past the end in small steps: a thumb that follows the mouse reaches the last rows.
    let steps = (bar.size().height / 5.0) as i32;
    for step in 1..=steps {
        app.window().dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(x, y + step as f32 * 5.0) });
    }
    let end = LogicalPosition::new(x, y + steps as f32 * 5.0);
    app.window().dispatch_event(WindowEvent::PointerReleased { position: end, button });
    mock_elapsed_time(Duration::from_millis(300));
    assert_ne!(first(), before);
    assert!(rows(&app, "DownloadRow").iter().any(|r| r.0.starts_with("file 199")), "stopped at {}", first());
}

#[test]
fn dragging_a_main_list_divider_left_widens_its_column() {
    use slint::platform::PointerEventButton;
    let app = window("list");
    app.window().set_size(LogicalSize::new(1400.0, HEIGHT));
    app.global::<Ui>().set_rows(downloads(30));
    let grip = || {
        ElementHandle::find_by_element_type_name(&app, "HeadGrip")
            .map(|item| item.absolute_position())
            .min_by(|a, b| a.x.total_cmp(&b.x))
            .expect("first divider")
    };
    let widths = || app.global::<Cols>().get_w().iter().collect::<Vec<f32>>();
    let (start, before) = (grip(), widths());
    let button = PointerEventButton::Left;
    let position = LogicalPosition::new(start.x + 0.5, start.y + 8.0);
    app.window().dispatch_event(WindowEvent::PointerMoved { position });
    app.window().dispatch_event(WindowEvent::PointerPressed { position, button });
    let position = LogicalPosition::new(position.x - 30.0, position.y);
    app.window().dispatch_event(WindowEvent::PointerMoved { position });
    app.window().dispatch_event(WindowEvent::PointerReleased { position, button });
    mock_elapsed_time(Duration::from_millis(50));
    let shift = start.x - grip().x;
    assert!((shift - 30.0).abs() < 1.5, "divider moved left by {shift}");
    let grown: Vec<f32> = widths().iter().zip(&before).map(|(a, b)| a - b).filter(|d| d.abs() > 0.1).collect();
    assert_eq!(grown.len(), 1, "only one column changes: {grown:?}");
    assert!((grown[0] - 30.0).abs() < 1.5);
}

#[test]
fn column_choices_and_sorting_survive_a_restart() {
    let app = window("list");
    let cols = app.global::<Cols>();
    cols.set_picked(true);
    cols.get_on().set_row_data(10, true);
    cols.get_w().set_row_data(1, 150.0);
    cols.set_found_site(200.0);
    cols.set_found_show_date(true);
    app.global::<Ui>().set_list_sort(0);
    app.global::<Ui>().set_list_sort_asc(true);
    let saved = crate::acts::read_columns(&app);
    let text = serde_json::to_string(&saved).unwrap();

    crate::acts::load_columns(&app, &Default::default());
    assert_ne!(crate::acts::read_columns(&app), saved);
    crate::acts::load_columns(&app, &serde_json::from_str(&text).unwrap());
    assert_eq!(crate::acts::read_columns(&app), saved);

    // A damaged file never leaves a column too thin to grab or too wide to use.
    let bad = sluice_core::settings::ColumnSettings { sort: 99, widths: vec![0, 1, 9000], ..Default::default() };
    crate::acts::load_columns(&app, &bad);
    assert_eq!(crate::acts::read_columns(&app).widths, crate::acts::WIDTHS.to_vec());
    assert_eq!(app.global::<Ui>().get_list_sort(), 9);
}

#[test]
fn torrent_dialogs_open_and_fit() {
    let app = window("list");
    let ui = app.global::<Ui>();
    ui.set_torrent_mode(true);
    ui.set_rows(downloads(3));
    let long = "a very long torrent name ".repeat(12);
    let lines = |n: usize| ModelRc::new(VecModel::from((0..n).map(|i| slint::SharedString::from(format!("udp://tracker{i}.example:80/{long}"))).collect::<Vec<_>>()));
    let (track, mv, cat, limit) = (app.global::<TrackBox>(), app.global::<MoveBox>(), app.global::<CatBox>(), app.global::<Limit>());
    for (width, height) in [(1120.0, 700.0), (860.0, 560.0), (520.0, 520.0)] {
        app.window().set_size(LogicalSize::new(width, height));
        track.set_list(lines(40));
        cat.set_names(lines(40));
        for t in [0, 1, 2, 3] {
            track.set_title(long.as_str().into());
            mv.set_title(long.as_str().into());
            mv.set_folder(long.as_str().into());
            cat.set_title(long.as_str().into());
            limit.set_torrent(true);
            limit.set_up_on(true);
            limit.set_on(true);
            track.set_open(t == 0);
            mv.set_open(t == 1);
            cat.set_open(t == 2);
            limit.set_open(t == 3);
            mock_elapsed_time(Duration::from_millis(600));
            let kind = ["TrackersDialog", "MoveDialog", "CategoryDialog", "LimitDialog"][t];
            assert_eq!(ElementHandle::find_by_element_type_name(&app, kind).count(), 1, "{kind} shows");
            let out = sticking_out(&app, &["Button", "Field", "MenuRow"], width);
            assert!(out.is_empty(), "{kind} at {width}: {out:?}");
            let low: Vec<f32> = ElementHandle::find_by_element_type_name(&app, "Button").map(|e| e.absolute_position().y + e.size().height).filter(|y| *y > height + 0.5).collect();
            assert!(low.is_empty(), "{kind} at {height} tall has buttons below the window: {low:?}");
        }
    }
}
