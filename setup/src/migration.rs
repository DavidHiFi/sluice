//! Import only profile data. Download paths (including .sdm-part files) are
//! absolute in the resume records. Moving or renaming those files breaks resume.
mod sqlite;
#[cfg(test)]
mod tests;

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];
const SETTINGS: &str = "settings.json";
const HISTORY: &str = "sluice.db";
const PENDING: &str = ".sdm-upgrade-pending";
const MARKER: &[u8] = b"Sluice profile upgrade 1\n";
const RSS: [&str; 3] = ["rss/feeds.json", "rss/download_rules.json", "rss/state.json"];

/// Distinguish missing from unreadable. Do not follow junctions into another profile.
fn present(path: &Path, directory: bool) -> Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        meta.file_attributes() & 0x400 == 0,
        "A profile path is redirected. Check the download manager folders."
    );
    ensure!(
        if directory { meta.is_dir() } else { meta.is_file() },
        "Unexpected profile file or folder."
    );
    Ok(true)
}

fn has_sidecars(dir: &Path, db: &str) -> Result<bool> {
    for suffix in SIDECARS {
        if present(&dir.join(format!("{db}{suffix}")), false)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn pending(new: &Path) -> Result<bool> {
    let path = new.join(PENDING);
    if !present(&path, false)? {
        return Ok(false);
    }
    ensure!(fs::read(path)? == MARKER, "An unknown file is blocking the upgrade.");
    Ok(true)
}

pub(super) fn needed(old: &Path, new: &Path) -> Result<bool> {
    present(new, true)?;
    if pending(new)? {
        return Ok(true);
    }
    needs_copy(old, new)
}

fn needs_copy(old: &Path, new: &Path) -> Result<bool> {
    if present(&new.join(HISTORY), false)? {
        return Ok(false);
    }
    if !present(old, true)? {
        return Ok(false);
    }
    let db = present(&old.join("sdm.db"), false)?;
    ensure!(
        db || !has_sidecars(old, "sdm.db")?,
        "The old download history is missing its main file."
    );
    let settings = present(&old.join(SETTINGS), false)?;
    if !db && (!settings || present(&new.join(SETTINGS), false)?) {
        return Ok(false);
    }
    ensure!(
        !has_sidecars(new, HISTORY)?,
        "Sluice has unfinished database recovery files."
    );
    Ok(true)
}

struct Stage(PathBuf);

impl Stage {
    fn create(parent: &Path) -> Result<Self> {
        for n in 0..64 {
            let path = parent.join(format!(".sluice-import-{}-{n}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        bail!("Could not create a temporary folder for your download history.")
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        // The directory was created exclusively by this attempt. Never reuse or
        // clean another attempt's folder, even when Windows reuses a process id.
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn locked_reader(path: &Path) -> Result<File> {
    // FILE_SHARE_READ denies writers and renames for the lifetime of this handle.
    File::options()
        .read(true)
        .share_mode(1)
        .open(path)
        .context("Close the old download manager and try again. A profile file is busy or unreadable.")
}

fn snapshot(old: &Path, stage: &Path, readers: &mut Vec<File>) -> Result<()> {
    // Acquire the main file first. SQLite needs a writable handle on it before
    // it can start a writer or replace the WAL. Recover only the private copy.
    let db = locked_reader(&old.join("sdm.db"))?;
    for suffix in ["", "-wal", "-journal"] {
        let src = old.join(format!("sdm.db{suffix}"));
        if !suffix.is_empty() && !present(&src, false)? {
            continue;
        }
        let mut input = if suffix.is_empty() {
            db.try_clone()?
        } else {
            locked_reader(&src)?
        };
        let mut output = File::create_new(stage.join(format!("{HISTORY}{suffix}")))?;
        let length = input.metadata()?.len();
        // SQLite treats an unreadable WAL header as an empty log. Do not
        // silently import only the older main database in that case.
        if suffix == "-wal" && length != 0 {
            let mut header = [0; 32];
            input
                .read_exact(&mut header)
                .context("The old download history has an incomplete write log.")?;
            ensure!(
                matches!(header[..4], [0x37, 0x7f, 0x06, 0x82 | 0x83]),
                "The old download history has an invalid write log."
            );
            output.write_all(&header)?;
        }
        io::copy(&mut input, &mut output)?;
        ensure!(output.metadata()?.len() == length, "Incomplete download history.");
        output.sync_all()?;
        readers.push(input);
    }
    // SQLite rebuilds its transient shared-memory index from the WAL.
    sqlite::recover(&stage.join(HISTORY)).context("Could not recover the old download history.")?;
    ensure!(
        !has_sidecars(stage, HISTORY)?,
        "Could not finish saving the download history."
    );
    Ok(())
}

fn stage_json(old: &Path, new: &Path, stage: &Path, name: &str, readers: &mut Vec<File>) -> Result<bool> {
    let source = old.join(name);
    if !present(&source, false)? {
        return Ok(false);
    }
    let mut text = String::new();
    let mut file = locked_reader(&source)?;
    file.read_to_string(&mut text)?;
    readers.push(file);
    ensure!(
        serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')).is_ok_and(|v| v.is_object()),
        "Could not read the old {name}. The original has been kept."
    );
    if present(&new.join(name), false)? {
        // A power loss can leave an already published settings file, before
        // the database. Accept an exact retry, never merge different profiles.
        ensure!(
            fs::read(new.join(name))? == text.as_bytes(),
            "Sluice already has different {name}. Both profiles have been kept."
        );
        return Ok(false);
    }
    let path = stage.join(name);
    let mut file = File::create_new(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    Ok(true)
}

/// Both application mutexes are held until the installer finishes. Publish
/// the history last, so interrupted upgrades can recognise a complete profile.
pub(super) fn with_profile(old: &Path, new: &Path, install: impl FnOnce() -> Result<()>) -> Result<()> {
    ensure!(needed(old, new)?, "The profile changed. Please run setup again.");
    // A hard stop after publishing the history can leave shortcuts or the
    // startup handover unfinished. Retry those steps without recopying data.
    let pending_path = new.join(PENDING);
    let resuming = pending(new)?;
    if resuming && !needs_copy(old, new)? {
        ensure!(
            present(&new.join(HISTORY), false)? || present(&new.join(SETTINGS), false)?,
            "The interrupted upgrade has no saved profile. The old files are intact."
        );
        install()?;
        fs::remove_file(pending_path)?;
        return Ok(());
    }
    let stage = Stage::create(new.parent().context("Missing profile folder")?)?;
    let mut files = Vec::new();
    let mut readers = Vec::new();
    if !resuming {
        fs::write(stage.0.join(PENDING), MARKER)?;
        files.push(PENDING);
    }
    if present(&old.join("rss"), true)? {
        present(&new.join("rss"), true)?;
        fs::create_dir(stage.0.join("rss"))?;
        for name in RSS {
            if stage_json(old, new, &stage.0, name, &mut readers)? {
                files.push(name);
            }
        }
    }
    // For a settings-only profile this is the final file, so an interruption
    // cannot cause setup to skip feed preferences on the next attempt.
    if stage_json(old, new, &stage.0, SETTINGS, &mut readers)? {
        files.push(SETTINGS);
    }
    if present(&old.join("sdm.db"), false)? {
        snapshot(old, &stage.0, &mut readers)?;
        files.push(HISTORY);
    }

    let mut added = Vec::new();
    let mut dirs = Vec::new();
    let result = (|| {
        if !present(new, true)? {
            fs::create_dir(new)?;
            dirs.push(new.to_owned());
        }
        for name in files {
            let dest = new.join(name);
            let dir = dest.parent().context("Missing profile folder")?;
            if !present(dir, true)? {
                fs::create_dir(dir)?;
                dirs.push(dir.to_owned());
            }
            // Link the verified independent copy, never the original. Creating
            // a link is atomic and cannot replace a file added concurrently.
            fs::hard_link(stage.0.join(name), &dest).with_context(|| format!("Could not put {name} in place."))?;
            added.push(dest.clone());
            readers.push(locked_reader(&dest)?);
        }
        install()
    })();
    drop(readers);
    if result.is_err() {
        for file in added.iter().rev() {
            fs::remove_file(file)
                .context("Setup stopped. Could not undo the profile copy. The old files are intact.")?;
        }
        for dir in dirs.iter().rev() {
            let _ = fs::remove_dir(dir); // only if still empty
        }
    } else {
        fs::remove_file(pending_path)?;
    }
    result
}
