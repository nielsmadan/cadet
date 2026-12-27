use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileFacts {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    len: u64,
    mtime: Option<SystemTime>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbStamp {
    db: Option<FileFacts>,
    wal: Option<FileFacts>,
    config: Option<FileFacts>,
}

pub(crate) fn wal_path(store: &Path) -> PathBuf {
    let mut os = store.as_os_str().to_os_string();
    os.push("-wal");
    PathBuf::from(os)
}

impl DbStamp {
    pub fn read(store: &Path, config: &Path) -> Self {
        Self {
            db: read_file_facts(store),
            wal: read_file_facts(&wal_path(store)).filter(|f| f.len > 0),
            config: read_file_facts(config),
        }
    }

    pub(crate) fn with_config_from(mut self, earlier: &Self) -> Self {
        self.config = earlier.config.clone();
        self
    }
}

fn read_file_facts(path: &Path) -> Option<FileFacts> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let (dev, ino) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    Some(FileFacts {
        #[cfg(unix)]
        dev,
        #[cfg(unix)]
        ino,
        len: meta.len(),
        mtime: meta.modified().ok(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn stamp_ignores_empty_wal_and_detects_wal_checkpoint_and_config_changes() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("work.db");
        let cfg = dir.path().join("work.toml");
        std::fs::write(&cfg, "name = \"Work\"\n").unwrap();

        let conn = Connection::open(&db).unwrap();
        conn.query_row("PRAGMA journal_mode = WAL;", [], |r| r.get::<_, String>(0))
            .unwrap();
        conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)", [])
            .unwrap();
        drop(conn);

        let after_init = DbStamp::read(&db, &cfg);

        // An empty 0-byte -wal (as created briefly on read-only open) does not change the stamp.
        std::fs::write(wal_path(&db), b"").unwrap();
        assert_eq!(DbStamp::read(&db, &cfg), after_init);
        std::fs::remove_file(wal_path(&db)).unwrap();

        let conn = Connection::open(&db).unwrap();
        conn.execute("INSERT INTO t (v) VALUES ('one')", [])
            .unwrap();
        let after_wal_write = DbStamp::read(&db, &cfg);
        assert_ne!(after_wal_write, after_init);

        conn.execute("INSERT INTO t (v) VALUES ('two')", [])
            .unwrap();
        let after_second_wal = DbStamp::read(&db, &cfg);
        assert_ne!(after_second_wal, after_wal_write);

        drop(conn);
        let after_checkpoint = DbStamp::read(&db, &cfg);
        assert_ne!(after_checkpoint, after_init);
        assert_ne!(after_checkpoint, after_second_wal);

        let conn = Connection::open(&db).unwrap();
        let _: i64 = conn
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        drop(conn);
        assert_eq!(DbStamp::read(&db, &cfg), after_checkpoint);

        std::fs::write(&cfg, "name = \"Renamed\"\n").unwrap();
        assert_ne!(DbStamp::read(&db, &cfg), after_checkpoint);
    }

    #[cfg(unix)]
    #[test]
    fn stamp_detects_atomic_file_replace_with_same_size_and_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("work.db");
        let cfg = dir.path().join("work.toml");
        std::fs::write(&db, b"same-size-bytes!").unwrap();
        std::fs::write(&cfg, "name = \"Work\"\n").unwrap();
        let fixed_mtime = std::fs::metadata(&db).unwrap().modified().unwrap();
        let before = DbStamp::read(&db, &cfg);

        let replacement = dir.path().join("work.db.new");
        {
            let file = std::fs::File::create(&replacement).unwrap();
            std::io::Write::write_all(&mut &file, b"diff-size-bytes!").unwrap();
            file.set_modified(fixed_mtime).unwrap();
        }
        std::fs::rename(&replacement, &db).unwrap();
        let after = DbStamp::read(&db, &cfg);
        assert_ne!(
            after, before,
            "atomic replacement with identical size and mtime must change DbStamp via inode"
        );
    }
}
