use super::{
    BoxFuture, ProjectRecord, ScanResult, Storage, StorageError, TaskWithPriorities, WriteIntent,
    Written, sqlite_schema,
};
use cadet_core::{
    CoreError, FieldType, FieldValue, ProjectConfig, Revision, Task, TaskKey, TaskUid,
    fieldcodec::{coerce_stored_field, encode_field},
    is_valid_transfer_from, matches_client_revision, priority_from_legacy_i64,
    priority_to_legacy_i64, raw_stored_priority, resolve_stored_priority, revision, validate_task,
};
use cadet_remote_protocol::{StorageKind, TransferLookupResponse, validate_project_id};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use std::collections::{BTreeMap, HashMap};
use std::ops::Deref;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore};

const DEFAULT_READ_POOL_SIZE: usize = 4;

#[derive(Clone)]
pub struct SqliteStorage {
    inner: Arc<SqliteInner>,
}

struct SqliteInner {
    mode: SqliteMode,
    tombstone_retention_secs: u64,
}

enum SqliteMode {
    File {
        writer: Arc<AsyncMutex<Connection>>,
        readers: Arc<ReadPool>,
    },
    Memory(Arc<AsyncMutex<Connection>>),
}

struct ReadPool {
    semaphore: Arc<Semaphore>,
    conns: Arc<StdMutex<Vec<Connection>>>,
}

struct ReadGuard {
    conn: Option<Connection>,
    conns: Arc<StdMutex<Vec<Connection>>>,
    _permit: OwnedSemaphorePermit,
}

impl Deref for ReadGuard {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.conn.as_ref().expect("reader connection missing")
    }
}

impl Drop for ReadGuard {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            let mut conns = self.conns.lock().unwrap_or_else(|e| e.into_inner());
            conns.push(conn);
        }
    }
}

struct RawTaskRow {
    uid: String,
    key_prefix: String,
    key_num: i64,
    title: String,
    state: String,
    created: String,
    updated: String,
    due: Option<String>,
    priority: i64,
    custom_priority_name: Option<String>,
    custom_priority_legacy: Option<i64>,
    body: String,
    renumbered_from: Option<String>,
    possible_duplicate_of: Option<String>,
    parent_uid: Option<String>,
}

impl SqliteStorage {
    pub fn open(path: &Path, tombstone_retention_secs: u64) -> Result<Self, StorageError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(internal_err)?;
        }

        let mut writer = Connection::open(path).map_err(internal_err)?;
        writer
            .execute_batch(
                "PRAGMA busy_timeout = 5000;
                 PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA foreign_keys = ON;
                 PRAGMA temp_store = MEMORY;",
            )
            .map_err(internal_err)?;
        writer
            .execute_batch(sqlite_schema::DDL)
            .map_err(internal_err)?;
        rotate_project_epochs(&mut writer)?;

        let mut reader_conns = Vec::with_capacity(DEFAULT_READ_POOL_SIZE);
        for _ in 0..DEFAULT_READ_POOL_SIZE {
            let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(internal_err)?;
            conn.execute_batch(
                "PRAGMA busy_timeout = 5000;
                 PRAGMA query_only = ON;",
            )
            .map_err(internal_err)?;
            reader_conns.push(conn);
        }

        Ok(Self {
            inner: Arc::new(SqliteInner {
                mode: SqliteMode::File {
                    writer: Arc::new(AsyncMutex::new(writer)),
                    readers: Arc::new(ReadPool {
                        semaphore: Arc::new(Semaphore::new(DEFAULT_READ_POOL_SIZE)),
                        conns: Arc::new(StdMutex::new(reader_conns)),
                    }),
                },
                tombstone_retention_secs,
            }),
        })
    }

    pub fn open_in_memory(tombstone_retention_secs: u64) -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory().map_err(internal_err)?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA temp_store = MEMORY;",
        )
        .map_err(internal_err)?;
        conn.execute_batch(sqlite_schema::DDL)
            .map_err(internal_err)?;

        Ok(Self {
            inner: Arc::new(SqliteInner {
                mode: SqliteMode::Memory(Arc::new(AsyncMutex::new(conn))),
                tombstone_retention_secs,
            }),
        })
    }

    pub async fn prune_tombstones_at(
        &self,
        project_id: &str,
        now_secs: i64,
    ) -> Result<u64, StorageError> {
        let project_id = project_id.to_string();
        let retention_secs = self.inner.tombstone_retention_secs;
        self.with_writer(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(internal_err)?;
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM projects WHERE id = ?1",
                    params![project_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(internal_err)?;
            if exists.is_none() {
                return Err(StorageError::ProjectNotFound(project_id));
            }
            if retention_secs == 0 {
                return Ok(0);
            }
            let pruned = prune_tombstones_tx(&tx, &project_id, now_secs, retention_secs)?;
            tx.commit().map_err(internal_err)?;
            Ok(pruned)
        })
        .await
    }

    async fn with_writer<T, F>(&self, f: F) -> Result<T, StorageError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, StorageError> + Send + 'static,
    {
        let writer = match &self.inner.mode {
            SqliteMode::File { writer, .. } => Arc::clone(writer),
            SqliteMode::Memory(conn) => Arc::clone(conn),
        };
        let mut guard = writer.lock_owned().await;
        tokio::task::spawn_blocking(move || f(&mut guard))
            .await
            .map_err(internal_err)?
    }

    async fn with_reader<T, F>(&self, f: F) -> Result<T, StorageError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, StorageError> + Send + 'static,
    {
        match &self.inner.mode {
            SqliteMode::File { readers, .. } => {
                let permit = readers
                    .semaphore
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(internal_err)?;
                let conn = {
                    let mut conns = readers.conns.lock().unwrap_or_else(|e| e.into_inner());
                    conns.pop().ok_or_else(|| {
                        StorageError::Internal("reader pool exhausted unexpectedly".into())
                    })?
                };
                let guard = ReadGuard {
                    conn: Some(conn),
                    conns: Arc::clone(&readers.conns),
                    _permit: permit,
                };
                tokio::task::spawn_blocking(move || f(&guard))
                    .await
                    .map_err(internal_err)?
            }
            SqliteMode::Memory(conn) => {
                let guard = conn.clone().lock_owned().await;
                tokio::task::spawn_blocking(move || f(&guard))
                    .await
                    .map_err(internal_err)?
            }
        }
    }
}

// This store keeps no undo history, so nothing can be missing from one.
fn written(seq: i64) -> Written {
    Written {
        seq,
        unrecorded: false,
    }
}

impl Storage for SqliteStorage {
    fn supports_transfer(&self) -> bool {
        true
    }

    fn lookup_transfer(
        &self,
        project_id: &str,
        _key: TaskKey,
    ) -> BoxFuture<'_, Result<Option<TransferLookupResponse>, StorageError>> {
        let project_id = project_id.to_string();
        Box::pin(async move {
            self.with_reader(move |conn| {
                let exists: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM projects WHERE id = ?1",
                        params![project_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(internal_err)?;
                if exists.is_none() {
                    return Err(StorageError::ProjectNotFound(project_id));
                }
                Ok(None)
            })
            .await
        })
    }

    fn health_check(&self) -> BoxFuture<'_, Result<(), StorageError>> {
        Box::pin(async move {
            self.with_writer(|conn| {
                if conn.is_readonly(rusqlite::MAIN_DB).map_err(internal_err)? {
                    return Err(StorageError::Internal("database is read-only".into()));
                }
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(internal_err)?;
                tx.rollback().map_err(internal_err)?;
                Ok(())
            })
            .await
        })
    }

    fn list_projects(&self) -> BoxFuture<'_, Result<Vec<ProjectRecord>, StorageError>> {
        Box::pin(async move {
            self.with_reader(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, config_toml, config_version, change_seq
                         FROM projects
                         ORDER BY id",
                    )
                    .map_err(internal_err)?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok(ProjectRecord {
                            id: r.get(0)?,
                            config_toml: r.get(1)?,
                            config_version: r.get(2)?,
                            change_seq: r.get(3)?,
                            not_shared_reason: None,
                            storage: Some(StorageKind::Sqlite),
                            supports_remote_undo: false,
                        })
                    })
                    .map_err(internal_err)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(internal_err)
            })
            .await
        })
    }

    fn create_project(
        &self,
        id: String,
        config_toml: String,
    ) -> BoxFuture<'_, Result<ProjectRecord, StorageError>> {
        Box::pin(async move {
            validate_project_id(&id).map_err(StorageError::BadRequest)?;
            let cfg = ProjectConfig::parse(&config_toml)
                .map_err(|e| StorageError::BadRequest(e.to_string()))?;
            if cfg.id != id {
                return Err(StorageError::BadRequest(format!(
                    "config project id `{}` does not match `{id}`",
                    cfg.id
                )));
            }
            let epoch = ulid::Ulid::generate().to_string();

            self.with_writer(move |conn| {
                let now = jiff::Timestamp::now().to_string();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(internal_err)?;
                let exists: Option<i64> = tx
                    .query_row("SELECT 1 FROM projects WHERE id = ?1", params![id], |r| {
                        r.get(0)
                    })
                    .optional()
                    .map_err(internal_err)?;
                if exists.is_some() {
                    return Err(StorageError::Conflict(format!(
                        "project `{id}` already exists"
                    )));
                }
                tx.execute(
                    "INSERT INTO projects
                     (id, epoch, config_toml, config_version, change_seq, prune_floor, high_water, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 1, 0, -1, 0, ?4, ?4)",
                    params![id, epoch, config_toml, now],
                )
                .map_err(internal_err)?;
                tx.commit().map_err(internal_err)?;
                Ok(ProjectRecord {
                    id,
                    config_toml,
                    config_version: 1,
                    change_seq: 0,
                    not_shared_reason: None,
                    storage: Some(StorageKind::Sqlite),
                    supports_remote_undo: false,
                })
            })
            .await
        })
    }

    fn get_project(
        &self,
        project_id: &str,
    ) -> BoxFuture<'_, Result<Option<ProjectRecord>, StorageError>> {
        let project_id = project_id.to_string();
        Box::pin(async move {
            self.with_reader(move |conn| {
                conn.query_row(
                    "SELECT id, config_toml, config_version, change_seq
                     FROM projects
                     WHERE id = ?1",
                    params![project_id],
                    |r| {
                        Ok(ProjectRecord {
                            id: r.get(0)?,
                            config_toml: r.get(1)?,
                            config_version: r.get(2)?,
                            change_seq: r.get(3)?,
                            not_shared_reason: None,
                            storage: Some(StorageKind::Sqlite),
                            supports_remote_undo: false,
                        })
                    },
                )
                .optional()
                .map_err(internal_err)
            })
            .await
        })
    }

    fn save_project_config(
        &self,
        project_id: &str,
        config_toml: String,
        expected_version: Option<i64>,
    ) -> BoxFuture<'_, Result<ProjectRecord, StorageError>> {
        let project_id = project_id.to_string();
        Box::pin(async move {
            self.with_writer(move |conn| {
                let now = jiff::Timestamp::now().to_string();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(internal_err)?;
                let (current_toml, current_version, current_seq): (String, i64, i64) = tx
                    .query_row(
                        "SELECT config_toml, config_version, change_seq FROM projects WHERE id = ?1",
                        params![project_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(internal_err)?
                    .ok_or_else(|| StorageError::ProjectNotFound(project_id.clone()))?;
                if let Some(expected) = expected_version
                    && current_version != expected
                {
                    return Err(StorageError::RevisionMismatch);
                }
                let old_cfg = parse_stored_config(&project_id, &current_toml)?;
                let cfg = ProjectConfig::parse(&config_toml)
                    .map_err(|e| StorageError::BadRequest(e.to_string()))?;
                if cfg.id != project_id {
                    return Err(StorageError::BadRequest(format!(
                        "config project id `{}` does not match `{project_id}`",
                        cfg.id
                    )));
                }
                {
                    let mut stmt = tx
                        .prepare("SELECT DISTINCT state FROM tasks WHERE project_id = ?1")
                        .map_err(internal_err)?;
                    let rows = stmt
                        .query_map(params![project_id], |r| r.get::<_, String>(0))
                        .map_err(internal_err)?;
                    for row in rows {
                        let state = row.map_err(internal_err)?;
                        if !cfg.workflow.states.contains(&state) {
                            return Err(StorageError::Conflict(format!(
                                "cannot remove state `{state}` while tasks still use it"
                            )));
                        }
                    }
                }
                {
                    let mut stmt = tx
                        .prepare(
                            "SELECT DISTINCT t.priority, tp.priority_name, tp.legacy_priority
                             FROM tasks t
                             LEFT JOIN task_priorities tp
                               ON tp.project_id = t.project_id AND tp.uid = t.uid
                             WHERE t.project_id = ?1",
                        )
                        .map_err(internal_err)?;
                    let rows = stmt
                        .query_map(params![project_id], |r| {
                            let legacy: i64 = r.get(0)?;
                            let name: Option<String> = r.get(1)?;
                            let side_legacy: Option<i64> = r.get(2)?;
                            Ok(raw_stored_priority(legacy, name.as_deref().zip(side_legacy)))
                        })
                        .map_err(internal_err)?;
                    for row in rows {
                        let priority = row.map_err(internal_err)?;
                        if cfg.priorities.resolve(priority.as_str()).is_none()
                            && old_cfg.priorities.resolve(priority.as_str()).is_some()
                        {
                            return Err(StorageError::Conflict(format!(
                                "cannot remove priority `{priority}` while tasks still use it"
                            )));
                        }
                    }
                }
                let new_version = current_version + 1;
                let new_seq = current_seq + 1;
                if old_cfg.priorities != cfg.priorities {
                    type StoredPriorityEntry = (String, i64, Option<(String, i64)>);
                    let stored: Vec<StoredPriorityEntry> = {
                        let mut stmt = tx
                            .prepare(
                                "SELECT t.uid, t.priority, tp.priority_name, tp.legacy_priority
                                 FROM tasks t
                                 LEFT JOIN task_priorities tp
                                   ON tp.project_id = t.project_id AND tp.uid = t.uid
                                 WHERE t.project_id = ?1",
                            )
                            .map_err(internal_err)?;
                        let rows = stmt
                            .query_map(params![project_id], |r| {
                                let uid: String = r.get(0)?;
                                let legacy: i64 = r.get(1)?;
                                let name: Option<String> = r.get(2)?;
                                let side_legacy: Option<i64> = r.get(3)?;
                                Ok((uid, legacy, name.zip(side_legacy)))
                            })
                            .map_err(internal_err)?;
                        rows.collect::<Result<Vec<_>, _>>().map_err(internal_err)?
                    };
                    for (uid, old_legacy, old_side) in stored {
                        let raw = raw_stored_priority(
                            old_legacy,
                            old_side.as_ref().map(|(n, l)| (n.as_str(), *l)),
                        );
                        let Some(canonical) = cfg.priorities.resolve(raw.as_str()) else {
                            continue;
                        };
                        let new_legacy = priority_to_legacy_i64(&canonical, &cfg.priorities);
                        let desired_side = (canonical != priority_from_legacy_i64(new_legacy))
                            .then(|| (canonical.as_str().to_string(), new_legacy));
                        if old_legacy != new_legacy || old_side != desired_side {
                            tx.execute(
                                "UPDATE tasks SET priority = ?1, seq = ?2
                                 WHERE project_id = ?3 AND uid = ?4",
                                params![new_legacy, new_seq, project_id, uid],
                            )
                            .map_err(internal_err)?;
                            match desired_side {
                                Some((name, legacy)) => {
                                    tx.execute(
                                        "INSERT INTO task_priorities (project_id, uid, priority_name, legacy_priority)
                                         VALUES (?1, ?2, ?3, ?4)
                                         ON CONFLICT(project_id, uid) DO UPDATE SET
                                             priority_name = excluded.priority_name,
                                             legacy_priority = excluded.legacy_priority",
                                        params![project_id, uid, name, legacy],
                                    )
                                    .map_err(internal_err)?;
                                }
                                None => {
                                    tx.execute(
                                        "DELETE FROM task_priorities WHERE project_id = ?1 AND uid = ?2",
                                        params![project_id, uid],
                                    )
                                    .map_err(internal_err)?;
                                }
                            }
                        }
                    }
                }
                tx.execute(
                    "UPDATE projects
                     SET config_toml = ?1,
                         config_version = ?2,
                         change_seq = ?3,
                         prune_floor = ?3,
                         updated_at = ?4
                     WHERE id = ?5",
                    params![config_toml, new_version, new_seq, now, project_id],
                )
                .map_err(internal_err)?;
                tx.commit().map_err(internal_err)?;
                Ok(ProjectRecord {
                    id: project_id,
                    config_toml,
                    config_version: new_version,
                    change_seq: new_seq,
                    not_shared_reason: None,
                    storage: Some(StorageKind::Sqlite),
                    supports_remote_undo: false,
                })
            })
            .await
        })
    }

    fn allocate_key_number(
        &self,
        project_id: &str,
        prefix: &str,
    ) -> BoxFuture<'_, Result<u32, StorageError>> {
        let project_id = project_id.to_string();
        let prefix = prefix.to_string();
        Box::pin(async move {
            self.with_writer(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(internal_err)?;
                let (config_toml, high_water): (String, i64) = tx
                    .query_row(
                        "SELECT config_toml, high_water FROM projects WHERE id = ?1",
                        params![project_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(internal_err)?
                    .ok_or_else(|| StorageError::ProjectNotFound(project_id.clone()))?;
                let cfg = parse_stored_config(&project_id, &config_toml)?;
                if prefix != cfg.prefix {
                    return Err(StorageError::BadRequest(format!(
                        "prefix `{prefix}` does not match project prefix `{}`",
                        cfg.prefix
                    )));
                }
                let current = u32::try_from(high_water).map_err(|_| {
                    StorageError::KeySpaceExhausted(format!(
                        "key space exhausted for prefix `{prefix}`"
                    ))
                })?;
                let next = current.checked_add(1).ok_or_else(|| {
                    StorageError::KeySpaceExhausted(format!(
                        "key space exhausted for prefix `{prefix}`"
                    ))
                })?;
                tx.execute(
                    "UPDATE projects SET high_water = ?1 WHERE id = ?2",
                    params![i64::from(next), project_id],
                )
                .map_err(internal_err)?;
                tx.commit().map_err(internal_err)?;
                Ok(next)
            })
            .await
        })
    }

    fn get_task_with_priorities(
        &self,
        project_id: &str,
        uid: TaskUid,
    ) -> BoxFuture<'_, Result<Option<TaskWithPriorities>, StorageError>> {
        let project_id = project_id.to_string();
        Box::pin(async move {
            self.with_reader(move |conn| {
                let tx = conn.unchecked_transaction().map_err(internal_err)?;
                let config_toml: String = tx
                    .query_row(
                        "SELECT config_toml FROM projects WHERE id = ?1",
                        params![project_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(internal_err)?
                    .ok_or_else(|| StorageError::ProjectNotFound(project_id.clone()))?;
                let cfg = parse_stored_config(&project_id, &config_toml)?;
                Ok(
                    load_task_with_undeclared_tx(&tx, &project_id, &uid, &cfg)?.map(
                        |(task, priority_undeclared)| TaskWithPriorities {
                            task,
                            priorities: cfg.priorities,
                            priority_undeclared,
                        },
                    ),
                )
            })
            .await
        })
    }

    fn get_task(
        &self,
        project_id: &str,
        uid: TaskUid,
    ) -> BoxFuture<'_, Result<Option<Task>, StorageError>> {
        let project_id = project_id.to_string();
        Box::pin(async move {
            self.with_reader(move |conn| {
                let tx = conn.unchecked_transaction().map_err(internal_err)?;
                let config_toml: String = tx
                    .query_row(
                        "SELECT config_toml FROM projects WHERE id = ?1",
                        params![project_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(internal_err)?
                    .ok_or_else(|| StorageError::ProjectNotFound(project_id.clone()))?;
                let cfg = parse_stored_config(&project_id, &config_toml)?;
                load_task_tx(&tx, &project_id, &uid, &cfg)
            })
            .await
        })
    }

    fn put_task(
        &self,
        project_id: &str,
        mut task: Task,
        expected: Option<Revision>,
        intent: WriteIntent,
    ) -> BoxFuture<'_, Result<(Revision, Written), StorageError>> {
        let project_id = project_id.to_string();
        Box::pin(async move {
            self.with_writer(move |conn| {
                let now = jiff::Timestamp::now().to_string();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(internal_err)?;
                let (config_toml, change_seq, high_water): (String, i64, i64) = tx
                    .query_row(
                        "SELECT config_toml, change_seq, high_water FROM projects WHERE id = ?1",
                        params![project_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(internal_err)?
                    .ok_or_else(|| StorageError::ProjectNotFound(project_id.clone()))?;
                let cfg = parse_stored_config(&project_id, &config_toml)?;

                if let Some(want) = &expected {
                    let current = load_task_tx(&tx, &project_id, &task.uid, &cfg)?
                        .ok_or(StorageError::RevisionMismatch)?;
                    if !matches_client_revision(
                        &current,
                        want,
                        &cfg.priorities,
                        intent.priority_from_client_name,
                        intent.parent_aware,
                    ) {
                        return Err(StorageError::RevisionMismatch);
                    }
                    if !intent.parent_aware {
                        task.parent = current.parent.clone();
                    }
                    if !intent.priority_from_client_name
                        && !intent.set.contains("priority")
                        && task.priority == cfg.priorities.legacy_priority(&current.priority)
                    {
                        task.priority = current.priority.clone();
                    }
                    if task.priority != current.priority && !cfg.priorities.contains(&task.priority)
                    {
                        return Err(StorageError::BadRequest(
                            CoreError::UnknownPriority {
                                value: task.priority.as_str().to_string(),
                                declared: cfg.priorities.values.clone(),
                            }
                            .to_string(),
                        ));
                    }
                    if task.state != current.state
                        && !intent.allow_open_sub_tasks
                        && cfg.workflow.terminal.contains(&task.state)
                        && !cfg.workflow.terminal.contains(&current.state)
                    {
                        let open = sqlite_open_descendants(&tx, &project_id, &task.uid)?;
                        if !open.is_empty() {
                            return Err(StorageError::Conflict(format_sqlite_open_sub_tasks(
                                &task.key,
                                &task.state,
                                &open,
                            )));
                        }
                    }
                    if task.parent != current.parent
                        && let Some(parent_uid) = &task.parent
                    {
                        sqlite_validate_parent_link(&tx, &task.uid, &task.key, parent_uid)?;
                    }
                } else if let Some(from) = intent.transfer_from.as_deref() {
                    if !is_valid_transfer_from(from) {
                        return Err(StorageError::BadRequest(
                            "invalid transfer source label".into(),
                        ));
                    }
                    task.renumbered_from = None;
                    task.possible_duplicate_of = None;
                    if task.key.prefix != cfg.prefix {
                        return Err(StorageError::Conflict(format!(
                            "this project's keys start with `{}`, not `{}`",
                            cfg.prefix, task.key.prefix
                        )));
                    }
                    validate_task(&task, &cfg)
                        .map_err(|e| StorageError::BadRequest(e.to_string()))?;
                    if let Some(current) = load_task_tx(&tx, &project_id, &task.uid, &cfg)? {
                        let mut probe = task.clone();
                        probe.key = current.key.clone();
                        probe.renumbered_from = current.renumbered_from.clone();
                        probe.possible_duplicate_of = current.possible_duplicate_of.clone();
                        if current.key.prefix == task.key.prefix
                            && revision(&probe) == revision(&current)
                        {
                            return Ok((revision(&current), written(change_seq)));
                        }
                        return Err(StorageError::RevisionMismatch);
                    }
                    let other_proj: Option<String> = tx
                        .query_row(
                            "SELECT project_id FROM tasks WHERE uid = ?1 AND project_id != ?2 LIMIT 1",
                            params![task.uid.as_str(), project_id],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(internal_err)?;
                    if let Some(other) = other_proj {
                        return Err(StorageError::Conflict(format!(
                            "cannot transfer {}: task UID already exists in `{other}`",
                            task.uid.as_str()
                        )));
                    }
                    let key_holder: Option<String> = tx
                        .query_row(
                            "SELECT uid FROM tasks
                             WHERE project_id = ?1 AND key_prefix = ?2 AND key_num = ?3
                             LIMIT 1",
                            params![project_id, task.key.prefix, i64::from(task.key.number)],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(internal_err)?;
                    if key_holder.is_some() {
                        let max_used: i64 = tx
                            .query_row(
                                "SELECT COALESCE(MAX(key_num), 0) FROM tasks
                                 WHERE project_id = ?1 AND key_prefix = ?2",
                                params![project_id, cfg.prefix],
                                |r| r.get(0),
                            )
                            .map_err(internal_err)?;
                        let base = u32::try_from(high_water.max(max_used)).map_err(|_| {
                            StorageError::KeySpaceExhausted(format!(
                                "key space exhausted for prefix `{}`",
                                cfg.prefix
                            ))
                        })?;
                        let next = base.checked_add(1).ok_or_else(|| {
                            StorageError::KeySpaceExhausted(format!(
                                "key space exhausted for prefix `{}`",
                                cfg.prefix
                            ))
                        })?;
                        task.key = TaskKey::new(cfg.prefix.clone(), next);
                    }
                    if let Some(parent_uid) = &task.parent {
                        sqlite_validate_parent_link(&tx, &task.uid, &task.key, parent_uid)?;
                    }
                } else {
                    if let Some(current) = load_task_tx(&tx, &project_id, &task.uid, &cfg)? {
                        if !intent.parent_aware {
                            task.parent = current.parent.clone();
                        }
                        if task.priority != current.priority
                            && !cfg.priorities.contains(&task.priority)
                        {
                            return Err(StorageError::BadRequest(
                                CoreError::UnknownPriority {
                                    value: task.priority.as_str().to_string(),
                                    declared: cfg.priorities.values.clone(),
                                }
                                .to_string(),
                            ));
                        }
                        if task.state != current.state
                            && !intent.allow_open_sub_tasks
                            && cfg.workflow.terminal.contains(&task.state)
                            && !cfg.workflow.terminal.contains(&current.state)
                        {
                            let open = sqlite_open_descendants(&tx, &project_id, &task.uid)?;
                            if !open.is_empty() {
                                return Err(StorageError::Conflict(format_sqlite_open_sub_tasks(
                                    &task.key,
                                    &task.state,
                                    &open,
                                )));
                            }
                        }
                        if task.parent != current.parent
                            && let Some(parent_uid) = &task.parent
                        {
                            sqlite_validate_parent_link(&tx, &task.uid, &task.key, parent_uid)?;
                        }
                    } else {
                        task.fields = cfg.with_field_defaults(task.fields);
                        if !cfg.priorities.contains(&task.priority) {
                            return Err(StorageError::BadRequest(
                                CoreError::UnknownPriority {
                                    value: task.priority.as_str().to_string(),
                                    declared: cfg.priorities.values.clone(),
                                }
                                .to_string(),
                            ));
                        }
                        if let Some(parent_uid) = &task.parent {
                            sqlite_validate_parent_link(&tx, &task.uid, &task.key, parent_uid)?;
                        }
                    }
                }

                let uid_str = task.uid.as_str();
                let new_seq = change_seq + 1;
                let existing_raw: Option<(i64, Option<(String, i64)>)> = tx
                    .query_row(
                        "SELECT t.priority, tp.priority_name, tp.legacy_priority
                         FROM tasks t
                         LEFT JOIN task_priorities tp
                           ON tp.project_id = t.project_id AND tp.uid = t.uid
                         WHERE t.project_id = ?1 AND t.uid = ?2",
                        params![project_id, uid_str],
                        |r| {
                            let legacy: i64 = r.get(0)?;
                            let name: Option<String> = r.get(1)?;
                            let side_legacy: Option<i64> = r.get(2)?;
                            Ok((legacy, name.zip(side_legacy)))
                        },
                    )
                    .optional()
                    .map_err(internal_err)?;
                let preserve_undeclared_legacy = existing_raw.as_ref().and_then(|(old_legacy, old_side)| {
                    let raw = raw_stored_priority(
                        *old_legacy,
                        old_side.as_ref().map(|(n, l)| (n.as_str(), *l)),
                    );
                    let is_undeclared = cfg.priorities.resolve(raw.as_str()).is_none();
                    let unchanged = !intent.set.contains("priority")
                        && task.priority == cfg.priorities.default_priority();
                    (is_undeclared && unchanged).then_some(*old_legacy)
                });
                let legacy_priority = preserve_undeclared_legacy
                    .unwrap_or_else(|| priority_to_legacy_i64(&task.priority, &cfg.priorities));

                // ON CONFLICT DO UPDATE avoids INSERT OR REPLACE's implicit DELETE, which would cascade-delete undeclared task_fields.
                tx.execute(
                    "INSERT INTO tasks
                     (project_id, uid, key_prefix, key_num, title, state, created, updated, due,
                      priority, body, renumbered_from, possible_duplicate_of, seq)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                     ON CONFLICT(project_id, uid) DO UPDATE SET
                         key_prefix = excluded.key_prefix,
                         key_num = excluded.key_num,
                         title = excluded.title,
                         state = excluded.state,
                         created = excluded.created,
                         updated = excluded.updated,
                         due = excluded.due,
                         priority = excluded.priority,
                         body = excluded.body,
                         renumbered_from = excluded.renumbered_from,
                         possible_duplicate_of = excluded.possible_duplicate_of,
                         seq = excluded.seq",
                    params![
                        project_id,
                        uid_str,
                        task.key.prefix,
                        i64::from(task.key.number),
                        task.title,
                        task.state,
                        task.created.to_string(),
                        task.updated.to_string(),
                        task.due,
                        legacy_priority,
                        task.body,
                        task.renumbered_from.as_ref().map(TaskKey::to_string),
                        task.possible_duplicate_of.as_ref().map(TaskUid::as_str),
                        new_seq,
                    ],
                )
                .map_err(internal_err)?;

                if preserve_undeclared_legacy.is_none() {
                    if task.priority != priority_from_legacy_i64(legacy_priority) {
                        tx.execute(
                            "INSERT INTO task_priorities (project_id, uid, priority_name, legacy_priority)
                             VALUES (?1, ?2, ?3, ?4)
                             ON CONFLICT(project_id, uid) DO UPDATE SET
                                 priority_name = excluded.priority_name,
                                 legacy_priority = excluded.legacy_priority",
                            params![
                                project_id,
                                uid_str,
                                task.priority.as_str(),
                                legacy_priority,
                            ],
                        )
                        .map_err(internal_err)?;
                    } else {
                        tx.execute(
                            "DELETE FROM task_priorities WHERE project_id = ?1 AND uid = ?2",
                            params![project_id, uid_str],
                        )
                        .map_err(internal_err)?;
                    }
                }

                tx.execute(
                    "DELETE FROM task_tags WHERE project_id = ?1 AND uid = ?2",
                    params![project_id, uid_str],
                )
                .map_err(internal_err)?;
                for (i, tag) in task.tags.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO task_tags (project_id, uid, ord, tag) VALUES (?1, ?2, ?3, ?4)",
                        params![project_id, uid_str, i as i64, tag],
                    )
                    .map_err(internal_err)?;
                }

                tx.execute(
                    "DELETE FROM task_dependencies WHERE project_id = ?1 AND uid = ?2",
                    params![project_id, uid_str],
                )
                .map_err(internal_err)?;
                for (i, prerequisite) in task.depends_on.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO task_dependencies (project_id, uid, ord, prerequisite)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![project_id, uid_str, i as i64, prerequisite],
                    )
                    .map_err(internal_err)?;
                }

                match &task.parent {
                    Some(parent_uid) => {
                        tx.execute(
                            "INSERT INTO task_parents (project_id, uid, parent_uid)
                             VALUES (?1, ?2, ?3)
                             ON CONFLICT(project_id, uid) DO UPDATE SET
                                 parent_uid = excluded.parent_uid",
                            params![project_id, uid_str, parent_uid.as_str()],
                        )
                        .map_err(internal_err)?;
                    }
                    None => {
                        tx.execute(
                            "DELETE FROM task_parents WHERE project_id = ?1 AND uid = ?2",
                            params![project_id, uid_str],
                        )
                        .map_err(internal_err)?;
                    }
                }

                for def in &cfg.fields {
                    if !task.fields.contains_key(def.name.as_str()) {
                        tx.execute(
                            "DELETE FROM task_fields
                             WHERE project_id = ?1 AND uid = ?2 AND name = ?3",
                            params![project_id, uid_str, def.name],
                        )
                        .map_err(internal_err)?;
                    }
                }
                for (name, value) in &task.fields {
                    let (kind, encoded) = encode_field(value);
                    tx.execute(
                        "INSERT INTO task_fields (project_id, uid, name, kind, value)
                         VALUES (?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT(project_id, uid, name) DO UPDATE SET
                             kind = excluded.kind,
                             value = excluded.value",
                        params![project_id, uid_str, name, kind, encoded],
                    )
                    .map_err(internal_err)?;
                }

                tx.execute(
                    "DELETE FROM deleted WHERE project_id = ?1 AND uid = ?2",
                    params![project_id, uid_str],
                )
                .map_err(internal_err)?;

                let new_high_water = if task.key.prefix == cfg.prefix {
                    high_water.max(i64::from(task.key.number))
                } else {
                    high_water
                };
                tx.execute(
                    "UPDATE projects
                     SET change_seq = ?1, high_water = ?2, updated_at = ?3
                     WHERE id = ?4",
                    params![new_seq, new_high_water, now, project_id],
                )
                .map_err(internal_err)?;

                let stored_task = load_task_tx(&tx, &project_id, &task.uid, &cfg)?
                    .ok_or_else(|| StorageError::Internal("task missing after put".into()))?;
                tx.commit().map_err(internal_err)?;
                Ok((revision(&stored_task), written(new_seq)))
            })
            .await
        })
    }

    fn delete_task(
        &self,
        project_id: &str,
        uid: TaskUid,
        expected: Option<Revision>,
        command: Option<TaskUid>,
    ) -> BoxFuture<'_, Result<Written, StorageError>> {
        self.delete_task_with_key(project_id, uid, expected, None, false, false, command)
    }

    fn delete_task_with_key(
        &self,
        project_id: &str,
        uid: TaskUid,
        expected: Option<Revision>,
        expected_key: Option<TaskKey>,
        strict_revision: bool,
        parent_aware: bool,
        _command: Option<TaskUid>,
    ) -> BoxFuture<'_, Result<Written, StorageError>> {
        let project_id = project_id.to_string();
        let retention_secs = self.inner.tombstone_retention_secs;
        Box::pin(async move {
            self.with_writer(move |conn| {
                let now = jiff::Timestamp::now();
                let now_str = now.to_string();
                let now_secs = now.as_second();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(internal_err)?;
                let (config_toml, change_seq): (String, i64) = tx
                    .query_row(
                        "SELECT config_toml, change_seq FROM projects WHERE id = ?1",
                        params![project_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(internal_err)?
                    .ok_or_else(|| StorageError::ProjectNotFound(project_id.clone()))?;
                let cfg = parse_stored_config(&project_id, &config_toml)?;
                let current = load_task_tx(&tx, &project_id, &uid, &cfg)?
                    .ok_or_else(|| StorageError::NotFound(uid.as_str().to_string()))?;
                if let Some(want_key) = expected_key
                    && current.key != want_key
                {
                    return Err(StorageError::Conflict(format!(
                        "task is stored as {}, not {want_key} (it may come from another move)",
                        current.key
                    )));
                }
                if let Some(want) = expected
                    && !matches_client_revision(
                        &current,
                        &want,
                        &cfg.priorities,
                        strict_revision,
                        parent_aware,
                    )
                {
                    return Err(StorageError::RevisionMismatch);
                }
                let children = sqlite_direct_children(&tx, &project_id, &uid)?;
                if !children.is_empty() {
                    return Err(StorageError::Conflict(format!(
                        "cannot delete {}: it has sub-task(s): {} — remove or re-parent them first",
                        current.key,
                        children.join(", ")
                    )));
                }

                let uid_str = uid.as_str();
                tx.execute(
                    "DELETE FROM task_parents WHERE project_id = ?1 AND uid = ?2",
                    params![project_id, uid_str],
                )
                .map_err(internal_err)?;
                tx.execute(
                    "DELETE FROM task_priorities WHERE project_id = ?1 AND uid = ?2",
                    params![project_id, uid_str],
                )
                .map_err(internal_err)?;
                tx.execute(
                    "DELETE FROM tasks WHERE project_id = ?1 AND uid = ?2",
                    params![project_id, uid_str],
                )
                .map_err(internal_err)?;
                let new_seq = change_seq + 1;
                tx.execute(
                    "INSERT INTO deleted (project_id, uid, seq, deleted_at)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(project_id, uid) DO UPDATE SET
                         seq = excluded.seq,
                         deleted_at = excluded.deleted_at",
                    params![project_id, uid_str, new_seq, now_secs],
                )
                .map_err(internal_err)?;
                tx.execute(
                    "UPDATE projects SET change_seq = ?1, updated_at = ?2 WHERE id = ?3",
                    params![new_seq, now_str, project_id],
                )
                .map_err(internal_err)?;
                if retention_secs > 0 {
                    prune_tombstones_tx(&tx, &project_id, now_secs, retention_secs)?;
                }
                tx.commit().map_err(internal_err)?;
                Ok(written(new_seq))
            })
            .await
        })
    }

    fn scan(
        &self,
        project_id: &str,
        since: Option<&str>,
    ) -> BoxFuture<'_, Result<ScanResult, StorageError>> {
        let project_id = project_id.to_string();
        let since = since.map(str::to_string);
        Box::pin(async move {
            self.with_reader(move |conn| {
                let tx = conn.unchecked_transaction().map_err(internal_err)?;
                let (epoch, change_seq, prune_floor, config_toml): (String, i64, i64, String) = tx
                    .query_row(
                        "SELECT epoch, change_seq, prune_floor, config_toml
                         FROM projects
                         WHERE id = ?1",
                        params![project_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()
                    .map_err(internal_err)?
                    .ok_or_else(|| StorageError::ProjectNotFound(project_id.clone()))?;
                let cfg = parse_stored_config(&project_id, &config_toml)?;
                let cursor = format!("{epoch}:{change_seq}");
                let sub_task_projects = sqlite_sub_task_projects(&tx, &project_id)?;
                match parse_cursor(since.as_deref(), &epoch, prune_floor) {
                    Some(since_seq)
                        if since_seq >= 0
                            && since_seq >= prune_floor
                            && since_seq <= change_seq =>
                    {
                        let upserts = hydrate_tasks(&tx, &project_id, &cfg, Some(since_seq))?;
                        let deletes = query_deleted_uids(&tx, &project_id, since_seq)?;
                        Ok(ScanResult::Delta {
                            upserts,
                            deletes,
                            priorities: cfg.priorities,
                            cursor,
                            sub_tasks_incomplete: false,
                            sub_task_projects,
                        })
                    }
                    _ => {
                        let tasks = hydrate_tasks(&tx, &project_id, &cfg, None)?;
                        Ok(ScanResult::Snapshot {
                            complete: true,
                            tasks,
                            priorities: cfg.priorities,
                            cursor,
                            hidden_sub_task_uids: std::collections::BTreeSet::new(),
                            sub_tasks_incomplete: false,
                            sub_task_projects,
                        })
                    }
                }
            })
            .await
        })
    }

    fn unowned_task_uids(
        &self,
        project_id: &str,
    ) -> BoxFuture<'_, Result<Vec<TaskUid>, StorageError>> {
        let project_id = project_id.to_string();
        Box::pin(async move {
            self.with_reader(move |conn| {
                let tx = conn.unchecked_transaction().map_err(internal_err)?;
                let config_toml: String = tx
                    .query_row(
                        "SELECT config_toml FROM projects WHERE id = ?1",
                        params![project_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(internal_err)?
                    .ok_or_else(|| StorageError::ProjectNotFound(project_id.clone()))?;
                let cfg = parse_stored_config(&project_id, &config_toml)?;
                let has_optional_owner = cfg
                    .fields
                    .iter()
                    .any(|f| f.name == "owner" && f.ty == FieldType::Str && !f.required);
                if !has_optional_owner {
                    return Err(StorageError::UnsafeOwnership(
                        "project config must declare an optional string `owner` field".into(),
                    ));
                }
                let mut stmt = tx
                    .prepare(
                        "SELECT t.uid
                         FROM tasks t
                         WHERE t.project_id = ?1
                           AND NOT EXISTS (
                               SELECT 1 FROM task_fields f
                               WHERE f.project_id = t.project_id
                                 AND f.uid = t.uid
                                 AND f.name = 'owner'
                           )
                         ORDER BY t.uid",
                    )
                    .map_err(internal_err)?;
                let rows = stmt
                    .query_map(params![project_id], |r| r.get::<_, String>(0))
                    .map_err(internal_err)?;
                let mut out = Vec::new();
                for row in rows {
                    let raw = row.map_err(internal_err)?;
                    let uid = TaskUid::parse(&raw).ok_or_else(|| {
                        StorageError::Internal(format!("invalid uid stored in tasks table: {raw}"))
                    })?;
                    out.push(uid);
                }
                Ok(out)
            })
            .await
        })
    }
}

fn prune_tombstones_tx(
    tx: &Transaction<'_>,
    project_id: &str,
    now_secs: i64,
    retention_secs: u64,
) -> Result<u64, StorageError> {
    let retention = i64::try_from(retention_secs).unwrap_or(i64::MAX);
    let cutoff = now_secs.saturating_sub(retention);
    let max_pruned: Option<i64> = tx
        .query_row(
            "SELECT MAX(seq) FROM deleted WHERE project_id = ?1 AND deleted_at < ?2",
            params![project_id, cutoff],
            |r| r.get(0),
        )
        .map_err(internal_err)?;
    let deleted = tx
        .execute(
            "DELETE FROM deleted WHERE project_id = ?1 AND deleted_at < ?2",
            params![project_id, cutoff],
        )
        .map_err(internal_err)?;
    if let Some(seq) = max_pruned {
        tx.execute(
            "UPDATE projects SET prune_floor = MAX(prune_floor, ?1) WHERE id = ?2",
            params![seq, project_id],
        )
        .map_err(internal_err)?;
    }
    Ok(deleted as u64)
}

fn parse_stored_config(project_id: &str, config_toml: &str) -> Result<ProjectConfig, StorageError> {
    ProjectConfig::parse(config_toml).map_err(|e| {
        StorageError::Internal(format!(
            "invalid stored config for project `{project_id}`: {e}"
        ))
    })
}

fn parse_cursor(since: Option<&str>, epoch: &str, prune_floor: i64) -> Option<i64> {
    let raw = since?;
    if raw == "0" && prune_floor < 0 {
        return Some(0);
    }
    let (cursor_epoch, seq_str) = raw.split_once(':')?;
    if cursor_epoch != epoch {
        return None;
    }
    if seq_str.is_empty() || !seq_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    seq_str.parse::<i64>().ok()
}

fn load_task_tx(
    tx: &Transaction<'_>,
    project_id: &str,
    uid: &TaskUid,
    cfg: &ProjectConfig,
) -> Result<Option<Task>, StorageError> {
    Ok(load_task_with_undeclared_tx(tx, project_id, uid, cfg)?.map(|(t, _)| t))
}

fn load_task_with_undeclared_tx(
    tx: &Transaction<'_>,
    project_id: &str,
    uid: &TaskUid,
    cfg: &ProjectConfig,
) -> Result<Option<(Task, bool)>, StorageError> {
    let uid_str = uid.as_str();
    let row = tx
        .query_row(
            "SELECT t.uid, t.key_prefix, t.key_num, t.title, t.state, t.created, t.updated, t.due,
                    t.priority, t.body, t.renumbered_from, t.possible_duplicate_of,
                    tp.priority_name, tp.legacy_priority, tpr.parent_uid
             FROM tasks t
             LEFT JOIN task_priorities tp
               ON tp.project_id = t.project_id AND tp.uid = t.uid
             LEFT JOIN task_parents tpr
               ON tpr.project_id = t.project_id AND tpr.uid = t.uid
             WHERE t.project_id = ?1 AND t.uid = ?2",
            params![project_id, uid_str],
            read_raw_task_row,
        )
        .optional()
        .map_err(internal_err)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let raw = raw_stored_priority(
        row.priority,
        row.custom_priority_name
            .as_deref()
            .zip(row.custom_priority_legacy),
    );
    let priority_undeclared = cfg.priorities.resolve(raw.as_str()).is_none();

    let tags = {
        let mut stmt = tx
            .prepare(
                "SELECT tag FROM task_tags
                 WHERE project_id = ?1 AND uid = ?2
                 ORDER BY ord",
            )
            .map_err(internal_err)?;
        let rows = stmt
            .query_map(params![project_id, uid_str], |r| r.get::<_, String>(0))
            .map_err(internal_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(internal_err)?
    };
    let depends_on = {
        let mut stmt = tx
            .prepare(
                "SELECT prerequisite FROM task_dependencies
                 WHERE project_id = ?1 AND uid = ?2
                 ORDER BY ord",
            )
            .map_err(internal_err)?;
        let rows = stmt
            .query_map(params![project_id, uid_str], |r| r.get::<_, String>(0))
            .map_err(internal_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(internal_err)?
    };
    let raw_fields = {
        let mut stmt = tx
            .prepare(
                "SELECT name, value FROM task_fields
                 WHERE project_id = ?1 AND uid = ?2",
            )
            .map_err(internal_err)?;
        let rows = stmt
            .query_map(params![project_id, uid_str], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(internal_err)?;
        let mut map = HashMap::new();
        for item in rows {
            let (name, value) = item.map_err(internal_err)?;
            map.insert(name, value);
        }
        map
    };

    build_task(row, tags, depends_on, &raw_fields, cfg).map(|t| Some((t, priority_undeclared)))
}

fn hydrate_tasks(
    tx: &Transaction<'_>,
    project_id: &str,
    cfg: &ProjectConfig,
    since_seq: Option<i64>,
) -> Result<Vec<Task>, StorageError> {
    let raw_rows = match since_seq {
        None => {
            let mut stmt = tx
                .prepare(
                    "SELECT t.uid, t.key_prefix, t.key_num, t.title, t.state, t.created, t.updated,
                            t.due, t.priority, t.body, t.renumbered_from, t.possible_duplicate_of,
                            tp.priority_name, tp.legacy_priority, tpr.parent_uid
                     FROM tasks t
                     LEFT JOIN task_priorities tp
                       ON tp.project_id = t.project_id AND tp.uid = t.uid
                     LEFT JOIN task_parents tpr
                       ON tpr.project_id = t.project_id AND tpr.uid = t.uid
                     WHERE t.project_id = ?1
                     ORDER BY t.uid",
                )
                .map_err(internal_err)?;
            let rows = stmt
                .query_map(params![project_id], read_raw_task_row)
                .map_err(internal_err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(internal_err)?
        }
        Some(seq) => {
            let mut stmt = tx
                .prepare(
                    "SELECT t.uid, t.key_prefix, t.key_num, t.title, t.state, t.created, t.updated,
                            t.due, t.priority, t.body, t.renumbered_from, t.possible_duplicate_of,
                            tp.priority_name, tp.legacy_priority, tpr.parent_uid
                     FROM tasks t
                     LEFT JOIN task_priorities tp
                       ON tp.project_id = t.project_id AND tp.uid = t.uid
                     LEFT JOIN task_parents tpr
                       ON tpr.project_id = t.project_id AND tpr.uid = t.uid
                     WHERE t.project_id = ?1 AND t.seq > ?2
                     ORDER BY t.uid",
                )
                .map_err(internal_err)?;
            let rows = stmt
                .query_map(params![project_id, seq], read_raw_task_row)
                .map_err(internal_err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(internal_err)?
        }
    };
    if raw_rows.is_empty() {
        return Ok(Vec::new());
    }

    let mut tags_by_uid: HashMap<String, Vec<String>> = HashMap::new();
    match since_seq {
        None => {
            let mut stmt = tx
                .prepare(
                    "SELECT uid, tag FROM task_tags
                     WHERE project_id = ?1
                     ORDER BY uid, ord",
                )
                .map_err(internal_err)?;
            let rows = stmt
                .query_map(params![project_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(internal_err)?;
            for row in rows {
                let (uid, tag) = row.map_err(internal_err)?;
                tags_by_uid.entry(uid).or_default().push(tag);
            }
        }
        Some(seq) => {
            let mut stmt = tx
                .prepare(
                    "SELECT tt.uid, tt.tag
                     FROM task_tags tt
                     JOIN tasks t ON t.project_id = tt.project_id AND t.uid = tt.uid
                     WHERE t.project_id = ?1 AND t.seq > ?2
                     ORDER BY tt.uid, tt.ord",
                )
                .map_err(internal_err)?;
            let rows = stmt
                .query_map(params![project_id, seq], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(internal_err)?;
            for row in rows {
                let (uid, tag) = row.map_err(internal_err)?;
                tags_by_uid.entry(uid).or_default().push(tag);
            }
        }
    }

    let mut deps_by_uid: HashMap<String, Vec<String>> = HashMap::new();
    match since_seq {
        None => {
            let mut stmt = tx
                .prepare(
                    "SELECT uid, prerequisite FROM task_dependencies
                     WHERE project_id = ?1
                     ORDER BY uid, ord",
                )
                .map_err(internal_err)?;
            let rows = stmt
                .query_map(params![project_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(internal_err)?;
            for row in rows {
                let (uid, prereq) = row.map_err(internal_err)?;
                deps_by_uid.entry(uid).or_default().push(prereq);
            }
        }
        Some(seq) => {
            let mut stmt = tx
                .prepare(
                    "SELECT td.uid, td.prerequisite
                     FROM task_dependencies td
                     JOIN tasks t ON t.project_id = td.project_id AND t.uid = td.uid
                     WHERE t.project_id = ?1 AND t.seq > ?2
                     ORDER BY td.uid, td.ord",
                )
                .map_err(internal_err)?;
            let rows = stmt
                .query_map(params![project_id, seq], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(internal_err)?;
            for row in rows {
                let (uid, prereq) = row.map_err(internal_err)?;
                deps_by_uid.entry(uid).or_default().push(prereq);
            }
        }
    }

    let mut fields_by_uid: HashMap<String, HashMap<String, String>> = HashMap::new();
    match since_seq {
        None => {
            let mut stmt = tx
                .prepare(
                    "SELECT uid, name, value FROM task_fields
                     WHERE project_id = ?1",
                )
                .map_err(internal_err)?;
            let rows = stmt
                .query_map(params![project_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .map_err(internal_err)?;
            for row in rows {
                let (uid, name, value) = row.map_err(internal_err)?;
                fields_by_uid.entry(uid).or_default().insert(name, value);
            }
        }
        Some(seq) => {
            let mut stmt = tx
                .prepare(
                    "SELECT tf.uid, tf.name, tf.value
                     FROM task_fields tf
                     JOIN tasks t ON t.project_id = tf.project_id AND t.uid = tf.uid
                     WHERE t.project_id = ?1 AND t.seq > ?2",
                )
                .map_err(internal_err)?;
            let rows = stmt
                .query_map(params![project_id, seq], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .map_err(internal_err)?;
            for row in rows {
                let (uid, name, value) = row.map_err(internal_err)?;
                fields_by_uid.entry(uid).or_default().insert(name, value);
            }
        }
    }

    let mut out = Vec::with_capacity(raw_rows.len());
    for row in raw_rows {
        let tags = tags_by_uid.remove(&row.uid).unwrap_or_default();
        let deps = deps_by_uid.remove(&row.uid).unwrap_or_default();
        let raw_fields = fields_by_uid.remove(&row.uid).unwrap_or_default();
        out.push(build_task(row, tags, deps, &raw_fields, cfg)?);
    }
    Ok(out)
}

fn query_deleted_uids(
    tx: &Transaction<'_>,
    project_id: &str,
    since_seq: i64,
) -> Result<Vec<TaskUid>, StorageError> {
    let mut stmt = tx
        .prepare(
            "SELECT uid FROM deleted
             WHERE project_id = ?1 AND seq > ?2
             ORDER BY uid",
        )
        .map_err(internal_err)?;
    let rows = stmt
        .query_map(params![project_id, since_seq], |r| r.get::<_, String>(0))
        .map_err(internal_err)?;
    let mut out = Vec::new();
    for row in rows {
        let raw = row.map_err(internal_err)?;
        let uid = TaskUid::parse(&raw).ok_or_else(|| {
            StorageError::Internal(format!("invalid uid stored in deleted table: {raw}"))
        })?;
        out.push(uid);
    }
    Ok(out)
}

fn read_raw_task_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawTaskRow> {
    Ok(RawTaskRow {
        uid: r.get(0)?,
        key_prefix: r.get(1)?,
        key_num: r.get(2)?,
        title: r.get(3)?,
        state: r.get(4)?,
        created: r.get(5)?,
        updated: r.get(6)?,
        due: r.get(7)?,
        priority: r.get(8)?,
        body: r.get(9)?,
        renumbered_from: r.get(10)?,
        possible_duplicate_of: r.get(11)?,
        custom_priority_name: r.get(12)?,
        custom_priority_legacy: r.get(13)?,
        parent_uid: r.get(14)?,
    })
}

fn build_task(
    row: RawTaskRow,
    tags: Vec<String>,
    depends_on: Vec<String>,
    raw_fields: &HashMap<String, String>,
    cfg: &ProjectConfig,
) -> Result<Task, StorageError> {
    let uid = TaskUid::parse(&row.uid)
        .ok_or_else(|| StorageError::Internal(format!("invalid stored uid `{}`", row.uid)))?;
    let key_num = u32::try_from(row.key_num).map_err(|_| {
        StorageError::Internal(format!(
            "invalid stored key number `{}` for task `{}`",
            row.key_num, row.uid
        ))
    })?;
    let created = row.created.parse().map_err(|e| {
        StorageError::Internal(format!(
            "invalid stored `created` timestamp for task `{}`: {e}",
            row.uid
        ))
    })?;
    let updated = row.updated.parse().map_err(|e| {
        StorageError::Internal(format!(
            "invalid stored `updated` timestamp for task `{}`: {e}",
            row.uid
        ))
    })?;
    let renumbered_from = row
        .renumbered_from
        .as_deref()
        .map(|s| {
            TaskKey::parse(s).ok_or_else(|| {
                StorageError::Internal(format!(
                    "invalid stored `renumbered_from` key `{s}` for task `{}`",
                    row.uid
                ))
            })
        })
        .transpose()?;
    let possible_duplicate_of = row
        .possible_duplicate_of
        .as_deref()
        .map(|s| {
            TaskUid::parse(s).ok_or_else(|| {
                StorageError::Internal(format!(
                    "invalid stored `possible_duplicate_of` uid `{s}` for task `{}`",
                    row.uid
                ))
            })
        })
        .transpose()?;
    let parent = row
        .parent_uid
        .as_deref()
        .map(|s| {
            TaskUid::parse(s).ok_or_else(|| {
                StorageError::Internal(format!(
                    "invalid stored `parent_uid` `{s}` for task `{}`",
                    row.uid
                ))
            })
        })
        .transpose()?;
    let mut fields: BTreeMap<String, FieldValue> = BTreeMap::new();
    for def in &cfg.fields {
        if let Some(value) = raw_fields.get(def.name.as_str()) {
            fields.insert(def.name.clone(), coerce_stored_field(&def.ty, value));
        }
    }
    Ok(Task {
        uid,
        key: TaskKey::new(row.key_prefix, key_num),
        title: row.title,
        state: row.state,
        created,
        updated,
        due: row.due,
        priority: resolve_stored_priority(
            row.priority,
            row.custom_priority_name
                .as_deref()
                .zip(row.custom_priority_legacy),
            &cfg.priorities,
        ),
        tags,
        renumbered_from,
        possible_duplicate_of,
        depends_on,
        parent,
        fields,
        body: row.body,
    })
}

fn sqlite_validate_parent_link(
    tx: &Transaction<'_>,
    child_uid: &TaskUid,
    child_key: &TaskKey,
    parent_uid: &TaskUid,
) -> Result<(), StorageError> {
    if child_uid == parent_uid {
        return Err(StorageError::Conflict(format!(
            "{child_key} cannot be its own parent"
        )));
    }
    let exists: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM tasks WHERE uid = ?1 LIMIT 1",
            params![parent_uid.as_str()],
            |r| r.get(0),
        )
        .optional()
        .map_err(internal_err)?;
    if exists.is_none() {
        return Err(StorageError::Conflict(format!(
            "parent task {} does not exist",
            parent_uid.as_str()
        )));
    }
    let mut parent_map: HashMap<String, String> = HashMap::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT tp.uid, tp.parent_uid
                 FROM task_parents tp
                 JOIN tasks t ON t.project_id = tp.project_id AND t.uid = tp.uid",
            )
            .map_err(internal_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(internal_err)?;
        for row in rows {
            let (u, p) = row.map_err(internal_err)?;
            parent_map.insert(u, p);
        }
    }
    let mut visited = std::collections::HashSet::new();
    let mut cur = parent_uid.as_str().to_string();
    while visited.insert(cur.clone()) {
        if cur == child_uid.as_str() {
            return Err(StorageError::Conflict(format!(
                "setting parent of {child_key} would create a parent cycle"
            )));
        }
        let Some(next) = parent_map.get(&cur) else {
            break;
        };
        cur = next.clone();
    }
    Ok(())
}

fn sqlite_open_descendants(
    tx: &Transaction<'_>,
    root_project: &str,
    root_uid: &TaskUid,
) -> Result<Vec<(String, String)>, StorageError> {
    let has_child: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM task_parents WHERE parent_uid = ?1 LIMIT 1",
            params![root_uid.as_str()],
            |r| r.get(0),
        )
        .optional()
        .map_err(internal_err)?;
    if has_child.is_none() {
        return Ok(Vec::new());
    }
    let mut children_by_parent: HashMap<String, Vec<(String, String, String, String)>> =
        HashMap::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT tp.parent_uid, tp.project_id, t.uid, t.key_prefix, t.key_num, t.state
                 FROM task_parents tp
                 JOIN tasks t ON t.project_id = tp.project_id AND t.uid = tp.uid",
            )
            .map_err(internal_err)?;
        let rows = stmt
            .query_map([], |r| {
                let parent_uid: String = r.get(0)?;
                let proj: String = r.get(1)?;
                let uid: String = r.get(2)?;
                let prefix: String = r.get(3)?;
                let num: i64 = r.get(4)?;
                let state: String = r.get(5)?;
                Ok((parent_uid, proj, uid, format!("{prefix}-{num}"), state))
            })
            .map_err(internal_err)?;
        for row in rows {
            let (parent_uid, proj, uid, key, state) = row.map_err(internal_err)?;
            children_by_parent
                .entry(parent_uid)
                .or_default()
                .push((proj, uid, key, state));
        }
    }
    if !children_by_parent.contains_key(root_uid.as_str()) {
        return Ok(Vec::new());
    }
    let mut descendants: Vec<(String, String, String)> = Vec::new();
    let mut descendant_projects: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    let mut visited = std::collections::HashSet::new();
    visited.insert(root_uid.as_str().to_string());
    let mut stack = vec![root_uid.as_str().to_string()];
    while let Some(cur) = stack.pop() {
        if let Some(children) = children_by_parent.get(&cur) {
            for (proj, uid, key, state) in children {
                if !visited.insert(uid.clone()) {
                    continue;
                }
                descendant_projects.insert(proj.clone());
                descendants.push((proj.clone(), key.clone(), state.clone()));
                stack.push(uid.clone());
            }
        }
    }
    let mut terminals: HashMap<String, Vec<String>> = HashMap::new();
    for id in &descendant_projects {
        if let Some(toml_src) = tx
            .query_row(
                "SELECT config_toml FROM projects WHERE id = ?1",
                params![id],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(internal_err)?
        {
            let cfg = parse_stored_config(id, &toml_src)?;
            terminals.insert(id.clone(), cfg.workflow.terminal);
        }
    }
    let mut open = Vec::new();
    for (proj, key, state) in descendants {
        let is_terminal = terminals
            .get(&proj)
            .is_some_and(|t| t.iter().any(|s| s == &state));
        if !is_terminal {
            let label = if proj == root_project {
                key
            } else {
                format!("{proj}/{key}")
            };
            open.push((label, state));
        }
    }
    open.sort();
    Ok(open)
}

fn format_sqlite_open_sub_tasks(
    key: &TaskKey,
    to_state: &str,
    open: &[(String, String)],
) -> String {
    let listed: Vec<String> = open
        .iter()
        .take(10)
        .map(|(k, s)| format!("{k} ({s})"))
        .collect();
    let suffix = if open.len() > 10 {
        format!(", and {} more", open.len() - 10)
    } else {
        String::new()
    };
    let force_cmd = if to_state == "done" {
        format!("cadet done {key} --force")
    } else if to_state
        .chars()
        .any(|c| c.is_whitespace() || c == '"' || c == '\'')
    {
        format!("cadet mv {key} {to_state:?} --force")
    } else {
        format!("cadet mv {key} {to_state} --force")
    };
    format!(
        "cannot close {key}: {} open sub-task(s): {}{suffix} — run `{force_cmd}` to close anyway",
        open.len(),
        listed.join(", ")
    )
}

fn sqlite_direct_children(
    tx: &Transaction<'_>,
    parent_project: &str,
    parent_uid: &TaskUid,
) -> Result<Vec<String>, StorageError> {
    let mut stmt = tx
        .prepare(
            "SELECT tp.project_id, t.key_prefix, t.key_num
             FROM task_parents tp
             JOIN tasks t ON t.project_id = tp.project_id AND t.uid = tp.uid
             WHERE tp.parent_uid = ?1
             ORDER BY tp.project_id, t.key_num",
        )
        .map_err(internal_err)?;
    let rows = stmt
        .query_map(params![parent_uid.as_str()], |r| {
            let proj: String = r.get(0)?;
            let prefix: String = r.get(1)?;
            let num: i64 = r.get(2)?;
            Ok(if proj == parent_project {
                format!("{prefix}-{num}")
            } else {
                format!("{proj}/{prefix}-{num}")
            })
        })
        .map_err(internal_err)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(internal_err)
}

fn sqlite_sub_task_projects(
    tx: &Transaction<'_>,
    project_id: &str,
) -> Result<Vec<String>, StorageError> {
    let mut links: Vec<(String, String, String)> = Vec::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT tp.project_id, tp.uid, tp.parent_uid
                 FROM task_parents tp
                 JOIN tasks t ON t.project_id = tp.project_id AND t.uid = tp.uid",
            )
            .map_err(internal_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(internal_err)?;
        for row in rows {
            links.push(row.map_err(internal_err)?);
        }
    }
    if links.is_empty() {
        return Ok(Vec::new());
    }
    let mut own_uids = std::collections::HashSet::new();
    {
        let mut stmt = tx
            .prepare("SELECT uid FROM tasks WHERE project_id = ?1")
            .map_err(internal_err)?;
        let rows = stmt
            .query_map(params![project_id], |r| r.get::<_, String>(0))
            .map_err(internal_err)?;
        for row in rows {
            own_uids.insert(row.map_err(internal_err)?);
        }
    }
    let mut children_by_parent: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
    for (proj, uid, parent_uid) in &links {
        children_by_parent
            .entry(parent_uid.as_str())
            .or_default()
            .push((proj.as_str(), uid.as_str()));
    }
    let mut visited: std::collections::HashSet<&str> =
        own_uids.iter().map(String::as_str).collect();
    let mut queue: std::collections::VecDeque<&str> = own_uids.iter().map(String::as_str).collect();
    let mut out = std::collections::BTreeSet::new();
    while let Some(cur) = queue.pop_front() {
        if let Some(children) = children_by_parent.get(cur) {
            for &(proj, cuid) in children {
                if proj != project_id {
                    out.insert(proj.to_string());
                }
                if visited.insert(cuid) {
                    queue.push_back(cuid);
                }
            }
        }
    }
    Ok(out.into_iter().collect())
}

fn rotate_project_epochs(conn: &mut Connection) -> Result<(), StorageError> {
    let has_projects: Option<i64> = conn
        .query_row("SELECT 1 FROM projects LIMIT 1", [], |r| r.get(0))
        .optional()
        .map_err(internal_err)?;
    if has_projects.is_none() {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(internal_err)?;
    let projects: Vec<(String, String)> = {
        let mut stmt = tx
            .prepare("SELECT id, epoch FROM projects ORDER BY id")
            .map_err(internal_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(internal_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(internal_err)?
    };
    for (id, old_epoch) in projects {
        let mut epoch = ulid::Ulid::generate().to_string();
        while epoch == old_epoch {
            epoch = ulid::Ulid::generate().to_string();
        }
        tx.execute(
            "UPDATE projects SET epoch = ?1 WHERE id = ?2",
            params![epoch, id],
        )
        .map_err(internal_err)?;
    }
    tx.commit().map_err(internal_err)?;
    Ok(())
}

fn internal_err<E: std::fmt::Display>(err: E) -> StorageError {
    StorageError::Internal(err.to_string())
}
