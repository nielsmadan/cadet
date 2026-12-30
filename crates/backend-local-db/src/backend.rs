use crate::database::{DatabaseFile, path_error};
use crate::place::{OpenPlace, Place};
use crate::schema;
use cadet_core::{
    Backend, BackendError, ChangeSet, Cursor, Observed, ProjectConfig, PutOptions, Revision,
    Snapshot, SourceCapabilities, Task, TaskKey, TaskUid, TransferRecord, TransferRecords,
    fieldcodec::{coerce_stored_field, encode_field},
    priority_from_legacy_i64, priority_to_legacy_i64, raw_stored_priority, resolve_stored_priority,
    revision,
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
    types::ValueRef,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub struct LocalDbBackend {
    conn: Connection,
    config_path: PathBuf,
    place: Option<OpenPlace>,
    file: Option<DatabaseFile>,
    config: OnceLock<ProjectConfig>,
    has_task_priorities: bool,
    has_task_parents: bool,
    has_task_dependencies: bool,
    has_transfers: bool,
}

type StoredPriorityRow = (i64, Option<(String, i64)>);

enum OpenMode {
    Open,
    Initialize,
    Existing,
    ReadOnly,
}

impl LocalDbBackend {
    pub fn open(db_path: &Path) -> Result<Self, BackendError> {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(db_path)
        {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(path_error(db_path, error)),
        }
        let path = db_path
            .canonicalize()
            .map_err(|error| path_error(db_path, error))?;
        Self::open_file(&path, db_path.with_extension("toml"), None, OpenMode::Open)
    }

    pub fn open_at(place: &Place) -> Result<Self, BackendError> {
        Self::open_place(place, OpenMode::Open)
    }

    pub fn initialize(place: &Place) -> Result<Self, BackendError> {
        Self::open_place(place, OpenMode::Initialize)
    }

    pub fn open_existing(place: &Place) -> Result<Self, BackendError> {
        Self::open_place(place, OpenMode::Existing)
    }

    pub fn open_read_only(place: &Place) -> Result<Self, BackendError> {
        Self::open_place(place, OpenMode::ReadOnly)
    }

    fn open_place(place: &Place, mode: OpenMode) -> Result<Self, BackendError> {
        let create = matches!(mode, OpenMode::Open | OpenMode::Initialize);
        let open = place.open().map_err(|error| {
            if !create && error.kind() == std::io::ErrorKind::NotFound {
                Self::missing_store(&place.store)
            } else {
                Self::place_error(&place.store, error)
            }
        })?;
        if create {
            open.create_store(&place.store)
                .map_err(|error| path_error(&place.store, error))?;
        }
        Self::open_file(&place.store, place.config.clone(), Some(open), mode)
    }

    fn open_file(
        db_path: &Path,
        config_path: PathBuf,
        place: Option<OpenPlace>,
        mode: OpenMode,
    ) -> Result<Self, BackendError> {
        let file = DatabaseFile::new(db_path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Self::missing_store(db_path)
            } else {
                path_error(db_path, error)
            }
        })?;
        let schema = file.inspect(place.is_some())?;
        if matches!(mode, OpenMode::Existing | OpenMode::ReadOnly) && schema.is_blank() {
            return Err(Self::empty_store(db_path));
        }
        let readonly = matches!(mode, OpenMode::ReadOnly);
        let access = if readonly {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        };
        let mut flags = access | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        flags.set(OpenFlags::SQLITE_OPEN_NOFOLLOW, place.is_some());
        let conn =
            Connection::open_with_flags(db_path, flags).map_err(|error| file.error(error))?;
        file.check()?;
        let schema = if readonly {
            let read = conn
                .unchecked_transaction()
                .map_err(|error| file.error(error))?;
            let schema = file.validate_schema(&read)?;
            read.commit().map_err(|error| file.error(error))?;
            if schema.is_blank() {
                return Err(Self::empty_store(db_path));
            }
            schema
        } else {
            schema
        };
        let backend = Self {
            conn,
            config_path,
            place,
            file: Some(file),
            config: OnceLock::new(),
            has_task_priorities: !readonly || schema.has("task_priorities"),
            has_task_parents: !readonly || schema.has("task_parents"),
            has_task_dependencies: !readonly || schema.has("task_dependencies"),
            has_transfers: !readonly || schema.has("transfers"),
        };
        backend.check_place()?;
        if readonly {
            let is_stand_in: bool = backend
                .conn
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM meta WHERE k = 'stand_in')",
                    [],
                    |row| row.get(0),
                )
                .map_err(|error| backend.db_error(error))?;
            if is_stand_in {
                let has_tasks: bool = backend
                    .conn
                    .query_row("SELECT EXISTS (SELECT 1 FROM tasks)", [], |row| row.get(0))
                    .map_err(|error| backend.db_error(error))?;
                if !has_tasks {
                    return Err(Self::empty_store(db_path));
                }
            }
        } else {
            backend.initialize_schema(matches!(mode, OpenMode::Initialize))?;
            backend.check_place()?;
            let _: String = backend
                .conn
                .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
                .map_err(|error| backend.db_error(error))?;
            if matches!(mode, OpenMode::Existing) && backend.store_id()?.is_none() {
                return Err(Self::empty_store(db_path));
            }
        }
        Ok(backend)
    }

    fn place_error(path: &Path, error: std::io::Error) -> BackendError {
        match error.kind() {
            std::io::ErrorKind::StaleNetworkFileHandle => {
                BackendError::Unavailable(format!("{}: {error}", path.display()))
            }
            _ => path_error(path, error),
        }
    }

    fn check_place(&self) -> Result<(), BackendError> {
        if let Some(file) = &self.file {
            if let Some(place) = &self.place {
                place
                    .check()
                    .map_err(|error| Self::place_error(&file.path, error))?;
            }
            file.check()?;
        }
        Ok(())
    }

    // SQLite keeps its journal by path, so nothing is written once that path leads elsewhere.
    fn begin(&self) -> Result<Transaction<'_>, BackendError> {
        self.check_place()?;
        Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .map_err(|error| self.db_error(error))
    }

    fn commit(&self, tx: Transaction<'_>) -> Result<(), BackendError> {
        self.check_place()?;
        tx.commit().map_err(|error| self.db_error(error))
    }

    fn shell_quote(path: &Path) -> String {
        format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
    }

    fn missing_store(path: &Path) -> BackendError {
        Self::absent_store(path, "missing")
    }

    fn empty_store(path: &Path) -> BackendError {
        Self::absent_store(path, "empty")
    }

    fn absent_store(path: &Path, state: &str) -> BackendError {
        let quoted = Self::shell_quote(path);
        BackendError::Io(format!(
            "database file is {state}: put it back, or start empty with `cadet project add <id> --backend local-db --path {quoted} --force`"
        ))
    }

    pub fn open_in_memory(config_path: PathBuf) -> Result<Self, BackendError> {
        let conn =
            Connection::open_in_memory().map_err(|error| BackendError::Io(error.to_string()))?;
        let backend = Self {
            conn,
            config_path,
            place: None,
            file: None,
            config: OnceLock::new(),
            has_task_priorities: true,
            has_task_parents: true,
            has_task_dependencies: true,
            has_transfers: true,
        };
        backend.initialize_schema(true)?;
        Ok(backend)
    }

    fn initialize_schema(&self, deliberate: bool) -> Result<(), BackendError> {
        let tx = self.begin()?;
        let blank = match &self.file {
            Some(file) => file.validate_schema(&tx)?.is_blank(),
            None => true,
        };
        tx.execute_batch(schema::DDL)
            .map_err(|error| self.db_error(error))?;
        tx.execute(
            "INSERT OR IGNORE INTO meta (k, v) VALUES ('change_seq', '0'), ('prune_floor', '-1')",
            [],
        )
        .map_err(|error| self.db_error(error))?;
        // A database created merely by opening its path may be standing in for one that is
        // briefly missing, so it has no identity until it holds a task.
        if deliberate {
            tx.execute("DELETE FROM meta WHERE k = 'stand_in'", [])
                .map_err(|error| self.db_error(error))?;
        } else if blank {
            tx.execute(
                "INSERT OR IGNORE INTO meta (k, v) VALUES ('stand_in', '1')",
                [],
            )
            .map_err(|error| self.db_error(error))?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO meta (k, v)
             SELECT 'store_id', lower(hex(randomblob(16)))
             WHERE EXISTS (SELECT 1 FROM tasks)
                OR NOT EXISTS (SELECT 1 FROM meta WHERE k = 'stand_in')",
            [],
        )
        .map_err(|error| self.db_error(error))?;
        self.commit(tx)
    }

    fn db_path_label(&self) -> String {
        self.file
            .as_ref()
            .map_or_else(|| ":memory:".into(), |file| file.path.display().to_string())
    }

    fn db_error(&self, error: impl std::fmt::Display) -> BackendError {
        match &self.file {
            Some(file) => file.error(error),
            None => BackendError::Io(error.to_string()),
        }
    }

    fn read_high_water_in(&self, conn: &Connection) -> Result<Option<u32>, BackendError> {
        let raw: Option<rusqlite::types::Value> = conn
            .query_row("SELECT v FROM meta WHERE k = 'high_water'", [], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|error| self.db_error(error))?;
        match raw {
            None => Ok(None),
            Some(rusqlite::types::Value::Text(value)) => {
                value
                    .parse::<u32>()
                    .map(Some)
                    .map_err(|_| BackendError::MalformedHighWater {
                        path: self.db_path_label(),
                        reason: format!("invalid `high_water` value in meta table: `{value}`"),
                    })
            }
            Some(other) => Err(BackendError::MalformedHighWater {
                path: self.db_path_label(),
                reason: format!("invalid `high_water` value type in meta table: {other:?}"),
            }),
        }
    }

    fn raise_high_water_in(&self, conn: &Connection, min_value: u32) -> Result<u32, BackendError> {
        let current = self.read_high_water_in(conn)?;
        if min_value == 0 || current.is_some_and(|existing| existing >= min_value) {
            return Ok(current.unwrap_or(0));
        }
        conn.execute(
            "INSERT OR REPLACE INTO meta (k, v) VALUES ('high_water', ?1)",
            params![min_value.to_string()],
        )
        .map_err(|error| self.db_error(error))?;
        Ok(min_value)
    }

    fn max_stored_key_number_in(
        &self,
        conn: &Connection,
        cfg: &ProjectConfig,
    ) -> Result<u32, BackendError> {
        let mut max_num = 0u32;
        for prefix in cfg.all_prefixes() {
            let max_live: Option<i64> = conn
                .query_row(
                    "SELECT MAX(key_num) FROM tasks WHERE key_prefix = ?1",
                    params![prefix],
                    |row| row.get(0),
                )
                .map_err(|error| self.db_error(error))?;
            let max_live = match max_live {
                None => 0,
                Some(n) => u32::try_from(n).map_err(|_| BackendError::Malformed {
                    path: self.db_path_label(),
                    reason: format!("invalid `key_num` in tasks table: {n}"),
                })?,
            };
            max_num = max_num.max(max_live);
        }
        let has_transfers = self.has_transfers
            || conn
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'transfers')",
                    [],
                    |row| row.get(0),
                )
                .map_err(|error| self.db_error(error))?;
        if has_transfers {
            for prefix in cfg.all_prefixes() {
                let raw: Option<i64> = conn
                    .query_row(
                        "SELECT MAX(key_num) FROM transfers
                         WHERE key_prefix = ?1 AND key_num BETWEEN 0 AND ?2",
                        params![prefix, i64::from(u32::MAX)],
                        |row| row.get(0),
                    )
                    .map_err(|error| self.db_error(error))?;
                max_num = max_num.max(raw.and_then(|n| u32::try_from(n).ok()).unwrap_or(0));
            }
        }
        Ok(max_num)
    }

    fn malformed_task(&self, uid: &str, reason: impl std::fmt::Display) -> BackendError {
        BackendError::Malformed {
            path: self
                .file
                .as_ref()
                .map_or_else(|| uid.to_string(), |file| file.path.display().to_string()),
            reason: format!("task {uid}: {reason}"),
        }
    }

    fn config(&self) -> Result<&ProjectConfig, BackendError> {
        if let Some(c) = self.config.get() {
            return Ok(c);
        }
        let cfg = self.load_project()?;
        Ok(self.config.get_or_init(|| cfg))
    }

    fn bump_seq(&self, conn: &Connection) -> Result<i64, BackendError> {
        conn.execute(
            "UPDATE meta SET v = CAST(v AS INTEGER) + 1 WHERE k = 'change_seq'",
            [],
        )
        .map_err(|error| self.db_error(error))?;
        conn.query_row(
            "SELECT CAST(v AS INTEGER) FROM meta WHERE k = 'change_seq'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map_err(|error| self.db_error(error))
    }

    fn query_raw_priority(
        &self,
        conn: &Connection,
        uid: &TaskUid,
    ) -> Result<Option<StoredPriorityRow>, BackendError> {
        let row = if self.has_task_priorities {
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
            .map_err(|error| self.db_error(error))?
        } else {
            conn.query_row(
                "SELECT priority FROM tasks WHERE uid = ?1",
                params![uid.as_str()],
                |r| Ok((r.get::<_, i64>(0)?, None)),
            )
            .optional()
            .map_err(|error| self.db_error(error))?
        };
        Ok(row)
    }

    fn read_tasks(&self, uid: Option<&TaskUid>) -> Result<BTreeMap<String, Task>, BackendError> {
        let (priority, join_priority) = if self.has_task_priorities {
            (
                "tp.priority_name, tp.legacy_priority",
                "LEFT JOIN task_priorities tp ON tp.uid = t.uid",
            )
        } else {
            ("NULL, NULL", "")
        };
        let (parent, join_parent) = if self.has_task_parents {
            ("p.parent_uid", "LEFT JOIN task_parents p ON p.uid = t.uid")
        } else {
            ("NULL", "")
        };
        let filter = if uid.is_some() { " WHERE uid = ?1" } else { "" };
        let task_filter = if uid.is_some() {
            " WHERE t.uid = ?1"
        } else {
            ""
        };
        let params = uid.map(TaskUid::as_str);
        let mut st = self
            .conn
            .prepare_cached(&format!(
                "SELECT t.uid, t.key_prefix, t.key_num, t.title, t.state, t.created,
                    t.updated, t.due, t.priority, t.body, t.renumbered_from,
                    t.possible_duplicate_of, {priority}, {parent}
             FROM tasks t {join_priority} {join_parent}{task_filter}"
            ))
            .map_err(|error| self.db_error(error))?;
        let mut rows = st
            .query(rusqlite::params_from_iter(params))
            .map_err(|error| self.db_error(error))?;
        let Some(first) = rows.next().map_err(|error| self.db_error(error))? else {
            return Ok(BTreeMap::new());
        };
        let cfg = self.config()?;
        let (id, task) = self.task_from_row(first, cfg)?;
        let mut tasks = BTreeMap::new();
        tasks.insert(id, task);
        while let Some(row) = rows.next().map_err(|error| self.db_error(error))? {
            let (id, task) = self.task_from_row(row, cfg)?;
            tasks.insert(id, task);
        }
        self.read_relation(
            &format!("SELECT uid, tag FROM task_tags{filter} ORDER BY uid, ord"),
            params,
            &mut tasks,
            |task, row| {
                task.tags.push(row.get(1)?);
                Ok(())
            },
        )?;
        if self.has_task_dependencies {
            self.read_relation(
                &format!(
                    "SELECT uid, prerequisite FROM task_dependencies{filter} ORDER BY uid, ord"
                ),
                params,
                &mut tasks,
                |task, row| {
                    task.depends_on.push(row.get(1)?);
                    Ok(())
                },
            )?;
        }
        self.read_relation(
            &format!("SELECT uid, name, value FROM task_fields{filter}"),
            params,
            &mut tasks,
            |task, row| {
                let name: String = row.get(1)?;
                if let Some(def) = cfg.fields.iter().find(|def| def.name == name) {
                    let value: String = row.get(2)?;
                    task.fields
                        .insert(name, coerce_stored_field(&def.ty, &value));
                }
                Ok(())
            },
        )?;
        Ok(tasks)
    }

    fn read_relation(
        &self,
        sql: &str,
        uid: Option<&str>,
        tasks: &mut BTreeMap<String, Task>,
        load: impl Fn(&mut Task, &rusqlite::Row<'_>) -> rusqlite::Result<()>,
    ) -> Result<(), BackendError> {
        let mut st = self
            .conn
            .prepare_cached(sql)
            .map_err(|error| self.db_error(error))?;
        let mut rows = st
            .query(rusqlite::params_from_iter(uid))
            .map_err(|error| self.db_error(error))?;
        while let Some(row) = rows.next().map_err(|error| self.db_error(error))? {
            let id: String = row.get(0).map_err(|error| self.db_error(error))?;
            if let Some(task) = tasks.get_mut(&id) {
                load(task, row).map_err(|error| self.db_error(error))?;
            }
        }
        Ok(())
    }

    fn task_from_row(
        &self,
        row: &rusqlite::Row<'_>,
        cfg: &ProjectConfig,
    ) -> Result<(String, Task), BackendError> {
        let read = || -> rusqlite::Result<_> {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, Option<String>>(11)?,
                row.get::<_, Option<String>>(12)?
                    .zip(row.get::<_, Option<i64>>(13)?),
                row.get::<_, Option<String>>(14)?,
            ))
        };
        let (
            id,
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
        ) = read().map_err(|error| self.db_error(error))?;
        let uid = TaskUid::parse(&id)
            .ok_or_else(|| self.malformed_task(&id, "invalid uid stored in tasks table"))?;
        let created = created.parse().map_err(|error| {
            self.malformed_task(&id, format_args!("invalid `created` timestamp: {error}"))
        })?;
        let updated = updated.parse().map_err(|error| {
            self.malformed_task(&id, format_args!("invalid `updated` timestamp: {error}"))
        })?;
        let renumbered_from = renumbered_from
            .as_deref()
            .map(|s| {
                TaskKey::parse(s).ok_or_else(|| {
                    self.malformed_task(&id, format_args!("invalid `renumbered_from` key: {s}"))
                })
            })
            .transpose()?;
        let possible_duplicate_of = possible_duplicate_of
            .as_deref()
            .map(|s| {
                TaskUid::parse(s).ok_or_else(|| {
                    self.malformed_task(
                        &id,
                        format_args!("invalid `possible_duplicate_of` uid: {s}"),
                    )
                })
            })
            .transpose()?;
        let parent = raw_parent
            .as_deref()
            .map(|s| {
                TaskUid::parse(s).ok_or_else(|| {
                    self.malformed_task(&id, format_args!("invalid `parent` uid: {s}"))
                })
            })
            .transpose()?;
        Ok((
            id,
            Task {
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
                tags: Vec::new(),
                renumbered_from,
                possible_duplicate_of,
                depends_on: Vec::new(),
                parent,
                fields: BTreeMap::new(),
                body,
            },
        ))
    }

    /// Every task currently in the store, as a complete `Snapshot`. `scan`
    /// calls this for `None`, for an unparseable cursor, and for a cursor
    /// below the prune floor — RFC 6578's fallback to full synchronization
    /// when an incremental sync token can no longer be honoured.
    fn full_snapshot(&self) -> Result<ChangeSet, BackendError> {
        self.snapshot(Cursor(self.current_seq()?.to_string().into_bytes()))
    }

    fn snapshot(&self, cursor: Cursor) -> Result<ChangeSet, BackendError> {
        let tasks = self.read_tasks(None)?;
        let observed = tasks
            .iter()
            .map(|(path, task)| Observed {
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
                uid: Some(task.uid.clone()),
                path: path.clone(),
                revision: revision(task),
            })
            .collect();
        Ok(ChangeSet::Snapshot {
            snapshot: Snapshot {
                complete: true,
                observed,
                ..Default::default()
            },
            tasks,
            cursor: Some(cursor),
        })
    }

    fn query_uids(&self, sql: &str, since: i64, table: &str) -> Result<Vec<TaskUid>, BackendError> {
        let mut st = self
            .conn
            .prepare(sql)
            .map_err(|error| self.db_error(error))?;
        let rows = st
            .query_map([since], |r| r.get::<_, String>(0))
            .map_err(|error| self.db_error(error))?;

        let mut out = Vec::new();
        for row in rows {
            let uid_str = row.map_err(|error| self.db_error(error))?;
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
            .map_err(|error| self.db_error(error))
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
            .map_err(|error| self.db_error(error))
    }

    fn raise_prune_floor(&self, conn: &Connection, seq: i64) -> Result<(), BackendError> {
        conn.execute(
            "UPDATE meta SET v = CAST(MAX(CAST(v AS INTEGER), ?1) AS TEXT)
             WHERE k = 'prune_floor'",
            params![seq],
        )
        .map_err(|error| self.db_error(error))?;
        Ok(())
    }

    fn prune_deleted(&self, through: i64) -> Result<(), BackendError> {
        let tx = self.begin()?;
        tx.execute("DELETE FROM deleted WHERE seq <= ?1", [through])
            .map_err(|error| self.db_error(error))?;
        self.raise_prune_floor(&tx, through)?;
        self.commit(tx)
    }

    fn tasks_since(&self, seq: i64) -> Result<Vec<Task>, BackendError> {
        let uids = self.query_uids("SELECT uid FROM tasks WHERE seq > ?1", seq, "tasks")?;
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
        self.query_uids("SELECT uid FROM deleted WHERE seq > ?1", seq, "deleted")
    }

    fn scan_from(&self, since: Option<Cursor>) -> Result<ChangeSet, BackendError> {
        self.config()?;
        self.check_place()?;
        let read = self
            .conn
            .unchecked_transaction()
            .map_err(|error| self.db_error(error))?;
        let Some(seq) = since.as_ref().and_then(parse_cursor) else {
            let snapshot = self.full_snapshot()?;
            self.commit(read)?;
            return Ok(snapshot);
        };
        let head = self.current_seq()?;
        if seq > head {
            let snapshot = self.full_snapshot()?;
            self.commit(read)?;
            return Ok(snapshot);
        }
        let floor = self.prune_floor()?;
        if seq < floor {
            let snapshot = self.full_snapshot()?;
            self.commit(read)?;
            return Ok(snapshot);
        }
        let deletes = self.deletes_since(seq)?;
        let upserts = self.tasks_since(seq)?;
        self.commit(read)?;

        if seq > floor {
            self.prune_deleted(seq)?;
        }
        Ok(ChangeSet::Delta {
            upserts,
            deletes,
            cursor: Cursor(head.to_string().into_bytes()),
        })
    }

    fn reconcile_cursor(&self, head: i64) -> Result<Cursor, BackendError> {
        let mut digest = blake3::Hasher::new();
        let queries = [
            (
                true,
                "SELECT uid, seq, key_prefix, key_num, title, state, created, updated,
                    due, priority, renumbered_from, possible_duplicate_of FROM tasks ORDER BY uid",
            ),
            (
                true,
                "SELECT uid, ord, tag FROM task_tags ORDER BY uid, ord",
            ),
            (
                true,
                "SELECT uid, name, kind, value FROM task_fields ORDER BY uid, name",
            ),
            (
                self.has_task_dependencies,
                "SELECT uid, ord, prerequisite FROM task_dependencies ORDER BY uid, ord",
            ),
            (
                self.has_task_priorities,
                "SELECT uid, priority_name, legacy_priority FROM task_priorities ORDER BY uid",
            ),
            (
                self.has_task_parents,
                "SELECT uid, parent_uid FROM task_parents ORDER BY uid",
            ),
            (
                self.has_transfers,
                "SELECT key_prefix, key_num, uid, to_project, to_key, transferred_at
                 FROM transfers ORDER BY key_prefix, key_num",
            ),
        ];
        let mut bytes = Vec::new();
        for (available, sql) in queries {
            digest.update(&[0xff]);
            if !available {
                continue;
            }
            let mut statement = self
                .conn
                .prepare(sql)
                .map_err(|error| self.db_error(error))?;
            let columns = statement.column_count();
            let mut rows = statement.query([]).map_err(|error| self.db_error(error))?;
            while let Some(row) = rows.next().map_err(|error| self.db_error(error))? {
                for column in 0..columns {
                    let value = row.get_ref(column).map_err(|error| self.db_error(error))?;
                    match value {
                        ValueRef::Null => bytes.push(0),
                        ValueRef::Integer(value) => {
                            bytes.push(1);
                            bytes.extend(value.to_le_bytes());
                        }
                        ValueRef::Real(value) => {
                            bytes.push(2);
                            bytes.extend(value.to_le_bytes());
                        }
                        ValueRef::Text(text) | ValueRef::Blob(text) => {
                            bytes.push(if matches!(value, ValueRef::Text(_)) {
                                3
                            } else {
                                4
                            });
                            bytes.extend((text.len() as u64).to_le_bytes());
                            bytes.extend(text);
                        }
                    }
                }
                digest.update(&bytes);
                bytes.clear();
            }
        }
        let mut cursor = Cursor::SNAPSHOT_DIGEST_PREFIX.to_vec();
        cursor.extend(b"1:");
        cursor.extend(head.to_le_bytes());
        cursor.extend(digest.finalize().as_bytes());
        Ok(Cursor(cursor))
    }
}

fn parse_cursor(c: &Cursor) -> Option<i64> {
    std::str::from_utf8(&c.0).ok()?.parse().ok()
}

impl Backend for LocalDbBackend {
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::full()
    }

    fn snapshots_are_complete_truth(&self) -> bool {
        true
    }

    fn store_id(&self) -> Result<Option<String>, BackendError> {
        self.check_place()?;
        self.conn
            .query_row("SELECT v FROM meta WHERE k = 'store_id'", [], |r| r.get(0))
            .optional()
            .map_err(|error| self.db_error(error))
    }

    fn persisted_high_water(&self) -> Result<Option<u32>, BackendError> {
        self.check_place()?;
        self.read_high_water_in(&self.conn)
    }

    fn persist_high_water(&self, min_value: u32) -> Result<(), BackendError> {
        self.check_place()?;
        let current = self.read_high_water_in(&self.conn)?;
        if min_value == 0 || current.is_some_and(|existing| existing >= min_value) {
            return Ok(());
        }
        if self
            .conn
            .is_readonly(rusqlite::MAIN_DB)
            .map_err(|error| self.db_error(error))?
        {
            return Err(self.db_error("attempt to write a readonly database"));
        }
        let tx = self.begin()?;
        self.raise_high_water_in(&tx, min_value)?;
        self.commit(tx)
    }

    fn reserve_next_key_number(&self, floor: u32) -> Result<Option<u32>, BackendError> {
        self.check_place()?;
        if self
            .conn
            .is_readonly(rusqlite::MAIN_DB)
            .map_err(|error| self.db_error(error))?
        {
            return Err(self.db_error("attempt to write a readonly database"));
        }
        let cfg = self.load_project()?;
        let tx = self.begin()?;
        let persisted = self.read_high_water_in(&tx)?.unwrap_or(0);
        let stored = self.max_stored_key_number_in(&tx, &cfg)?;
        let next = persisted
            .max(floor)
            .max(stored)
            .checked_add(1)
            .ok_or(BackendError::KeySpaceExhausted)?;
        self.raise_high_water_in(&tx, next)?;
        self.commit(tx)?;
        Ok(Some(next))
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
        .map_err(|error| path_error(&self.config_path, error))?;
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
        self.check_place()?;
        let task = self.read_tasks(Some(&uid))?.into_values().next();
        self.check_place()?;
        Ok(task)
    }

    fn raw_priority(&self, uid: TaskUid) -> Result<Option<Option<String>>, BackendError> {
        self.check_place()?;
        let Some((legacy, side)) = self.query_raw_priority(&self.conn, &uid)? else {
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
        let existing_raw = self.query_raw_priority(&tx, &task.uid)?;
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
        let seq = self.bump_seq(&tx)?;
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
        .map_err(|error| self.db_error(error))?;

        if preserve_undeclared_legacy.is_none() {
            if task.priority != priority_from_legacy_i64(legacy_priority) {
                tx.execute(
                    "INSERT OR REPLACE INTO task_priorities (uid, priority_name, legacy_priority)
                     VALUES (?1, ?2, ?3)",
                    params![task.uid.as_str(), task.priority.as_str(), legacy_priority],
                )
                .map_err(|error| self.db_error(error))?;
            } else {
                tx.execute(
                    "DELETE FROM task_priorities WHERE uid = ?1",
                    params![task.uid.as_str()],
                )
                .map_err(|error| self.db_error(error))?;
            }
        }

        tx.execute(
            "DELETE FROM task_tags WHERE uid = ?1",
            params![task.uid.as_str()],
        )
        .map_err(|error| self.db_error(error))?;
        for (i, tag) in task.tags.iter().enumerate() {
            tx.execute(
                "INSERT INTO task_tags (uid, ord, tag) VALUES (?1, ?2, ?3)",
                params![task.uid.as_str(), i as i64, tag],
            )
            .map_err(|error| self.db_error(error))?;
        }

        tx.execute(
            "DELETE FROM task_dependencies WHERE uid = ?1",
            params![task.uid.as_str()],
        )
        .map_err(|error| self.db_error(error))?;
        for (i, prerequisite) in task.depends_on.iter().enumerate() {
            tx.execute(
                "INSERT INTO task_dependencies (uid, ord, prerequisite) VALUES (?1, ?2, ?3)",
                params![task.uid.as_str(), i as i64, prerequisite],
            )
            .map_err(|error| self.db_error(error))?;
        }
        match &task.parent {
            Some(parent) => {
                tx.execute(
                    "INSERT OR REPLACE INTO task_parents (uid, parent_uid) VALUES (?1, ?2)",
                    params![task.uid.as_str(), parent.as_str()],
                )
                .map_err(|error| self.db_error(error))?;
            }
            None => {
                tx.execute(
                    "DELETE FROM task_parents WHERE uid = ?1",
                    params![task.uid.as_str()],
                )
                .map_err(|error| self.db_error(error))?;
            }
        }
        for name in declared_and_absent {
            tx.execute(
                "DELETE FROM task_fields WHERE uid = ?1 AND name = ?2",
                params![task.uid.as_str(), name],
            )
            .map_err(|error| self.db_error(error))?;
        }
        for (name, value) in &task.fields {
            let (kind, encoded) = encode_field(value);
            tx.execute(
                "INSERT OR REPLACE INTO task_fields (uid, name, kind, value) VALUES (?1, ?2, ?3, ?4)",
                params![task.uid.as_str(), name, kind, encoded],
            )
            .map_err(|error| self.db_error(error))?;
        }

        tx.execute(
            "DELETE FROM deleted WHERE uid = ?1",
            params![task.uid.as_str()],
        )
        .map_err(|error| self.db_error(error))?;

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
        let seq = self.bump_seq(&tx)?;
        tx.execute(
            "DELETE FROM task_dependencies WHERE uid = ?1",
            params![uid.as_str()],
        )
        .map_err(|error| self.db_error(error))?;
        tx.execute(
            "DELETE FROM task_parents WHERE uid = ?1",
            params![uid.as_str()],
        )
        .map_err(|error| self.db_error(error))?;
        tx.execute(
            "DELETE FROM task_priorities WHERE uid = ?1",
            params![uid.as_str()],
        )
        .map_err(|error| self.db_error(error))?;
        tx.execute("DELETE FROM tasks WHERE uid = ?1", params![uid.as_str()])
            .map_err(|error| self.db_error(error))?;
        tx.execute(
            "DELETE FROM task_tags WHERE uid = ?1",
            params![uid.as_str()],
        )
        .map_err(|error| self.db_error(error))?;
        tx.execute(
            "DELETE FROM task_fields WHERE uid = ?1",
            params![uid.as_str()],
        )
        .map_err(|error| self.db_error(error))?;
        tx.execute(
            "INSERT OR REPLACE INTO deleted (uid, seq) VALUES (?1, ?2)",
            params![uid.as_str(), seq],
        )
        .map_err(|error| self.db_error(error))?;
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
        _possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Task, BackendError> {
        Err(BackendError::Unsupported {
            capability: "adopting an existing note".into(),
        })
    }

    fn scan(&self, since: Option<Cursor>) -> Result<ChangeSet, BackendError> {
        // Direct Backend callers use numeric cursors. The app uses scan_for_reconcile.
        self.scan_from(since)
    }

    fn scan_for_reconcile(&self, since: Option<Cursor>) -> Result<Option<ChangeSet>, BackendError> {
        self.config()?;
        self.check_place()?;
        let read = self
            .conn
            .unchecked_transaction()
            .map_err(|error| self.db_error(error))?;
        let head = self.current_seq()?;
        let cursor = self.reconcile_cursor(head)?;
        if since.as_ref() == Some(&cursor) {
            self.commit(read)?;
            return Ok(None);
        }
        let snapshot = self.snapshot(cursor)?;
        let prune: bool = !self
            .conn
            .is_readonly(rusqlite::MAIN_DB)
            .map_err(|error| self.db_error(error))?
            && self
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM deleted WHERE seq <= ?1)",
                    [head],
                    |row| row.get(0),
                )
                .map_err(|error| self.db_error(error))?;
        self.commit(read)?;
        if prune {
            self.prune_deleted(head)?;
        }
        Ok(Some(snapshot))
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
        .map_err(|error| self.db_error(error))?;
        self.commit(tx)?;
        Ok(())
    }

    fn remove_transfer(&self, from_key: TaskKey, uid: TaskUid) -> Result<(), BackendError> {
        let tx = self.begin()?;
        tx.execute(
            "DELETE FROM transfers WHERE key_prefix = ?1 AND key_num = ?2 AND uid = ?3",
            params![from_key.prefix, i64::from(from_key.number), uid.as_str()],
        )
        .map_err(|error| self.db_error(error))?;
        self.commit(tx)?;
        Ok(())
    }

    fn list_transfers(&self) -> Result<TransferRecords, BackendError> {
        self.check_place()?;
        let has_table = self.has_transfers
            || self.conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'transfers')",
                [],
                |row| row.get(0),
            ).map_err(|error| self.db_error(error))?;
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
            .map_err(|error| self.db_error(error))?;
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
            .map_err(|error| self.db_error(error))?;
        let mut records = Vec::new();
        let mut malformed = Vec::new();
        for row in rows {
            let (key_prefix, key_num, uid_raw, to_project, to_key_raw, at_raw) =
                row.map_err(|error| self.db_error(error))?;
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
        self.check_place()?;
        let cfg = self.config()?;
        let mut st = self
            .conn
            .prepare("SELECT name, value FROM task_fields WHERE uid = ?1 ORDER BY name")
            .map_err(|error| self.db_error(error))?;
        let rows = st
            .query_map(params![uid.as_str()], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|error| self.db_error(error))?;
        let mut extras = Vec::new();
        for row in rows {
            let (name, value) = row.map_err(|error| self.db_error(error))?;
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

    fn supports_prefix_rename(&self) -> bool {
        true
    }

    fn check_prefix_rename(&self, uids: Vec<TaskUid>) -> Result<(), BackendError> {
        let tx = self.begin()?;
        for uid in &uids {
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM tasks WHERE uid = ?1)",
                    params![uid.as_str()],
                    |r| r.get(0),
                )
                .map_err(|error| self.db_error(error))?;
            if !exists {
                return Err(BackendError::NotFound);
            }
        }
        self.commit(tx)
    }

    fn rename_key_prefix(
        &self,
        uids: Vec<TaskUid>,
        from_prefix: String,
        to_prefix: String,
    ) -> Result<usize, BackendError> {
        let tx = self.begin()?;
        let mut to_update: Vec<(String, i64)> = Vec::new();
        for uid in &uids {
            let row: Option<(String, i64)> = tx
                .query_row(
                    "SELECT key_prefix, key_num FROM tasks WHERE uid = ?1",
                    params![uid.as_str()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(|error| self.db_error(error))?;
            let Some((prefix, num)) = row else {
                return Err(BackendError::NotFound);
            };
            if prefix == to_prefix {
                continue;
            }
            if prefix != from_prefix {
                return Err(BackendError::Refused(format!(
                    "task {prefix}-{num} has unexpected prefix `{prefix}` (expected `{from_prefix}`)"
                )));
            }
            let collision: Option<String> = tx
                .query_row(
                    "SELECT uid FROM tasks WHERE key_prefix = ?1 AND key_num = ?2 AND uid != ?3",
                    params![to_prefix, num, uid.as_str()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|error| self.db_error(error))?;
            if collision.is_some() {
                return Err(BackendError::Refused(format!(
                    "key {to_prefix}-{num} already exists in this project"
                )));
            }
            to_update.push((uid.as_str().to_string(), num));
        }
        let migrated = to_update.len();
        if migrated > 0 {
            let seq = self.bump_seq(&tx)?;
            for (uid, _) in &to_update {
                tx.execute(
                    "UPDATE tasks SET key_prefix = ?1, seq = ?2 WHERE uid = ?3 AND key_prefix = ?4",
                    params![to_prefix, seq, uid, from_prefix],
                )
                .map_err(|error| self.db_error(error))?;
            }
        }
        self.commit(tx)?;
        Ok(migrated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cadet_core::FieldValue;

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
