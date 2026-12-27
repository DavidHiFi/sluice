use super::*;
use sqlite::Database;

struct Profiles {
    root: Stage,
    old: PathBuf,
    new: PathBuf,
}

impl Profiles {
    fn create() -> Self {
        let root = Stage::create(&std::env::temp_dir()).unwrap();
        let old = root.0.join("SeamlessDownloadManager");
        let new = root.0.join("Sluice");
        fs::create_dir(&old).unwrap();
        Self { root, old, new }
    }

    fn settings(&self) {
        fs::write(
            self.old.join(SETTINGS),
            "\u{feff}{\"temp_suffix\":\".sdm-part\",\"thread_count\":4,\"future\":true}",
        )
        .unwrap();
    }

    fn database(&self) -> Database {
        let path = self.old.join("sdm.db");
        File::create_new(&path).unwrap();
        let db = Database::open(&path).unwrap();
        // Released schema 2. The app, not setup, adds mirrors and torrent columns.
        db.run(
            "CREATE TABLE downloads (
                id INTEGER PRIMARY KEY AUTOINCREMENT, url TEXT NOT NULL, kind TEXT NOT NULL,
                referrer TEXT, user_agent TEXT, secrets BLOB, folder TEXT NOT NULL, name TEXT NOT NULL,
                name_locked INTEGER NOT NULL DEFAULT 0, size INTEGER, downloaded INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL, error TEXT, date_added INTEGER NOT NULL, date_started INTEGER,
                date_finished INTEGER, queue_id INTEGER, category_id INTEGER, threads INTEGER,
                speed_limit INTEGER NOT NULL DEFAULT 0, checksum TEXT, resume TEXT
             );
             CREATE TABLE queues (id INTEGER PRIMARY KEY, name TEXT NOT NULL, max_concurrent INTEGER NOT NULL,
                items TEXT NOT NULL, schedule TEXT NOT NULL, stop_on_empty INTEGER NOT NULL,
                power_action TEXT NOT NULL DEFAULT 'none');
             CREATE TABLE categories (id INTEGER PRIMARY KEY, name TEXT NOT NULL, icon TEXT NOT NULL,
                folder TEXT NOT NULL, use_folder INTEGER NOT NULL, extensions TEXT NOT NULL, url_patterns TEXT NOT NULL);
             PRAGMA user_version=2;
             INSERT INTO downloads (id,url,kind,folder,name,status,date_added,downloaded,secrets)
             VALUES (7,'https://example.invalid/a','http','saved','a','completed',1,55,X'0011AA');
             INSERT INTO queues VALUES(1,'Queue',2,'[7]','{}',0,'none');
             INSERT INTO categories VALUES(1,'Files','','saved',1,'[]','[]');"
        ).unwrap();
        db
    }

    fn migrate(&self) -> Result<()> {
        with_profile(&self.old, &self.new, || Ok(()))
    }

    fn no_stage(&self) {
        for file in fs::read_dir(&self.root.0).unwrap() {
            assert!(
                !file
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".sluice-import-")
            );
        }
    }
}

#[test]
fn first_install_and_existing_sluice_skip_import() {
    let p = Profiles::create();
    assert!(!needed(&p.old, &p.new).unwrap());
    assert!(!needed(&p.root.0.join("absent"), &p.new).unwrap());
    p.settings();
    fs::create_dir(&p.new).unwrap();
    fs::write(p.new.join(HISTORY), b"newer").unwrap();
    fs::write(p.new.join(SETTINGS), b"mine").unwrap();
    assert!(!needed(&p.old, &p.new).unwrap());
    assert_eq!(fs::read(p.new.join(SETTINGS)).unwrap(), b"mine");
    assert_eq!(fs::read(p.new.join(HISTORY)).unwrap(), b"newer");
}

#[test]
fn committed_wal_and_partial_path_survive_without_touching_originals() {
    let p = Profiles::create();
    p.settings();
    let partial = p.root.0.join("résumé '26.sdm-part");
    fs::write(&partial, b"part").unwrap();
    let resume = serde_json::json!({
        "working_path": partial, "file_name": "résumé '26", "total": 10, "resumable": true,
        "validator": {"etag": "same", "last_modified": null},
        "parts": [{"from": 0, "to": 9, "current": 4}], "hls_next_segment": null
    })
    .to_string();

    let db = p.database();
    assert_eq!(db.run("PRAGMA journal_mode=WAL").unwrap(), "wal");
    db.run("PRAGMA wal_autocheckpoint=0").unwrap();
    db.run(&format!(
        "INSERT INTO downloads (id,url,kind,folder,name,status,date_added,downloaded,size,resume)
         VALUES (8,'https://example.invalid/b','http','saved','b','paused',2,4,10,'{}')",
        resume.replace('\'', "''")
    ))
    .unwrap();
    let committed_len = fs::metadata(p.old.join("sdm.db-wal")).unwrap().len();
    db.run(
        "PRAGMA cache_size=2; PRAGMA cache_spill=ON;
            BEGIN; UPDATE downloads SET downloaded=99, secrets=zeroblob(262144) WHERE id=8",
    )
    .unwrap();
    // Reproduce the disk image left by an interrupted writer, before the
    // final connection can checkpoint. Do not include its shared memory.
    let main = fs::read(p.old.join("sdm.db")).unwrap();
    let wal = fs::read(p.old.join("sdm.db-wal")).unwrap();
    assert!(committed_len > 0 && wal.len() as u64 > committed_len);
    drop(db);
    fs::write(p.old.join("sdm.db"), &main).unwrap();
    fs::write(p.old.join("sdm.db-wal"), &wal).unwrap();
    fs::write(p.old.join("sdm.db-shm"), b"stale index").unwrap();

    p.migrate().unwrap();
    assert!(!has_sidecars(&p.new, HISTORY).unwrap());
    let migrated = Database::open(&p.new.join(HISTORY)).unwrap();
    assert_eq!(migrated.run("PRAGMA user_version").unwrap(), "2");
    assert_eq!(migrated.run("SELECT count(*) FROM downloads").unwrap(), "2");
    assert_eq!(
        migrated
            .run("SELECT hex(secrets) FROM downloads WHERE id=7 AND status='completed'")
            .unwrap(),
        "0011AA"
    );
    assert_eq!(migrated.run("SELECT items FROM queues").unwrap(), "[7]");
    assert_eq!(migrated.run("SELECT name FROM categories").unwrap(), "Files");
    assert_eq!(
        migrated
            .run("SELECT resume FROM downloads WHERE id=8 AND status='paused' AND downloaded=4")
            .unwrap(),
        resume
    );
    assert_eq!(fs::read(&partial).unwrap(), b"part");
    assert_eq!(fs::read(p.old.join("sdm.db")).unwrap(), main);
    assert_eq!(fs::read(p.old.join("sdm.db-wal")).unwrap(), wal);
    assert_eq!(fs::read(p.old.join("sdm.db-shm")).unwrap(), b"stale index");
    assert_eq!(
        fs::read(p.new.join(SETTINGS)).unwrap(),
        fs::read(p.old.join(SETTINGS)).unwrap()
    );
    assert!(!needed(&p.old, &p.new).unwrap());
    p.no_stage();
}

#[test]
fn failed_install_rolls_back_only_new_files_then_retries() {
    let p = Profiles::create();
    p.settings();
    drop(p.database());
    fs::create_dir_all(p.new.join("bin")).unwrap();
    let keep = p.new.join("bin/keep.txt");
    fs::write(&keep, b"untouched").unwrap();
    let before = fs::read(p.old.join("sdm.db")).unwrap();
    let error = with_profile(&p.old, &p.new, || {
        assert!(p.new.join(HISTORY).is_file() && p.new.join(SETTINGS).is_file());
        bail!("simulated setup failure")
    })
    .unwrap_err();
    assert_eq!(error.to_string(), "simulated setup failure");
    assert!(!p.new.join(HISTORY).exists() && !p.new.join(SETTINGS).exists());
    assert_eq!(fs::read(keep).unwrap(), b"untouched");
    assert_eq!(fs::read(p.old.join("sdm.db")).unwrap(), before);
    p.no_stage();
    p.migrate().unwrap();
    assert!(!needed(&p.old, &p.new).unwrap());
    p.no_stage();
}

#[test]
fn busy_history_fails_before_install_and_can_retry() {
    let p = Profiles::create();
    p.settings();
    let writer = p.database();
    assert!(with_profile(&p.old, &p.new, || panic!("installed while busy")).is_err());
    assert!(!p.new.exists());
    p.no_stage();
    drop(writer);
    p.migrate().unwrap();
    assert!(p.new.join(HISTORY).is_file());
}

#[test]
fn interrupted_registration_retries_without_overwriting_a_completed_import() {
    let p = Profiles::create();
    p.settings();
    drop(p.database());
    p.migrate().unwrap();
    fs::write(p.new.join(PENDING), MARKER).unwrap();
    fs::write(p.new.join(SETTINGS), b"{}").unwrap();
    let before = fs::read(p.new.join(HISTORY)).unwrap();
    assert!(needed(&p.old, &p.new).unwrap());
    assert!(with_profile(&p.old, &p.new, || bail!("registration failed")).is_err());
    assert!(needed(&p.old, &p.new).unwrap());
    p.migrate().unwrap();
    assert!(!needed(&p.old, &p.new).unwrap());
    assert_eq!(fs::read(p.new.join(SETTINGS)).unwrap(), b"{}");
    assert_eq!(fs::read(p.new.join(HISTORY)).unwrap(), before);
    p.no_stage();
}

#[test]
fn retry_after_interruption_keeps_identical_settings_but_refuses_a_merge() {
    let p = Profiles::create();
    p.settings();
    drop(p.database());
    fs::create_dir(&p.new).unwrap();
    fs::write(p.new.join(SETTINGS), b"{}").unwrap();
    assert!(p.migrate().is_err());
    assert_eq!(fs::read(p.new.join(SETTINGS)).unwrap(), b"{}");
    assert!(!p.new.join(HISTORY).exists());
    fs::copy(p.old.join(SETTINGS), p.new.join(SETTINGS)).unwrap();
    assert!(with_profile(&p.old, &p.new, || bail!("late failure")).is_err());
    assert!(p.new.join(SETTINGS).exists());
    p.migrate().unwrap();
    assert!(p.new.join(HISTORY).is_file());
    p.no_stage();
}

#[test]
fn corrupt_settings_history_and_unknown_schema_block_import() {
    let p = Profiles::create();
    fs::write(p.old.join(SETTINGS), b"{").unwrap();
    assert!(p.migrate().is_err());
    p.settings();
    let db = p.database();
    db.run("PRAGMA user_version=6").unwrap();
    drop(db);
    assert!(p.migrate().is_err());
    fs::write(p.old.join("sdm.db"), b"damaged").unwrap();
    assert!(p.migrate().is_err());
    assert!(!p.new.exists());
    p.no_stage();
}

#[test]
fn orphan_database_files_never_attach_to_another_profile() {
    let p = Profiles::create();
    p.settings();
    fs::write(p.old.join("sdm.db-wal"), b"unpaired").unwrap();
    assert!(p.migrate().is_err());
    fs::remove_file(p.old.join("sdm.db-wal")).unwrap();
    drop(p.database());
    fs::create_dir(&p.new).unwrap();
    for suffix in SIDECARS {
        let path = p.new.join(format!("{HISTORY}{suffix}"));
        fs::write(&path, b"existing").unwrap();
        assert!(p.migrate().is_err());
        assert_eq!(fs::read(&path).unwrap(), b"existing");
        fs::remove_file(path).unwrap();
    }
    assert!(!p.new.join(SETTINGS).exists());
}

#[test]
fn damaged_wal_does_not_silently_lose_pending_history() {
    let p = Profiles::create();
    drop(p.database());
    for bad in [b"short".as_slice(), &[0u8; 32]] {
        fs::write(p.old.join("sdm.db-wal"), bad).unwrap();
        assert!(p.migrate().is_err());
        assert!(!p.new.exists());
        assert_eq!(fs::read(p.old.join("sdm.db-wal")).unwrap(), bad);
    }
    p.no_stage();
}

#[test]
fn database_only_import_is_independent_and_never_reused_as_a_source() {
    let p = Profiles::create();
    drop(p.database());
    p.migrate().unwrap();
    let old = Database::open(&p.old.join("sdm.db")).unwrap();
    old.run("DELETE FROM downloads").unwrap();
    let new = Database::open(&p.new.join(HISTORY)).unwrap();
    assert_eq!(new.run("SELECT count(*) FROM downloads").unwrap(), "1");
    assert!(!needed(&p.old, &p.new).unwrap());
    assert!(!p.new.join(SETTINGS).exists());
    p.no_stage();
}

#[test]
fn settings_only_keeps_feed_preferences_and_skips_code_and_binaries() {
    let p = Profiles::create();
    p.settings();
    fs::create_dir_all(p.old.join("rss")).unwrap();
    for name in RSS {
        fs::write(p.old.join(name), b"{}").unwrap();
    }
    fs::create_dir_all(p.old.join("search/nova3")).unwrap();
    fs::write(p.old.join("search/nova3/old.py"), b"unused").unwrap();
    fs::write(p.old.join("other.exe"), b"unused").unwrap();
    p.migrate().unwrap();
    for name in RSS {
        assert_eq!(fs::read(p.new.join(name)).unwrap(), b"{}");
    }
    assert!(!p.new.join("search").exists() && !p.new.join("other.exe").exists());
    assert!(!p.new.join(HISTORY).exists());
    assert!(!needed(&p.old, &p.new).unwrap());
    p.no_stage();
}

#[test]
fn locked_write_log_copy_blocks_then_retries_without_changing_either_copy() {
    use std::os::windows::fs::OpenOptionsExt;
    let p = Profiles::create();
    p.settings();
    let db = p.database();
    assert_eq!(db.run("PRAGMA journal_mode=WAL").unwrap(), "wal");
    db.run("PRAGMA wal_autocheckpoint=0").unwrap();
    db.run(
        "PRAGMA cache_size=2; PRAGMA cache_spill=ON;
         BEGIN; UPDATE downloads SET downloaded=99, secrets=zeroblob(262144) WHERE id=7",
    )
    .unwrap();
    let main = fs::read(p.old.join("sdm.db")).unwrap();
    let wal = fs::read(p.old.join("sdm.db-wal")).unwrap();
    assert!(wal.len() > 32, "write log was {} bytes", wal.len());
    drop(db);
    let copy = p.root.0.join("copy");
    fs::create_dir(&copy).unwrap();
    fs::write(copy.join("sdm.db"), &main).unwrap();
    fs::write(copy.join("sdm.db-wal"), &wal).unwrap();
    fs::copy(p.old.join(SETTINGS), copy.join(SETTINGS)).unwrap();
    let lock = File::options().read(true).share_mode(0).open(copy.join("sdm.db-wal")).unwrap();
    let err = with_profile(&copy, &p.new, || panic!("installed while the write log was locked")).unwrap_err();
    assert!(err.to_string().contains("busy or unreadable"), "{err}");
    assert!(!p.new.exists());
    assert_eq!(fs::read(copy.join("sdm.db")).unwrap(), main);
    let still_locked = fs::read(copy.join("sdm.db-wal"));
    assert!(still_locked.is_err(), "the locked write log was readable");
    drop(lock);
    assert_eq!(fs::read(copy.join("sdm.db-wal")).unwrap(), wal);
    with_profile(&copy, &p.new, || Ok(())).unwrap();
    assert_eq!(fs::read(copy.join("sdm.db")).unwrap(), main);
    assert_eq!(fs::read(copy.join("sdm.db-wal")).unwrap(), wal);
    assert!(p.new.join(HISTORY).is_file());
    assert!(!has_sidecars(&p.new, HISTORY).unwrap());
    p.no_stage();
}

#[test]
fn newer_profile_copy_is_left_unchanged() {
    let p = Profiles::create();
    p.settings();
    drop(p.database());
    let copy = p.root.0.join("copy");
    fs::create_dir(&copy).unwrap();
    fs::copy(p.old.join("sdm.db"), copy.join("sdm.db")).unwrap();
    fs::copy(p.old.join(SETTINGS), copy.join(SETTINGS)).unwrap();
    fs::create_dir(&p.new).unwrap();
    let history = b"newer-history-copy";
    let settings = b"{\"mine\":true}";
    fs::write(p.new.join(HISTORY), history).unwrap();
    fs::write(p.new.join(SETTINGS), settings).unwrap();
    let err = with_profile(&copy, &p.new, || panic!("installed over a newer profile")).unwrap_err();
    assert!(err.to_string().contains("Please run setup again"), "{err}");
    assert_eq!(fs::read(p.new.join(HISTORY)).unwrap(), history);
    assert_eq!(fs::read(p.new.join(SETTINGS)).unwrap(), settings);
    assert_eq!(fs::read(copy.join("sdm.db")).unwrap(), fs::read(p.old.join("sdm.db")).unwrap());
    p.no_stage();
}

#[test]
fn interrupted_upgrade_retries_from_a_copy_without_merging_later_changes() {
    let p = Profiles::create();
    p.settings();
    drop(p.database());
    let copy = p.root.0.join("copy");
    fs::create_dir(&copy).unwrap();
    fs::copy(p.old.join("sdm.db"), copy.join("sdm.db")).unwrap();
    fs::copy(p.old.join(SETTINGS), copy.join(SETTINGS)).unwrap();
    let old_db = fs::read(copy.join("sdm.db")).unwrap();
    let old_settings = fs::read(copy.join(SETTINGS)).unwrap();
    with_profile(&copy, &p.new, || Ok(())).unwrap();
    let saved_history = fs::read(p.new.join(HISTORY)).unwrap();
    let saved_settings = fs::read(p.new.join(SETTINGS)).unwrap();
    fs::write(p.new.join(PENDING), MARKER).unwrap();
    fs::write(copy.join(SETTINGS), b"{\"other\":true}").unwrap();
    with_profile(&copy, &p.new, || Ok(())).unwrap();
    assert!(!p.new.join(PENDING).exists());
    assert_eq!(fs::read(p.new.join(HISTORY)).unwrap(), saved_history);
    assert_eq!(fs::read(p.new.join(SETTINGS)).unwrap(), saved_settings);
    assert_eq!(fs::read(p.new.join(SETTINGS)).unwrap(), old_settings);
    assert_eq!(fs::read(copy.join("sdm.db")).unwrap(), old_db);
    assert_eq!(fs::read(copy.join(SETTINGS)).unwrap(), b"{\"other\":true}");
    p.no_stage();
}
