//! Unified torrent search: windowless nova3 Python plugins plus native Prowlarr and Jackett.
//! Dedupes by info hash and redacts API keys from anything shown or logged.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::settings::SearchSettings;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchHit {
    pub name: String,
    /// Magnet link, HTTP .torrent URL, or plugin download URL.
    pub link: String,
    /// Size in bytes (-1 or 0 when unknown).
    pub size: i64,
    /// Seeders (-1 when unknown).
    pub seeders: i64,
    /// Leechers (-1 when unknown).
    pub leechers: i64,
    /// Display name of the plugin/indexer.
    pub engine: String,
    /// Plugin short id (e.g. "yts", "prowlarr") or site URL.
    pub engine_id: String,
    /// Description page URL, if provided.
    pub desc_link: String,
    /// Publish timestamp (unix seconds) or formatted date string.
    pub pub_date: String,
    /// Extracted 40-char hex info hash if present (used for deduplication & copy-hash).
    pub info_hash: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SiteStatus {
    pub id: String,
    pub name: String,
    /// "running" | "ok" | "empty" | "error" | "timeout"
    pub state: String,
    pub count: usize,
    pub message: String,
}

impl SiteStatus {
    fn new(id: &str, name: &str, state: &str, count: usize, message: impl Into<String>) -> Self {
        Self { id: id.into(), name: name.into(), state: state.into(), count, message: message.into() }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchResponse {
    pub hits: Vec<SearchHit>,
    pub statuses: Vec<SiteStatus>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub url: String,
    pub categories: Vec<String>,
    pub enabled: bool,
    /// "nova3" | "native"
    pub kind: String,
    pub has_download: bool,
}

pub fn search_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("search").join("nova3")
}

pub fn engines_dir(data_dir: &Path) -> PathBuf {
    search_dir(data_dir).join("engines")
}

pub fn qbt_nova3_dir() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    let p = PathBuf::from(local).join("qBittorrent").join("nova3");
    p.is_dir().then_some(p)
}

/// Redacts `apikey=...` or `api_key=...` query parameters before any string is logged or shown.
pub fn redact_secrets(text: &str) -> String {
    let mut out = text.to_string();
    for key in ["apikey=", "api_key=", "passkey=", "token="] {
        let lower = out.to_ascii_lowercase();
        let mut search_from = 0;
        let mut rebuilt = String::with_capacity(out.len());
        while let Some(pos) = lower[search_from..].find(key) {
            let abs = search_from + pos;
            rebuilt.push_str(&out[search_from..abs + key.len()]);
            rebuilt.push_str("[REDACTED]");
            let rest = &out[abs + key.len()..];
            let end = rest
                .find(|c: char| c == '&' || c == ' ' || c == '"' || c == '\'' || c == '\r' || c == '\n')
                .unwrap_or(rest.len());
            search_from = abs + key.len() + end;
        }
        rebuilt.push_str(&out[search_from..]);
        out = rebuilt;
    }
    out
}

/// Extract info-hash from a magnet URI if present.
pub fn extract_info_hash(link: &str) -> String {
    let lower = link.to_ascii_lowercase();
    if let Some(pos) = lower.find("xt=urn:btih:") {
        let rest = &lower[pos + 12..];
        let hash: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
        if hash.len() >= 32 {
            return hash;
        }
    }
    String::new()
}

/// Find a usable Python 3.13+ (or any Python 3) executable for running nova3 plugins.
pub fn find_python(data_dir: &Path, configured: &str) -> Option<PathBuf> {
    let cfg = configured.trim();
    if !cfg.is_empty() {
        let p = PathBuf::from(cfg);
        if p.is_file() {
            return Some(p);
        }
    }
    let managed = data_dir.join("python").join("python.exe");
    if managed.is_file() {
        return Some(managed);
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let base = PathBuf::from(local);
        for candidate in [
            base.join("Programs").join("Python").join("Python314").join("python.exe"),
            base.join("Programs").join("Python").join("Python313").join("python.exe"),
            base.join("Programs").join("Python").join("Python312").join("python.exe"),
            base.join("Microsoft").join("WindowsApps").join("python3.exe"),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    for name in ["python3.exe", "python.exe"] {
        if let Ok(path_env) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path_env) {
                let p = dir.join(name);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// Copy qBittorrent's `nova3` scripts, all search plugins, and RSS feeds into SDM's data dir,
/// and return any discovered Prowlarr/Jackett URLs & API keys.
#[derive(Clone, Debug, Default, Serialize)]
pub struct ImportSummary {
    pub plugins_copied: usize,
    pub rss_copied: bool,
    pub prowlarr_url: Option<String>,
    pub prowlarr_key: Option<String>,
    pub jackett_url: Option<String>,
    pub jackett_key: Option<String>,
}

pub fn import_from_qbittorrent(data_dir: &Path) -> Result<ImportSummary> {
    let src_root = qbt_nova3_dir().ok_or_else(|| anyhow!("No plugin folder to import was found on this PC"))?;
    let dst_root = search_dir(data_dir);
    let dst_engines = engines_dir(data_dir);
    fs::create_dir_all(&dst_engines)?;

    for file in ["__init__.py", "nova2.py", "nova2dl.py", "novaprinter.py", "helpers.py", "socks.py", "tracker_scrape.py"] {
        let src = src_root.join(file);
        if src.is_file() {
            let dst = dst_root.join(file);
            unlock(&dst);
            let _ = fs::copy(&src, &dst);
        }
    }

    let mut summary = ImportSummary::default();
    let src_engines = src_root.join("engines");
    if src_engines.is_dir() {
        for entry in fs::read_dir(&src_engines)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.contains(".bak-") || name.ends_with(".pyc") || name.ends_with(".zip") {
                continue;
            }
            let dst = dst_engines.join(&name);
            unlock(&dst);
            let _ = fs::copy(&path, &dst);
            if name.ends_with(".py") && !name.starts_with('_') {
                summary.plugins_copied += 1;
            }
        }
    }

    if let Ok(text) = fs::read_to_string(dst_engines.join("prowlarr.json")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            summary.prowlarr_url = v.get("url").and_then(|x| x.as_str()).map(|s| s.to_string());
            summary.prowlarr_key = v.get("api_key").and_then(|x| x.as_str()).filter(|s| !s.is_empty()).map(|s| s.to_string());
        }
    }
    if let Ok(text) = fs::read_to_string(dst_engines.join("jackett.json")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            summary.jackett_url = v.get("url").and_then(|x| x.as_str()).map(|s| s.to_string());
            summary.jackett_key = v.get("api_key").and_then(|x| x.as_str()).filter(|s| !s.is_empty()).map(|s| s.to_string());
        }
    }

    if let Some(roaming) = std::env::var_os("APPDATA") {
        let qbt_rss = PathBuf::from(roaming).join("qBittorrent").join("rss");
        if qbt_rss.is_dir() {
            let dst_rss = data_dir.join("rss");
            let _ = fs::create_dir_all(&dst_rss);
            for f in ["feeds.json", "download_rules.json"] {
                let s = qbt_rss.join(f);
                if s.is_file() && fs::copy(&s, dst_rss.join(f)).is_ok() {
                    summary.rss_copied = true;
                }
            }
        }
    }

    Ok(summary)
}

/// Plugin folders copied from elsewhere can carry read-only files, which refuse new contents.
fn unlock(path: &Path) {
    if let Ok(mut perms) = fs::metadata(path).map(|m| m.permissions()) {
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
        }
    }
}

/// The search plugins shipped with the program, in a `plugins\nova3` folder beside the exe.
pub fn bundled_nova3_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let p = exe.parent()?.join("plugins").join("nova3");
    p.is_dir().then_some(p)
}

/// Ensure SDM's own nova3 folder is seeded on first use and brought up to date after an
/// app update.
pub fn ensure_imported(data_dir: &Path) {
    let eng = engines_dir(data_dir);
    // Empty means no engine scripts at all, so a stray cache folder cannot block seeding forever.
    let has_engines = eng.is_dir()
        && fs::read_dir(&eng)
            .map(|d| {
                d.flatten()
                    .any(|e| e.path().extension().is_some_and(|x| x == "py") && !e.file_name().to_string_lossy().starts_with('_'))
            })
            .unwrap_or(false);
    if !has_engines {
        let _ = fs::remove_file(bundle_marker(data_dir));
        let seeded = bundled_nova3_dir().is_some_and(|src| seed_from(data_dir, &src).is_ok())
            || seed_from_embedded(data_dir).is_ok();
        if !seeded && qbt_nova3_dir().is_some() {
            let _ = import_from_qbittorrent(data_dir);
        }
    }
    if let Err(e) = refresh_bundled(data_dir, BUNDLED_NOVA3) {
        tracing::warn!("search plugins could not be brought up to date: {e:#}");
    }
}

/// What this app last wrote into the plugin folder, so an update can tell its own files
/// from ones the user edited, updated or removed.
#[derive(Default, Serialize, Deserialize)]
struct BundleMarker {
    id: String,
    files: HashMap<String, String>,
}

fn bundle_marker(data_dir: &Path) -> PathBuf {
    data_dir.join("search").join("bundled.json")
}

fn content_id(bytes: &[u8]) -> String {
    let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3));
    format!("{hash:016x}")
}

fn plugin_version(bytes: &[u8]) -> Vec<u32> {
    String::from_utf8_lossy(bytes)
        .lines()
        .take(15)
        .find_map(|l| {
            let compact: String = l.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_ascii_uppercase();
            compact.strip_prefix("#VERSION:").map(|v| v.split('.').map(|n| n.parse().unwrap_or(0)).collect())
        })
        .unwrap_or_default()
}

/// Replaces shipped plugins left over from an older version of the app. Settings files,
/// plugins the user added, edited, updated or removed all stay as they are; anything
/// replaced is kept in `search\replaced`.
fn refresh_bundled(data_dir: &Path, bundle: &[(&str, &[u8])]) -> Result<()> {
    if bundle.is_empty() {
        return Ok(());
    }
    let all: String = bundle.iter().map(|(rel, bytes)| format!("{rel}:{}\n", content_id(bytes))).collect();
    let id = content_id(all.as_bytes());
    let marker_path = bundle_marker(data_dir);
    let old: Option<BundleMarker> = fs::read(&marker_path).ok().and_then(|b| serde_json::from_slice(&b).ok());
    if old.as_ref().is_some_and(|m| m.id == id) {
        return Ok(());
    }
    let root = search_dir(data_dir);
    let mut marker = BundleMarker { id, files: HashMap::new() };
    // One file that will not take its update must not leave the ones after it missing.
    let mut failed = None;
    for &(rel, bytes) in bundle {
        marker.files.insert(rel.to_string(), content_id(bytes));
        let dst = root.join(rel.replace('/', "\\"));
        let is_engine = rel.starts_with("engines/");
        let shipped_before = old.as_ref().and_then(|m| m.files.get(rel));
        match fs::read(&dst) {
            Ok(current) => {
                let edited = shipped_before.is_some_and(|h| *h != content_id(&current));
                let newer = shipped_before.is_none() && plugin_version(&current) > plugin_version(bytes);
                if current == bytes || rel.ends_with(".json") || (is_engine && (edited || newer)) {
                    continue;
                }
                let kept = data_dir.join("search").join("replaced");
                fs::create_dir_all(&kept)?;
                fs::write(kept.join(dst.file_name().unwrap_or_default()), &current)?;
            }
            Err(_) if is_engine && shipped_before.is_some() => continue,
            Err(_) => {}
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        unlock(&dst);
        if let Err(e) = fs::write(&dst, bytes) {
            failed = Some(anyhow::Error::new(e).context(format!("writing {rel}")));
        }
    }
    clear_pycache(&root);
    if let Some(e) = failed {
        return Err(e);
    }
    fs::write(&marker_path, serde_json::to_vec_pretty(&marker)?)?;
    Ok(())
}

include!(concat!(env!("OUT_DIR"), "/bundled_nova3.rs"));

/// Writes the plugins packed inside the program into SDM's own folder.
pub fn seed_from_embedded(data_dir: &Path) -> Result<()> {
    if BUNDLED_NOVA3.is_empty() {
        anyhow::bail!("no plugins packed into this build");
    }
    let dst_root = search_dir(data_dir);
    for (rel, bytes) in BUNDLED_NOVA3 {
        let dst = dst_root.join(rel.replace('/', "\\"));
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        unlock(&dst);
        fs::write(dst, bytes)?;
    }
    Ok(())
}

/// Copies the nova3 scripts and every engine from `src` into SDM's own folder.
/// A copy that lands nothing is an error, so the embedded pack gets its turn.
fn seed_from(data_dir: &Path, src: &Path) -> Result<()> {
    let dst_root = search_dir(data_dir);
    let dst_engines = engines_dir(data_dir);
    fs::create_dir_all(&dst_engines)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        if !entry.path().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.contains(".bak-") || name.ends_with(".pyc") || name.ends_with(".zip") {
            continue;
        }
        let dst = dst_root.join(entry.file_name());
        unlock(&dst);
        let _ = fs::copy(entry.path(), dst);
    }
    let src_engines = src.join("engines");
    let mut copied = 0usize;
    if src_engines.is_dir() {
        for entry in fs::read_dir(&src_engines)? {
            let entry = entry?;
            if !entry.path().is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.contains(".bak-") || name.ends_with(".pyc") || name.ends_with(".zip") {
                continue;
            }
            let dst = dst_engines.join(&name);
            unlock(&dst);
            if fs::copy(entry.path(), dst).is_ok() {
                copied += 1;
            }
        }
    }
    if copied == 0 {
        anyhow::bail!("no search plugins could be copied from {src:?}");
    }
    Ok(())
}

/// Parse plugin metadata directly from its Python source (fast, never blocks).
fn parse_plugin_file(path: &Path, disabled: &HashSet<String>) -> Option<PluginInfo> {
    let stem = path.file_stem()?.to_string_lossy().into_owned();
    if stem.starts_with('_') {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    let mut version = String::new();
    let mut name = stem.clone();
    let mut url = String::new();
    let mut categories = vec!["all".to_string()];
    let mut has_download = false;

    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if idx < 15 && version.is_empty() {
            let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
            if let Some(rest) = compact.to_ascii_uppercase().strip_prefix("#VERSION:") {
                let raw_start = compact.len() - rest.len();
                version = compact[raw_start..].to_string();
            }
        }
        if trimmed.starts_with("name") && trimmed.contains('=') && name == stem {
            if let Some(v) = extract_py_str(trimmed) {
                name = v.trim().to_string();
            }
        }
        if trimmed.starts_with("url") && trimmed.contains('=') && url.is_empty() {
            if let Some(v) = extract_py_str(trimmed) {
                url = v.trim().to_string();
            }
        }
        if trimmed.starts_with("supported_categories") {
            for cat in ["anime", "books", "games", "movies", "music", "pictures", "software", "tv"] {
                if trimmed.contains(&format!("'{cat}'")) || trimmed.contains(&format!("\"{cat}\"")) {
                    categories.push(cat.to_string());
                }
            }
        }
        if trimmed.starts_with("def download_torrent(") {
            has_download = true;
        }
    }

    Some(PluginInfo {
        enabled: !disabled.contains(&stem),
        id: stem,
        name,
        version: if version.is_empty() { "1.0".into() } else { version },
        url,
        categories,
        kind: "nova3".into(),
        has_download,
    })
}

fn extract_py_str(line: &str) -> Option<String> {
    let after_eq = line.split_once('=')?.1.trim();
    let quote = after_eq.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let rest = &after_eq[1..];
    let end = rest.find(quote)?;
    Some(rest[..end].to_string())
}

/// Sites that only answer through a self-hosted FlareSolverr; off until its address is set.
pub const NEEDS_FLARESOLVERR: [&str; 2] = ["dodi_repacks", "onlinefix"];

/// Plugins that search a whole-site list, and that list's name.
const SITE_LISTS: [(&str, &str); 3] = [("fitgirl_repacks", "fitgirl"), ("dodi_repacks", "dodi"), ("onlinefix", "onlinefix")];
const LIST_MAX_AGE: Duration = Duration::from_secs(6 * 3600);

fn lists_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("search").join("lists")
}

/// Fetches missing or old site lists in the background. A search always uses the copy on
/// disk: one fetch can take over a minute, far longer than anyone wants to wait.
fn refresh_site_lists(data_dir: &Path, plugins: &[PluginInfo], flaresolverr_url: &str) {
    static BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static LAST_TRY: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    use std::sync::atomic::Ordering;

    let Some(endpoint) = flaresolverr_endpoint(flaresolverr_url) else { return };
    let dir = lists_dir(data_dir);
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let mut due = Vec::new();
    for (id, name) in SITE_LISTS {
        if !plugins.iter().any(|p| p.id == id) {
            continue;
        }
        let path = dir.join(format!("{name}.json"));
        // Older versions kept the list in the temp folder.
        if !path.is_file() {
            let _ = fs::copy(std::env::temp_dir().join(format!("qbt-{name}.json")), &path);
        }
        let age = fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        if age.is_none_or(|a| a > LIST_MAX_AGE) {
            due.push((name, path));
        }
    }
    let mut last = LAST_TRY.lock().unwrap_or_else(|e| e.into_inner());
    if due.is_empty()
        || last.is_some_and(|t| t.elapsed() < Duration::from_secs(600))
        || BUSY.swap(true, Ordering::SeqCst)
    {
        return;
    }
    *last = Some(std::time::Instant::now());
    tokio::spawn(async move {
        for (name, path) in due {
            if let Err(e) = fetch_site_list(&endpoint, name, &path).await {
                tracing::warn!("site list {name} was not refreshed: {e:#}");
            }
        }
        BUSY.store(false, Ordering::SeqCst);
    });
}

async fn fetch_site_list(endpoint: &str, name: &str, path: &Path) -> Result<()> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(150)).build()?;
    let ask = serde_json::json!({
        "cmd": "request.get",
        "url": format!("https://hydralinks.cloud/sources/{name}.json"),
        "maxTimeout": 120_000,
    });
    let answer: serde_json::Value = client.post(endpoint).json(&ask).send().await?.json().await?;
    let page = answer.pointer("/solution/response").and_then(|v| v.as_str()).context("no page came back")?;
    let text = json_from_page(page);
    let list: serde_json::Value = serde_json::from_str(&text).context("the page was not a list")?;
    anyhow::ensure!(list.get("downloads").and_then(|d| d.as_array()).is_some_and(|d| !d.is_empty()), "the list was empty");
    let part = path.with_extension("part");
    fs::write(&part, text)?;
    fs::rename(&part, path)?;
    Ok(())
}

/// A browser shows raw JSON inside a `<pre>`, with the markup characters escaped.
fn json_from_page(page: &str) -> String {
    let inner = page
        .find("<pre")
        .and_then(|i| page[i..].find('>').map(|j| i + j + 1))
        .and_then(|start| page.rfind("</pre>").filter(|end| *end > start).map(|end| &page[start..end]));
    match inner {
        Some(t) => t.replace("&lt;", "<").replace("&gt;", ">").replace("&nbsp;", " ").replace("&quot;", "\"").replace("&amp;", "&"),
        None => page.to_string(),
    }
}

pub fn list_plugins(data_dir: &Path, settings: &SearchSettings) -> Vec<PluginInfo> {
    ensure_imported(data_dir);
    let disabled: HashSet<String> = settings.disabled_plugins.iter().cloned().collect();
    let mut out = Vec::new();

    if !settings.prowlarr_url.trim().is_empty() && !settings.prowlarr_api_key.trim().is_empty() {
        out.push(PluginInfo {
            id: "native_prowlarr".into(),
            name: "Prowlarr".into(),
            version: "built-in".into(),
            url: settings.prowlarr_url.clone(),
            categories: vec!["all", "anime", "books", "games", "movies", "music", "pictures", "software", "tv"]
                .into_iter()
                .map(String::from)
                .collect(),
            enabled: !disabled.contains("native_prowlarr"),
            kind: "native".into(),
            has_download: false,
        });
    }
    if !settings.jackett_url.trim().is_empty() && !settings.jackett_api_key.trim().is_empty() {
        out.push(PluginInfo {
            id: "native_jackett".into(),
            name: "Jackett".into(),
            version: "built-in".into(),
            url: settings.jackett_url.clone(),
            categories: vec!["all", "anime", "books", "games", "movies", "music", "pictures", "software", "tv"]
                .into_iter()
                .map(String::from)
                .collect(),
            enabled: !disabled.contains("native_jackett"),
            kind: "native".into(),
            has_download: false,
        });
    }

    let eng = engines_dir(data_dir);
    if let Ok(entries) = fs::read_dir(&eng) {
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("py"))
            .collect();
        files.sort();
        let flare_ready = !settings.flaresolverr_url.trim().is_empty();
        for path in files {
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
            // Prowlarr and Jackett are built in natively above; their script copies would
            // only show twice, and fail with no key.
            if stem == "prowlarr" || stem == "jackett" {
                continue;
            }
            if let Some(mut info) = parse_plugin_file(&path, &disabled) {
                if NEEDS_FLARESOLVERR.contains(&stem) && !flare_ready {
                    info.enabled = false;
                }
                out.push(info);
            }
        }
    }
    out
}

pub fn install_plugin_file(data_dir: &Path, source: &Path) -> Result<PluginInfo> {
    if source.extension().and_then(|s| s.to_str()) != Some("py") {
        bail!("Only .py search plugin files can be installed.");
    }
    let name = source.file_name().ok_or_else(|| anyhow!("Invalid plugin path"))?;
    let dst_dir = engines_dir(data_dir);
    fs::create_dir_all(&dst_dir)?;
    let dst = dst_dir.join(name);
    fs::copy(source, &dst).context("Could not copy plugin file")?;
    clear_pycache(&search_dir(data_dir));
    parse_plugin_file(&dst, &HashSet::new()).ok_or_else(|| anyhow!("That file does not look like a search plugin."))
}

pub async fn install_plugin_url(data_dir: &Path, url: &str) -> Result<PluginInfo> {
    let parsed = url::Url::parse(url.trim()).context("Invalid plugin URL")?;
    let file_name = parsed
        .path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|s| s.ends_with(".py"))
        .ok_or_else(|| anyhow!("The link must point to a .py plugin file."))?
        .to_string();
    let client = reqwest::Client::builder().timeout(Duration::from_secs(20)).build()?;
    let body = client.get(url.trim()).send().await?.error_for_status()?.text().await?;
    let dst_dir = engines_dir(data_dir);
    fs::create_dir_all(&dst_dir)?;
    let dst = dst_dir.join(&file_name);
    fs::write(&dst, body)?;
    clear_pycache(&search_dir(data_dir));
    parse_plugin_file(&dst, &HashSet::new()).ok_or_else(|| anyhow!("Downloaded file is not a valid search plugin."))
}

pub fn remove_plugin(data_dir: &Path, plugin_id: &str) -> Result<()> {
    let eng = engines_dir(data_dir);
    let clean = plugin_id.trim();
    if clean.is_empty() || clean.contains(['/', '\\', '.']) {
        bail!("Invalid plugin name.");
    }
    if let Ok(entries) = fs::read_dir(&eng) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.file_stem().and_then(|s| s.to_str()) == Some(clean) {
                let _ = fs::remove_file(p);
            }
        }
    }
    clear_pycache(&search_dir(data_dir));
    Ok(())
}

fn clear_pycache(root: &Path) {
    let cache = root.join("__pycache__");
    if cache.is_dir() {
        let _ = fs::remove_dir_all(&cache);
    }
    let eng_cache = root.join("engines").join("__pycache__");
    if eng_cache.is_dir() {
        let _ = fs::remove_dir_all(&eng_cache);
    }
}

/// Basic adult-name filter matching the owner's novaprinter.py filter.
fn is_nsfw(name: &str) -> bool {
    const TERMS: &[&str] = &[
        "xxx", "porn", "hentai", "brazzers", "bangbros", "naughtyamerica",
        "onlyfans", "chaturbate", "myfreecams", "xvideos", "pornhub", "milf",
        "stepmom", "stepsis", "blowjob", "creampie", "gangbang", "nsfw",
    ];
    let lower = name.to_ascii_lowercase();
    // Short words only count whole, or "Canal" and "Java" would be hidden.
    TERMS.iter().any(|t| lower.contains(t))
        || lower.split(|c: char| !c.is_alphanumeric()).any(|w| w == "anal" || w == "jav")
}

/// Run a full search across enabled nova3 plugins + native Prowlarr/Jackett + public fallbacks.
pub async fn search(
    data_dir: &Path,
    settings: &SearchSettings,
    query: &str,
    category: &str,
    plugin_scope: &str, // "enabled" | "all" | comma-separated plugin ids
) -> Result<SearchResponse> {
    search_with(data_dir, settings, query, category, plugin_scope, None).await
}

/// How far a running search has got: everything found so far and where each site is up to.
pub type SearchProgress = tokio::sync::mpsc::UnboundedSender<(Vec<SearchHit>, Vec<SiteStatus>)>;

/// What each site reports back while a search runs.
enum SiteEvent {
    Hits(Vec<SearchHit>),
    Status(SiteStatus),
}
type SiteSender = tokio::sync::mpsc::UnboundedSender<SiteEvent>;

const PLUGINS_AT_ONCE: usize = 10;
const INDEXERS_AT_ONCE: usize = 16;
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

/// Same as [`search`], reporting through `progress` as results arrive. Every plugin and
/// indexer runs on its own with its own time limit, so a slow one never holds up the rest.
fn health_path(data_dir: &Path) -> PathBuf {
    search_dir(data_dir).join("last-answers.json")
}

/// What each site said the last time it was searched, by id.
pub fn last_answers(data_dir: &Path) -> std::collections::HashMap<String, SiteStatus> {
    fs::read_to_string(health_path(data_dir))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn remember_answers(data_dir: &Path, statuses: &[SiteStatus]) {
    let mut all = last_answers(data_dir);
    all.extend(statuses.iter().map(|s| (s.id.clone(), s.clone())));
    let Ok(text) = serde_json::to_string(&all) else { return };
    let path = health_path(data_dir);
    let part = path.with_extension("part");
    if let Err(e) = fs::write(&part, text).and_then(|_| fs::rename(&part, &path)) {
        tracing::warn!("could not save the last site answers: {e}");
    }
}

pub async fn search_with(
    data_dir: &Path,
    settings: &SearchSettings,
    query: &str,
    category: &str,
    plugin_scope: &str, // "enabled" | "all" | comma-separated plugin ids
    progress: Option<SearchProgress>,
) -> Result<SearchResponse> {
    let query = query.trim();
    anyhow::ensure!(!query.is_empty(), "Type what you want to search for first.");
    let category = if category.is_empty() { "all" } else { category };

    let all_plugins = list_plugins(data_dir, settings);
    let selected: Vec<PluginInfo> = match plugin_scope {
        "all" => all_plugins,
        "" | "enabled" => all_plugins.into_iter().filter(|p| p.enabled).collect(),
        custom => {
            let wanted: HashSet<&str> = custom.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
            all_plugins.into_iter().filter(|p| wanted.contains(p.id.as_str())).collect()
        }
    };
    refresh_site_lists(data_dir, &selected, &settings.flaresolverr_url);

    let limit = Duration::from_secs(settings.search_timeout_secs.max(15));
    // What to ask each server for: the global cap (0 = no cap, so ask big), floored so a
    // tiny cap never starves a server that could return more.
    let server_limit = if settings.results_limit == 0 { 5000 } else { settings.results_limit.max(40) };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SiteEvent>();
    let mut tasks = tokio::task::JoinSet::new();
    let mut statuses: Vec<SiteStatus> = Vec::new();

    let nova: Vec<&PluginInfo> = selected.iter().filter(|p| p.kind == "nova3").collect();
    if !nova.is_empty() {
        let nova2 = search_dir(data_dir).join("nova2.py");
        match find_python(data_dir, &settings.python_path) {
            None => statuses.push(SiteStatus::new(
                "nova3", "Search plugins", "error", 0,
                "Python 3 was not found. Set its path in Settings, Search.",
            )),
            Some(_) if !nova2.is_file() => statuses.push(SiteStatus::new(
                "nova3", "Search plugins", "error", 0,
                "The search helper files are missing. Restart the app to put them back.",
            )),
            Some(python) => {
                let run = std::sync::Arc::new(PluginRun {
                    python,
                    nova2,
                    category: category.to_string(),
                    query: query.to_string(),
                    limit,
                    flaresolverr: flaresolverr_endpoint(&settings.flaresolverr_url),
                    lists: lists_dir(data_dir),
                    slots: tokio::sync::Semaphore::new(PLUGINS_AT_ONCE),
                });
                for p in nova {
                    statuses.push(SiteStatus::new(&p.id, &p.name, "running", 0, ""));
                    tasks.spawn(run_plugin(run.clone(), p.id.clone(), p.name.clone(), tx.clone()));
                }
            }
        }
    }

    for (id, name, url, key) in [
        ("native_prowlarr", "Prowlarr", &settings.prowlarr_url, &settings.prowlarr_api_key),
        ("native_jackett", "Jackett", &settings.jackett_url, &settings.jackett_api_key),
    ] {
        if !selected.iter().any(|p| p.id == id) {
            continue;
        }
        statuses.push(SiteStatus::new(id, name, "running", 0, ""));
        let server = IndexerServer {
            id,
            name,
            base: url.trim().trim_end_matches('/').to_string(),
            key: key.trim().to_string(),
            query: query.to_string(),
            category: category.to_string(),
            limit,
            max: server_limit,
        };
        tasks.spawn(search_indexer_server(server, tx.clone()));
    }

    // Fall back to built-in trackers when nothing else ran.
    if tasks.is_empty() {
        let q = query.to_string();
        let limit = settings.results_limit.max(40);
        let tx = tx.clone();
        tasks.spawn(async move {
            let status = match crate::torrent::search(&q, None, limit).await {
                Ok(list) => {
                    let hits: Vec<SearchHit> = list
                        .into_iter()
                        .map(|r| SearchHit {
                            info_hash: extract_info_hash(&r.magnet),
                            name: r.name,
                            link: r.magnet,
                            size: r.size as i64,
                            seeders: r.seeders as i64,
                            leechers: r.leechers as i64,
                            engine: r.site.to_string(),
                            engine_id: r.site.to_string(),
                            desc_link: r.page,
                            pub_date: r.published,
                        })
                        .collect();
                    let count = hits.len();
                    let _ = tx.send(SiteEvent::Hits(hits));
                    SiteStatus::new("builtin", "Built-in trackers", if count > 0 { "ok" } else { "empty" }, count, "")
                }
                Err(e) => SiteStatus::new("builtin", "Built-in trackers", "error", 0, redact_secrets(&e.to_string())),
            };
            let _ = tx.send(SiteEvent::Status(status));
        });
    }
    drop(tx);

    let mut found = Found::new(settings);
    let mut changed = true;
    let mut tick = tokio::time::interval(PROGRESS_EVERY);
    loop {
        tokio::select! {
            event = rx.recv() => match event {
                Some(SiteEvent::Hits(hits)) => { found.add(hits); changed = true; }
                Some(SiteEvent::Status(st)) => {
                    match statuses.iter_mut().find(|s| s.id == st.id) {
                        Some(slot) => *slot = st,
                        None => statuses.push(st),
                    }
                    changed = true;
                }
                None => break,
            },
            _ = tick.tick(), if changed => {
                changed = false;
                if let Some(tx) = &progress {
                    let _ = tx.send((found.sorted(), statuses.clone()));
                }
            }
        }
    }
    for s in statuses.iter_mut().filter(|s| s.state == "running") {
        s.state = "error".into();
        s.message = "Stopped unexpectedly".into();
    }
    remember_answers(data_dir, &statuses);
    Ok(SearchResponse { hits: found.sorted(), statuses })
}

/// Results so far, with the user's filters applied and the same torrent kept once.
struct Found {
    hits: Vec<SearchHit>,
    seen: HashMap<String, usize>,
    hide_adult: bool,
    min_seeds: i64,
    limit: usize,
}

impl Found {
    fn new(settings: &SearchSettings) -> Self {
        Self {
            hits: Vec::new(),
            seen: HashMap::new(),
            hide_adult: settings.hide_adult,
            min_seeds: settings.min_seeds as i64,
            limit: settings.results_limit,
        }
    }

    fn add(&mut self, hits: Vec<SearchHit>) {
        for hit in hits {
            if self.hide_adult && is_nsfw(&hit.name) {
                continue;
            }
            if self.min_seeds > 0 && hit.seeders >= 0 && hit.seeders < self.min_seeds {
                continue;
            }
            let key = if hit.info_hash.is_empty() { hit.link.clone() } else { hit.info_hash.to_ascii_lowercase() };
            if let Some(&at) = self.seen.get(&key) {
                // The same torrent from a second site fills in what the first left out.
                let kept = &mut self.hits[at];
                if hit.seeders > kept.seeders {
                    kept.seeders = hit.seeders;
                    kept.leechers = hit.leechers;
                }
                if kept.size <= 0 {
                    kept.size = hit.size;
                }
                continue;
            }
            self.seen.insert(key, self.hits.len());
            self.hits.push(hit);
        }
    }

    fn sorted(&self) -> Vec<SearchHit> {
        let mut order: Vec<&SearchHit> = self.hits.iter().collect();
        order.sort_by(|a, b| b.seeders.cmp(&a.seeders).then_with(|| b.size.cmp(&a.size)));
        if self.limit > 0 {
            order.truncate(self.limit);
        }
        order.into_iter().cloned().collect()
    }
}

/// The FlareSolverr settings value as the endpoint the repack plugins POST to.
fn flaresolverr_endpoint(url: &str) -> Option<String> {
    let u = url.trim().trim_end_matches('/');
    if u.is_empty() {
        None
    } else if u.ends_with("/v1") {
        Some(u.to_string())
    } else {
        Some(format!("{u}/v1"))
    }
}

/// The saved FlareSolverr address, read without going through a full Settings load
/// (which can write a fresh key back). Used on the download-resolve path.
fn flaresolverr_from_settings(data_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(data_dir.join("settings.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    flaresolverr_endpoint(v.get("search")?.get("flaresolverr_url")?.as_str()?)
}

struct PluginRun {
    python: PathBuf,
    nova2: PathBuf,
    category: String,
    query: String,
    limit: Duration,
    flaresolverr: Option<String>,
    lists: PathBuf,
    slots: tokio::sync::Semaphore,
}

/// Runs one plugin in its own windowless Python and streams its results.
async fn run_plugin(run: std::sync::Arc<PluginRun>, id: String, name: String, tx: SiteSender) {
    let Ok(_slot) = run.slots.acquire().await else { return };
    let mut cmd = Command::new(&run.python);
    cmd.arg("-I").arg("-Xutf8=1").arg(&run.nova2).arg(&id).arg(&run.category);
    cmd.args(run.query.split_whitespace());
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    cmd.env("SLUICE_LIST_DIR", &run.lists);
    if let Some(endpoint) = &run.flaresolverr {
        cmd.env("SLUICE_FLARESOLVERR_URL", endpoint);
    }
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let done = |state: &str, count: usize, message: String| {
        let _ = tx.send(SiteEvent::Status(SiteStatus::new(&id, &name, state, count, message)));
    };
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return done("error", 0, "Could not start Python for this plugin.".into()),
    };
    let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
        return done("error", 0, "Could not read from this plugin.".into());
    };

    let mut count = 0usize;
    let mut problem = String::new();
    let read_hits = async {
        let mut lines = BufReader::new(out).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(hit) = parse_nova_line(&line, &id, &name) {
                count += 1;
                let _ = tx.send(SiteEvent::Hits(vec![hit]));
            }
        }
    };
    // Always drained: a chatty plugin would otherwise fill the pipe and hang.
    let read_errors = async {
        let mut lines = BufReader::new(err).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if !line.trim().is_empty() {
                problem = line.trim().to_string();
            }
        }
    };
    let finished = tokio::time::timeout(run.limit, async {
        tokio::join!(read_hits, read_errors);
    })
    .await
    .is_ok();
    if !finished {
        let _ = child.kill().await;
    }
    match (count, finished) {
        (0, false) => done("timeout", 0, format!("No answer in {} seconds", run.limit.as_secs())),
        (n, false) => done("ok", n, format!("Stopped after {} seconds", run.limit.as_secs())),
        (0, true) if !problem.is_empty() => done("error", 0, plain_problem(&problem)),
        (0, true) => done("empty", 0, String::new()),
        (n, true) => done("ok", n, String::new()),
    }
}

/// The last line of a Python error without its class name, and never with a key in it.
fn plain_problem(line: &str) -> String {
    let text = match line.split_once(": ") {
        Some((head, rest)) if !head.contains(' ') && !rest.trim().is_empty() => rest,
        _ => line,
    };
    redact_secrets(text.trim()).chars().take(160).collect()
}

fn parse_nova_line(line: &str, engine_id: &str, engine: &str) -> Option<SearchHit> {
    let parts: Vec<&str> = line.split('|').collect();
    if parts.len() < 6 {
        return None;
    }
    let link = parts[0].trim().to_string();
    if link.is_empty() {
        return None;
    }
    let number = |i: usize| parts[i].trim().parse::<i64>().unwrap_or(-1);
    let extra = |i: usize| parts.get(i).map(|s| s.trim()).filter(|s| *s != "-1").unwrap_or_default().to_string();
    Some(SearchHit {
        name: percent_encoding::percent_decode_str(parts[1].trim()).decode_utf8_lossy().into_owned(),
        size: number(2),
        seeders: number(3),
        leechers: number(4),
        engine: engine.to_string(),
        engine_id: engine_id.to_string(),
        desc_link: extra(6),
        pub_date: extra(7),
        info_hash: extract_info_hash(&link),
        link,
    })
}

/// A self-hosted Prowlarr or Jackett.
struct IndexerServer {
    id: &'static str,
    name: &'static str,
    base: String,
    key: String,
    query: String,
    category: String,
    limit: Duration,
    max: usize,
}

/// The numbers both servers use for a search category; empty means everything.
fn torznab_categories(category: &str) -> &'static [u32] {
    match category {
        "games" => &[1000, 4050],
        "movies" => &[2000],
        "tv" => &[5000],
        "software" => &[4000],
        "music" => &[3000],
        "anime" => &[5070],
        "books" => &[7000],
        "pictures" => &[8000],
        _ => &[],
    }
}

/// Asks every indexer on the server separately. One request for all of them only answers
/// when the slowest does, so a single dead site used to lose every result.
async fn search_indexer_server(server: IndexerServer, tx: SiteSender) {
    let status = |state: &str, count: usize, message: String| {
        let _ = tx.send(SiteEvent::Status(SiteStatus::new(server.id, server.name, state, count, message)));
    };
    let client = match reqwest::Client::builder().timeout(server.limit).build() {
        Ok(c) => c,
        Err(e) => return status("error", 0, redact_secrets(&e.to_string())),
    };
    let sites = match list_indexers(&client, &server).await {
        Ok(s) => s,
        Err(e) => return status("error", 0, redact_secrets(&format!("{e:#}"))),
    };
    if sites.is_empty() {
        return status("empty", 0, format!("No sites are switched on in {}", server.name));
    }
    for (site_id, site) in &sites {
        let _ = tx.send(SiteEvent::Status(SiteStatus::new(
            &format!("{}:{site_id}", server.id),
            &format!("{site} ({})", server.name),
            "running", 0, "",
        )));
    }
    let total = sites.len();
    let server = std::sync::Arc::new(server);
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(INDEXERS_AT_ONCE));
    let mut tasks = tokio::task::JoinSet::new();
    for (site_id, site) in sites {
        let (server, slots, client, tx) = (server.clone(), slots.clone(), client.clone(), tx.clone());
        tasks.spawn(async move {
            let Ok(_slot) = slots.acquire().await else { return 0 };
            let (state, count, message) = match search_indexer(&client, &server, &site_id, &site).await {
                Ok(hits) if hits.is_empty() => ("empty", 0, String::new()),
                Ok(hits) => {
                    let n = hits.len();
                    let _ = tx.send(SiteEvent::Hits(hits));
                    ("ok", n, String::new())
                }
                Err(e) if e.downcast_ref::<reqwest::Error>().is_some_and(|r| r.is_timeout()) => {
                    ("timeout", 0, format!("No answer in {} seconds", server.limit.as_secs()))
                }
                Err(e) => ("error", 0, redact_secrets(&format!("{e:#}"))),
            };
            let _ = tx.send(SiteEvent::Status(SiteStatus::new(
                &format!("{}:{site_id}", server.id),
                &format!("{site} ({})", server.name),
                state, count, message,
            )));
            count
        });
    }
    let mut count = 0;
    while let Some(n) = tasks.join_next().await {
        count += n.unwrap_or(0);
    }
    status(if count > 0 { "ok" } else { "empty" }, count, format!("{total} sites asked"));
}

/// The switched-on indexers as (id, name).
async fn list_indexers(client: &reqwest::Client, server: &IndexerServer) -> Result<Vec<(String, String)>> {
    let unreachable = || format!("{} is not answering", server.name);
    if server.id == "native_prowlarr" {
        let list: Vec<serde_json::Value> = client
            .get(format!("{}/api/v1/indexer", server.base))
            .header("X-Api-Key", &server.key)
            .send().await.with_context(unreachable)?
            .error_for_status()?
            .json().await?;
        return Ok(list
            .iter()
            .filter(|i| i["enable"].as_bool().unwrap_or(false) && i["protocol"].as_str() != Some("usenet"))
            .filter_map(|i| Some((i["id"].as_i64()?.to_string(), i["name"].as_str()?.to_string())))
            .collect());
    }
    let xml = client
        .get(format!("{}/api/v2.0/indexers/all/results/torznab/api", server.base))
        .query(&[("t", "indexers"), ("configured", "true"), ("apikey", server.key.as_str())])
        .send().await.with_context(unreachable)?
        .error_for_status()?
        .text().await?;
    jackett_indexers(&xml)
}

fn jackett_indexers(xml: &str) -> Result<Vec<(String, String)>> {
    let doc = roxmltree::Document::parse(xml).context("Jackett did not accept the key")?;
    if let Some(e) = doc.descendants().find(|n| n.has_tag_name("error")) {
        bail!("{}", e.attribute("description").unwrap_or("Jackett refused the request"));
    }
    Ok(doc
        .descendants()
        .filter(|n| n.has_tag_name("indexer") && n.attribute("configured") != Some("false"))
        .filter_map(|n| {
            let id = n.attribute("id")?;
            let title = n.children().find(|c| c.has_tag_name("title")).and_then(|t| t.text()).unwrap_or(id);
            Some((id.to_string(), title.trim().to_string()))
        })
        .collect())
}

async fn search_indexer(client: &reqwest::Client, server: &IndexerServer, site_id: &str, site: &str) -> Result<Vec<SearchHit>> {
    let cats = torznab_categories(&server.category);
    let prowlarr = server.id == "native_prowlarr";
    let mut url = if prowlarr {
        format!("{}/api/v1/search?type=search&limit={}&indexerIds={site_id}&query={}", server.base, server.max, urlencoding(&server.query))
    } else {
        format!("{}/api/v2.0/indexers/{site_id}/results?apikey={}&Query={}", server.base, urlencoding(&server.key), urlencoding(&server.query))
    };
    for c in cats {
        url.push_str(&format!("&{}={c}", if prowlarr { "categories" } else { "Category%5B%5D" }));
    }
    let mut ask = client.get(url);
    if prowlarr {
        ask = ask.header("X-Api-Key", &server.key);
    }
    let resp = ask.send().await?;
    if prowlarr && resp.status() == reqwest::StatusCode::BAD_REQUEST {
        bail!("Prowlarr is resting this site after repeated failures");
    }
    let engine = format!("{site} ({})", server.name);
    if prowlarr {
        let items: Vec<ProwlarrItem> = resp.error_for_status()?.json().await?;
        return Ok(items.into_iter().filter_map(|i| i.into_hit(&engine)).collect());
    }
    let body: serde_json::Value = resp.error_for_status()?.json().await?;
    let items = body["Results"].as_array().map(Vec::as_slice).unwrap_or_default();
    if items.is_empty()
        && let Some(e) = body["Indexers"].as_array().and_then(|l| l.iter().find_map(|i| i["Error"].as_str()))
    {
        bail!("{}", e.lines().next().unwrap_or(e).chars().take(160).collect::<String>());
    }
    Ok(items.iter().filter_map(|i| jackett_hit(i, &engine)).collect())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProwlarrItem {
    title: Option<String>,
    magnet_url: Option<String>,
    download_url: Option<String>,
    guid: Option<String>,
    info_url: Option<String>,
    size: Option<i64>,
    seeders: Option<i64>,
    leechers: Option<i64>,
    publish_date: Option<String>,
    info_hash: Option<String>,
}

impl ProwlarrItem {
    fn into_hit(self, engine: &str) -> Option<SearchHit> {
        // A real magnet first; Prowlarr's own links go through the server and hold its key.
        let link = [self.guid.filter(|g| g.starts_with("magnet:?")), self.magnet_url, self.download_url]
            .into_iter()
            .flatten()
            .find(|s| !s.is_empty())?;
        Some(SearchHit {
            info_hash: self
                .info_hash
                .filter(|s| !s.is_empty())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_else(|| extract_info_hash(&link)),
            name: self.title.unwrap_or_default(),
            link,
            size: self.size.unwrap_or(-1),
            seeders: self.seeders.unwrap_or(-1),
            leechers: self.leechers.unwrap_or(-1),
            engine: engine.to_string(),
            engine_id: "native_prowlarr".into(),
            desc_link: self.info_url.unwrap_or_default(),
            pub_date: self.publish_date.unwrap_or_default().chars().take(10).collect(),
        })
    }
}

fn jackett_hit(item: &serde_json::Value, engine: &str) -> Option<SearchHit> {
    let text = |k: &str| item[k].as_str().filter(|s| !s.is_empty());
    let link = text("MagnetUri").or_else(|| text("Link"))?.to_string();
    let number = |k: &str| item[k].as_i64().unwrap_or(-1);
    let (seeders, peers) = (number("Seeders"), number("Peers"));
    Some(SearchHit {
        name: text("Title").unwrap_or_default().to_string(),
        size: number("Size"),
        seeders,
        // Jackett counts seeders in with the peers.
        leechers: if peers >= 0 { (peers - seeders.max(0)).max(0) } else { -1 },
        engine: engine.to_string(),
        engine_id: "native_jackett".into(),
        desc_link: text("Details").unwrap_or_default().to_string(),
        pub_date: text("PublishDate").unwrap_or_default().chars().take(10).collect(),
        info_hash: text("InfoHash").map(|s| s.to_ascii_lowercase()).unwrap_or_else(|| extract_info_hash(&link)),
        link,
    })
}

/// Resolve a non-magnet search hit through `nova2dl.py` (windowless, with timeout and redacted errors).
pub async fn resolve_download(
    data_dir: &Path,
    configured_py: &str,
    engine_id: &str,
    link: &str,
) -> Result<String> {
    let trimmed = link.trim();
    if trimmed.starts_with("magnet:?") {
        return Ok(trimmed.to_string());
    }
    // Native Prowlarr/Jackett HTTP links can redirect to magnet: or serve a .torrent directly
    if engine_id == "native_prowlarr" || engine_id == "native_jackett" {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()?;
        match client.get(trimmed).send().await {
            Ok(resp) => {
                if let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok()) {
                    if loc.starts_with("magnet:?") {
                        return Ok(loc.to_string());
                    }
                }
                if resp.status().is_client_error() || resp.status().is_server_error() {
                    bail!("That site did not hand over the download. Try the same result from another site.");
                }
            }
            Err(_) => bail!("The search server did not answer in time. Try the download again."),
        }
        return Ok(trimmed.to_string());
    }

    let Some(python) = find_python(data_dir, configured_py) else {
        return Ok(trimmed.to_string());
    };
    let nova2dl = search_dir(data_dir).join("nova2dl.py");
    if !nova2dl.is_file() {
        return Ok(trimmed.to_string());
    }

    let mut cmd = Command::new(&python);
    cmd.arg("-I")
        .arg("-Xutf8=1")
        .arg(&nova2dl)
        .arg(engine_id)
        .arg(trimmed)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    if let Some(endpoint) = flaresolverr_from_settings(data_dir) {
        cmd.env("SLUICE_FLARESOLVERR_URL", endpoint);
    }
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let child = cmd.spawn().context("Could not run the plugin download helper.")?;
    let output = tokio::time::timeout(Duration::from_secs(180), child.wait_with_output())
        .await
        .map_err(|_| anyhow!("Timed out waiting for the plugin to prepare that download."))?
        .context("Could not run the plugin download helper.")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let first_line = stdout.lines().next().unwrap_or("").trim();
    if let Some((resolved, _)) = first_line.split_once(' ') {
        if !resolved.trim().is_empty() {
            return Ok(resolved.trim().to_string());
        }
    }
    if !output.status.success() {
        let err = redact_secrets(String::from_utf8_lossy(&output.stderr).trim());
        let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("the site gave no reason");
        bail!("That site did not hand over the download: {}", plain_problem(last));
    }
    // The plugin ran but gave nothing. A torrent file link still works on its own; a web page does not.
    let path = trimmed.split(['?', '#']).next().unwrap_or(trimmed).to_ascii_lowercase();
    if path.ends_with(".torrent") || path.contains("/download") {
        return Ok(trimmed.to_string());
    }
    bail!("That site did not hand over a download. Try the same result from another site.")
}

fn urlencoding(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_api_keys_in_urls() {
        let s = "Failed GET http://127.0.0.1:9696/api?apikey=SECRET123&q=test";
        let clean = redact_secrets(s);
        assert!(!clean.contains("SECRET123"));
        assert!(clean.contains("apikey=[REDACTED]"));
    }

    #[test]
    fn parses_nova_output_line() {
        let line = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567|My%20File|1024|15|3|https://example.org|https://example.org/1|2026-12-11";
        let hit = parse_nova_line(line, "example", "Example").unwrap();
        assert_eq!(hit.name, "My File");
        assert_eq!(hit.size, 1024);
        assert_eq!(hit.seeders, 15);
        assert_eq!(hit.leechers, 3);
        assert_eq!(hit.engine, "Example");
        assert_eq!(hit.info_hash, "0123456789abcdef0123456789abcdef01234567");
    }

    #[test]
    fn nsfw_filter_catches_adult_names() {
        assert!(is_nsfw("Some XXX Video 1080p"));
        assert!(!is_nsfw("Ubuntu 24.04 Desktop ISO"));
        assert!(!is_nsfw("Canal Plus Java 21"));
    }

    fn hit(name: &str, link: &str, seeders: i64, size: i64) -> SearchHit {
        SearchHit {
            name: name.into(), link: link.into(), size, seeders, leechers: 0, engine: "a".into(), engine_id: "a".into(),
            desc_link: String::new(), pub_date: String::new(), info_hash: extract_info_hash(link),
        }
    }

    #[test]
    fn the_same_torrent_from_two_sites_shows_once_with_the_best_numbers() {
        let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
        let mut found = Found::new(&SearchSettings { results_limit: 0, min_seeds: 0, ..Default::default() });
        found.add(vec![hit("one", magnet, -1, -1), hit("two", "https://x/2.torrent", 3, 9)]);
        found.add(vec![hit("one again", &magnet.to_uppercase().replace("MAGNET:?XT=URN:BTIH", "magnet:?xt=urn:btih"), 50, 700)]);
        let all = found.sorted();
        assert_eq!(all.len(), 2);
        assert_eq!((all[0].name.as_str(), all[0].seeders, all[0].size), ("one", 50, 700));
    }

    #[test]
    fn an_update_replaces_old_plugins_but_keeps_the_users_own() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let eng = engines_dir(root);
        fs::create_dir_all(&eng).unwrap();
        let read = |n: &str| fs::read_to_string(eng.join(n)).ok();
        for (n, t) in [("a.py", "# VERSION: 1.0\nold"), ("b.py", "# VERSION: 9.0\nnewer"), ("mine.py", "mine"), ("c.json", "{\"mine\":1}")] {
            fs::write(eng.join(n), t).unwrap();
        }
        let v1: &[(&str, &[u8])] = &[
            ("nova2.py", b"core1"), ("engines/a.py", b"# VERSION: 1.0\nnew"), ("engines/b.py", b"# VERSION: 2.0\nx"),
            ("engines/c.json", b"{}"), ("engines/d.py", b"d1"), ("engines/e.py", b"e1"),
        ];
        refresh_bundled(root, v1).unwrap();
        assert_eq!(read("a.py").unwrap(), "# VERSION: 1.0\nnew");
        assert_eq!(read("b.py").unwrap(), "# VERSION: 9.0\nnewer");
        assert_eq!(read("mine.py").unwrap(), "mine");
        assert_eq!(read("c.json").unwrap(), "{\"mine\":1}");
        assert!(root.join("search").join("replaced").join("a.py").is_file());

        fs::remove_file(eng.join("d.py")).unwrap();
        fs::write(eng.join("e.py"), "edited").unwrap();
        let v2: &[(&str, &[u8])] = &[
            ("nova2.py", b"core2"), ("engines/a.py", b"a2"), ("engines/d.py", b"d2"), ("engines/e.py", b"e2"),
        ];
        refresh_bundled(root, v2).unwrap();
        assert_eq!(read("a.py").unwrap(), "a2");
        assert_eq!(read("d.py"), None);
        assert_eq!(read("e.py").unwrap(), "edited");
        assert_eq!(fs::read_to_string(search_dir(root).join("nova2.py")).unwrap(), "core2");
    }

    #[test]
    fn a_read_only_file_does_not_stop_an_update() {
        let dir = tempfile::tempdir().unwrap();
        let root = search_dir(dir.path());
        fs::create_dir_all(&root).unwrap();
        let helpers = root.join("helpers.py");
        fs::write(&helpers, "old").unwrap();
        let mut perms = fs::metadata(&helpers).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&helpers, perms).unwrap();

        refresh_bundled(dir.path(), &[("helpers.py", b"new"), ("sitelists.py", b"lists")]).unwrap();
        assert_eq!(fs::read_to_string(&helpers).unwrap(), "new");
        assert_eq!(fs::read_to_string(root.join("sitelists.py")).unwrap(), "lists");
        assert!(bundle_marker(dir.path()).is_file());
    }

    #[test]
    fn a_list_shown_in_a_browser_page_is_read_back() {
        let page = r#"<html><body><pre style="x">{"downloads":[{"title":"A &amp;amp; B","uris":["magnet:?a&amp;b"]}]}</pre></body></html>"#;
        let v: serde_json::Value = serde_json::from_str(&json_from_page(page)).unwrap();
        assert_eq!(v["downloads"][0]["uris"][0], "magnet:?a&b");
    }

    #[test]
    fn plugin_errors_read_plainly() {
        assert_eq!(plain_problem("RuntimeError: The site is down"), "The site is down");
        assert_eq!(plain_problem("Connection error: Forbidden"), "Connection error: Forbidden");
    }

    #[test]
    fn reads_jackett_sites_and_peers() {
        let xml = r#"<indexers><indexer id="eztv" configured="true"><title>EZTV</title></indexer><indexer id="x" configured="false"><title>X</title></indexer></indexers>"#;
        assert_eq!(jackett_indexers(xml).unwrap(), vec![("eztv".to_string(), "EZTV".to_string())]);
        assert!(jackett_indexers(r#"<error code="100" description="Invalid API Key"/>"#).is_err());
        let h = jackett_hit(&serde_json::json!({"Title":"T","Link":"http://x/1","Seeders":5,"Peers":7,"Size":10}), "EZTV").unwrap();
        assert_eq!((h.seeders, h.leechers), (5, 2));
    }
}
