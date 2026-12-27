use cadet_backend_local_db::{LocalDbBackend, Place};
use rusqlite::Connection;
use std::path::{Path, PathBuf};

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

fn assert_refused(path: &Path) {
    let place = Place::new(path.into(), path.with_extension("toml"));
    let opens = [
        LocalDbBackend::initialize,
        LocalDbBackend::open_existing,
        LocalDbBackend::open_read_only,
    ];
    for open in opens {
        let message = open(&place).err().unwrap().to_string();
        let name = path.to_str().unwrap();
        assert_eq!(message.matches(name).count(), 1, "{message}");
        assert!(
            message.contains("file is not a Cadet project database"),
            "{message}"
        );
    }
}

#[test]
fn foreign_databases_are_refused_before_journal_or_schema_writes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for (name, sql) in [
        (
            "other-table",
            "CREATE TABLE deliveries (id INTEGER PRIMARY KEY);",
        ),
        (
            "other-meta",
            "CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
                        INSERT INTO meta VALUES ('version', '2');",
        ),
        ("application", "PRAGMA application_id = 932;"),
    ] {
        let path = root.join(format!("{name}.db"));
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(sql).unwrap();
        drop(conn);
        let before = std::fs::read(&path).unwrap();
        assert_refused(&path);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(!sidecar(&path, "-wal").exists());
        assert!(!sidecar(&path, "-shm").exists());
    }

    let path = root.join("foreign-table-in-wal-mode.db");
    let place = Place::new(path.clone(), path.with_extension("toml"));
    drop(LocalDbBackend::initialize(&place).unwrap());
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TABLE deliveries (id INTEGER PRIMARY KEY);")
        .unwrap();
    drop(conn);
    let before = std::fs::read(&path).unwrap();
    assert_refused(&path);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(!sidecar(&path, "-wal").exists());
    assert!(!sidecar(&path, "-shm").exists());

    let journal = sidecar(&path, "-journal");
    std::fs::write(&journal, []).unwrap();
    assert_refused(&path);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(std::fs::read(&journal).unwrap(), []);
    assert!(!sidecar(&path, "-wal").exists());
    assert!(!sidecar(&path, "-shm").exists());
}

#[test]
fn foreign_schema_still_in_wal_is_refused_without_creating_shared_memory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let source = root.join("source.db");
    let conn = Connection::open(&source).unwrap();
    conn.execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE foreign_data (value TEXT);")
        .unwrap();
    for existing_shm in [false, true] {
        let path = root.join(format!("foreign-{existing_shm}.db"));
        let wal = sidecar(&path, "-wal");
        let shm = sidecar(&path, "-shm");
        std::fs::copy(&source, &path).unwrap();
        std::fs::copy(sidecar(&source, "-wal"), &wal).unwrap();
        if existing_shm {
            std::fs::copy(sidecar(&source, "-shm"), &shm).unwrap();
        }

        let before = std::fs::read(&path).unwrap();
        let before_wal = std::fs::read(&wal).unwrap();
        let before_shm = existing_shm.then(|| std::fs::read(&shm).unwrap());
        assert_refused(&path);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(std::fs::read(&wal).unwrap(), before_wal);
        if let Some(before) = before_shm {
            assert_eq!(std::fs::read(&shm).unwrap(), before);
        } else {
            assert!(!shm.exists());
        }
    }
}
