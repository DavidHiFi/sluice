//! Windows ships SQLite with the OS. Use it only on the closed, private
//! snapshot. The app owns schema upgrades when it first opens sluice.db.
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::ptr;

use anyhow::{Context, Result, ensure};

type Callback = unsafe extern "system" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int;

#[link(name = "winsqlite3")]
unsafe extern "system" {
    fn sqlite3_open_v2(path: *const c_char, db: *mut *mut c_void, flags: c_int, vfs: *const c_char) -> c_int;
    fn sqlite3_exec(
        db: *mut c_void,
        sql: *const c_char,
        cb: Callback,
        data: *mut c_void,
        err: *mut *mut c_char,
    ) -> c_int;
    fn sqlite3_close(db: *mut c_void) -> c_int;
}

pub(super) struct Database(*mut c_void);

impl Drop for Database {
    fn drop(&mut self) {
        // SQLite accepts a null handle and may return a handle even on error.
        unsafe {
            sqlite3_close(self.0);
        }
    }
}

impl Database {
    pub(super) fn open(path: &Path) -> Result<Self> {
        const SQLITE_OPEN_READWRITE: c_int = 2;
        let path = CString::new(path.to_str().context("Invalid database path")?)?;
        let mut db = Self(ptr::null_mut());
        // Do not let SQLite create a missing database in place of the snapshot.
        let rc = unsafe { sqlite3_open_v2(path.as_ptr(), &mut db.0, SQLITE_OPEN_READWRITE, ptr::null()) };
        ensure!(rc == 0, "Could not open the database copy (SQLite {rc}).");
        Ok(db)
    }

    // All queries return at most one row. Never include profile contents in errors.
    pub(super) fn run(&self, sql: &str) -> Result<String> {
        unsafe extern "system" fn first(
            data: *mut c_void,
            n: c_int,
            values: *mut *mut c_char,
            _: *mut *mut c_char,
        ) -> c_int {
            if n > 0 && !values.is_null() && unsafe { !(*values).is_null() } {
                // sqlite3_exec calls this synchronously. Copy the text before
                // returning to SQLite, which owns the callback's value array.
                unsafe { *data.cast::<String>() = CStr::from_ptr(*values).to_string_lossy().into_owned() };
            }
            0
        }
        let sql = CString::new(sql)?;
        let mut answer = String::new();
        let rc = unsafe {
            sqlite3_exec(
                self.0,
                sql.as_ptr(),
                first,
                ptr::from_mut(&mut answer).cast(),
                ptr::null_mut(),
            )
        };
        ensure!(rc == 0, "Could not read the database copy (SQLite {rc}).");
        Ok(answer)
    }
}

pub(super) fn recover(path: &Path) -> Result<()> {
    let db = Database::open(path)?;
    // Leaving WAL mode checkpoints committed transactions and discards incomplete
    // ones. Never publish a database that still depends on a sidecar.
    ensure!(
        db.run("PRAGMA trusted_schema=OFF; PRAGMA journal_mode=DELETE")? == "delete",
        "Database is busy."
    );
    ensure!(db.run("PRAGMA integrity_check(1)")? == "ok", "The database is damaged.");
    let version: u32 = db.run("PRAGMA user_version")?.parse()?;
    ensure!((1..=5).contains(&version), "Unsupported download history version.");
    db.run(
        "SELECT id, url, kind, referrer, user_agent, secrets, folder, name, name_locked, size,
                downloaded, status, error, date_added, date_started, date_finished, queue_id,
                category_id, threads, speed_limit, checksum, resume FROM downloads LIMIT 0;
         SELECT id, name, max_concurrent, items, schedule, stop_on_empty FROM queues LIMIT 0;
         SELECT id, name, icon, folder, use_folder, extensions, url_patterns FROM categories LIMIT 0;",
    )?;
    for (since, query) in [
        (2, "SELECT power_action FROM queues LIMIT 0"),
        (3, "SELECT mirrors FROM downloads LIMIT 0"),
        (4, "SELECT video_format, audio_only FROM downloads LIMIT 0"),
        (5, "SELECT torrent_options FROM downloads LIMIT 0"),
    ] {
        if version >= since {
            db.run(query)?;
        }
    }
    Ok(())
}
