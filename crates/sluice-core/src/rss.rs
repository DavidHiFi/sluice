//! Feeds that bring torrents in by themselves: reading the feeds, deciding which items a
//! rule wants, and adding those to the download list.
//!
//! Feeds and rules keep the file layout they were imported in, and fields this code does
//! not know are written back untouched.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Local, Utc};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::manager::{AddRequest, Manager};
use crate::model::SourceKind;
use crate::search_plugins::redact_secrets;
use crate::util::now_ms;

const MAX_FEED_BYTES: usize = 8 * 1024 * 1024;
/// More than any set of feeds shows at once, so nothing still listed is forgotten.
const MAX_REMEMBERED: usize = 20_000;

/// Held for every read-change-write of the files below.
static FILES: Mutex<()> = Mutex::new(());
/// Held for a whole check, so two never add the same item.
static CHECKING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Feed {
    /// Folders above it, joined with `/`. Empty at the top level.
    pub folder: String,
    pub name: String,
    pub url: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Rule {
    pub enabled: bool,
    /// Lower goes first.
    pub priority: i64,
    pub use_regex: bool,
    pub must_contain: String,
    pub must_not_contain: String,
    pub episode_filter: String,
    /// Addresses of the feeds it watches. None means it does nothing.
    pub affected_feeds: Vec<String>,
    /// Days to wait after a match before taking another.
    pub ignore_days: i64,
    pub last_match: String,
    /// Take each episode once.
    pub smart_filter: bool,
    pub previously_matched_episodes: Vec<String>,
    pub torrent_params: RuleTarget,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

impl Default for Rule {
    fn default() -> Self {
        Self {
            enabled: true,
            priority: 0,
            use_regex: false,
            must_contain: String::new(),
            must_not_contain: String::new(),
            episode_filter: String::new(),
            affected_feeds: Vec::new(),
            ignore_days: 0,
            last_match: String::new(),
            smart_filter: false,
            previously_matched_episodes: Vec::new(),
            torrent_params: RuleTarget::default(),
            other: Map::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RuleTarget {
    pub category: String,
    pub save_path: String,
    /// Add it without starting it.
    pub stopped: bool,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedItem {
    pub id: String,
    pub title: String,
    /// `None` for news that has no torrent.
    pub torrent: Option<String>,
}

/// What the last check did, kept so the window can show it after a restart.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FeedState {
    pub last_check: i64,
    pub added: usize,
    /// Feed address or rule name, and what went wrong.
    pub problems: BTreeMap<String, String>,
    /// Item ids already taken, with when.
    taken: BTreeMap<String, i64>,
}

fn files() -> MutexGuard<'static, ()> {
    FILES.lock().unwrap_or_else(|e| e.into_inner())
}

fn path(data_dir: &Path, name: &str) -> PathBuf {
    data_dir.join("rss").join(name)
}

/// A missing file is an empty one. A damaged one is an error, so it is never saved over.
fn read<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("{} is damaged", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}

fn write<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension("json.new");
    std::fs::write(&temp, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(&temp, path)?;
    Ok(())
}

pub fn feeds(data_dir: &Path) -> Result<Vec<Feed>> {
    let tree: Map<String, Value> = read(&path(data_dir, "feeds.json"))?;
    let mut out = Vec::new();
    collect_feeds(&tree, "", &mut out);
    Ok(out)
}

fn collect_feeds(tree: &Map<String, Value>, folder: &str, out: &mut Vec<Feed>) {
    for (name, value) in tree {
        if let Some(url) = feed_url(value) {
            out.push(Feed { folder: folder.into(), name: name.clone(), url: url.into() });
        } else if let Value::Object(inner) = value {
            let folder = if folder.is_empty() { name.clone() } else { format!("{folder}/{name}") };
            collect_feeds(inner, &folder, out);
        }
    }
}

fn feed_url(value: &Value) -> Option<&str> {
    value.as_str().or_else(|| value.get("url")?.as_str()).filter(|u| !u.trim().is_empty())
}

pub fn add_feed(data_dir: &Path, name: &str, url: &str) -> Result<()> {
    let url = url.trim();
    let parsed = url::Url::parse(url).map_err(|_| anyhow!("that is not a web address"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("a feed address starts with http or https");
    }
    let name = match name.trim() {
        "" => parsed.host_str().unwrap_or(url).to_string(),
        name => name.to_string(),
    };
    let _files = files();
    let file = path(data_dir, "feeds.json");
    let mut tree: Map<String, Value> = read(&file)?;
    let mut known = Vec::new();
    collect_feeds(&tree, "", &mut known);
    if known.iter().any(|f| f.url == url) {
        bail!("that feed is already on the list");
    }
    if tree.contains_key(&name) {
        bail!("another feed or folder already has that name");
    }
    tree.insert(name, serde_json::json!({ "url": url }));
    write(&file, &tree)
}

pub fn remove_feed(data_dir: &Path, url: &str) -> Result<()> {
    fn prune(tree: &mut Map<String, Value>, url: &str) {
        tree.retain(|_, value| {
            if let Some(found) = feed_url(value) {
                return found != url;
            }
            if let Value::Object(inner) = value {
                let had = !inner.is_empty();
                prune(inner, url);
                return !(had && inner.is_empty());
            }
            true
        });
    }
    let _files = files();
    let file = path(data_dir, "feeds.json");
    let mut tree: Map<String, Value> = read(&file)?;
    prune(&mut tree, url);
    write(&file, &tree)
}

pub fn rules(data_dir: &Path) -> Result<BTreeMap<String, Rule>> {
    read(&path(data_dir, "download_rules.json"))
}

/// Saves one rule. `was` is its old name when it is being renamed.
pub fn save_rule(data_dir: &Path, was: Option<&str>, name: &str, rule: Rule) -> Result<()> {
    let name = name.trim();
    if name.is_empty() {
        bail!("the rule needs a name");
    }
    Matcher::new(&rule)?;
    let _files = files();
    let file = path(data_dir, "download_rules.json");
    let mut all: BTreeMap<String, Rule> = read(&file)?;
    if was != Some(name) && all.contains_key(name) {
        bail!("another rule already has that name");
    }
    if let Some(was) = was {
        all.remove(was);
    }
    all.insert(name.to_string(), rule);
    write(&file, &all)
}

pub fn remove_rule(data_dir: &Path, name: &str) -> Result<()> {
    let _files = files();
    let file = path(data_dir, "download_rules.json");
    let mut all: BTreeMap<String, Rule> = read(&file)?;
    all.remove(name);
    write(&file, &all)
}

pub fn state(data_dir: &Path) -> FeedState {
    read(&path(data_dir, "state.json")).unwrap_or_default()
}

pub fn parse(xml: &str) -> Result<Vec<FeedItem>> {
    let options = roxmltree::ParsingOptions { allow_dtd: true, nodes_limit: 500_000, ..Default::default() };
    let doc = roxmltree::Document::parse_with_options(xml.trim_start_matches('\u{feff}').trim_start(), options)
        .map_err(|e| anyhow!("that address did not answer with a feed ({e})"))?;
    let root = doc.root_element().tag_name().name().to_ascii_lowercase();
    if !matches!(root.as_str(), "rss" | "feed" | "rdf") {
        bail!("that address did not answer with a feed");
    }
    Ok(doc
        .descendants()
        .filter(|n| matches!(n.tag_name().name(), "item" | "entry"))
        .map(|node| {
            let text = |name: &str| {
                node.children()
                    .find(|c| c.tag_name().name().eq_ignore_ascii_case(name))
                    .and_then(|c| c.text())
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
            };
            let torrent = torrent_link(node);
            let title = text("title").unwrap_or_default().to_string();
            let id = text("guid").or_else(|| text("id")).or(torrent.as_deref()).or_else(|| text("link"));
            FeedItem { id: id.unwrap_or(&title).to_string(), title, torrent }
        })
        .collect())
}

fn torrent_link(item: roxmltree::Node) -> Option<String> {
    let mut found: [Option<String>; 3] = [None, None, None];
    for node in item.descendants() {
        let name = node.tag_name().name().to_ascii_lowercase();
        let address = match name.as_str() {
            "enclosure" => node.attribute("url"),
            "link" => node.attribute("href").or_else(|| node.text()),
            "magneturi" => node.text(),
            _ => None,
        };
        let Some(address) = address.map(str::trim) else { continue };
        let typed = node.attribute("type") == Some("application/x-bittorrent");
        let web = address.starts_with("http://") || address.starts_with("https://");
        let rank = if web && typed {
            0
        } else if web && looks_like_torrent(address) {
            1
        } else if address.starts_with("magnet:?") {
            2
        } else {
            continue;
        };
        found[rank].get_or_insert_with(|| address.to_string());
    }
    found.into_iter().flatten().next()
}

fn looks_like_torrent(address: &str) -> bool {
    let path = address.split(['?', '#']).next().unwrap_or_default().trim_end_matches('/').to_ascii_lowercase();
    path.ends_with(".torrent") || path.ends_with("/torrent")
}

/// A rule's words and episode list, ready to try on titles.
pub struct Matcher {
    want: Vec<Vec<Regex>>,
    avoid: Vec<Vec<Regex>>,
    episodes: Option<EpisodeList>,
}

impl Matcher {
    pub fn new(rule: &Rule) -> Result<Self> {
        let compile = |text: &str| -> Result<Vec<Vec<Regex>>> {
            if text.trim().is_empty() {
                return Ok(Vec::new());
            }
            if rule.use_regex {
                return Ok(vec![vec![pattern(text).map_err(|_| anyhow!("\"{text}\" is not a valid pattern"))?]]);
            }
            text.split('|')
                .map(str::trim)
                .filter(|choice| !choice.is_empty())
                .map(|choice| {
                    choice
                        .split_whitespace()
                        .map(|word| {
                            let word = regex::escape(word).replace(r"\*", ".*").replace(r"\?", ".");
                            pattern(&word).map_err(|_| anyhow!("\"{choice}\" is too long"))
                        })
                        .collect()
                })
                .collect()
        };
        Ok(Self {
            want: compile(&rule.must_contain)?,
            avoid: compile(&rule.must_not_contain)?,
            episodes: match rule.episode_filter.trim() {
                "" => None,
                text => Some(EpisodeList::parse(text)?),
            },
        })
    }

    pub fn wants(&self, title: &str) -> bool {
        let any = |choices: &[Vec<Regex>]| choices.iter().any(|words| words.iter().all(|w| w.is_match(title)));
        (self.want.is_empty() || any(&self.want))
            && !any(&self.avoid)
            && self.episodes.as_ref().is_none_or(|list| list.has(title))
    }
}

fn pattern(text: &str) -> Result<Regex, regex::Error> {
    RegexBuilder::new(text).case_insensitive(true).build()
}

/// `1x2;5-8;10-;` : season 1, episodes 2, 5 to 8, and 10 onwards (later seasons too).
struct EpisodeList {
    season: u32,
    ranges: Vec<(u32, Option<u32>)>,
}

impl EpisodeList {
    fn parse(text: &str) -> Result<Self> {
        let parsed = || {
            let (season, list) = text.split_once(['x', 'X'])?;
            let ranges = list
                .split(';')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(|part| match part.split_once('-') {
                    None => part.parse().ok().map(|n| (n, Some(n))),
                    Some((from, to)) if to.trim().is_empty() => Some((from.trim().parse().ok()?, None)),
                    Some((from, to)) => Some((from.trim().parse().ok()?, Some(to.trim().parse().ok()?))),
                })
                .collect::<Option<Vec<_>>>()?;
            (!ranges.is_empty()).then_some(Self { season: season.trim().parse().ok()?, ranges })
        };
        parsed().ok_or_else(|| anyhow!("write the episodes like 1x2;5-8;10-;"))
    }

    fn has(&self, title: &str) -> bool {
        let Some((season, episode)) = season_episode(title) else { return false };
        self.ranges.iter().any(|(from, to)| match to {
            Some(to) => season == self.season && (*from..=*to).contains(&episode),
            None => season > self.season || (season == self.season && episode >= *from),
        })
    }
}

fn season_episode(title: &str) -> Option<(u32, u32)> {
    static SHAPES: LazyLock<[Regex; 2]> = LazyLock::new(|| {
        [r"\bs(\d{1,4})[ ._-]*e(\d{1,4})", r"\b(\d{1,3})x(\d{1,4})\b"].map(|p| pattern(p).expect("fixed pattern"))
    });
    SHAPES.iter().find_map(|shape| {
        let found = shape.captures(title)?;
        Some((found[1].parse().ok()?, found[2].parse().ok()?))
    })
}

/// What to remember an episode by: `1x2`, or its date for daily shows. A repaired release
/// counts as its own episode, so it is still taken once.
fn episode_key(title: &str) -> Option<String> {
    static DATE: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"\b((?:19|20)\d\d)[ ._-](\d{1,2})[ ._-](\d{1,2})\b").expect("fixed pattern"));
    static REPAIRED: LazyLock<Regex> = LazyLock::new(|| pattern(r"\b(?:repack|proper)\b").expect("fixed pattern"));
    let key = match season_episode(title) {
        Some((season, episode)) => format!("{season}x{episode}"),
        None => {
            let date = DATE.captures(title)?;
            format!("{}-{:0>2}-{:0>2}", &date[1], &date[2], &date[3])
        }
    };
    Some(if REPAIRED.is_match(title) { format!("{key}-REPACK") } else { key })
}

fn waiting(rule: &Rule, now: DateTime<Utc>) -> bool {
    rule.ignore_days > 0
        && DateTime::parse_from_rfc2822(&rule.last_match)
            .is_ok_and(|last| (now - last.with_timezone(&Utc)).num_days() < rule.ignore_days)
}

fn client(redirects: reqwest::redirect::Policy) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36")
        .redirect(redirects)
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(45))
        .build()?)
}

/// Reads one feed now.
pub async fn fetch(address: &str) -> Result<Vec<FeedItem>> {
    let get = async {
        let mut answer = client(reqwest::redirect::Policy::limited(10))?.get(address).send().await?.error_for_status()?;
        let mut body = Vec::new();
        while let Some(chunk) = answer.chunk().await? {
            if body.len() + chunk.len() > MAX_FEED_BYTES {
                bail!("that feed is too big to read");
            }
            body.extend_from_slice(&chunk);
        }
        parse(&String::from_utf8_lossy(&body))
    };
    // Feed addresses can carry a private key, so it never reaches a message.
    get.await.map_err(|e| match e.downcast::<reqwest::Error>() {
        Ok(e) => anyhow!("{}", e.without_url()),
        Err(e) => anyhow!("{}", redact_secrets(&e.to_string())),
    })
}

/// Some sites answer a torrent address by sending the browser to a magnet link, which a
/// plain download cannot follow.
async fn follow_to_magnet(link: &str) -> String {
    let Ok(client) = client(reqwest::redirect::Policy::none()) else { return link.into() };
    let mut at = link.to_string();
    for _ in 0..5 {
        let Ok(answer) = client.get(&at).send().await else { break };
        let Some(next) = answer.headers().get("location").and_then(|v| v.to_str().ok()) else { break };
        if next.starts_with("magnet:?") {
            return next.to_string();
        }
        let Ok(next) = answer.url().join(next) else { break };
        at = next.to_string();
    }
    link.into()
}

/// Reads every feed a switched-on rule watches and adds what the rules want. Returns how
/// many were added.
pub async fn check(manager: &Arc<Manager>) -> Result<usize> {
    let Ok(_one) = CHECKING.try_lock() else { bail!("the feeds are already being checked") };
    let data_dir = manager.data_dir().to_path_buf();
    let mut problems = BTreeMap::new();
    let mut active: Vec<(String, Rule, Matcher)> = Vec::new();
    for (name, rule) in rules(&data_dir)? {
        if !rule.enabled {
            continue;
        }
        match Matcher::new(&rule) {
            Ok(matcher) => active.push((name, rule, matcher)),
            Err(e) => {
                problems.insert(name, e.to_string());
            }
        }
    }
    active.sort_by_key(|(_, rule, _)| rule.priority);
    let before: FeedState = read(&path(&data_dir, "state.json"))?;
    let mut taken = before.taken.clone();
    let mut added = 0;

    for feed in feeds(&data_dir)? {
        if !active.iter().any(|(_, rule, _)| rule.affected_feeds.contains(&feed.url)) {
            continue;
        }
        let items = match fetch(&feed.url).await {
            Ok(items) => items,
            Err(e) => {
                problems.insert(feed.url, e.to_string());
                continue;
            }
        };
        for item in items {
            let Some(link) = &item.torrent else { continue };
            if taken.contains_key(&item.id) {
                continue;
            }
            let episode = episode_key(&item.title);
            let wanted = active.iter_mut().find(|(_, rule, matcher)| {
                rule.affected_feeds.contains(&feed.url)
                    && !waiting(rule, Utc::now())
                    && matcher.wants(&item.title)
                    && !(rule.smart_filter
                        && episode.as_ref().is_some_and(|e| rule.previously_matched_episodes.contains(e)))
            });
            let Some((name, rule, _)) = wanted else { continue };
            let url = if link.starts_with("magnet:?") { link.clone() } else { follow_to_magnet(link).await };
            let target = &rule.torrent_params;
            let category = manager.categories().into_iter().find(|c| c.name.eq_ignore_ascii_case(&target.category));
            let request = AddRequest {
                url,
                kind: SourceKind::Torrent,
                folder: Some(target.save_path.clone()).filter(|p| !p.trim().is_empty()),
                category_id: category.map(|c| c.id),
                start: !target.stopped,
                ..Default::default()
            };
            if let Err(e) = manager.add(request) {
                problems.insert(name.clone(), redact_secrets(&e.to_string()));
                continue;
            }
            added += 1;
            taken.insert(item.id.clone(), now_ms());
            rule.last_match = Local::now().to_rfc2822();
            if let Some(episode) = episode.filter(|_| rule.smart_filter) {
                rule.previously_matched_episodes.push(episode);
            }
            // Saved at once: a crash half way must not bring the same things in twice.
            remember(&data_dir, name, rule)?;
            save_state(&data_dir, &FeedState { taken: taken.clone(), ..before.clone() })?;
        }
    }
    if taken.len() > MAX_REMEMBERED {
        let mut by_age: Vec<_> = taken.into_iter().collect();
        by_age.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
        by_age.truncate(MAX_REMEMBERED);
        taken = by_age.into_iter().collect();
    }
    save_state(&data_dir, &FeedState { last_check: now_ms(), added, problems, taken })?;
    Ok(added)
}

fn save_state(data_dir: &Path, state: &FeedState) -> Result<()> {
    let _files = files();
    write(&path(data_dir, "state.json"), state)
}

/// Writes back only what a match changes, so an edit made during the check is kept.
fn remember(data_dir: &Path, name: &str, matched: &Rule) -> Result<()> {
    let _files = files();
    let file = path(data_dir, "download_rules.json");
    let mut all: BTreeMap<String, Rule> = read(&file)?;
    if let Some(rule) = all.get_mut(name) {
        rule.last_match = matched.last_match.clone();
        rule.previously_matched_episodes = matched.previously_matched_episodes.clone();
        write(&file, &all)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(want: &str) -> Rule {
        Rule { must_contain: want.into(), ..Rule::default() }
    }

    fn wants(rule: &Rule, title: &str) -> bool {
        Matcher::new(rule).unwrap().wants(title)
    }

    #[test]
    fn words_choices_and_wildcards() {
        assert!(wants(&rule("show 1080p"), "The.Show.S01E02.1080p.WEB"));
        assert!(!wants(&rule("show 1080p"), "The.Show.S01E02.720p.WEB"));
        assert!(wants(&rule("720p | 1080p"), "Show 1080P"));
        assert!(wants(&rule("s0?e*web"), "Show.S01E02.WEB"));
        assert!(wants(&rule(""), "anything"));
        assert!(!wants(&rule("a.b"), "axb"), "a dot is only a dot");
        let avoid = Rule { must_not_contain: "cam | hdts".into(), ..rule("film") };
        assert!(wants(&avoid, "Film 2160p") && !wants(&avoid, "Film HDTS"));
    }

    #[test]
    fn patterns_and_a_broken_one() {
        let iso = Rule { use_regex: true, ..rule(r"^ubuntu-\d\d\.04(\.\d+)?-desktop-amd64\.iso\.torrent$") };
        assert!(wants(&iso, "ubuntu-26.04.1-desktop-amd64.iso.torrent"));
        assert!(!wants(&iso, "ubuntu-26.10-desktop-amd64.iso.torrent"));
        assert!(Matcher::new(&Rule { use_regex: true, ..rule("(") }).is_err());
    }

    #[test]
    fn episode_lists() {
        let list = Rule { episode_filter: "1x2;5-8;10-;".into(), ..rule("") };
        for (title, hit) in [
            ("Show S01E02", true),
            ("Show 1x03", false),
            ("Show s01e08", true),
            ("Show S01E09", false),
            ("Show S01E40", true),
            ("Show S02E01", true),
            ("Show 1920x1080", false),
        ] {
            assert_eq!(wants(&list, title), hit, "{title}");
        }
        assert!(Matcher::new(&Rule { episode_filter: "two".into(), ..rule("") }).is_err());
        assert_eq!(episode_key("Show.S01E02.PROPER").as_deref(), Some("1x2-REPACK"));
        assert_eq!(episode_key("Daily 2026.12.7 720p").as_deref(), Some("2026-12-07"));
        assert_eq!(episode_key("A film 2026 1080p"), None);
    }

    #[test]
    fn links_from_the_usual_kinds_of_feed() {
        let items = parse(
            r#"<?xml version="1.0"?><!DOCTYPE rss><rss xmlns:torrent="http://xmlns.ezrss.it/0.1/"><channel>
            <item><title>Enclosure</title><guid>g1</guid><link>https://x.test/page</link>
              <enclosure url="https://x.test/get/1" type="application/x-bittorrent"/></item>
            <item><title>Magnet &amp; page</title><link>https://x.test/page</link>
              <torrent:magnetURI><![CDATA[magnet:?xt=urn:btih:aa&dn=b]]></torrent:magnetURI></item>
            <item><title>File</title><link>https://x.test/a.torrent?k=1</link></item>
            <item><title>News</title><link>https://x.test/news</link></item>
            </channel></rss>"#,
        )
        .unwrap();
        let links: Vec<_> = items.iter().map(|i| i.torrent.as_deref()).collect();
        assert_eq!(
            links,
            [Some("https://x.test/get/1"), Some("magnet:?xt=urn:btih:aa&dn=b"), Some("https://x.test/a.torrent?k=1"), None]
        );
        assert_eq!((items[0].id.as_str(), items[1].title.as_str()), ("g1", "Magnet & page"));
        let atom = r#"<feed xmlns="http://www.w3.org/2005/Atom"><entry><id>e</id><title>T</title>
            <link href="magnet:?xt=urn:btih:bb"/></entry></feed>"#;
        assert_eq!(parse(atom).unwrap()[0].torrent.as_deref(), Some("magnet:?xt=urn:btih:bb"));
        assert!(parse("<html><body>Blocked</body></html>").is_err());
    }

    #[test]
    fn imported_files_keep_what_we_do_not_know() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("rss")).unwrap();
        let file = path(dir.path(), "feeds.json");
        std::fs::write(&file, r#"{"TV":{"One":{"uid":"{1}","url":"https://a.test/"}},"Two":"https://b.test/"}"#).unwrap();
        add_feed(dir.path(), "Three", "https://c.test/rss").unwrap();
        assert!(add_feed(dir.path(), "Again", "https://a.test/").is_err());
        assert_eq!(feeds(dir.path()).unwrap().len(), 3);
        assert!(std::fs::read_to_string(&file).unwrap().contains("{1}"));
        remove_feed(dir.path(), "https://a.test/").unwrap();
        let mut left: Vec<String> = feeds(dir.path()).unwrap().into_iter().map(|f| f.name).collect();
        left.sort();
        assert_eq!(left, ["Three", "Two"]);

        let file = path(dir.path(), "download_rules.json");
        std::fs::write(&file, r#"{"R":{"enabled":false,"useRegex":true,"odd":7,"torrentParams":{"tags":["x"]}}}"#).unwrap();
        let rule = rules(dir.path()).unwrap().remove("R").unwrap();
        save_rule(dir.path(), Some("R"), "Renamed", Rule { enabled: true, ..rule }).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("\"odd\": 7") && text.contains("\"tags\"") && text.contains("Renamed"));
        std::fs::write(&file, "{broken").unwrap();
        assert!(remove_rule(dir.path(), "R").is_err(), "a damaged file is not saved over");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{broken");
    }

    /// Serves one feed, then checks what lands on the list.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rule_takes_each_wanted_item_once() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/rss", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let item = |title: &str, hash: char| {
                let hash = hash.to_string().repeat(40);
                format!("<item><title>{title}</title><link>magnet:?xt=urn:btih:{hash}</link></item>")
            };
            let body = format!(
                "<rss><channel>{}{}{}</channel></rss>",
                item("Show S01E01 1080p", 'a'),
                item("Show 1x01 1080p other group", 'b'),
                item("Else S01E01 1080p", 'c')
            );
            while let Ok((mut socket, _)) = listener.accept().await {
                let _ = socket.read(&mut [0u8; 4096]).await;
                let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = socket.write_all(format!("{head}{body}").as_bytes()).await;
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let manager = Manager::open(dir.path().to_path_buf()).unwrap();
        add_feed(dir.path(), "Local", &address).unwrap();
        let target =
            RuleTarget { save_path: dir.path().join("tv").to_string_lossy().into(), stopped: true, ..Default::default() };
        let wanted =
            Rule { affected_feeds: vec![address], smart_filter: true, torrent_params: target, ..rule("show 1080p") };
        save_rule(dir.path(), None, "Show", wanted).unwrap();

        assert_eq!(check(&manager).await.unwrap(), 1, "the second group's copy of the episode is skipped");
        assert_eq!(check(&manager).await.unwrap(), 0, "nothing comes in twice");
        let list = manager.list();
        assert_eq!(list.len(), 1);
        assert!(list[0].folder.ends_with("tv"));
        assert_eq!(rules(dir.path()).unwrap()["Show"].previously_matched_episodes, ["1x1"]);
        assert!(state(dir.path()).problems.is_empty());
    }
}
