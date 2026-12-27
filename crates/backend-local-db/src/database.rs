use crate::schema;
use cadet_core::BackendError;
use rusqlite::{Connection, OpenFlags, ffi};
use std::collections::BTreeSet;
use std::fmt::{Display, Write as _};
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const SIDECARS: [&str; 2] = ["-wal", "-journal"];

pub(crate) struct DatabaseFile {
    pub(crate) path: PathBuf,
    #[cfg(unix)]
    device_inode: (u64, u64),
}

pub(crate) struct Schema {
    tables: BTreeSet<String>,
}

#[derive(PartialEq, Eq)]
struct FileState {
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    device_inode: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
}

impl FileState {
    fn read(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::metadata(path)?;
        Ok(Self {
            size: metadata.len(),
            modified: metadata.modified()?,
            #[cfg(unix)]
            device_inode: device_inode(&metadata),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

impl Schema {
    pub(crate) fn is_blank(&self) -> bool {
        self.tables.is_empty()
    }

    pub(crate) fn has(&self, name: &str) -> bool {
        self.tables.contains(name)
    }
}

impl DatabaseFile {
    pub(crate) fn new(path: &Path) -> io::Result<Self> {
        let metadata = fs::metadata(path)?;
        if !metadata.is_file() {
            return Err(io::Error::other("database path is not a regular file"));
        }
        Ok(Self {
            path: path.into(),
            #[cfg(unix)]
            device_inode: device_inode(&metadata),
        })
    }

    pub(crate) fn check(&self) -> Result<(), BackendError> {
        #[cfg(unix)]
        if device_inode(&fs::metadata(&self.path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                self.replaced()
            } else {
                self.error(error)
            }
        })?) != self.device_inode
        {
            return Err(self.replaced());
        }
        Ok(())
    }

    #[cfg(unix)]
    fn replaced(&self) -> BackendError {
        BackendError::Unavailable(format!(
            "database file {} changed while it was open",
            self.path.display()
        ))
    }

    pub(crate) fn error(&self, error: impl Display) -> BackendError {
        path_error(&self.path, error)
    }

    pub(crate) fn validate_schema(&self, conn: &Connection) -> Result<Schema, BackendError> {
        inspect_connection(conn)
            .map_err(|error| self.error(error))?
            .ok_or_else(|| self.error("file is not a Cadet project database"))
    }

    pub(crate) fn inspect(&self, nofollow: bool) -> Result<Schema, BackendError> {
        let mut flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        flags.set(OpenFlags::SQLITE_OPEN_NOFOLLOW, nofollow);
        let before = self.file_state(&self.path)?;
        let companions = self.companion_states()?;
        let schema = if companions.iter().any(Option::is_some) {
            self.inspect_copy(flags, before, companions)?
        } else {
            let schema = inspect_path(
                Path::new(&immutable_uri(&self.path)),
                flags | OpenFlags::SQLITE_OPEN_URI,
            );
            let companions = self.companion_states()?;
            if companions.iter().any(Option::is_some) {
                self.inspect_copy(flags, before, companions)?
            } else if before == self.file_state(&self.path)? {
                schema.map_err(|error| self.error(error))?
            } else {
                return Err(self.probe_changed());
            }
        };
        self.check()?;
        schema.ok_or_else(|| self.error("file is not a Cadet project database"))
    }

    fn companion_states(&self) -> Result<[Option<FileState>; 2], BackendError> {
        let state = |suffix| match FileState::read(&sidecar(&self.path, suffix)) {
            Ok(state) => Ok(Some(state)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(self.error(error)),
        };
        Ok([state(SIDECARS[0])?, state(SIDECARS[1])?])
    }

    fn inspect_copy(
        &self,
        flags: OpenFlags,
        main: FileState,
        companions: [Option<FileState>; 2],
    ) -> Result<Option<Schema>, BackendError> {
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let scratch = builder.tempdir().map_err(|error| self.error(error))?;
        let copy = scratch
            .path()
            .canonicalize()
            .map_err(|error| self.error(error))?
            .join("store.db");
        self.copy_main(&copy, flags, main.size)?;
        for (suffix, state) in SIDECARS.into_iter().zip(&companions) {
            if state.is_some() {
                fs::copy(sidecar(&self.path, suffix), sidecar(&copy, suffix))
                    .map_err(|error| self.probe_error(error))?;
            }
        }
        if main != self.file_state(&self.path)? || companions != self.companion_states()? {
            return Err(self.probe_changed());
        }
        let flags = (flags - OpenFlags::SQLITE_OPEN_READ_ONLY) | OpenFlags::SQLITE_OPEN_READ_WRITE;
        inspect_path(&copy, flags).map_err(|error| self.error(error))
    }

    fn copy_main(
        &self,
        destination: &Path,
        flags: OpenFlags,
        size: u64,
    ) -> Result<(), BackendError> {
        let size = i64::try_from(size).map_err(|error| self.error(error))?;
        let source = Connection::open_with_flags(
            immutable_uri(&self.path),
            flags | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(|error| self.error(error))?;
        let mut file = std::ptr::null_mut::<ffi::sqlite3_file>();
        // SAFETY: The result points into source, which stays open through the copy.
        let status = unsafe {
            ffi::sqlite3_file_control(
                source.handle(),
                c"main".as_ptr(),
                ffi::SQLITE_FCNTL_FILE_POINTER,
                (&raw mut file).cast(),
            )
        };
        if status != ffi::SQLITE_OK {
            return Err(self.error(ffi::Error::new(status)));
        }
        let file = std::ptr::NonNull::new(file)
            .ok_or_else(|| self.error("SQLite did not open a database file"))?;
        // SAFETY: The open main database owns file and its VFS method table.
        let read = unsafe { file.as_ref().pMethods.as_ref() }
            .and_then(|methods| methods.xRead)
            .ok_or_else(|| self.error("SQLite's file driver cannot read the database file"))?;
        let mut target = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(destination)
            .map_err(|error| self.error(error))?;
        let mut buffer = vec![0u8; 64 * 1024];
        let mut offset = 0;
        while offset < size {
            let count = (size - offset).min(buffer.len() as i64) as usize;
            // SAFETY: xRead gets a writable buffer of at least count bytes and a live file.
            let status = unsafe {
                read(
                    file.as_ptr(),
                    buffer.as_mut_ptr().cast(),
                    count as i32,
                    offset,
                )
            };
            if status == ffi::SQLITE_IOERR_SHORT_READ {
                return Err(self.probe_changed());
            }
            if status != ffi::SQLITE_OK {
                return Err(self.error(ffi::Error::new(status)));
            }
            target
                .write_all(&buffer[..count])
                .map_err(|error| self.error(error))?;
            offset += count as i64;
        }
        Ok(())
    }

    fn file_state(&self, path: &Path) -> Result<FileState, BackendError> {
        FileState::read(path).map_err(|error| self.probe_error(error))
    }

    fn probe_error(&self, error: io::Error) -> BackendError {
        if error.kind() == io::ErrorKind::NotFound {
            self.probe_changed()
        } else {
            self.error(error)
        }
    }

    fn probe_changed(&self) -> BackendError {
        BackendError::Unavailable(format!(
            "database file {} changed during inspection, retry the command",
            self.path.display()
        ))
    }
}

pub(crate) fn path_error(path: &Path, error: impl Display) -> BackendError {
    let detail = error.to_string();
    let path = path.display();
    if detail.ends_with(&format!(": {path}")) {
        BackendError::Io(detail)
    } else {
        BackendError::Io(format!("{path}: {detail}"))
    }
}

#[cfg(unix)]
fn device_inode(metadata: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

fn immutable_uri(path: &Path) -> String {
    let mut uri = String::from("file:");
    for &byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || b"/:._-".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri.push_str("?immutable=1");
    uri
}

fn inspect_path(path: &Path, flags: OpenFlags) -> rusqlite::Result<Option<Schema>> {
    let conn = Connection::open_with_flags(path, flags)?;
    let tx = conn.unchecked_transaction()?;
    inspect_connection(&tx)
}

fn inspect_connection(conn: &Connection) -> rusqlite::Result<Option<Schema>> {
    let application_id: i64 = conn.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let user_version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if application_id != 0 || user_version != 0 {
        return Ok(None);
    }

    let mut st = conn.prepare(
        "SELECT type, name, sql FROM sqlite_schema
         WHERE sql IS NOT NULL AND name NOT IN ('sqlite_stat1', 'sqlite_stat4')",
    )?;
    let mut rows = st.query([])?;
    let mut tables = BTreeSet::new();
    while let Some(row) = rows.next()? {
        let kind: String = row.get(0)?;
        let name: String = row.get(1)?;
        let sql: String = row.get(2)?;
        if !matches_ddl(&kind, &name, &sql) {
            return Ok(None);
        }
        if kind == "table" {
            tables.insert(name);
        }
    }
    if tables.is_empty() {
        return Ok(Some(Schema { tables }));
    }
    for table in ["tasks", "task_tags", "task_fields", "deleted", "meta"] {
        if !tables.contains(table) {
            return Ok(None);
        }
    }

    let mut st = conn.prepare(
        "SELECT k, v FROM meta WHERE k IN ('change_seq', 'prune_floor', 'store_id', 'stand_in')",
    )?;
    let mut rows = st.query([])?;
    let mut has_sequence = false;
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let value: String = row.get(1)?;
        let valid = match key.as_str() {
            "change_seq" => {
                has_sequence = true;
                value.parse::<i64>().is_ok_and(|seq| seq >= 0)
            }
            "prune_floor" => value.parse::<i64>().is_ok_and(|seq| seq >= -1),
            "store_id" => value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "stand_in" => value == "1",
            _ => false,
        };
        if !valid {
            return Ok(None);
        }
    }
    Ok(has_sequence.then_some(Schema { tables }))
}

fn matches_ddl(kind: &str, name: &str, sql: &str) -> bool {
    let prefix = format!("CREATE {} IF NOT EXISTS {name} ", kind.to_ascii_uppercase());
    schema::DDL.split(';').any(|statement| {
        let Some((_, body)) = statement.split_once(&prefix) else {
            return false;
        };
        let expected = format!("CREATE {kind} {name} {body}");
        let mut expected = ddl_tokens(&expected);
        ddl_tokens(sql).all(|token| {
            expected
                .next()
                .is_some_and(|want| want.eq_ignore_ascii_case(token))
        }) && expected.next().is_none()
    })
}

fn ddl_tokens(mut sql: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        sql = sql.trim_start_matches(|ch: char| ch.is_ascii_whitespace());
        if sql.is_empty() {
            return None;
        }
        let end = sql
            .find(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '(' | ')' | ','))
            .unwrap_or(sql.len())
            .max(1);
        let (token, rest) = sql.split_at(end);
        sql = rest;
        Some(token)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LocalDbBackend, Place};
    use cadet_core::Backend;

    #[test]
    fn a_commit_during_wal_inspection_leaves_the_writers_data_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let place = Place::new(root.join("work.db"), root.join("work.toml"));
        drop(LocalDbBackend::initialize(&place).unwrap());
        let file = DatabaseFile::new(&place.store).unwrap();
        let writer = Connection::open(&place.store).unwrap();
        writer
            .execute("UPDATE meta SET v = '1' WHERE k = 'change_seq'", [])
            .unwrap();
        let main = file.file_state(&place.store).unwrap();
        let companions = file.companion_states().unwrap();
        writer
            .execute(
                "INSERT INTO transfers VALUES ('W', 7, '01ARZ3NDEKTSV4RRFFQ69G5FA4',
             'other', 'O-2', '2026-04-04T00:00:00Z')",
                [],
            )
            .unwrap();

        let result = file.inspect_copy(OpenFlags::SQLITE_OPEN_READ_ONLY, main, companions);
        assert!(
            matches!(result, Err(BackendError::Unavailable(message)) if message.contains(&*place.store.to_string_lossy()))
        );
        let opened = LocalDbBackend::open_existing(&place).unwrap();
        file.check().unwrap();
        let transfers = opened.list_transfers().unwrap();
        assert_eq!(transfers.records[0].from_key.number, 7);
    }
}
