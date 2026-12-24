//! What the row menu does beyond start and stop: trackers, moving and renaming, categories,
//! checking a torrent again, and the lists' column choices.

use std::cell::RefCell;
use std::rc::Rc;

use sluice_core::manager::DownloadView;
use sluice_core::settings::ColumnSettings;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{AppWindow, CatBox, Cols, MoveBox, TrackBox, Ui, View, toast};

/// Column widths in the order the window lists them; the first is the name, which takes what is left.
pub const WIDTHS: [u32; 13] = [0, 96, 132, 58, 58, 92, 92, 86, 58, 108, 110, 108, 140];
const FOUND_WIDTHS: [u32; 5] = [84, 58, 54, 120, 90];

thread_local! {
    /// The downloads an open dialog is about, and the categories it lists.
    static ABOUT: RefCell<Vec<i64>> = const { RefCell::new(Vec::new()) };
    static CATEGORIES: RefCell<Vec<Option<i64>>> = const { RefCell::new(Vec::new()) };
}

fn about() -> Vec<i64> {
    ABOUT.with(|a| a.borrow().clone())
}

fn strings(list: Vec<String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(list.into_iter().map(SharedString::from).collect::<Vec<_>>()))
}

fn title(items: &[DownloadView]) -> SharedString {
    match items {
        [one] => one.name.as_str().into(),
        many => format!("{} downloads", many.len()).into(),
    }
}

/// One row-menu action on the selected downloads.
pub fn run(app: &AppWindow, view: &Rc<RefCell<View>>, name: &str, items: &[DownloadView]) {
    let Some(first) = items.first() else { return };
    let manager = view.borrow().manager.clone();
    ABOUT.with(|a| *a.borrow_mut() = items.iter().map(|d| d.id).collect());
    match name {
        "recheck" => {
            let failed: Vec<String> = items.iter().filter_map(|d| manager.recheck(d.id).err()).map(|e| e.to_string()).collect();
            match failed.first() {
                None if items.len() == 1 => toast(app, view, "Checking its files", 1),
                None => toast(app, view, format!("Checking {} torrents", items.len()), 1),
                Some(e) => toast(app, view, format!("Could not check {}: {e}", if items.len() == 1 { "it" } else { "all of them" }), 4),
            }
        }
        "reannounce" => {
            let asked = items.iter().filter(|d| manager.reannounce(d.id)).count();
            if asked > 0 {
                toast(app, view, "Asking the trackers for more people", 1);
            } else {
                toast(app, view, "Start the torrent first", 4);
            }
        }
        "trackers" => {
            let t = app.global::<TrackBox>();
            t.set_title(first.name.as_str().into());
            t.set_list(strings(manager.trackers(first.id)));
            t.set_new("".into());
            t.set_error("".into());
            t.set_open(true);
        }
        "move" => {
            let m = app.global::<MoveBox>();
            m.set_title(first.name.as_str().into());
            m.set_name(first.name.as_str().into());
            m.set_folder(first.folder.as_str().into());
            m.set_error("".into());
            m.set_busy(false);
            m.set_open(true);
        }
        "category" => {
            let categories = manager.categories();
            let ids: Vec<Option<i64>> = std::iter::once(None).chain(categories.iter().map(|c| Some(c.id))).collect();
            let same = items.iter().all(|d| d.category_id == first.category_id);
            let current = if same { ids.iter().position(|id| *id == first.category_id) } else { None };
            let c = app.global::<CatBox>();
            c.set_title(title(items));
            c.set_names(strings(std::iter::once("No category".to_string()).chain(categories.into_iter().map(|c| c.name)).collect()));
            c.set_current(current.map_or(-1, |i| i as i32));
            CATEGORIES.with(|k| *k.borrow_mut() = ids);
            c.set_open(true);
        }
        _ => {}
    }
}

pub fn wire(app: &AppWindow, view: &Rc<RefCell<View>>) {
    let edit = {
        let (weak, view) = (app.as_weak(), view.clone());
        move |add: Vec<String>, drop: Vec<String>| {
            let Some(app) = weak.upgrade() else { return };
            let [id] = about()[..] else { return };
            let manager = view.borrow().manager.clone();
            let t = app.global::<TrackBox>();
            match manager.edit_trackers(id, &add, &drop) {
                Ok(()) => {
                    t.set_error("".into());
                    if !add.is_empty() {
                        t.set_new("".into());
                    }
                    t.set_list(strings(manager.trackers(id)));
                }
                Err(e) => t.set_error(e.to_string().into()),
            }
        }
    };
    let t = app.global::<TrackBox>();
    {
        let (weak, edit) = (app.as_weak(), edit.clone());
        t.on_add(move || {
            let Some(app) = weak.upgrade() else { return };
            let text = app.global::<TrackBox>().get_new();
            let add: Vec<String> = text.split_whitespace().map(str::to_string).collect();
            if !add.is_empty() {
                edit(add, Vec::new());
            }
        });
    }
    {
        let weak = app.as_weak();
        t.on_drop(move |row| {
            let Some(app) = weak.upgrade() else { return };
            if let Some(tracker) = app.global::<TrackBox>().get_list().row_data(row as usize) {
                edit(Vec::new(), vec![tracker.to_string()]);
            }
        });
    }

    let m = app.global::<MoveBox>();
    {
        let weak = app.as_weak();
        m.on_browse(move || {
            let Some(app) = weak.upgrade() else { return };
            let m = app.global::<MoveBox>();
            let mut dialog = rfd::FileDialog::new().set_title("Move to folder");
            if std::path::Path::new(m.get_folder().as_str()).is_dir() {
                dialog = dialog.set_directory(m.get_folder().as_str());
            }
            if let Some(folder) = dialog.pick_folder() {
                m.set_folder(folder.display().to_string().into());
            }
        });
    }
    {
        let (weak, view) = (app.as_weak(), view.clone());
        m.on_save(move || {
            let Some(app) = weak.upgrade() else { return };
            let [id] = about()[..] else { return };
            let m = app.global::<MoveBox>();
            if m.get_busy() {
                return;
            }
            let (folder, name) = (m.get_folder().to_string(), m.get_name().to_string());
            m.set_error("".into());
            m.set_busy(true);
            let manager = view.borrow().manager.clone();
            let weak = app.as_weak();
            tokio::spawn(async move {
                let result = manager.relocate(id, Some(folder), Some(name)).await.map_err(|e| e.to_string());
                let _ = weak.upgrade_in_event_loop(move |app| {
                    let m = app.global::<MoveBox>();
                    // The box may have been hidden, or opened again for another download.
                    let still = m.get_open() && m.get_busy() && about() == [id];
                    if still {
                        m.set_busy(false);
                    }
                    match result {
                        Ok(()) => {
                            if still {
                                m.set_open(false);
                            }
                            crate::extras::toast(&app, "Saved", 1);
                        }
                        Err(e) if still => m.set_error(e.into()),
                        Err(e) => crate::extras::toast(&app, format!("Could not move it: {e}"), 4),
                    }
                });
            });
        });
    }

    {
        let (weak, view) = (app.as_weak(), view.clone());
        app.global::<CatBox>().on_pick(move |row| {
            let Some(app) = weak.upgrade() else { return };
            let Some(category) = CATEGORIES.with(|k| k.borrow().get(row as usize).copied()) else { return };
            app.global::<CatBox>().set_open(false);
            let manager = view.borrow().manager.clone();
            match manager.set_category(&about(), category) {
                Ok(()) => toast(&app, &view, if category.is_some() { "Category changed" } else { "Category removed" }, 1),
                Err(e) => toast(&app, &view, e.to_string(), 4),
            }
        });
    }

    let c = app.global::<Cols>();
    {
        let (weak, view) = (app.as_weak(), view.clone());
        c.on_changed(move || {
            if let Some(app) = weak.upgrade() {
                save_columns(&app, &view);
            }
        });
    }
    {
        let (weak, view) = (app.as_weak(), view.clone());
        c.on_reset(move || {
            let Some(app) = weak.upgrade() else { return };
            let kept = read_columns(&app);
            load_columns(&app, &ColumnSettings { picked: false, shown: Vec::new(), widths: Vec::new(), ..kept });
            save_columns(&app, &view);
        });
    }
}

/// Puts saved column choices in the window; anything missing or silly gets its default.
pub fn load_columns(app: &AppWindow, saved: &ColumnSettings) {
    let width = |list: &[u32], i: usize, default: u32| list.get(i).filter(|w| (48..=420).contains(*w)).copied().unwrap_or(default) as f32;
    let c = app.global::<Cols>();
    c.set_picked(saved.picked);
    let on: Vec<bool> = (0..WIDTHS.len()).map(|i| saved.shown.get(i).copied().unwrap_or(i < 10)).collect();
    c.set_on(ModelRc::new(VecModel::from(on)));
    let w: Vec<f32> = WIDTHS.iter().enumerate().map(|(i, d)| if i == 0 { 0.0 } else { width(&saved.widths, i, *d) }).collect();
    c.set_w(ModelRc::new(VecModel::from(w)));
    let found = |i: usize| width(&saved.found_widths, i, FOUND_WIDTHS[i]);
    c.set_found_size(found(0));
    c.set_found_seeds(found(1));
    c.set_found_peers(found(2));
    c.set_found_site(found(3));
    c.set_found_date(found(4));
    let shown = |i: usize| saved.found_shown.get(i).copied().unwrap_or(i < 3);
    c.set_found_show_size(shown(0));
    c.set_found_show_seeds(shown(1));
    c.set_found_show_peers(shown(2));
    c.set_found_show_site(shown(3));
    c.set_found_show_date(shown(4));
    let ui = app.global::<Ui>();
    ui.set_list_sort(if (0..WIDTHS.len() as i32).contains(&saved.sort) { saved.sort } else { 9 });
    ui.set_list_sort_asc(saved.sort_ascending);
}

pub fn read_columns(app: &AppWindow) -> ColumnSettings {
    let c = app.global::<Cols>();
    let ui = app.global::<Ui>();
    let px = |w: f32| w.round().max(0.0) as u32;
    ColumnSettings {
        sort: ui.get_list_sort(),
        sort_ascending: ui.get_list_sort_asc(),
        picked: c.get_picked(),
        shown: c.get_on().iter().collect(),
        widths: c.get_w().iter().map(px).collect(),
        found_shown: vec![c.get_found_show_size(), c.get_found_show_seeds(), c.get_found_show_peers(), c.get_found_show_site(), c.get_found_show_date()],
        found_widths: [c.get_found_size(), c.get_found_seeds(), c.get_found_peers(), c.get_found_site(), c.get_found_date()].map(px).to_vec(),
    }
}

pub fn save_columns(app: &AppWindow, view: &Rc<RefCell<View>>) {
    let columns = read_columns(app);
    let manager = view.borrow().manager.clone();
    manager.save_columns(columns);
}
