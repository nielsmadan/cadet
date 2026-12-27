use crate::place::{OpenPlace, Place};
use crate::schema;
use cadet_core::{
    Backend, BackendError, ChangeSet, Cursor, FieldValue, Observed, ProjectConfig, PutOptions,
    Revision, Snapshot, Task, TaskKey, TaskUid, TransferRecord, TransferRecords,
    fieldcodec::{coerce_stored_field, encode_field},
    priority_from_legacy_i64, priority_to_legacy_i64, raw_stored_priority, resolve_stored_priority,
    revision,
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

pub struct LocalDbBackend {
    conn: Connection,
    config_path: PathBuf,
    place: Option<OpenPlace>,
    config: OnceLock<ProjectConfig>,
    has_task_priorities: bool,
    has_task_parents: bool,
}

type StoredPriorityRow = (i64, Option<(String, i64)>);

impl LocalDbBackend {
    /// `db_path` is the SQLite file. The project config is read from the
    /// sibling `.toml` — `scratch.db` pairs with `scratch.toml`.
    pub fn open(db_path: &Path) -> Result<Self, BackendError> {
        let config_path = db_path.with_extension("toml");
        let conn = Connection::open(db_path).map_err(Self::io)?;
        Self::from_connection(conn, config_path, None, false, true)
    }

    // `place` has its links resolved already, so a link found in it now would lead to another
    // database: SQLite refuses it before anything is created or written.
    pub fn open_at(place: &Place) -> Result<Self, BackendError> {
        let (conn, open) = Self::connect(place, true)?;
        Self::from_connection(conn, place.config.clone(), Some(open), false, true)
    }

    // As `open_at`, for a database that is meant to be new if it is missing or blank.
    pub fn initialize(place: &Place) -> Result<Self, BackendError> {
        let (conn, open) = Self::connect(place, true)?;
        Self::from_connection(conn, place.config.clone(), Some(open), true, true)
    }

    // As `open_at`, but a missing or blank database is refused and left as it is.
    pub fn open_existing(place: &Place) -> Result<Self, BackendError> {
        let (conn, open) = Self::connect(place, false)?;
        if Self::is_blank(&conn)? {
            return Err(Self::empty_store(&place.store));
        }
        let backend = Self::from_connection(conn, place.config.clone(), Some(open), false, true)?;
        match backend.store_id()? {
            Some(_) => Ok(backend),
            None => Err(Self::empty_store(&place.store)),
        }
    }

    pub fn open_read_only(place: &Place) -> Result<Self, BackendError> {
        let open = place.open().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Self::missing_store(&place.store)
            } else {
                Self::lost(e)
            }
        })?;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&place.store, flags).map_err(|e| {
            if std::fs::symlink_metadata(&place.store)
                .is_err_and(|io_err| io_err.kind() == std::io::ErrorKind::NotFound)
            {
                Self::missing_store(&place.store)
            } else {
                BackendError::Io(format!("{}: {e}", place.store.display()))
            }
        })?;
        open.check().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Self::missing_store(&place.store)
            } else {
                Self::lost(e)
            }
        })?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(Self::io)?;
        if Self::is_blank(&conn)? {
            return Err(Self::empty_store(&place.store));
        }
        let has_task_priorities: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'task_priorities')",
                [],
                |r| r.get(0),
            )
            .map_err(Self::io)?;
        let has_task_parents: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'task_parents')",
                [],
                |r| r.get(0),
            )
            .map_err(Self::io)?;
        let backend = Self {
            conn,
            config_path: place.config.clone(),
            place: Some(open),
            config: OnceLock::new(),
            has_task_priorities,
            has_task_parents,
        };
        let is_stand_in: bool = backend
            .conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM meta WHERE k = 'stand_in')",
                [],
                |r| r.get(0),
            )
            .map_err(Self::io)?;
        let has_tasks: bool = backend
            .conn
            .query_row("SELECT EXISTS (SELECT 1 FROM tasks)", [], |r| r.get(0))
            .map_err(Self::io)?;
        if is_stand_in && !has_tasks {
            return Err(Self::empty_store(&place.store));
        }
        Ok(backend)
    }

    // SQLite opens by path, so it never creates the file itself, and the folders are checked
    // again once it has it open.
    fn connect(place: &Place, create: bool) -> Result<(Connection, OpenPlace), BackendError> {
        let open = place.open().map_err(|e| {
            if !create && e.kind() == std::io::ErrorKind::NotFound {
                Self::missing_store(&place.store)
            } else {
                Self::lost(e)
            }
        })?;
        if create {
            open.create_store(&place.store).map_err(Self::io)?;
        }
        let flags = (OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW)
            & !OpenFlags::SQLITE_OPEN_CREATE;
        let conn = Connection::open_with_flags(&place.store, flags).map_err(|e| {
            if !create
                && std::fs::symlink_metadata(&place.store)
                    .is_err_and(|io_err| io_err.kind() == std::io::ErrorKind::NotFound)
            {
                Self::missing_store(&place.store)
            } else {
                BackendError::Io(format!("{}: {e}", place.store.display()))
            }
        })?;
        open.check().map_err(|e| {
            if !create && e.kind() == std::io::ErrorKind::NotFound {
                Self::missing_store(&place.store)
            } else {
                Self::lost(e)
            }
        })?;
        Ok((conn, open))
    }

    fn lost(e: std::io::Error) -> BackendError {
        match e.kind() {
            std::io::ErrorKind::StaleNetworkFileHandle => BackendError::Unavailable(e.to_string()),
            _ => Self::io(e),
        }
    }

    fn check_place(&self) -> Result<(), BackendError> {
        match &self.place {
            Some(place) => place.check().map_err(Self::lost),
            None => Ok(()),
        }
    }

    // SQLite keeps its journal by path, so nothing is written once that path leads elsewhere.
    fn begin(&self) -> Result<Transaction<'_>, BackendError> {
        self.check_place()?;
        Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate).map_err(Self::io)
    }

    fn commit(&self, tx: Transaction<'_>) -> Result<(), BackendError> {
        self.check_place()?;
        tx.commit().map_err(Self::io)
    }

    fn shell_quote(path: &Path) -> String {
        format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
    }

    fn missing_store(path: &Path) -> BackendError {
        let display = path.display();
        let quoted = Self::shell_quote(path);
        BackendError::Io(format!(
            "database file {display} is missing: put it back, or start empty with `cadet project add <id> --backend local-db --path {quoted} --force`"
        ))
    }

    fn empty_store(path: &Path) -> BackendError {
        let display = path.display();
        let quoted = Self::shell_quote(path);
        BackendError::Io(format!(
            "database file {display} is empty: put it back, or start empty with `cadet project add <id> --backend local-db --path {quoted} --force`"
        ))
    }

    fn is_blank(conn: &Connection) -> Result<bool, BackendError> {
        conn.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'meta')",
            [],
            |r| r.get(0),
        )
        .map_err(Self::io)
    }

    pub fn open_in_memory(config_path: PathBuf) -> Result<Self, BackendError> {
        let conn = Connection::open_in_memory().map_err(Self::io)?;
        Self::from_connection(conn, config_path, None, true, false)
    }

    fn from_connection(
        conn: Connection,
        config_path: PathBuf,
        place: Option<OpenPlace>,
        deliberate: bool,
        file_backed: bool,
    ) -> Result<Self, BackendError> {
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(Self::io)?;
        if file_backed {
            let _: String = conn
                .query_row("PRAGMA journal_mode = WAL;", [], |row| row.get(0))
                .map_err(Self::io)?;
        }
        let blank = Self::is_blank(&conn)?;
        conn.execute_batch(schema::DDL).map_err(Self::io)?;
        conn.execute(
            "INSERT OR IGNORE INTO meta (k, v) VALUES ('change_seq', '0')",
            [],
        )
        .map_err(Self::io)?;
        // `-1` means "no cursor has ever been served" — every real seq is
        // >= 0, so no incoming cursor can be older than that. Once a delta
        // has been served for some seq, this becomes a watermark: a cursor
        // presented later that is older than the watermark may reference
        // tombstones this backend has already pruned, so `scan` must refuse
        // to serve it incrementally rather than silently under-report.
        conn.execute(
            "INSERT OR IGNORE INTO meta (k, v) VALUES ('prune_floor', '-1')",
            [],
        )
        .map_err(Self::io)?;
        // A database created merely by opening its path may be standing in for one that is
        // briefly missing, so it has no identity until it holds a task.
        if deliberate {
            conn.execute("DELETE FROM meta WHERE k = 'stand_in'", [])
                .map_err(Self::io)?;
        } else if blank {
            conn.execute(
                "INSERT OR IGNORE INTO meta (k, v) VALUES ('stand_in', '1')",
                [],
            )
            .map_err(Self::io)?;
        }
        conn.execute(
            "INSERT OR IGNORE INTO meta (k, v)
             SELECT 'store_id', lower(hex(randomblob(16)))
             WHERE EXISTS (SELECT 1 FROM tasks)
                OR NOT EXISTS (SELECT 1 FROM meta WHERE k = 'stand_in')",
            [],
        )
        .map_err(Self::io)?;
        Ok(Self {
            conn,
            config_path,
            place,
            config: OnceLock::new(),
            has_task_priorities: true,
            has_task_parents: true,
        })
    }

    fn io<E: std::fmt::Display>(e: E) -> BackendError {
        BackendError::Io(e.to_string())
    }

    /// Cached project config: parsed from the sibling `.toml` at most once
    /// per process, since `load_fields` needs it — to coerce every stored
    /// field to its currently declared type — on every task read a scan
    /// touches. Mirrors `MarkdownBackend::config`.
    fn config(&self) -> Result<&ProjectConfig, BackendError> {
        if let Some(c) = self.config.get() {
            return Ok(c);
        }
        let cfg = self.load_project()?;
        Ok(self.config.get_or_init(|| cfg))
    }

    /// Takes `&Connection` rather than `&self` so it can run against either
    /// the plain connection (unused today, kept for symmetry) or a
    /// `Transaction` — `Transaction` derefs to `Connection`, so `&tx` coerces
    /// straight in and the bump becomes part of the same atomic write.
    fn bump_seq(conn: &Connection) -> Result<i64, BackendError> {
        conn.execute(
            "UPDATE meta SET v = CAST(v AS INTEGER) + 1 WHERE k = 'change_seq'",
            [],
        )
        .map_err(Self::io)?;
        conn.query_row(
            "SELECT CAST(v AS INTEGER) FROM meta WHERE k = 'change_seq'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map_err(Self::io)
    }

    fn query_raw_priority(
        conn: &Connection,
        has_task_priorities: bool,
        uid: &TaskUid,
    ) -> Result<Option<StoredPriorityRow>, BackendError> {
        let row = if has_task_priorities {
            conn.query_row(
                "SELECT t.priority, tp.priority_name, tp.legacy_priority
                 FROM tasks t
                 LEFT JOIN task_priorities tp ON tp.uid = t.uid
                 WHERE t.uid = ?1",
                params![uid.as_str()],
                |r| {
                    let legacy: i64 = r.get(0)?;
                    let name: Option<String> = r.get(1)?;
                    let side_legacy: Option<i64> = r.get(2)?;
                    Ok((legacy, name.zip(side_legacy)))
                },
            )
            .optional()
            .map_err(Self::io)?
        } else {
            conn.query_row(
                "SELECT priority FROM tasks WHERE uid = ?1",
                params![uid.as_str()],
                |r| Ok((r.get::<_, i64>(0)?, None)),
            )
            .optional()
            .map_err(Self::io)?
        };
        Ok(row)
    }

    fn load_dependencies(&self, uid: &TaskUid) -> Result<Vec<String>, BackendError> {
        let has_table: bool = self
            .conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'task_dependencies')",
                [],
                |r| r.get(0),
            )
            .map_err(Self::io)?;
        if !has_table {
            return Ok(Vec::new());
        }
        let mut st = self
            .conn
            .prepare("SELECT prerequisite FROM task_dependencies WHERE uid = ?1 ORDER BY ord")
            .map_err(Self::io)?;
        let rows = st
            .query_map(params![uid.as_str()], |r| r.get::<_, String>(0))
            .map_err(Self::io)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Self::io)
    }

    fn load_tags(&self, uid: &TaskUid) -> Result<Vec<String>, BackendError> {
        let mut st = self
            .conn
            .prepare("SELECT tag FROM task_tags WHERE uid = ?1 ORDER BY ord")
            .map_err(Self::io)?;
        let rows = st
            .query_map(params![uid.as_str()], |r| r.get::<_, String>(0))
            .map_err(Self::io)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(Self::io)?);
        }
        Ok(out)
    }

    /// Only a field the project currently declares enters `task.fields`,
    /// coerced to its currently declared type — mirrors
    /// `MarkdownBackend::read_task`. A stored key the project no longer
    /// declares is not Cadet's to keep reporting: if it stayed, every
    /// future `validate_task` on this task would reject it as unknown, and
    /// changing or removing a field declaration is an ordinary edit to
    /// `project.toml`, not something that should be able to brick a
    /// project.
    fn load_fields(&self, uid: &TaskUid) -> Result<BTreeMap<String, FieldValue>, BackendError> {
        let cfg = self.config()?;
        let mut st = self
            .conn
            .prepare("SELECT name, value FROM task_fields WHERE uid = ?1")
            .map_err(Self::io)?;
        let rows = st
            .query_map(params![uid.as_str()], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(Self::io)?;
        let mut raw: BTreeMap<String, String> = BTreeMap::new();
        for row in rows {
            let (name, value) = row.map_err(Self::io)?;
            raw.insert(name, value);
        }
        let mut out = BTreeMap::new();
        for def in &cfg.fields {
            if let Some(value) = raw.get(def.name.as_str()) {
                out.insert(def.name.clone(), coerce_stored_field(&def.ty, value));
            }
        }
        Ok(out)
    }

    /// Every task currently in the store, as a complete `Snapshot`. `scan`
    /// calls this for `None`, for an unparseable cursor, and for a cursor
    /// below the prune floor — RFC 6578's fallback to full synchronization
    /// when an incremental sync token can no longer be honoured.
    fn full_snapshot(&self) -> Result<ChangeSet, BackendError> {
        let uids = self.query_uids("SELECT uid FROM tasks", None, "tasks")?;

        let mut observed = Vec::new();
        let mut tasks = BTreeMap::new();
        for uid in uids {
            let task = self
                .get(uid.clone())?
                .ok_or_else(|| BackendError::Malformed {
                    path: uid.as_str().to_string(),
                    reason: "task vanished mid-scan".into(),
                })?;
            let rev = revision(&task);
            observed.push(Observed {
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
                uid: Some(uid.clone()),
                path: uid.as_str().to_string(),
                revision: rev,
            });
            tasks.insert(uid.as_str().to_string(), task);
        }

        // Unlike a filesystem, this backend always has a resume point, even
        // when falling back to a full snapshot (a stale or lost cursor) — so
        // the caller can resume incrementally from here rather than falling
        // back to a full snapshot forever.
        let head = self.current_seq()?;
        Ok(ChangeSet::Snapshot {
            snapshot: Snapshot {
                complete: true,
                observed,
                ..Default::default()
            },
            tasks,
            cursor: Some(Cursor(head.to_string().into_bytes())),
        })
    }

    /// Shared by `full_snapshot`, `tasks_since` and `deletes_since`: read a
    /// column of stored uid strings and parse each into a `TaskUid`, naming
    /// `table` in the error a malformed row produces. `since` filters to
    /// `seq > since` when given, or reads the whole table when `None`.
    fn query_uids(
        &self,
        sql: &str,
        since: Option<i64>,
        table: &str,
    ) -> Result<Vec<TaskUid>, BackendError> {
        let mut st = self.conn.prepare(sql).map_err(Self::io)?;
        let bound: Vec<i64> = since.into_iter().collect();
        let rows = st
            .query_map(rusqlite::params_from_iter(&bound), |r| {
                r.get::<_, String>(0)
            })
            .map_err(Self::io)?;

        let mut out = Vec::new();
        for row in rows {
            let uid_str = row.map_err(Self::io)?;
            let uid = TaskUid::parse(&uid_str).ok_or_else(|| BackendError::Malformed {
                path: uid_str.clone(),
                reason: format!("invalid uid stored in {table} table"),
            })?;
            out.push(uid);
        }
        Ok(out)
    }

    fn current_seq(&self) -> Result<i64, BackendError> {
        self.conn
            .query_row(
                "SELECT CAST(v AS INTEGER) FROM meta WHERE k = 'change_seq'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map_err(Self::io)
    }

    /// The newest `seq` any `scan(Some(_))` call has ever been served for —
    /// deliberately *not* `MIN(seq) FROM deleted`, because a full prune
    /// empties that table and would make a stale cursor look safe again.
    fn prune_floor(&self) -> Result<i64, BackendError> {
        self.conn
            .query_row(
                "SELECT CAST(v AS INTEGER) FROM meta WHERE k = 'prune_floor'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map_err(Self::io)
    }

    /// Takes `&Connection` rather than `&self` for the same reason as
    /// `bump_seq`: a `Transaction` derefs to `Connection`, so this runs
    /// against either a plain connection or as part of a larger transaction.
    fn raise_prune_floor(conn: &Connection, seq: i64) -> Result<(), BackendError> {
        conn.execute(
            "UPDATE meta SET v = CAST(MAX(CAST(v AS INTEGER), ?1) AS TEXT)
             WHERE k = 'prune_floor'",
            params![seq],
        )
        .map_err(Self::io)?;
        Ok(())
    }

    fn tasks_since(&self, seq: i64) -> Result<Vec<Task>, BackendError> {
        let uids = self.query_uids("SELECT uid FROM tasks WHERE seq > ?1", Some(seq), "tasks")?;
        let mut out = Vec::new();
        for uid in uids {
            let task = self
                .get(uid.clone())?
                .ok_or_else(|| BackendError::Malformed {
                    path: uid.as_str().to_string(),
                    reason: "task vanished mid-scan".into(),
                })?;
            out.push(task);
        }
        Ok(out)
    }

    fn deletes_since(&self, seq: i64) -> Result<Vec<TaskUid>, BackendError> {
        self.query_uids(
            "SELECT uid FROM deleted WHERE seq > ?1",
            Some(seq),
            "deleted",
        )
    }
}

fn parse_cursor(c: &Cursor) -> Option<i64> {
    std::str::from_utf8(&c.0).ok()?.parse().ok()
}

impl Backend for LocalDbBackend {
    fn snapshots_are_complete_truth(&self) -> bool {
        true
    }

    fn store_id(&self) -> Result<Option<String>, BackendError> {
        self.conn
            .query_row("SELECT v FROM meta WHERE k = 'store_id'", [], |r| r.get(0))
            .optional()
            .map_err(Self::io)
    }

    fn unowned_task_uids(&self) -> Result<Vec<TaskUid>, BackendError> {
        match self.scan(None)? {
            ChangeSet::Snapshot {
                snapshot, tasks, ..
            } if snapshot.complete => Ok(tasks
                .into_values()
                .filter(|task| !task.fields.contains_key("owner"))
                .map(|task| task.uid)
                .collect()),
            _ => Err(BackendError::UnsafeOwnership(
                "cannot list owners from an incomplete snapshot".into(),
            )),
        }
    }
    fn load_project(&self) -> Result<ProjectConfig, BackendError> {
        let src = match &self.place {
            Some(place) => place.read_config(),
            None => std::fs::read_to_string(&self.config_path),
        }
        .map_err(Self::io)?;
        ProjectConfig::parse(&src)
            .map_err(|e| BackendError::malformed_project_config(&self.config_path, e))
    }

    /// Not implemented: a from-scratch renderer would overwrite the sibling
    /// `.toml` wholesale, destroying whatever comments, unmodelled keys and
    /// section ordering a user wrote — the exact bug `render_project_toml`
    /// in `crates/cli/src/project.rs` was written to prevent (see its doc
    /// comment). Nothing calls this today; when something does, it should
    /// go through that renderer — parse the existing document, mutate only
    /// the keys that changed, write it back — not a fresh implementation
    /// here that repeats the bug in a second place.
    fn save_project(&self, _cfg: ProjectConfig) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            capability: "writing the project config".into(),
        })
    }

    fn get(&self, uid: TaskUid) -> Result<Option<Task>, BackendError> {
        let row = match (self.has_task_priorities, self.has_task_parents) {
            (true, true) => self.conn.query_row(
                "SELECT t.key_prefix, t.key_num, t.title, t.state, t.created, t.updated, t.due,
                        t.priority, t.body, t.renumbered_from, t.possible_duplicate_of,
                        tp.priority_name, tp.legacy_priority, tpar.parent_uid
                 FROM tasks t
                 LEFT JOIN task_priorities tp ON tp.uid = t.uid
                 LEFT JOIN task_parents tpar ON tpar.uid = t.uid
                 WHERE t.uid = ?1",
                params![uid.as_str()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, Option<String>>(10)?,
                        r.get::<_, Option<String>>(11)?
                            .zip(r.get::<_, Option<i64>>(12)?),
                        r.get::<_, Option<String>>(13)?,
                    ))
                },
            ),
            (true, false) => self.conn.query_row(
                "SELECT t.key_prefix, t.key_num, t.title, t.state, t.created, t.updated, t.due,
                        t.priority, t.body, t.renumbered_from, t.possible_duplicate_of,
                        tp.priority_name, tp.legacy_priority
                 FROM tasks t
                 LEFT JOIN task_priorities tp ON tp.uid = t.uid
                 WHERE t.uid = ?1",
                params![uid.as_str()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, Option<String>>(10)?,
                        r.get::<_, Option<String>>(11)?
                            .zip(r.get::<_, Option<i64>>(12)?),
                        None,
                    ))
                },
            ),
            (false, true) => self.conn.query_row(
                "SELECT t.key_prefix, t.key_num, t.title, t.state, t.created, t.updated, t.due,
                        t.priority, t.body, t.renumbered_from, t.possible_duplicate_of,
                        tpar.parent_uid
                 FROM tasks t
                 LEFT JOIN task_parents tpar ON tpar.uid = t.uid
                 WHERE t.uid = ?1",
                params![uid.as_str()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, Option<String>>(10)?,
                        None,
                        r.get::<_, Option<String>>(11)?,
                    ))
                },
            ),
            (false, false) => self.conn.query_row(
                "SELECT key_prefix, key_num, title, state, created, updated, due, priority, body,
                        renumbered_from, possible_duplicate_of
                 FROM tasks WHERE uid = ?1",
                params![uid.as_str()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, Option<String>>(10)?,
                        None,
                        None,
                    ))
                },
            ),
        };
        let (
            key_prefix,
            key_num,
            title,
            state,
            created,
            updated,
            due,
            priority,
            body,
            renumbered_from,
            possible_duplicate_of,
            custom_priority,
            raw_parent,
        ) = match row {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
            Err(e) => return Err(Self::io(e)),
        };
        let cfg = self.config()?;
        let created = created.parse().map_err(|e| BackendError::Malformed {
            path: uid.as_str().to_string(),
            reason: format!("invalid `created` timestamp: {e}"),
        })?;
        let updated = updated.parse().map_err(|e| BackendError::Malformed {
            path: uid.as_str().to_string(),
            reason: format!("invalid `updated` timestamp: {e}"),
        })?;
        let renumbered_from = renumbered_from
            .as_deref()
            .map(|s| {
                TaskKey::parse(s).ok_or_else(|| BackendError::Malformed {
                    path: uid.as_str().to_string(),
                    reason: format!("invalid `renumbered_from` key: {s}"),
                })
            })
            .transpose()?;
        let possible_duplicate_of = possible_duplicate_of
            .as_deref()
            .map(|s| {
                TaskUid::parse(s).ok_or_else(|| BackendError::Malformed {
                    path: uid.as_str().to_string(),
                    reason: format!("invalid `possible_duplicate_of` uid: {s}"),
                })
            })
            .transpose()?;
        let parent = raw_parent
            .as_deref()
            .map(|s| {
                TaskUid::parse(s).ok_or_else(|| BackendError::Malformed {
                    path: uid.as_str().to_string(),
                    reason: format!("invalid `parent` uid: {s}"),
                })
            })
            .transpose()?;
        let tags = self.load_tags(&uid)?;
        let fields = self.load_fields(&uid)?;
        let depends_on = self.load_dependencies(&uid)?;
        Ok(Some(Task {
            uid,
            key: TaskKey::new(key_prefix, key_num as u32),
            title,
            state,
            created,
            updated,
            due,
            priority: resolve_stored_priority(
                priority,
                custom_priority.as_ref().map(|(n, l)| (n.as_str(), *l)),
                &cfg.priorities,
            ),
            tags,
            renumbered_from,
            possible_duplicate_of,
            depends_on,
            parent,
            fields,
            body,
        }))
    }

    fn raw_priority(&self, uid: TaskUid) -> Result<Option<Option<String>>, BackendError> {
        let Some((legacy, side)) =
            Self::query_raw_priority(&self.conn, self.has_task_priorities, &uid)?
        else {
            return Ok(None);
        };
        let raw = raw_stored_priority(legacy, side.as_ref().map(|(n, l)| (n.as_str(), *l)));
        Ok(Some(Some(raw.as_str().to_string())))
    }

    fn put(
        &self,
        task: Task,
        expected: Option<Revision>,
        options: PutOptions,
    ) -> Result<Revision, BackendError> {
        if let Some(want) = &expected {
            let current = self
                .get(task.uid.clone())?
                .ok_or(BackendError::RevisionMismatch)?;
            if &revision(&current) != want {
                return Err(BackendError::RevisionMismatch);
            }
        }

        // A currently declared field absent from `task.fields` is an
        // explicit removal and gets deleted below. Anything else —
        // including a stored row whose name the project no longer declares
        // — is left completely alone: mirrors `MarkdownBackend::put`, which
        // only ever emits a splice removal for a field in `cfg.fields`, so
        // an undeclared key already on disk is untouched. Filtering reads
        // to declared fields without this would mean the very next ordinary
        // edit — read (fields hidden), modify something else, write back —
        // permanently deletes every field the project doesn't currently
        // declare, rather than merely hiding it while undeclared.
        let cfg = self.config()?;
        let declared_and_absent: Vec<&str> = cfg
            .fields
            .iter()
            .map(|d| d.name.as_str())
            .filter(|name| !task.fields.contains_key(*name))
            .collect();

        // One transaction for the row, its tags, its fields and the
        // tombstone clear: a mid-write failure must leave the task exactly
        // as it was before `put` was called, never a blend of old and new.
        // `unchecked_transaction` is used because `Backend` methods take
        // `&self`, not `&mut self` — this backend is not shared across
        // threads, so the lack of a compile-time exclusivity check is safe
        // in practice.
        let tx = self.begin()?;
        let existing_raw = Self::query_raw_priority(&tx, self.has_task_priorities, &task.uid)?;
        let preserve_undeclared_legacy =
            existing_raw.as_ref().and_then(|(old_legacy, old_side)| {
                let raw = raw_stored_priority(
                    *old_legacy,
                    old_side.as_ref().map(|(n, l)| (n.as_str(), *l)),
                );
                let is_undeclared = cfg.priorities.resolve(raw.as_str()).is_none();
                let unchanged = !options.set.contains("priority")
                    && task.priority == cfg.priorities.default_priority();
                (is_undeclared && unchanged).then_some(*old_legacy)
            });
        let legacy_priority = preserve_undeclared_legacy
            .unwrap_or_else(|| priority_to_legacy_i64(&task.priority, &cfg.priorities));
        let seq = Self::bump_seq(&tx)?;
        tx.execute(
            "INSERT OR REPLACE INTO tasks
             (uid, key_prefix, key_num, title, state, created, updated, due, priority, body,
              renumbered_from, possible_duplicate_of, seq)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                task.uid.as_str(),
                task.key.prefix,
                task.key.number as i64,
                task.title,
                task.state,
                task.created.to_string(),
                task.updated.to_string(),
                task.due,
                legacy_priority,
                task.body,
                task.renumbered_from.as_ref().map(TaskKey::to_string),
                task.possible_duplicate_of.as_ref().map(TaskUid::as_str),
                seq,
            ],
        )
        .map_err(Self::io)?;

        if preserve_undeclared_legacy.is_none() {
            if task.priority != priority_from_legacy_i64(legacy_priority) {
                tx.execute(
                    "INSERT OR REPLACE INTO task_priorities (uid, priority_name, legacy_priority)
                     VALUES (?1, ?2, ?3)",
                    params![task.uid.as_str(), task.priority.as_str(), legacy_priority],
                )
                .map_err(Self::io)?;
            } else {
                tx.execute(
                    "DELETE FROM task_priorities WHERE uid = ?1",
                    params![task.uid.as_str()],
                )
                .map_err(Self::io)?;
            }
        }

        tx.execute(
            "DELETE FROM task_tags WHERE uid = ?1",
            params![task.uid.as_str()],
        )
        .map_err(Self::io)?;
        for (i, tag) in task.tags.iter().enumerate() {
            tx.execute(
                "INSERT INTO task_tags (uid, ord, tag) VALUES (?1, ?2, ?3)",
                params![task.uid.as_str(), i as i64, tag],
            )
            .map_err(Self::io)?;
        }

        tx.execute(
            "DELETE FROM task_dependencies WHERE uid = ?1",
            params![task.uid.as_str()],
        )
        .map_err(Self::io)?;
        for (i, prerequisite) in task.depends_on.iter().enumerate() {
            tx.execute(
                "INSERT INTO task_dependencies (uid, ord, prerequisite) VALUES (?1, ?2, ?3)",
                params![task.uid.as_str(), i as i64, prerequisite],
            )
            .map_err(Self::io)?;
        }
        match &task.parent {
            Some(parent) => {
                tx.execute(
                    "INSERT OR REPLACE INTO task_parents (uid, parent_uid) VALUES (?1, ?2)",
                    params![task.uid.as_str(), parent.as_str()],
                )
                .map_err(Self::io)?;
            }
            None => {
                tx.execute(
                    "DELETE FROM task_parents WHERE uid = ?1",
                    params![task.uid.as_str()],
                )
                .map_err(Self::io)?;
            }
        }
        for name in declared_and_absent {
            tx.execute(
                "DELETE FROM task_fields WHERE uid = ?1 AND name = ?2",
                params![task.uid.as_str(), name],
            )
            .map_err(Self::io)?;
        }
        for (name, value) in &task.fields {
            let (kind, encoded) = encode_field(value);
            tx.execute(
                "INSERT OR REPLACE INTO task_fields (uid, name, kind, value) VALUES (?1, ?2, ?3, ?4)",
                params![task.uid.as_str(), name, kind, encoded],
            )
            .map_err(Self::io)?;
        }

        tx.execute(
            "DELETE FROM deleted WHERE uid = ?1",
            params![task.uid.as_str()],
        )
        .map_err(Self::io)?;

        self.commit(tx)?;
        Ok(revision(&task))
    }

    fn delete(&self, uid: TaskUid, expected: Option<Revision>) -> Result<(), BackendError> {
        let current = self.get(uid.clone())?.ok_or(BackendError::NotFound)?;
        if let Some(want) = expected
            && revision(&current) != want
        {
            return Err(BackendError::RevisionMismatch);
        }

        // Same atomicity argument as `put`: the row, its tags, its fields
        // and the tombstone insert must land together or not at all.
        let tx = self.begin()?;
        let seq = Self::bump_seq(&tx)?;
        tx.execute(
            "DELETE FROM task_dependencies WHERE uid = ?1",
            params![uid.as_str()],
        )
        .map_err(Self::io)?;
        tx.execute(
            "DELETE FROM task_parents WHERE uid = ?1",
            params![uid.as_str()],
        )
        .map_err(Self::io)?;
        tx.execute(
            "DELETE FROM task_priorities WHERE uid = ?1",
            params![uid.as_str()],
        )
        .map_err(Self::io)?;
        tx.execute("DELETE FROM tasks WHERE uid = ?1", params![uid.as_str()])
            .map_err(Self::io)?;
        tx.execute(
            "DELETE FROM task_tags WHERE uid = ?1",
            params![uid.as_str()],
        )
        .map_err(Self::io)?;
        tx.execute(
            "DELETE FROM task_fields WHERE uid = ?1",
            params![uid.as_str()],
        )
        .map_err(Self::io)?;
        tx.execute(
            "INSERT OR REPLACE INTO deleted (uid, seq) VALUES (?1, ?2)",
            params![uid.as_str(), seq],
        )
        .map_err(Self::io)?;
        self.commit(tx)?;
        Ok(())
    }

    /// A database has no loose rows: every row cadet writes already carries
    /// a uid, so there is nothing here for `adopt` to claim.
    fn adopt(
        &self,
        _path: String,
        _uid: TaskUid,
        _key: TaskKey,
        _now: jiff::Timestamp,
    ) -> Result<Task, BackendError> {
        Err(BackendError::Unsupported {
            capability: "adopting an existing note".into(),
        })
    }

    fn scan(&self, since: Option<Cursor>) -> Result<ChangeSet, BackendError> {
        // A broken or unreadable `project.toml` is a genuine failure and
        // must error out — unlike an individual task row below, there is no
        // meaningful way to "skip" the project config. Loading it here also
        // warms the cache once, up front, so no task read below can
        // independently fail on it.
        self.config()?;
        self.check_place()?;
        let Some(cursor) = since else {
            return self.full_snapshot();
        };
        let Some(seq) = parse_cursor(&cursor) else {
            return self.full_snapshot();
        };
        let head = self.current_seq()?;
        // A cursor greater than the current head is not a valid delta
        // request — malformed input, a cursor from another project's DB, a
        // corrupted `cursors` row — and must be rejected before it can touch
        // `prune_floor` at all: accepting it would raise the floor past
        // every legitimately-issued cursor still in flight, permanently
        // forcing every later `scan(Some(_))` onto the full-snapshot path.
        if seq > head {
            return self.full_snapshot();
        }
        // A cursor older than the watermark of some previously served delta
        // may reference tombstones this backend has already pruned in
        // response to that earlier call, so it cannot be served
        // incrementally. RFC 6578 calls for exactly this fallback when a
        // sync token is no longer valid.
        if seq < self.prune_floor()? {
            return self.full_snapshot();
        }

        let upserts = self.tasks_since(seq)?;
        let deletes = self.deletes_since(seq)?;

        // A consumer that has acknowledged `seq` will never ask for anything
        // at or below it again, so those tombstones can go. Single consumer
        // per database — see the spec. The prune and the floor raise must
        // land together: same atomicity argument as `put` and `delete` — a
        // mid-sequence failure must never leave tombstones pruned with the
        // floor unraised, which would silently hide the deletions that
        // pruning is supposed to have already handed to the caller.
        let tx = self.begin()?;
        tx.execute("DELETE FROM deleted WHERE seq <= ?1", params![seq])
            .map_err(Self::io)?;
        Self::raise_prune_floor(&tx, seq)?;
        self.commit(tx)?;

        Ok(ChangeSet::Delta {
            upserts,
            deletes,
            cursor: Cursor(head.to_string().into_bytes()),
        })
    }

    fn record_transfer(&self, record: TransferRecord) -> Result<(), BackendError> {
        let tx = self.begin()?;
        tx.execute(
            "INSERT OR REPLACE INTO transfers
             (key_prefix, key_num, uid, to_project, to_key, transferred_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                record.from_key.prefix,
                i64::from(record.from_key.number),
                record.uid.as_str(),
                record.to_project,
                record.to_key.to_string(),
                record.transferred_at.to_string(),
            ],
        )
        .map_err(Self::io)?;
        self.commit(tx)?;
        Ok(())
    }

    fn remove_transfer(&self, from_key: TaskKey, uid: TaskUid) -> Result<(), BackendError> {
        let tx = self.begin()?;
        tx.execute(
            "DELETE FROM transfers WHERE key_prefix = ?1 AND key_num = ?2 AND uid = ?3",
            params![from_key.prefix, i64::from(from_key.number), uid.as_str()],
        )
        .map_err(Self::io)?;
        self.commit(tx)?;
        Ok(())
    }

    fn list_transfers(&self) -> Result<TransferRecords, BackendError> {
        self.check_place()?;
        let has_table: bool = self
            .conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'transfers')",
                [],
                |r| r.get(0),
            )
            .map_err(Self::io)?;
        if !has_table {
            return Ok(TransferRecords::default());
        }
        let mut st = self
            .conn
            .prepare(
                "SELECT key_prefix, key_num, uid, to_project, to_key, transferred_at
                 FROM transfers
                 ORDER BY key_prefix, key_num",
            )
            .map_err(Self::io)?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })
            .map_err(Self::io)?;
        let mut records = Vec::new();
        let mut malformed = Vec::new();
        for row in rows {
            let (key_prefix, key_num, uid_raw, to_project, to_key_raw, at_raw) =
                row.map_err(Self::io)?;
            let label = format!("{key_prefix}-{key_num}");
            if key_prefix.trim().is_empty() || cadet_core::has_unsafe_transfer_chars(&key_prefix) {
                malformed.push((label, format!("invalid key prefix `{key_prefix}`")));
                continue;
            }
            if to_project.trim().is_empty() || cadet_core::has_unsafe_transfer_chars(&to_project) {
                malformed.push((label, format!("invalid to_project `{to_project}`")));
                continue;
            }
            if cadet_core::has_unsafe_transfer_chars(&to_key_raw) {
                malformed.push((label, format!("invalid to_key `{to_key_raw}`")));
                continue;
            }
            let Ok(number) = u32::try_from(key_num) else {
                malformed.push((label, format!("invalid key number `{key_num}`")));
                continue;
            };
            let Some(uid) = TaskUid::parse(&uid_raw) else {
                malformed.push((label, format!("invalid uid `{uid_raw}`")));
                continue;
            };
            let Some(to_key) = TaskKey::parse(&to_key_raw) else {
                malformed.push((label, format!("invalid to_key `{to_key_raw}`")));
                continue;
            };
            let Ok(transferred_at) = at_raw.parse() else {
                malformed.push((label, format!("invalid transferred_at `{at_raw}`")));
                continue;
            };
            records.push(TransferRecord {
                from_key: TaskKey::new(key_prefix, number),
                uid,
                to_project,
                to_key,
                transferred_at,
            });
        }
        Ok(TransferRecords { records, malformed })
    }

    fn transfer_extras(
        &self,
        uid: TaskUid,
    ) -> Result<Vec<cadet_core::TransferExtra>, BackendError> {
        let cfg = self.config()?;
        let mut st = self
            .conn
            .prepare("SELECT name, value FROM task_fields WHERE uid = ?1 ORDER BY name")
            .map_err(Self::io)?;
        let rows = st
            .query_map(params![uid.as_str()], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(Self::io)?;
        let mut extras = Vec::new();
        for row in rows {
            let (name, value) = row.map_err(Self::io)?;
            if !cfg.fields.iter().any(|d| d.name == name) {
                extras.push(cadet_core::TransferExtra {
                    name,
                    value,
                    reason: "undeclared field stored in source database".to_string(),
                    frontmatter_key: None,
                    non_droppable: false,
                    blocks_markdown_target: false,
                });
            }
        }
        Ok(extras)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `get` (and so `delete`, which always calls it) reads the declared
    /// fields via `config()` on every call now, so the config path must
    /// resolve to a real, valid `project.toml` even for tests that never
    /// call `load_project` directly — the returned `TempDir` must be kept
    /// alive for as long as the backend is used, or the directory (and the
    /// file `config()` reads) is gone.
    fn backend() -> (tempfile::TempDir, LocalDbBackend) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("t.toml"),
            "[project]\nid = \"t\"\nname = \"T\"\nprefix = \"T\"\n\n\
             [tasks]\nmatch = \"frontmatter\"\n\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\n\
             initial = \"todo\"\nterminal = [\"done\"]\n\n\
             [[fields]]\nname = \"a\"\ntype = \"int\"\n",
        )
        .unwrap();
        let b = LocalDbBackend::open_in_memory(dir.path().join("t.toml")).unwrap();
        (dir, b)
    }

    fn task(n: u32) -> Task {
        use cadet_core::Priority;
        Task {
            uid: TaskUid::generate(),
            key: TaskKey::new("T", n),
            title: "half written".into(),
            state: "todo".into(),
            created: jiff::Timestamp::UNIX_EPOCH,
            updated: jiff::Timestamp::UNIX_EPOCH,
            due: None,
            priority: Priority::Normal,
            tags: vec!["ok".into()],
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
            fields: BTreeMap::new(),
            body: String::new(),
        }
    }

    #[test]
    fn opening_pre_dependency_database_preserves_existing_tasks() {
        let (dir, _) = backend();
        let path = dir.path().join("t.db");
        let b = LocalDbBackend::open(&path).unwrap();
        let original = task(1);
        b.put(original.clone(), None, PutOptions::default())
            .unwrap();
        b.conn
            .execute_batch("DROP TABLE task_dependencies")
            .unwrap();
        drop(b);

        let b = LocalDbBackend::open(&path).unwrap();
        assert_eq!(b.get(original.uid.clone()).unwrap(), Some(original.clone()));
        let mut updated = original.clone();
        updated.depends_on = vec![TaskUid::generate().as_str().to_string()];
        b.put(
            updated.clone(),
            Some(revision(&original)),
            PutOptions::default(),
        )
        .unwrap();
        assert_eq!(b.get(original.uid).unwrap(), Some(updated));
    }

    /// `put` writes a row, its tags and its fields as several statements.
    /// A trigger fires partway through the field inserts (after the tags —
    /// which are also several statements — have already landed), simulating
    /// any real mid-write failure (disk full, a constraint violation on a
    /// concurrent writer, `SQLITE_BUSY`). Without a transaction wrapping the
    /// whole write, the row and its tags survive even though `put` reports
    /// `Err` — the caller is told nothing landed when part of it did.
    #[test]
    fn a_failed_put_does_not_leave_a_half_written_task_behind() {
        let (_dir, b) = backend();
        b.conn
            .execute_batch(
                "CREATE TRIGGER inject_failure BEFORE INSERT ON task_fields
                 WHEN NEW.name = 'boom'
                 BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
            )
            .unwrap();

        let mut t = task(1);
        t.fields.insert("a".into(), FieldValue::Int(1));
        t.fields.insert("boom".into(), FieldValue::Int(2));
        t.depends_on = vec![TaskUid::generate().as_str().to_string()];

        let err = b.put(t.clone(), None, PutOptions::default()).unwrap_err();
        assert!(matches!(err, BackendError::Io(_)), "{err:?}");

        assert!(
            b.get(t.uid).unwrap().is_none(),
            "a failed put must not leave a half-written task behind — \
             the row and its tags were written before the field insert \
             that failed, and without a transaction they are never undone"
        );
    }

    /// Same argument as `put`, for `delete`: the row delete, the tag
    /// delete, the field delete and the final tombstone insert must land
    /// together. The trigger fires on the tombstone insert — the last of
    /// the four statements — so an un-transactional `delete` would have
    /// already removed the row, its tag and its field for good by the time
    /// it fails: a caller told "this delete failed" would have no reason to
    /// suspect the task is now permanently gone with no tombstone to show
    /// for it.
    #[test]
    fn a_failed_delete_leaves_the_task_fully_intact() {
        let (_dir, b) = backend();
        let mut t = task(1);
        t.fields.insert("a".into(), FieldValue::Int(1));
        b.put(t.clone(), None, PutOptions::default()).unwrap();

        b.conn
            .execute_batch(
                "CREATE TRIGGER inject_failure BEFORE INSERT ON deleted
                 BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
            )
            .unwrap();

        let err = b.delete(t.uid.clone(), None).unwrap_err();
        assert!(matches!(err, BackendError::Io(_)), "{err:?}");

        assert_eq!(
            b.get(t.uid.clone()).unwrap(),
            Some(t),
            "a failed delete must leave the task exactly as it was before \
             `delete` was called"
        );
    }

    /// `scan`'s prune-and-advance is two statements: the tombstone `DELETE`
    /// and the `prune_floor` `UPDATE`. Same argument as `put` and `delete`:
    /// without a transaction wrapping both, a mid-sequence failure can prune
    /// tombstones the floor was never raised to acknowledge — which reopens,
    /// by partial failure, exactly the "the floor looks safe again after a
    /// prune" bug the floor exists to close by construction. The trigger
    /// fires on the `prune_floor` update, which runs after the tombstone
    /// delete has already landed.
    #[test]
    fn a_failed_scan_prune_does_not_desync_the_floor_from_the_tombstones() {
        let (_dir, b) = backend();
        let t1 = task(1);
        b.put(t1.clone(), None, PutOptions::default()).unwrap(); // seq 1
        b.delete(t1.uid.clone(), None).unwrap(); // seq 2, tombstone(seq=2)
        let t2 = task(2);
        b.put(t2.clone(), None, PutOptions::default()).unwrap(); // seq 3
        b.delete(t2.uid.clone(), None).unwrap(); // seq 4, tombstone(seq=4)

        b.conn
            .execute_batch(
                "CREATE TRIGGER inject_failure BEFORE UPDATE ON meta
                 WHEN NEW.k = 'prune_floor'
                 BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
            )
            .unwrap();

        let err = b.scan(Some(Cursor(b"2".to_vec()))).unwrap_err();
        assert!(matches!(err, BackendError::Io(_)), "{err:?}");

        let remaining: i64 = b
            .conn
            .query_row("SELECT COUNT(*) FROM deleted", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            remaining, 2,
            "a failed scan must not prune any tombstones — the delete and \
             the floor raise must land together or not at all"
        );

        let floor: i64 = b
            .conn
            .query_row(
                "SELECT CAST(v AS INTEGER) FROM meta WHERE k = 'prune_floor'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            floor, -1,
            "a failed scan must not raise the prune floor either — a \
             pruned-but-unacknowledged tombstone is invisible to a later \
             scan at the same cursor"
        );
    }

    #[cfg(unix)]
    #[test]
    fn nothing_is_stored_when_the_folder_is_replaced_during_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let [home, other, aside] = ["home", "other", "aside"].map(|name| root.join(name));
        for folder in [&home, &other] {
            std::fs::create_dir(folder).unwrap();
            std::fs::write(
                folder.join("t.toml"),
                "[project]\nid = \"t\"\nprefix = \"T\"\n[workflow]\n\
                 states = [\"todo\"]\ninitial = \"todo\"\n",
            )
            .unwrap();
        }
        let place = Place::select(&home, "t.db".as_ref(), Path::to_path_buf);
        let b = LocalDbBackend::initialize(&place).unwrap();
        b.put(task(1), None, PutOptions::default()).unwrap();

        let tx = b.begin().unwrap();
        tx.execute("UPDATE tasks SET title = 'changed'", [])
            .unwrap();
        std::fs::rename(&home, &aside).unwrap();
        std::fs::rename(&other, &home).unwrap();
        assert!(matches!(b.commit(tx), Err(BackendError::Unavailable(_))));
        let put = b.put(task(2), None, PutOptions::default());
        assert!(matches!(put, Err(BackendError::Unavailable(_))));
        assert!(matches!(b.scan(None), Err(BackendError::Unavailable(_))));
        drop(b);

        let moved = Place::select(&aside, "t.db".as_ref(), Path::to_path_buf);
        let b = LocalDbBackend::open_existing(&moved).unwrap();
        let ChangeSet::Snapshot { tasks, .. } = b.scan(None).unwrap() else {
            panic!("a first scan is a snapshot");
        };
        let titles: Vec<_> = tasks.into_values().map(|task| task.title).collect();
        assert_eq!(titles, ["half written"]);
        assert!(!home.join("t.db").exists());
    }

    #[test]
    fn file_backed_backend_enables_wal_and_busy_timeout() {
        let (dir, _) = backend();
        let b = LocalDbBackend::open(&dir.path().join("t.db")).unwrap();
        let mode: String = b
            .conn
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .unwrap();
        let timeout: i64 = b
            .conn
            .query_row("PRAGMA busy_timeout;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        assert_eq!(timeout, 5_000);
    }

    #[test]
    fn undeclared_stored_priority_reads_as_default_and_stays_untouched_until_priority_is_set() {
        let (_dir, b) = backend();
        let mut t = task(1);
        b.put(t.clone(), None, PutOptions::default()).unwrap();
        b.conn
            .execute(
                "UPDATE tasks SET priority = 0 WHERE uid = ?1",
                params![t.uid.as_str()],
            )
            .unwrap();
        b.conn
            .execute(
                "INSERT INTO task_priorities (uid, priority_name, legacy_priority) VALUES (?1, 'ghost', 0)",
                params![t.uid.as_str()],
            )
            .unwrap();

        let read = b.get(t.uid.clone()).unwrap().unwrap();
        assert_eq!(read.priority, cadet_core::Priority::Normal);
        assert_eq!(
            b.raw_priority(t.uid.clone()).unwrap(),
            Some(Some("ghost".into()))
        );

        // Editing only the title must keep the undeclared stored priority and legacy integer untouched.
        t.title = "renamed title".into();
        t.priority = read.priority.clone();
        b.put(
            t.clone(),
            Some(revision(&read)),
            PutOptions {
                set: ["title".to_string()].into(),
                ..Default::default()
            },
        )
        .unwrap();
        let stored_after_title: (i64, Option<String>, Option<i64>) = b
            .conn
            .query_row(
                "SELECT t.priority, tp.priority_name, tp.legacy_priority
                 FROM tasks t LEFT JOIN task_priorities tp ON tp.uid = t.uid
                 WHERE t.uid = ?1",
                params![t.uid.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(stored_after_title, (0, Some("ghost".into()), Some(0)));

        // Explicitly setting priority replaces the undeclared stored row and removes the side row for `normal`.
        let read2 = b.get(t.uid.clone()).unwrap().unwrap();
        b.put(
            t.clone(),
            Some(revision(&read2)),
            PutOptions {
                set: ["priority".to_string()].into(),
                ..Default::default()
            },
        )
        .unwrap();
        let stored_after_set: (i64, Option<String>, Option<i64>) = b
            .conn
            .query_row(
                "SELECT t.priority, tp.priority_name, tp.legacy_priority
                 FROM tasks t LEFT JOIN task_priorities tp ON tp.uid = t.uid
                 WHERE t.uid = ?1",
                params![t.uid.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(stored_after_set, (1, None, None));
    }
}
