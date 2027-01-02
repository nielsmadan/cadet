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
const MAX_WAL_CHURN_ATTEMPTS: usize = 4;

enum InspectError {
    WalChurn,
    Fatal(BackendError),
}

#[cfg(test)]
impl InspectError {
    fn into_backend(self, file: &DatabaseFile) -> BackendError {
        match self {
            Self::WalChurn => file.probe_changed(),
            Self::Fatal(error) => error,
        }
    }
}

#[derive(Clone, Copy)]
enum InspectPoint {
    BeforeWalCopy,
    AfterCopy,
}

fn is_empty_wal(state: &Option<FileState>) -> bool {
    state.as_ref().is_none_or(|state| state.size == 0)
}

fn is_empty_wal_churn(
    main_unchanged: bool,
    before: &[Option<FileState>; 2],
    after: &[Option<FileState>; 2],
) -> bool {
    main_unchanged
        && before[1] == after[1]
        && before[0] != after[0]
        && is_empty_wal(&before[0])
        && is_empty_wal(&after[0])
}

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
        self.inspect_with_hook(nofollow, |_, _| {})
    }

    fn inspect_with_hook(
        &self,
        nofollow: bool,
        mut on_point: impl FnMut(usize, InspectPoint),
    ) -> Result<Schema, BackendError> {
        let mut flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        flags.set(OpenFlags::SQLITE_OPEN_NOFOLLOW, nofollow);
        for attempt in 0..MAX_WAL_CHURN_ATTEMPTS {
            if attempt > 0 {
                self.check()?;
            }
            match self.inspect_once(flags, &mut |point| on_point(attempt, point)) {
                Ok(schema) => return Ok(schema),
                Err(InspectError::WalChurn) => continue,
                Err(InspectError::Fatal(error)) => return Err(error),
            }
        }
        Err(self.probe_changed())
    }

    fn inspect_once(
        &self,
        flags: OpenFlags,
        on_point: &mut dyn FnMut(InspectPoint),
    ) -> Result<Schema, InspectError> {
        let before = self.file_state(&self.path).map_err(InspectError::Fatal)?;
        let companions = self.companion_states().map_err(InspectError::Fatal)?;
        let schema = if companions.iter().any(Option::is_some) {
            self.inspect_copy_once(flags, before, companions, on_point)?
        } else {
            let schema = inspect_path(
                Path::new(&immutable_uri(&self.path)),
                flags | OpenFlags::SQLITE_OPEN_URI,
            );
            let companions = self.companion_states().map_err(InspectError::Fatal)?;
            if companions.iter().any(Option::is_some) {
                self.inspect_copy_once(flags, before, companions, on_point)?
            } else if before == self.file_state(&self.path).map_err(InspectError::Fatal)? {
                schema.map_err(|error| InspectError::Fatal(self.error(error)))?
            } else {
                return Err(InspectError::Fatal(self.probe_changed()));
            }
        };
        self.check().map_err(InspectError::Fatal)?;
        schema
            .ok_or_else(|| InspectError::Fatal(self.error("file is not a Cadet project database")))
    }

    fn companion_state(&self, suffix: &str) -> Result<Option<FileState>, BackendError> {
        match FileState::read(&sidecar(&self.path, suffix)) {
            Ok(state) => Ok(Some(state)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(self.error(error)),
        }
    }

    fn companion_states(&self) -> Result<[Option<FileState>; 2], BackendError> {
        Ok([
            self.companion_state(SIDECARS[0])?,
            self.companion_state(SIDECARS[1])?,
        ])
    }

    #[cfg(test)]
    fn inspect_copy(
        &self,
        flags: OpenFlags,
        main: FileState,
        companions: [Option<FileState>; 2],
    ) -> Result<Option<Schema>, BackendError> {
        self.inspect_copy_once(flags, main, companions, &mut |_| {})
            .map_err(|error| error.into_backend(self))
    }

    fn inspect_copy_once(
        &self,
        flags: OpenFlags,
        main: FileState,
        companions: [Option<FileState>; 2],
        on_point: &mut dyn FnMut(InspectPoint),
    ) -> Result<Option<Schema>, InspectError> {
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let scratch = builder
            .tempdir()
            .map_err(|error| InspectError::Fatal(self.error(error)))?;
        let copy = scratch
            .path()
            .canonicalize()
            .map_err(|error| InspectError::Fatal(self.error(error)))?
            .join("store.db");
        self.copy_main(&copy, flags, main.size)
            .map_err(InspectError::Fatal)?;
        for (suffix, state) in SIDECARS.into_iter().zip(&companions) {
            if state.is_some() {
                if suffix == SIDECARS[0] {
                    on_point(InspectPoint::BeforeWalCopy);
                }
                if let Err(error) = fs::copy(sidecar(&self.path, suffix), sidecar(&copy, suffix)) {
                    if suffix == SIDECARS[0]
                        && error.kind() == io::ErrorKind::NotFound
                        && is_empty_wal(&companions[0])
                    {
                        let main_after =
                            self.file_state(&self.path).map_err(InspectError::Fatal)?;
                        let journal_after = self
                            .companion_state(SIDECARS[1])
                            .map_err(InspectError::Fatal)?;
                        if main == main_after && companions[1] == journal_after {
                            return Err(InspectError::WalChurn);
                        }
                    }
                    return Err(InspectError::Fatal(self.probe_error(error)));
                }
            }
        }
        on_point(InspectPoint::AfterCopy);
        let main_after = self.file_state(&self.path).map_err(InspectError::Fatal)?;
        let companions_after = self.companion_states().map_err(InspectError::Fatal)?;
        if main != main_after || companions != companions_after {
            if is_empty_wal_churn(main == main_after, &companions, &companions_after) {
                return Err(InspectError::WalChurn);
            }
            return Err(InspectError::Fatal(self.probe_changed()));
        }
        let flags = (flags - OpenFlags::SQLITE_OPEN_READ_ONLY) | OpenFlags::SQLITE_OPEN_READ_WRITE;
        inspect_path(&copy, flags).map_err(|error| InspectError::Fatal(self.error(error)))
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

    fn init_wal_db() -> (tempfile::TempDir, Place, DatabaseFile, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let place = Place::new(root.join("work.db"), root.join("work.toml"));
        drop(LocalDbBackend::initialize(&place).unwrap());
        let file = DatabaseFile::new(&place.store).unwrap();
        let wal = sidecar(&place.store, "-wal");
        fs::write(&wal, []).unwrap();
        (dir, place, file, wal)
    }

    fn replace_empty_wal(wal: &Path, held: &mut Vec<fs::File>) {
        let prev = fs::File::open(wal).unwrap();
        let next = wal.with_extension("wal.next");
        fs::write(&next, []).unwrap();
        fs::rename(&next, wal).unwrap();
        held.push(prev);
    }

    #[test]
    fn empty_wal_replaced_restarts_inspection_and_succeeds() {
        let (_dir, _place, file, wal) = init_wal_db();
        let mut held = Vec::new();
        let mut attempts = 0;
        let schema = file
            .inspect_with_hook(false, |attempt, point| {
                if matches!(point, InspectPoint::AfterCopy) {
                    attempts = attempt + 1;
                    if attempt == 0 {
                        replace_empty_wal(&wal, &mut held);
                    }
                }
            })
            .unwrap();
        assert_eq!(attempts, 2);
        assert!(schema.has("tasks"));
    }

    #[cfg(unix)]
    #[test]
    fn empty_wal_ctime_only_change_classifies_as_wal_churn() {
        let base = SystemTime::UNIX_EPOCH;
        let wal_before = Some(FileState {
            size: 0,
            modified: base,
            device_inode: (1, 10),
            changed: (100, 1),
        });
        let wal_after = Some(FileState {
            size: 0,
            modified: base,
            device_inode: (1, 10),
            changed: (100, 2),
        });
        let before = [wal_before, None];
        let after = [wal_after, None];
        assert!(is_empty_wal_churn(true, &before, &after));
        assert!(!is_empty_wal_churn(false, &before, &after));

        let non_empty_before = [
            Some(FileState {
                size: 4096,
                modified: base,
                device_inode: (1, 10),
                changed: (100, 1),
            }),
            None,
        ];
        let non_empty_after = [
            Some(FileState {
                size: 4096,
                modified: base,
                device_inode: (1, 10),
                changed: (100, 2),
            }),
            None,
        ];
        assert!(!is_empty_wal_churn(
            true,
            &non_empty_before,
            &non_empty_after
        ));
    }

    #[test]
    fn empty_wal_removed_after_copy_restarts_inspection_and_succeeds() {
        let (_dir, _place, file, wal) = init_wal_db();
        let mut seen = Vec::new();
        let schema = file
            .inspect_with_hook(false, |attempt, point| {
                let after = matches!(point, InspectPoint::AfterCopy);
                seen.push((attempt, after));
                if attempt == 0 && after {
                    fs::remove_file(&wal).unwrap();
                }
            })
            .unwrap();
        assert_eq!(seen, [(0, false), (0, true)]);
        assert!(schema.has("tasks"));
    }

    #[test]
    fn empty_wal_removed_before_copy_restarts_inspection_and_succeeds() {
        let (_dir, _place, file, wal) = init_wal_db();
        let mut seen = Vec::new();
        let schema = file
            .inspect_with_hook(false, |attempt, point| {
                seen.push((attempt, matches!(point, InspectPoint::BeforeWalCopy)));
                if attempt == 0 && matches!(point, InspectPoint::BeforeWalCopy) {
                    fs::remove_file(&wal).unwrap();
                }
            })
            .unwrap();
        assert_eq!(seen, [(0, true)]);
        assert!(schema.has("tasks"));
    }

    #[test]
    fn continued_empty_wal_churn_fails_closed_after_bound() {
        let (_dir, place, file, wal) = init_wal_db();
        let mut held = Vec::new();
        let mut attempts = 0;
        let err = file
            .inspect_with_hook(false, |attempt, point| {
                if matches!(point, InspectPoint::AfterCopy) {
                    attempts = attempt + 1;
                    replace_empty_wal(&wal, &mut held);
                }
            })
            .err()
            .unwrap();
        assert_eq!(attempts, MAX_WAL_CHURN_ATTEMPTS);
        assert!(
            matches!(err, BackendError::Unavailable(message) if message.contains(&*place.store.to_string_lossy()))
        );
    }

    #[test]
    fn non_empty_wal_removed_before_copy_fails_without_restart() {
        let (_dir, place, file, wal) = init_wal_db();
        let writer = Connection::open(&place.store).unwrap();
        writer
            .execute_batch(
                "PRAGMA wal_autocheckpoint = 0; UPDATE meta SET v = '1' WHERE k = 'change_seq';",
            )
            .unwrap();
        let mut attempts = 0;
        let err = file
            .inspect_with_hook(false, |attempt, point| {
                if matches!(point, InspectPoint::BeforeWalCopy) {
                    attempts = attempt + 1;
                    fs::remove_file(&wal).unwrap();
                }
            })
            .err()
            .unwrap();
        assert_eq!(attempts, 1);
        assert!(
            matches!(err, BackendError::Unavailable(message) if message.contains(&*place.store.to_string_lossy()))
        );
    }

    #[test]
    fn non_empty_wal_change_fails_without_restart() {
        let (_dir, place, file, _wal) = init_wal_db();
        let writer = Connection::open(&place.store).unwrap();
        writer
            .execute_batch(
                "PRAGMA wal_autocheckpoint = 0; UPDATE meta SET v = '1' WHERE k = 'change_seq';",
            )
            .unwrap();
        let mut attempts = 0;
        let err = file
            .inspect_with_hook(false, |attempt, point| {
                if matches!(point, InspectPoint::AfterCopy) {
                    attempts = attempt + 1;
                    writer
                        .execute_batch("UPDATE meta SET v = '2' WHERE k = 'change_seq';")
                        .unwrap();
                }
            })
            .err()
            .unwrap();
        assert_eq!(attempts, 1);
        assert!(
            matches!(err, BackendError::Unavailable(message) if message.contains(&*place.store.to_string_lossy()))
        );
    }

    #[test]
    fn journal_change_during_empty_wal_churn_fails_without_restart() {
        let (_dir, place, file, wal) = init_wal_db();
        let journal = sidecar(&place.store, "-journal");
        let mut attempts = 0;
        let err = file
            .inspect_with_hook(false, |attempt, point| {
                if matches!(point, InspectPoint::AfterCopy) {
                    attempts = attempt + 1;
                    fs::remove_file(&wal).unwrap();
                    fs::write(&journal, []).unwrap();
                }
            })
            .err()
            .unwrap();
        assert_eq!(attempts, 1);
        assert!(
            matches!(err, BackendError::Unavailable(message) if message.contains(&*place.store.to_string_lossy()))
        );
    }

    #[test]
    fn empty_wal_growing_non_empty_after_copy_fails_without_restart() {
        let (_dir, place, file, _wal) = init_wal_db();
        let writer = Connection::open(&place.store).unwrap();
        writer
            .execute_batch("PRAGMA wal_autocheckpoint = 0;")
            .unwrap();
        let mut attempts = 0;
        let err = file
            .inspect_with_hook(false, |attempt, point| {
                if matches!(point, InspectPoint::AfterCopy) {
                    attempts = attempt + 1;
                    writer
                        .execute_batch("UPDATE meta SET v = '1' WHERE k = 'change_seq';")
                        .unwrap();
                }
            })
            .err()
            .unwrap();
        assert_eq!(attempts, 1);
        assert!(
            matches!(err, BackendError::Unavailable(message) if message.contains(&*place.store.to_string_lossy()))
        );
    }

    #[test]
    fn empty_wal_removed_before_copy_with_journal_change_fails_without_restart() {
        let (_dir, place, file, wal) = init_wal_db();
        let journal = sidecar(&place.store, "-journal");
        let mut attempts = 0;
        let err = file
            .inspect_with_hook(false, |attempt, point| {
                if matches!(point, InspectPoint::BeforeWalCopy) {
                    attempts = attempt + 1;
                    fs::remove_file(&wal).unwrap();
                    fs::write(&journal, []).unwrap();
                }
            })
            .err()
            .unwrap();
        assert_eq!(attempts, 1);
        assert!(
            matches!(err, BackendError::Unavailable(message) if message.contains(&*place.store.to_string_lossy()))
        );
    }

    #[cfg(unix)]
    #[test]
    fn replaced_database_during_empty_wal_churn_fails_without_restart() {
        let (_dir, place, file, wal) = init_wal_db();
        let replacement = place.store.with_extension("replacement.db");
        fs::copy(&place.store, &replacement).unwrap();
        let mut attempts = 0;
        let err = file
            .inspect_with_hook(false, |attempt, point| {
                if matches!(point, InspectPoint::AfterCopy) {
                    attempts = attempt + 1;
                    fs::remove_file(&wal).unwrap();
                    fs::rename(&replacement, &place.store).unwrap();
                }
            })
            .err()
            .unwrap();
        assert_eq!(attempts, 1);
        assert!(
            matches!(err, BackendError::Unavailable(message) if message.contains(&*place.store.to_string_lossy()))
        );
    }
}
