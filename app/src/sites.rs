//! Turns what each site answered into the rows and the one-line summary the search page shows.
use std::rc::Rc;

use sluice_core::search_plugins::SiteStatus;
use slint::VecModel;

use crate::{SiteRow, TorrentBox};

pub fn tone(state: &str) -> i32 {
    match state {
        "running" => 0,
        "ok" => 1,
        "empty" => 2,
        _ => 3,
    }
}

pub fn about(s: &SiteStatus) -> String {
    match (tone(&s.state), s.count) {
        (0, 0) => "Still searching".into(),
        (0, n) => format!("{n} so far"),
        (1, 1) => "1 result".into(),
        (1, n) => format!("{n} results"),
        (2, _) => "Nothing found".into(),
        _ if s.message.is_empty() => "Did not answer".into(),
        _ => s.message.clone(),
    }
}

/// A server that reports each of its sites is left out itself, so nothing counts twice.
fn single_sites(statuses: &[SiteStatus]) -> Vec<&SiteStatus> {
    let has_sites = |id: &str| statuses.iter().any(|s| s.id.strip_prefix(id).is_some_and(|rest| rest.starts_with(':')));
    let mut list: Vec<&SiteStatus> = statuses.iter().filter(|s| !has_sites(&s.id)).collect();
    // Answers first, biggest on top, then the ones still going, then nothing found, then failures.
    let rank = |s: &SiteStatus| [1, 0, 2, 3][tone(&s.state) as usize];
    list.sort_by(|a, b| {
        rank(a).cmp(&rank(b)).then(b.count.cmp(&a.count)).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    list
}

fn summary(list: &[&SiteStatus]) -> String {
    let count = |t: i32| list.iter().filter(|s| tone(&s.state) == t).count();
    let (waiting, failed) = (count(0), count(3));
    let answered = list.len() - waiting - failed;
    let mut text = format!("{answered} of {} sites answered", list.len());
    if failed > 0 {
        text += &format!(", {failed} failed");
    }
    if waiting > 0 {
        text += &format!(", {waiting} still searching");
    }
    text
}

pub fn show(t: &TorrentBox, statuses: &[SiteStatus]) {
    let list = single_sites(statuses);
    if !list.is_empty() {
        t.set_status_summary(summary(&list).into());
    }
    let rows: Vec<SiteRow> = list
        .iter()
        .map(|s| SiteRow { name: s.name.as_str().into(), about: about(s).into(), tone: tone(&s.state) })
        .collect();
    t.set_sites(Rc::new(VecModel::from(rows)).into());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(id: &str, state: &str, count: usize) -> SiteStatus {
        SiteStatus { id: id.into(), name: id.into(), state: state.into(), count, message: String::new() }
    }

    #[test]
    fn a_server_with_its_own_sites_is_not_counted_twice() {
        let all = [
            site("yts", "timeout", 0),
            site("native_prowlarr", "ok", 9),
            site("native_prowlarr:1", "ok", 9),
            site("nyaa", "running", 0),
            site("rutor", "empty", 0),
        ];
        let list = single_sites(&all);
        let order: Vec<&str> = list.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(order, ["native_prowlarr:1", "nyaa", "rutor", "yts"]);
        assert_eq!(summary(&list), "2 of 4 sites answered, 1 failed, 1 still searching");
    }
}
