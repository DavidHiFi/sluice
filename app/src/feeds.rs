//! The feeds and rules window.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use sluice_core::Manager;
use sluice_core::rss::{self, Rule};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{AppWindow, FeedBox, FeedRow, RuleRow, View, toast};

const NO_CATEGORY: &str = "No category";

fn model<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    Rc::new(VecModel::from(rows)).into()
}

/// Feed addresses can carry a private key, so only the site is shown.
fn site(url: &str) -> String {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default()
}

fn feed_rows(manager: &Manager, watched: &[String]) -> anyhow::Result<Vec<FeedRow>> {
    let problems = rss::state(manager.data_dir()).problems;
    Ok(rss::feeds(manager.data_dir())?
        .into_iter()
        .map(|f| FeedRow {
            name: if f.folder.is_empty() { f.name } else { format!("{} / {}", f.folder, f.name) }.into(),
            site: site(&f.url).into(),
            problem: problems.get(&f.url).cloned().unwrap_or_default().into(),
            watched: watched.contains(&f.url),
            url: f.url.into(),
        })
        .collect())
}

fn describe(rule: &Rule) -> String {
    let what = if rule.must_contain.trim().is_empty() { "Everything" } else { rule.must_contain.trim() };
    let feeds = match rule.affected_feeds.len() {
        0 => "no feeds picked".to_string(),
        1 => "1 feed".to_string(),
        n => format!("{n} feeds"),
    };
    format!("{what}, {feeds}")
}

fn last_check(manager: &Manager) -> String {
    let state = rss::state(manager.data_dir());
    let Some(at) = chrono::DateTime::from_timestamp_millis(state.last_check).filter(|_| state.last_check > 0) else {
        return "Not checked yet.".into();
    };
    let at = at.with_timezone(&chrono::Local).format("%-d %b, %-I:%M %P");
    let failed = match state.problems.len() {
        0 => String::new(),
        1 => " 1 problem, shown below.".into(),
        n => format!(" {n} problems, shown below."),
    };
    format!("Last checked {at}. Added {}.{failed}", state.added)
}

fn refresh(app: &AppWindow, manager: &Manager) {
    let b = app.global::<FeedBox>();
    let shown = (|| -> anyhow::Result<()> {
        let problems = rss::state(manager.data_dir()).problems;
        b.set_feeds(model(feed_rows(manager, &[])?));
        b.set_rules(model(
            rss::rules(manager.data_dir())?
                .into_iter()
                .map(|(name, rule)| RuleRow {
                    about: describe(&rule).into(),
                    problem: problems.get(&name).cloned().unwrap_or_default().into(),
                    enabled: rule.enabled,
                    name: name.into(),
                })
                .collect(),
        ));
        Ok(())
    })();
    b.set_status(match shown {
        Ok(()) => last_check(manager).into(),
        Err(e) => e.to_string().into(),
    });
}

fn edit(app: &AppWindow, manager: &Manager, name: &str, rule: Rule) {
    let b = app.global::<FeedBox>();
    let mut categories = vec![SharedString::from(NO_CATEGORY)];
    categories.extend(manager.categories().iter().map(|c| SharedString::from(c.name.as_str())));
    let wanted = rule.torrent_params.category.trim();
    if !wanted.is_empty() && !categories.iter().any(|c| c.eq_ignore_ascii_case(wanted)) {
        categories.push(wanted.into());
    }
    let at = categories.iter().position(|c| c.eq_ignore_ascii_case(wanted)).unwrap_or(0);
    b.set_categories(model(categories));
    b.set_category(at as i32);
    b.set_choices(model(feed_rows(manager, &rule.affected_feeds).unwrap_or_default()));
    b.set_was(name.into());
    b.set_name(name.into());
    b.set_want(rule.must_contain.as_str().into());
    b.set_avoid(rule.must_not_contain.as_str().into());
    b.set_episodes(rule.episode_filter.as_str().into());
    b.set_wait_days(rule.ignore_days.to_string().into());
    b.set_folder(rule.torrent_params.save_path.as_str().into());
    b.set_pattern(rule.use_regex);
    b.set_once(rule.smart_filter);
    b.set_paused(rule.torrent_params.stopped);
    b.set_error(SharedString::new());
    b.set_editing(true);
}

fn save(app: &AppWindow, manager: &Manager) -> anyhow::Result<()> {
    let b = app.global::<FeedBox>();
    let was = b.get_was().to_string();
    // Starting from the saved rule keeps its history and anything this window does not show.
    let mut rule = rss::rules(manager.data_dir())?.remove(&was).unwrap_or_default();
    rule.must_contain = b.get_want().trim().into();
    rule.must_not_contain = b.get_avoid().trim().into();
    rule.episode_filter = b.get_episodes().trim().into();
    rule.ignore_days = match b.get_wait_days().trim() {
        "" => 0,
        days => days.parse::<u16>().map_err(|_| anyhow::anyhow!("the days to wait must be a number"))?.into(),
    };
    rule.use_regex = b.get_pattern();
    rule.smart_filter = b.get_once();
    rule.torrent_params.stopped = b.get_paused();
    rule.torrent_params.save_path = b.get_folder().trim().into();
    rule.torrent_params.category = match b.get_category() {
        0 => String::new(),
        at => b.get_categories().row_data(at as usize).unwrap_or_default().to_string(),
    };
    rule.affected_feeds = b.get_choices().iter().filter(|f| f.watched).map(|f| f.url.to_string()).collect();
    rss::save_rule(manager.data_dir(), Some(was.as_str()).filter(|w| !w.is_empty()), &b.get_name(), rule)
}

pub fn wire(app: &AppWindow, view: &Rc<RefCell<View>>) {
    let b = app.global::<FeedBox>();
    /// Runs a change, then shows the new lists or what went wrong.
    macro_rules! on {
        ($hook:ident, |$app:ident, $manager:ident $(, $arg:ident)*| $body:expr) => {{
            let (weak, view) = (app.as_weak(), view.clone());
            b.$hook(move |$($arg),*| {
                let Some($app) = weak.upgrade() else { return };
                let $manager: Arc<Manager> = view.borrow().manager.clone();
                let result: anyhow::Result<()> = $body;
                match result {
                    Ok(()) => refresh(&$app, &$manager),
                    Err(e) => toast(&$app, &view, e.to_string(), 4),
                }
            });
        }};
    }
    on!(on_show, |app, _manager| {
        let b = app.global::<FeedBox>();
        b.set_editing(false);
        b.set_open(true);
        Ok(())
    });
    on!(on_add_feed, |app, manager| {
        let b = app.global::<FeedBox>();
        rss::add_feed(manager.data_dir(), &b.get_new_name(), &b.get_new_url()).map(|()| {
            b.set_new_name(SharedString::new());
            b.set_new_url(SharedString::new());
        })
    });
    on!(on_remove_feed, |app, manager, url| rss::remove_feed(manager.data_dir(), &url));
    on!(on_remove_rule, |app, manager, name| rss::remove_rule(manager.data_dir(), &name));
    on!(on_toggle_rule, |app, manager, name, enabled| {
        rss::rules(manager.data_dir()).and_then(|mut all| match all.remove(name.as_str()) {
            Some(rule) => rss::save_rule(manager.data_dir(), Some(&name), &name, Rule { enabled, ..rule }),
            None => Ok(()),
        })
    });
    on!(on_new_rule, |app, manager| {
        edit(&app, &manager, "", Rule::default());
        Ok(())
    });
    on!(on_edit_rule, |app, manager, name| {
        rss::rules(manager.data_dir()).map(|mut all| {
            if let Some(rule) = all.remove(name.as_str()) {
                edit(&app, &manager, &name, rule);
            }
        })
    });
    on!(on_save_rule, |app, manager| {
        let b = app.global::<FeedBox>();
        match save(&app, &manager) {
            Ok(()) => b.set_editing(false),
            Err(e) => b.set_error(e.to_string().into()),
        }
        Ok(())
    });

    {
        let weak = app.as_weak();
        b.on_watch(move |index, watched| {
            let Some(app) = weak.upgrade() else { return };
            let choices = app.global::<FeedBox>().get_choices();
            if let Some(row) = choices.row_data(index as usize) {
                choices.set_row_data(index as usize, FeedRow { watched, ..row });
            }
        });
    }
    {
        let (weak, view) = (app.as_weak(), view.clone());
        b.on_check(move || {
            let Some(app) = weak.upgrade() else { return };
            let b = app.global::<FeedBox>();
            b.set_busy(true);
            b.set_status("Checking the feeds".into());
            let manager = view.borrow().manager.clone();
            let weak = weak.clone();
            tokio::spawn(async move {
                let result = rss::check(&manager).await;
                let _ = weak.upgrade_in_event_loop(move |app| {
                    refresh(&app, &manager);
                    let b = app.global::<FeedBox>();
                    b.set_busy(false);
                    if let Err(e) = result {
                        b.set_status(e.to_string().into());
                    }
                });
            });
        });
    }
}
