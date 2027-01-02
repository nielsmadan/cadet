pub mod schema;
mod stream;

pub use stream::{
    ProjectProjection, SourceStream, StreamCommit, StreamCommitOutcome, StreamRecord,
};

use cadet_core::{
    Cursor, FieldValue, IndexEntry, IndexView, Priorities, Priority, ProjectConfig, Revision,
    SourceCapabilities, Task, TaskKey, TaskUid,
    fieldcodec::{decode_field, encode_field},
    priority_from_legacy_i64, priority_to_legacy_i64, resolve_stored_priority,
};
use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior, params,
};
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const READ_ONLY_PROBE_BUSY_TIMEOUT: Duration = Duration::from_millis(50);
const WAL_BUSY_SLICE: Duration = Duration::from_millis(250);
const WAL_RETRY_INITIAL_BACKOFF: Duration = Duration::from_millis(2);
const WAL_RETRY_MAX_BACKOFF: Duration = Duration::from_millis(25);

const TASK_COLUMN_MIGRATIONS: &[(&str, &str)] = &[
    ("body", "TEXT NOT NULL DEFAULT ''"),
    ("created", "TEXT NOT NULL DEFAULT ''"),
    ("updated", "TEXT"),
    ("renumbered_from", "TEXT"),
    ("possible_duplicate_of", "TEXT"),
];

const SOURCE_LISTING_COLUMN_MIGRATIONS: &[(&str, &str)] = &[
    ("server_version", "TEXT"),
    ("provider", "TEXT NOT NULL DEFAULT 'cadet'"),
    ("account_id", "TEXT"),
    ("completeness", "TEXT NOT NULL DEFAULT 'complete'"),
    ("partial_reason", "TEXT"),
    ("checkpoint", "BLOB"),
    ("capabilities", "TEXT NOT NULL DEFAULT ''"),
];

const SOURCE_PROJECT_COLUMN_MIGRATIONS: &[(&str, &str)] = &[
    ("storage", "TEXT"),
    ("status", "TEXT NOT NULL DEFAULT 'listed'"),
    ("provider_id", "TEXT"),
    ("display_name", "TEXT"),
    ("capabilities", "TEXT NOT NULL DEFAULT ''"),
];

const MISSING_UPDATED_INDEX: &str =
    "CREATE INDEX IF NOT EXISTS tasks_missing_updated ON tasks(project) WHERE updated IS NULL";

#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("malformed cached data: {0}")]
    Malformed(String),
}

pub struct CachedTask {
    pub task: Task,
    pub updated_known: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CachedHierarchy {
    pub supported: bool,
    pub incomplete: bool,
    pub meta: cadet_core::ScanSubTaskMeta,
}

pub struct SnapshotCommit<'a> {
    pub clear_pending: bool,
    pub high_water: Option<u32>,
    pub entries: Option<&'a [IndexEntry]>,
    pub tasks: Option<&'a [Task]>,
    pub observed_tasks: Option<&'a std::collections::BTreeSet<TaskUid>>,
    pub reap_live_paths: Option<&'a std::collections::BTreeSet<String>>,
    pub config_toml: &'a str,
    pub cursor: Option<&'a Cursor>,
    pub hierarchy: Option<CachedHierarchy>,
}

pub struct DeltaCommit<'a> {
    pub deletes: &'a [TaskUid],
    pub settled_renumbers: &'a [String],
    pub high_water: Option<u32>,
    pub clear_pending_deletions: &'a [TaskUid],
    pub entries: &'a [IndexEntry],
    pub forget_tasks: &'a [TaskUid],
    pub upsert_tasks: &'a [Task],
    pub config_toml: &'a str,
    pub cursor: Option<&'a Cursor>,
    pub hierarchy: Option<CachedHierarchy>,
}

/// What a list view needs. Deliberately not a full `Task`: rendering a list
/// must never require the body or custom fields, so it never requires a file read.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskSummary {
    pub uid: String,
    pub key: TaskKey,
    pub title: String,
    pub state: String,
    pub updated: Option<String>,
    pub due: Option<String>,
    pub priority: Priority,
    pub tags: Vec<String>,
    pub depends_on: Vec<String>,
    pub parent: Option<TaskUid>,
    pub fields: BTreeMap<String, FieldValue>,
}

struct Source {
    location: String,
    store_id: Option<String>,
}

#[derive(PartialEq, Eq)]
enum SourceChange {
    None,
    Record,
    Replace,
}

fn source_change(recorded: Option<&Source>, current: &Source) -> SourceChange {
    let Some(recorded) = recorded else {
        return SourceChange::Record;
    };
    if recorded.location != current.location {
        return SourceChange::Replace;
    }
    match (&recorded.store_id, &current.store_id) {
        (Some(old), Some(new)) if old != new => SourceChange::Replace,
        (None, Some(_)) => SourceChange::Record,
        _ => SourceChange::None,
    }
}

pub struct SqliteIndex {
    conn: Connection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedProjectStatus {
    Listed,
    Unlisted,
    LostAccess,
    Deleted,
}

impl SavedProjectStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Listed => "listed",
            Self::Unlisted => "unlisted",
            Self::LostAccess => "lost_access",
            Self::Deleted => "deleted",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "listed" => Self::Listed,
            "unlisted" => Self::Unlisted,
            "lost_access" => Self::LostAccess,
            "deleted" => Self::Deleted,
            _ => Self::Unlisted,
        }
    }

    pub fn is_listed(&self) -> bool {
        *self == Self::Listed
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SavedListingCompleteness {
    Complete,
    Partial { reason: Option<String> },
}

impl SavedListingCompleteness {
    pub fn is_partial(&self) -> bool {
        matches!(self, Self::Partial { .. })
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Complete => None,
            Self::Partial { reason } => reason.as_deref(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedListing {
    pub synced_ms: i64,
    pub server_version: Option<String>,
    pub provider: String,
    pub account_id: Option<String>,
    pub completeness: SavedListingCompleteness,
    pub checkpoint: Option<Vec<u8>>,
    pub capabilities: SourceCapabilities,
    pub projects: Vec<SavedProject>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedProject {
    pub id: String,
    pub listed: bool,
    pub storage: Option<String>,
    pub status: SavedProjectStatus,
    pub provider_id: Option<String>,
    pub display_name: Option<String>,
    pub capabilities: SourceCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredProjectRecord {
    pub id: String,
    pub storage: Option<String>,
    pub status: SavedProjectStatus,
    pub provider_id: Option<String>,
    pub display_name: Option<String>,
    pub capabilities: SourceCapabilities,
}

pub struct DiscoveryRecord<'a> {
    pub source: &'a str,
    pub provider: &'a str,
    pub url: &'a str,
    pub account_id: Option<&'a str>,
    pub server_version: Option<&'a str>,
    pub capabilities: SourceCapabilities,
    pub completeness: SavedListingCompleteness,
    pub checkpoint: Option<&'a [u8]>,
    pub projects: &'a [DiscoveredProjectRecord],
    pub now_ms: i64,
}

fn priorities_from_toml(toml: &str) -> Priorities {
    ProjectConfig::parse(toml)
        .map(|cfg| cfg.priorities)
        .unwrap_or_default()
}

fn sort_by_due_priority_key<T>(
    items: &mut [T],
    priorities: &Priorities,
    fields: impl Fn(&T) -> (Option<&str>, &Priority, u32),
) {
    items.sort_by(|a, b| {
        let (a_due, a_prio, a_num) = fields(a);
        let (b_due, b_prio, b_num) = fields(b);
        a_due
            .is_none()
            .cmp(&b_due.is_none())
            .then_with(|| a_due.cmp(&b_due))
            .then_with(|| priorities.rank(a_prio).cmp(&priorities.rank(b_prio)))
            .then_with(|| a_num.cmp(&b_num))
    });
}

fn priorities_in(conn: &Connection, project: &str) -> Result<Priorities, IndexError> {
    let toml: Option<String> = conn
        .query_row(
            "SELECT config_toml FROM project_configs WHERE project = ?1",
            params![project],
            |r| r.get(0),
        )
        .optional()?;
    Ok(toml
        .as_deref()
        .map(priorities_from_toml)
        .unwrap_or_default())
}

fn begin_immediate(conn: &Connection) -> Result<Transaction<'_>, rusqlite::Error> {
    Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
}

fn table_columns(conn: &Connection, table: &str) -> rusqlite::Result<BTreeSet<String>> {
    let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
    rows.collect()
}

fn digest_invalidation_triggers()
-> impl Iterator<Item = (String, &'static str, &'static str, &'static str)> {
    ["entries", "tasks", "task_parents"]
        .into_iter()
        .flat_map(|table| {
            [
                ("insert", "NEW.project"),
                ("delete", "OLD.project"),
                ("update", "OLD.project, NEW.project"),
            ]
            .into_iter()
            .map(move |(event, projects)| {
                (
                    format!("invalidate_digest_{table}_{event}"),
                    table,
                    event,
                    projects,
                )
            })
        })
}

fn create_digest_invalidation_triggers(conn: &Connection) -> rusqlite::Result<()> {
    let prefix = Cursor::SNAPSHOT_DIGEST_PREFIX;
    let prefix_text = String::from_utf8_lossy(prefix);
    for (name, table, event, projects) in digest_invalidation_triggers() {
        conn.execute_batch(&format!(
            "CREATE TRIGGER IF NOT EXISTS {name} AFTER {event} ON {table}
             BEGIN DELETE FROM cursors
             WHERE project IN ({projects}) AND substr(cursor, 1, {}) = CAST('{prefix_text}' AS BLOB);
             END;",
            prefix.len()
        ))?;
    }
    Ok(())
}

fn schema_is_current(conn: &Connection) -> rusqlite::Result<bool> {
    let mut statement = conn.prepare("SELECT name FROM sqlite_schema")?;
    let names = statement.query_map([], |row| row.get::<_, String>(0))?;
    let names: BTreeSet<_> = names.collect::<Result<_, _>>()?;
    let mut objects = schema::DDL
        .lines()
        .chain(schema::UNIQUE_KEY_INDEX.lines())
        .chain([MISSING_UPDATED_INDEX])
        .filter(|line| line.starts_with("CREATE "))
        .filter_map(|line| line.split_once(" IF NOT EXISTS "))
        .filter_map(|(_, definition)| definition.split([' ', '(']).next());
    if names.contains("tasks_by_key")
        || !objects.all(|name| names.contains(name))
        || !digest_invalidation_triggers().all(|(name, _, _, _)| names.contains(&name))
    {
        return Ok(false);
    }
    let columns = table_columns(conn, "tasks")?;
    let listing_columns = table_columns(conn, "source_listings")?;
    let project_columns = table_columns(conn, "source_projects")?;
    Ok(TASK_COLUMN_MIGRATIONS
        .iter()
        .all(|(name, _)| columns.contains(*name))
        && SOURCE_LISTING_COLUMN_MIGRATIONS
            .iter()
            .all(|(name, _)| listing_columns.contains(*name))
        && SOURCE_PROJECT_COLUMN_MIGRATIONS
            .iter()
            .all(|(name, _)| project_columns.contains(*name)))
}

fn is_sqlite_busy(error: &rusqlite::Error) -> bool {
    error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
}

fn wal_retry_jitter(attempt: u32) -> Duration {
    let mut hasher = DefaultHasher::new();
    std::process::id().hash(&mut hasher);
    std::thread::current().id().hash(&mut hasher);
    attempt.hash(&mut hasher);
    Duration::from_millis(hasher.finish() % 11)
}

// Concurrent WAL switches on a new file can return SQLITE_BUSY without waiting on busy_timeout.
pub fn enable_wal(conn: &Connection, timeout: Duration) -> rusqlite::Result<()> {
    let deadline = Instant::now() + timeout;
    conn.busy_timeout(Duration::ZERO)?;
    if let Ok(mode) = conn.query_row("PRAGMA journal_mode;", [], |row| row.get::<_, String>(0))
        && mode.eq_ignore_ascii_case("wal")
    {
        return conn.busy_timeout(timeout);
    }
    let mut backoff = WAL_RETRY_INITIAL_BACKOFF;
    let mut attempt = 0u32;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        conn.busy_timeout(remaining.min(WAL_BUSY_SLICE))?;
        match conn.query_row("PRAGMA journal_mode = WAL;", [], |row| {
            row.get::<_, String>(0)
        }) {
            Ok(_) => return conn.busy_timeout(timeout),
            Err(error) if is_sqlite_busy(&error) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining < Duration::from_millis(1) {
                    let _ = conn.busy_timeout(timeout);
                    return Err(error);
                }
                let sleep_for = (backoff + wal_retry_jitter(attempt)).min(remaining);
                std::thread::sleep(sleep_for);
                backoff = (backoff * 2).min(WAL_RETRY_MAX_BACKOFF);
                attempt = attempt.saturating_add(1);
            }
            Err(error) => {
                let _ = conn.busy_timeout(timeout);
                return Err(error);
            }
        }
    }
}

// The batch drops the old non-unique index before creating the unique one,
// so a failed attempt rolls back and leaves the old index in place.
fn create_unique_key_index(conn: &mut Connection) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(schema::UNIQUE_KEY_INDEX)?;
    tx.commit()
}

impl SqliteIndex {
    pub fn open(path: &std::path::Path) -> Result<Self, IndexError> {
        Self::from_connection(Connection::open(path)?, true)
    }

    pub fn open_read_only_if_current(path: &std::path::Path) -> Result<Option<Self>, IndexError> {
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = match Connection::open_with_flags(path, flags) {
            Ok(conn) => conn,
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == rusqlite::ErrorCode::CannotOpen =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        };
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )?;
        conn.busy_timeout(READ_ONLY_PROBE_BUSY_TIMEOUT)?;
        let mode: String = match conn.query_row("PRAGMA journal_mode;", [], |row| row.get(0)) {
            Ok(mode) => mode,
            Err(err) if is_sqlite_busy(&err) => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        if !mode.eq_ignore_ascii_case("wal") {
            return Ok(None);
        }
        let current = match schema_is_current(&conn) {
            Ok(current) => current,
            Err(err) if is_sqlite_busy(&err) => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        if !current {
            return Ok(None);
        }
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.execute_batch("PRAGMA query_only = ON;")?;
        Ok(Some(Self { conn }))
    }

    pub fn open_in_memory() -> Result<Self, IndexError> {
        Self::from_connection(Connection::open_in_memory()?, false)
    }

    fn from_connection(mut conn: Connection, file_backed: bool) -> Result<Self, IndexError> {
        conn.busy_timeout(BUSY_TIMEOUT)?;
        if file_backed {
            enable_wal(&conn, BUSY_TIMEOUT)?;
            if schema_is_current(&conn)? {
                return Ok(Self { conn });
            }
        }
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let had_dependency_table: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'task_dependencies')",
            [],
            |row| row.get(0),
        )?;
        let had_priorities_table: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'task_priorities')",
            [],
            |row| row.get(0),
        )?;
        let had_parents_table: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'task_parents')",
            [],
            |row| row.get(0),
        )?;
        let had_tasks_table: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'tasks')",
            [],
            |row| row.get(0),
        )?;
        let had_source_listings: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'source_listings')",
            [],
            |row| row.get(0),
        )?;
        let had_source_projects: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'source_projects')",
            [],
            |row| row.get(0),
        )?;
        let existing_task_cols = table_columns(&tx, "tasks")?;
        let existing_listing_cols = table_columns(&tx, "source_listings")?;
        let existing_project_cols = table_columns(&tx, "source_projects")?;
        tx.execute_batch(schema::DDL)?;
        create_digest_invalidation_triggers(&tx)?;
        if !had_dependency_table || !had_priorities_table || !had_parents_table {
            tx.execute("DELETE FROM cursors", [])?;
        }
        if had_tasks_table {
            let mut migrated = false;
            for &(col, spec) in TASK_COLUMN_MIGRATIONS {
                if !existing_task_cols.contains(col) {
                    tx.execute(&format!("ALTER TABLE tasks ADD COLUMN {col} {spec}"), [])?;
                    migrated = true;
                }
            }
            if migrated {
                tx.execute("DELETE FROM tasks", [])?;
                tx.execute("DELETE FROM task_priorities", [])?;
                tx.execute("DELETE FROM task_tags", [])?;
                tx.execute("DELETE FROM task_fields", [])?;
                tx.execute("DELETE FROM task_dependencies", [])?;
                tx.execute("DELETE FROM task_parents", [])?;
                tx.execute("DELETE FROM cursors", [])?;
            }
        }
        if had_source_listings {
            let mut migrated_listings = false;
            for &(col, spec) in SOURCE_LISTING_COLUMN_MIGRATIONS {
                if !existing_listing_cols.contains(col) {
                    tx.execute(
                        &format!("ALTER TABLE source_listings ADD COLUMN {col} {spec}"),
                        [],
                    )?;
                    migrated_listings = true;
                }
            }
            if migrated_listings && !existing_listing_cols.contains("capabilities") {
                let full_token = SourceCapabilities::full().encode_token();
                tx.execute(
                    "UPDATE source_listings SET capabilities = ?1 WHERE capabilities = '' AND provider = 'cadet'",
                    params![full_token],
                )?;
            }
        }
        if had_source_projects {
            let mut migrated_projects = false;
            for &(col, spec) in SOURCE_PROJECT_COLUMN_MIGRATIONS {
                if !existing_project_cols.contains(col) {
                    tx.execute(
                        &format!("ALTER TABLE source_projects ADD COLUMN {col} {spec}"),
                        [],
                    )?;
                    migrated_projects = true;
                }
            }
            if migrated_projects {
                if !existing_project_cols.contains("status") {
                    tx.execute(
                        "UPDATE source_projects SET status = CASE WHEN listed = 1 THEN 'listed' ELSE 'unlisted' END",
                        [],
                    )?;
                }
                if !existing_project_cols.contains("capabilities") {
                    let full_token = SourceCapabilities::full().encode_token();
                    tx.execute(
                        "UPDATE source_projects
                            SET capabilities = CASE
                                WHEN EXISTS (
                                    SELECT 1 FROM source_listings l
                                     WHERE l.source = source_projects.source AND l.provider = 'cadet'
                                ) THEN ?1
                                ELSE ''
                            END
                          WHERE capabilities = ''",
                        params![full_token],
                    )?;
                }
            }
        }
        tx.execute(MISSING_UPDATED_INDEX, [])?;
        tx.commit()?;
        if let Err(error) = create_unique_key_index(&mut conn) {
            // A cache built before the constraint existed may already hold
            // the duplicate keys the constraint exists to prevent. `tasks` is
            // disposable display data, refilled by the next reconcile — empty
            // it and retry rather than refusing to open the index at all.
            if error.sqlite_error_code() != Some(ErrorCode::ConstraintViolation) {
                return Err(error.into());
            }
            conn.execute_batch("DELETE FROM tasks; DELETE FROM task_priorities;")?;
            create_unique_key_index(&mut conn)?;
        }
        Ok(Self { conn })
    }

    pub fn entry_path(&self, project: &str, uid: &TaskUid) -> Result<Option<String>, IndexError> {
        match self.conn.query_row(
            "SELECT path FROM entries WHERE project = ?1 AND uid = ?2",
            params![project, uid.as_str()],
            |r| r.get::<_, String>(0),
        ) {
            Ok(path) => Ok(Some(path)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn view(&self, project: &str) -> Result<IndexView, IndexError> {
        let mut v = IndexView::default();

        let mut st = self
            .conn
            .prepare("SELECT uid, path, revision, first_seen_ms FROM entries WHERE project = ?1")?;
        let rows = st.query_map(params![project], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let (uid, path, rev, seen) = row?;
            if let Some(uid) = TaskUid::parse(&uid) {
                v.entries.push(IndexEntry {
                    uid,
                    path,
                    revision: Revision::from_raw(rev),
                    first_seen_ms: seen,
                });
            }
        }

        let mut st = self
            .conn
            .prepare("SELECT path, revision, since_ms FROM pending WHERE project = ?1")?;
        let rows = st.query_map(params![project], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (path, rev, since) = row?;
            v.pending.insert(path, (Revision::from_raw(rev), since));
        }

        let mut st = self
            .conn
            .prepare("SELECT uid, since_ms FROM pending_deletions WHERE project = ?1")?;
        let rows = st.query_map(params![project], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (uid, since) = row?;
            if let Some(uid) = TaskUid::parse(&uid) {
                v.pending_deletions.insert(uid, since);
            }
        }

        Ok(v)
    }

    /// Replaces the project's entries wholesale — the index is disposable and
    /// always rebuilt from a complete snapshot.
    pub fn apply(&self, project: &str, entries: &[IndexEntry]) -> Result<(), IndexError> {
        let tx = begin_immediate(&self.conn)?;
        tx.execute("DELETE FROM entries WHERE project = ?1", params![project])?;
        for e in entries {
            Self::upsert_entry_row(&tx, project, e)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Merges `entries` into the project's index without touching any other
    /// uid's row — the delta counterpart to `apply`, which replaces the whole
    /// project. A delta describes a change, not the store: handing it to
    /// `apply` would wipe every uid this call doesn't mention, including
    /// ones from a delta batch too small to say anything about them (an
    /// empty batch would wipe the table outright).
    pub fn apply_upsert(&self, project: &str, entries: &[IndexEntry]) -> Result<(), IndexError> {
        let tx = begin_immediate(&self.conn)?;
        for e in entries {
            Self::upsert_entry_row(&tx, project, e)?;
        }
        tx.commit()?;
        Ok(())
    }

    fn upsert_entry_row(
        conn: &Connection,
        project: &str,
        e: &IndexEntry,
    ) -> Result<(), IndexError> {
        conn.execute(
            "INSERT OR REPLACE INTO entries (project, uid, path, revision, first_seen_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                project,
                e.uid.as_str(),
                e.path,
                e.revision.as_str(),
                e.first_seen_ms
            ],
        )?;
        Ok(())
    }

    /// Records a note as pending adoption. Unlike a plain upsert, `since_ms`
    /// is preserved across repeated calls with the same `revision` — a
    /// reconcile run every time `cadet ls` is called must not restart the
    /// grace-period countdown on every poll, or a note that changes hands
    /// less often than the polling interval never finishes adopting. A
    /// genuinely changed revision still resets the clock: that's the
    /// "changed content restarts the grace period" rule (§5), preserved by
    /// the `WHERE` clause only firing when the revision actually differs.
    pub fn mark_pending(
        &self,
        project: &str,
        path: &str,
        rev: &Revision,
        since_ms: i64,
    ) -> Result<(), IndexError> {
        self.conn.execute(
            "INSERT INTO pending (project, path, revision, since_ms) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(project, path) DO UPDATE SET
                 revision = excluded.revision,
                 since_ms = excluded.since_ms
             WHERE pending.revision != excluded.revision",
            params![project, path, rev.as_str(), since_ms],
        )?;
        Ok(())
    }

    pub fn mark_pending_deletion(
        &self,
        project: &str,
        uid: &TaskUid,
        since_ms: i64,
    ) -> Result<(), IndexError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO pending_deletions (project, uid, since_ms) VALUES (?1, ?2, ?3)",
            params![project, uid.as_str(), since_ms],
        )?;
        Ok(())
    }

    /// Called whenever a uid is reclaimed by an `Update` or `Rename`. Without this,
    /// a task that vanishes, returns, then vanishes again is deleted with no grace
    /// period at all, because the original absence timestamp is still on record.
    pub fn clear_pending_deletion(&self, project: &str, uid: &TaskUid) -> Result<(), IndexError> {
        Self::clear_pending_deletion_in(&self.conn, project, uid)
    }

    fn clear_pending_deletion_in(
        conn: &Connection,
        project: &str,
        uid: &TaskUid,
    ) -> Result<(), IndexError> {
        conn.execute(
            "DELETE FROM pending_deletions WHERE project = ?1 AND uid = ?2",
            params![project, uid.as_str()],
        )?;
        Ok(())
    }

    /// Called whenever a path is claimed by an `Outcome::Adopt`. Without this,
    /// a path that is adopted, deleted, and later recreated inherits the stale
    /// `since_ms` from the first observation — paths, unlike uids, are reused
    /// — so the grace-period check is trivially satisfied and the newcomer is
    /// adopted immediately with no grace period at all, defeating the "never
    /// mutate on first observation" rule that exists to stop a rename delivered
    /// mid-sync from being written to.
    pub fn clear_pending(&self, project: &str, path: &str) -> Result<(), IndexError> {
        self.conn.execute(
            "DELETE FROM pending WHERE project = ?1 AND path = ?2",
            params![project, path],
        )?;
        Ok(())
    }

    /// Records a path whose key must be renumbered, so the write can wait out
    /// the §5 grace period. `since_ms` survives repeated calls with the same
    /// revision for the same reason `mark_pending` preserves its own: a
    /// reconcile runs on every command, and re-marking on each poll would
    /// mean the countdown never finishes.
    pub fn mark_pending_renumber(
        &self,
        project: &str,
        path: &str,
        rev: &Revision,
        since_ms: i64,
    ) -> Result<(), IndexError> {
        self.conn.execute(
            "INSERT INTO pending_renumbers (project, path, revision, since_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(project, path) DO UPDATE SET
                 revision = excluded.revision,
                 since_ms = excluded.since_ms
             WHERE pending_renumbers.revision != excluded.revision",
            params![project, path, rev.as_str(), since_ms],
        )?;
        Ok(())
    }

    pub fn shown_keys(
        &self,
        project: &str,
    ) -> Result<std::collections::BTreeMap<TaskUid, u32>, IndexError> {
        let mut st = self
            .conn
            .prepare("SELECT uid, key_num FROM shown_keys WHERE project = ?1")?;
        let rows = st.query_map(params![project], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        let mut out = std::collections::BTreeMap::new();
        for row in rows {
            let (uid, number) = row?;
            if let Some(uid) = TaskUid::parse(&uid) {
                out.insert(uid, number as u32);
            }
        }
        Ok(out)
    }

    pub fn set_shown_keys(
        &self,
        project: &str,
        keys: &std::collections::BTreeMap<TaskUid, u32>,
    ) -> Result<(), IndexError> {
        let tx = begin_immediate(&self.conn)?;
        tx.execute(
            "DELETE FROM shown_keys WHERE project = ?1",
            params![project],
        )?;
        for (uid, number) in keys {
            tx.execute(
                "INSERT INTO shown_keys (project, uid, key_num) VALUES (?1, ?2, ?3)",
                params![project, uid.as_str(), *number as i64],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn clear_pending_renumber(&self, project: &str, path: &str) -> Result<(), IndexError> {
        Self::clear_pending_renumber_in(&self.conn, project, path)
    }

    fn clear_pending_renumber_in(
        conn: &Connection,
        project: &str,
        path: &str,
    ) -> Result<(), IndexError> {
        conn.execute(
            "DELETE FROM pending_renumbers WHERE project = ?1 AND path = ?2",
            params![project, path],
        )?;
        Ok(())
    }

    /// path -> (revision when the collision was first seen, timestamp ms).
    pub fn pending_renumbers(
        &self,
        project: &str,
    ) -> Result<std::collections::BTreeMap<String, (Revision, i64)>, IndexError> {
        let mut st = self
            .conn
            .prepare("SELECT path, revision, since_ms FROM pending_renumbers WHERE project = ?1")?;
        let rows = st.query_map(params![project], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        let mut out = std::collections::BTreeMap::new();
        for row in rows {
            let (path, rev, since) = row?;
            out.insert(path, (Revision::from_raw(rev), since));
        }
        Ok(out)
    }

    /// Drops every grace-period row whose subject no longer exists — across
    /// all three tables, in one function, deliberately not three near-copies
    /// of one rule. Three near-copies is how "one half of a symmetric pair
    /// fixed, the other left" kept reproducing here; a reaper that covered
    /// `pending_deletions` alone left `pending` and `pending_renumbers` to
    /// grow without bound, and a stale row is worse than clutter — it reads
    /// as "already mid grace period", so the subject gets no grace period at
    /// all when it comes back.
    ///
    /// The two halves are keyed differently and cannot share a predicate.
    /// `pending_deletions` is keyed on uid and orphaned when `entries` no
    /// longer knows it. `pending` and `pending_renumbers` are keyed on path,
    /// and `pending` holds paths that by definition have no `entries` row yet
    /// (they are awaiting adoption), so only the scan's own live-path set can
    /// judge them. Pass `None` for `live_paths` when the scan was incomplete:
    /// absence is not evidence then, and reaping on it would wipe every
    pub fn earliest_pending_since_ms(&self, project: &str) -> Result<Option<i64>, IndexError> {
        let earliest = self.conn.query_row(
            "SELECT MIN(since_ms) FROM (
                SELECT since_ms FROM pending WHERE project = ?1
                UNION ALL
                SELECT since_ms FROM pending_deletions WHERE project = ?1
                UNION ALL
                SELECT since_ms FROM pending_renumbers WHERE project = ?1
            )",
            params![project],
            |row| row.get(0),
        )?;
        Ok(earliest)
    }

    /// adoption countdown in the project.
    pub fn reap_orphans(
        &self,
        project: &str,
        live_paths: Option<&std::collections::BTreeSet<String>>,
    ) -> Result<usize, IndexError> {
        let tx = begin_immediate(&self.conn)?;
        let reaped = Self::reap_orphans_in(&tx, project, live_paths)?;
        tx.commit()?;
        Ok(reaped)
    }

    fn reap_orphans_in(
        conn: &Connection,
        project: &str,
        live_paths: Option<&std::collections::BTreeSet<String>>,
    ) -> Result<usize, IndexError> {
        let mut reaped = conn.execute(
            "DELETE FROM pending_deletions
             WHERE project = ?1
               AND uid NOT IN (SELECT uid FROM entries WHERE project = ?1)",
            params![project],
        )?;
        let Some(live) = live_paths else {
            return Ok(reaped);
        };
        for table in ["pending", "pending_renumbers"] {
            let mut st = conn.prepare(&format!("SELECT path FROM {table} WHERE project = ?1"))?;
            let rows = st.query_map(params![project], |r| r.get::<_, String>(0))?;
            let mut orphans = Vec::new();
            for row in rows {
                let path = row?;
                if !live.contains(&path) {
                    orphans.push(path);
                }
            }
            for path in orphans {
                reaped += conn.execute(
                    &format!("DELETE FROM {table} WHERE project = ?1 AND path = ?2"),
                    params![project, path],
                )?;
            }
        }
        Ok(reaped)
    }

    pub fn high_water(&self, project: &str) -> Result<u32, IndexError> {
        Self::high_water_in(&self.conn, project)
    }

    fn high_water_in(conn: &Connection, project: &str) -> Result<u32, IndexError> {
        match conn.query_row(
            "SELECT value FROM high_water WHERE project = ?1",
            params![project],
            |r| r.get::<_, i64>(0),
        ) {
            Ok(v) => Ok(v as u32),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(0),
            Err(e) => Err(e.into()),
        }
    }

    /// Monotonic: keys are never reused, so this only ever increases (§5).
    pub fn bump_high_water(&self, project: &str, value: u32) -> Result<(), IndexError> {
        if self.high_water(project)? >= value {
            return Ok(());
        }
        Self::bump_high_water_in(&self.conn, project, value)
    }

    pub fn bump_high_water_with<E: From<IndexError>>(
        &self,
        project: &str,
        value: u32,
        persist: impl FnOnce(u32) -> Result<(), E>,
    ) -> Result<(), E> {
        let tx = begin_immediate(&self.conn).map_err(IndexError::from)?;
        let effective = Self::high_water_in(&tx, project)?.max(value);
        if effective > 0 {
            Self::bump_high_water_in(&tx, project, effective)?;
        }
        persist(effective)?;
        tx.commit().map_err(IndexError::from)?;
        Ok(())
    }

    pub fn reserve_high_water_with<E: From<IndexError>>(
        &self,
        project: &str,
        reserve: impl FnOnce(u32) -> Result<u32, E>,
    ) -> Result<u32, E> {
        let tx = begin_immediate(&self.conn).map_err(IndexError::from)?;
        let current = Self::high_water_in(&tx, project)?;
        let next = reserve(current)?;
        Self::bump_high_water_in(&tx, project, next)?;
        tx.commit().map_err(IndexError::from)?;
        Ok(next)
    }

    fn bump_high_water_in(conn: &Connection, project: &str, value: u32) -> Result<(), IndexError> {
        conn.execute(
            "INSERT INTO high_water (project, value) VALUES (?1, ?2)
             ON CONFLICT(project) DO UPDATE SET value = excluded.value
             WHERE high_water.value < excluded.value",
            params![project, value as i64],
        )?;
        Ok(())
    }

    pub fn source_matches(
        &self,
        project: &str,
        location: &str,
        store_id: Option<&str>,
    ) -> Result<bool, IndexError> {
        let current = Source {
            location: location.to_string(),
            store_id: store_id.map(str::to_string),
        };
        Ok(
            source_change(Self::source_in(&self.conn, project)?.as_ref(), &current)
                == SourceChange::None,
        )
    }

    pub fn bind_source(
        &self,
        project: &str,
        location: &str,
        store_id: Option<&str>,
    ) -> Result<(), IndexError> {
        let current = Source {
            location: location.to_string(),
            store_id: store_id.map(str::to_string),
        };
        if source_change(Self::source_in(&self.conn, project)?.as_ref(), &current)
            == SourceChange::None
        {
            return Ok(());
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        Self::bind_source_in(&tx, project, &current)?;
        tx.commit()?;
        Ok(())
    }

    fn bind_source_in(
        conn: &Connection,
        project: &str,
        current: &Source,
    ) -> Result<(), IndexError> {
        match source_change(Self::source_in(conn, project)?.as_ref(), current) {
            SourceChange::None => return Ok(()),
            SourceChange::Record => {}
            SourceChange::Replace => Self::clear_in(conn, project)?,
        }
        conn.execute(
            "INSERT OR REPLACE INTO sources (project, location, store_id) VALUES (?1, ?2, ?3)",
            params![project, current.location, current.store_id],
        )?;
        Ok(())
    }

    pub fn is_bound_to(&self, project: &str, location: &str) -> Result<bool, IndexError> {
        Ok(Self::source_in(&self.conn, project)?.is_some_and(|source| source.location == location))
    }

    // Reads made inside see one state of the index, whatever another process commits meanwhile.
    pub fn read_together<T, E: From<IndexError>>(
        &self,
        read: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)
            .map_err(IndexError::from)?;
        let value = read()?;
        tx.commit().map_err(IndexError::from)?;
        Ok(value)
    }

    fn source_in(conn: &Connection, project: &str) -> Result<Option<Source>, IndexError> {
        Ok(conn
            .query_row(
                "SELECT location, store_id FROM sources WHERE project = ?1",
                params![project],
                |r| {
                    Ok(Source {
                        location: r.get(0)?,
                        store_id: r.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn record_sync(&self, project: &str, now_ms: i64) -> Result<(), IndexError> {
        Self::record_sync_in(&self.conn, project, now_ms)
    }

    fn record_sync_in(conn: &Connection, project: &str, now_ms: i64) -> Result<(), IndexError> {
        conn.execute(
            "INSERT OR REPLACE INTO syncs (project, synced_ms) VALUES (?1, ?2)",
            params![project, now_ms],
        )?;
        Ok(())
    }

    pub fn last_sync(&self, project: &str) -> Result<Option<i64>, IndexError> {
        Ok(self
            .conn
            .query_row(
                "SELECT synced_ms FROM syncs WHERE project = ?1",
                params![project],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn record_listing(
        &self,
        source: &str,
        url: &str,
        projects: &[String],
        now_ms: i64,
    ) -> Result<(), IndexError> {
        let items: Vec<(&str, Option<&str>)> =
            projects.iter().map(|id| (id.as_str(), None)).collect();
        self.record_source_listing(source, url, None, &items, now_ms)
    }

    pub fn record_source_listing(
        &self,
        source: &str,
        url: &str,
        server_version: Option<&str>,
        projects: &[(&str, Option<&str>)],
        now_ms: i64,
    ) -> Result<(), IndexError> {
        let discovered: Vec<DiscoveredProjectRecord> = projects
            .iter()
            .map(|(id, storage)| DiscoveredProjectRecord {
                id: (*id).to_string(),
                storage: storage.map(str::to_string),
                status: SavedProjectStatus::Listed,
                provider_id: Some((*id).to_string()),
                display_name: None,
                capabilities: SourceCapabilities::full(),
            })
            .collect();
        self.record_discovery(DiscoveryRecord {
            source,
            provider: "cadet",
            url,
            account_id: None,
            server_version,
            capabilities: SourceCapabilities::full(),
            completeness: SavedListingCompleteness::Complete,
            checkpoint: None,
            projects: &discovered,
            now_ms,
        })
    }

    pub fn record_discovery(&self, record: DiscoveryRecord<'_>) -> Result<(), IndexError> {
        let tx = begin_immediate(&self.conn)?;
        let source = record.source;
        if !Self::record_discovery_in(&tx, record)? {
            Self::forget_stream_in(&tx, source)?;
        }
        tx.commit()?;
        Ok(())
    }

    // Returns whether the listing on record came from the same provider, address and account.
    fn record_discovery_in(
        tx: &Connection,
        record: DiscoveryRecord<'_>,
    ) -> Result<bool, IndexError> {
        struct ExistingListing {
            provider: String,
            url: String,
            account_id: Option<String>,
            synced_ms: i64,
            server_version: Option<String>,
            checkpoint: Option<Vec<u8>>,
        }
        let existing: Option<ExistingListing> = tx
            .query_row(
                "SELECT provider, url, account_id, synced_ms, server_version, checkpoint FROM source_listings WHERE source = ?1",
                params![record.source],
                |r| {
                    Ok(ExistingListing {
                        provider: r.get(0)?,
                        url: r.get(1)?,
                        account_id: r.get(2)?,
                        synced_ms: r.get(3)?,
                        server_version: r.get(4)?,
                        checkpoint: r.get(5)?,
                    })
                },
            )
            .optional()?;
        let same_binding = existing.as_ref().is_some_and(|prev| {
            prev.provider == record.provider
                && prev.url == record.url
                && prev.account_id.as_deref() == record.account_id
        });
        let is_complete = matches!(record.completeness, SavedListingCompleteness::Complete);
        if !same_binding {
            tx.execute(
                "DELETE FROM source_projects WHERE source = ?1",
                params![record.source],
            )?;
            tx.execute(
                "DELETE FROM syncs WHERE substr(project, 1, length(?1)) = ?1",
                params![format!("{}/", record.source)],
            )?;
        } else if is_complete {
            tx.execute(
                "UPDATE source_projects
                    SET capabilities = 'v1:none'
                  WHERE source = ?1 AND capabilities = ''",
                params![record.source],
            )?;
            tx.execute(
                "UPDATE source_projects SET listed = 0, status = 'unlisted' WHERE source = ?1 AND status = 'listed'",
                params![record.source],
            )?;
        }
        for project in record.projects {
            let caps = project.capabilities.encode_token();
            let authoritative_metadata = is_complete && project.status.is_listed();
            let sql = if authoritative_metadata {
                "INSERT INTO source_projects
                 (source, project, listed, storage, status, provider_id, display_name, capabilities)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(source, project) DO UPDATE SET
                   listed = excluded.listed,
                   storage = excluded.storage,
                   status = excluded.status,
                   provider_id = excluded.provider_id,
                   display_name = excluded.display_name,
                   capabilities = excluded.capabilities"
            } else {
                "INSERT INTO source_projects
                 (source, project, listed, storage, status, provider_id, display_name, capabilities)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(source, project) DO UPDATE SET
                   listed = excluded.listed,
                   storage = COALESCE(excluded.storage, source_projects.storage),
                   status = excluded.status,
                   provider_id = COALESCE(excluded.provider_id, source_projects.provider_id),
                   display_name = COALESCE(excluded.display_name, source_projects.display_name),
                   capabilities = excluded.capabilities"
            };
            tx.execute(
                sql,
                params![
                    record.source,
                    project.id,
                    i64::from(project.status.is_listed()),
                    project.storage,
                    project.status.as_str(),
                    project.provider_id,
                    project.display_name,
                    caps,
                ],
            )?;
        }
        let (synced_ms, server_version, checkpoint) = if is_complete {
            (
                record.now_ms,
                record.server_version.map(str::to_string),
                record.checkpoint.map(Vec::from),
            )
        } else if same_binding {
            let prev = existing.expect("same_binding implies existing");
            (
                prev.synced_ms,
                record
                    .server_version
                    .map(str::to_string)
                    .or(prev.server_version),
                prev.checkpoint,
            )
        } else {
            (
                record.now_ms,
                record.server_version.map(str::to_string),
                None,
            )
        };
        let (completeness_str, partial_reason) = match &record.completeness {
            SavedListingCompleteness::Complete => ("complete", None),
            SavedListingCompleteness::Partial { reason } => ("partial", reason.as_deref()),
        };
        let caps_token = record.capabilities.encode_token();
        tx.execute(
            "INSERT INTO source_listings
             (source, url, synced_ms, server_version, provider, account_id, completeness, partial_reason, checkpoint, capabilities)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(source) DO UPDATE SET
               url = excluded.url,
               synced_ms = excluded.synced_ms,
               server_version = excluded.server_version,
               provider = excluded.provider,
               account_id = excluded.account_id,
               completeness = excluded.completeness,
               partial_reason = excluded.partial_reason,
               checkpoint = excluded.checkpoint,
               capabilities = excluded.capabilities",
            params![
                record.source,
                record.url,
                synced_ms,
                server_version,
                record.provider,
                record.account_id,
                completeness_str,
                partial_reason,
                checkpoint,
                caps_token,
            ],
        )?;
        Ok(same_binding)
    }

    pub fn listing(&self, source: &str, url: &str) -> Result<Option<SavedListing>, IndexError> {
        self.listing_for_binding(source, "cadet", url, None)
    }

    pub fn listing_for_binding(
        &self,
        source: &str,
        provider: &str,
        url: &str,
        expected_account: Option<&str>,
    ) -> Result<Option<SavedListing>, IndexError> {
        self.read_together(|| {
            let Some((
                synced_ms,
                server_version,
                stored_provider,
                account_id,
                completeness_raw,
                partial_reason,
                checkpoint,
                caps_raw,
            )) = self
                .conn
                .query_row(
                    "SELECT synced_ms, server_version, provider, account_id, completeness, partial_reason, checkpoint, capabilities
                       FROM source_listings
                      WHERE source = ?1 AND provider = ?2 AND url = ?3",
                    params![source, provider, url],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, Option<String>>(5)?,
                            r.get::<_, Option<Vec<u8>>>(6)?,
                            r.get::<_, String>(7)?,
                        ))
                    },
                )
                .optional()?
            else {
                return Ok(None);
            };
            if account_id.as_deref() != expected_account {
                return Ok(None);
            }
            let completeness = match completeness_raw.as_str() {
                "complete" => SavedListingCompleteness::Complete,
                "partial" => SavedListingCompleteness::Partial {
                    reason: partial_reason,
                },
                _ => SavedListingCompleteness::Partial {
                    reason: Some("unrecognized listing state".into()),
                },
            };
            let capabilities = SourceCapabilities::decode_token(&caps_raw)
                .unwrap_or_else(SourceCapabilities::read_only);
            let mut st = self.conn.prepare(
                "SELECT project, listed, storage, status, provider_id, display_name, capabilities
                   FROM source_projects
                  WHERE source = ?1
                  ORDER BY project",
            )?;
            let projects = st
                .query_map(params![source], |r| {
                    let id: String = r.get(0)?;
                    let listed: bool = r.get(1)?;
                    let storage: Option<String> = r.get(2)?;
                    let status_raw: String = r.get(3)?;
                    let provider_id: Option<String> = r.get(4)?;
                    let display_name: Option<String> = r.get(5)?;
                    let project_caps_raw: String = r.get(6)?;
                    let status = SavedProjectStatus::parse(&status_raw);
                    let project_caps = SourceCapabilities::decode_token(&project_caps_raw)
                        .unwrap_or_else(SourceCapabilities::read_only)
                        .intersect(&capabilities);
                    Ok(SavedProject {
                        id,
                        listed: listed && status.is_listed(),
                        storage,
                        status,
                        provider_id,
                        display_name,
                        capabilities: project_caps,
                    })
                })?
                .collect::<Result<_, _>>()?;
            Ok(Some(SavedListing {
                synced_ms,
                server_version,
                provider: stored_provider,
                account_id,
                completeness,
                checkpoint,
                capabilities,
                projects,
            }))
        })
    }

    pub fn has_empty_capabilities_for_binding(
        &self,
        source: &str,
        provider: &str,
        url: &str,
        expected_account: Option<&str>,
        project: Option<&str>,
    ) -> Result<bool, IndexError> {
        self.read_together(|| {
            let Some((account_id, listing_caps_raw)) = self
                .conn
                .query_row(
                    "SELECT account_id, capabilities
                       FROM source_listings
                      WHERE source = ?1 AND provider = ?2 AND url = ?3",
                    params![source, provider, url],
                    |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()?
            else {
                return Ok(false);
            };
            if account_id.as_deref() != expected_account {
                return Ok(false);
            }
            if !listing_caps_raw.is_empty()
                && SourceCapabilities::decode_token(&listing_caps_raw).is_none()
            {
                return Ok(false);
            }
            if let Some(project_id) = project
                && let Some((status_raw, project_caps_raw)) = self
                    .conn
                    .query_row(
                        "SELECT status, capabilities
                           FROM source_projects
                          WHERE source = ?1 AND project = ?2",
                        params![source, project_id],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    )
                    .optional()?
            {
                let status = SavedProjectStatus::parse(&status_raw);
                if matches!(
                    status,
                    SavedProjectStatus::LostAccess | SavedProjectStatus::Deleted
                ) {
                    return Ok(false);
                }
                if !project_caps_raw.is_empty()
                    && SourceCapabilities::decode_token(&project_caps_raw).is_none()
                {
                    return Ok(false);
                }
                return Ok(listing_caps_raw.is_empty() || project_caps_raw.is_empty());
            }
            Ok(listing_caps_raw.is_empty())
        })
    }

    pub fn listing_account_for_source(
        &self,
        source: &str,
        provider: &str,
        url: &str,
    ) -> Result<Option<String>, IndexError> {
        Ok(self
            .conn
            .query_row(
                "SELECT account_id
                   FROM source_listings
                  WHERE source = ?1 AND provider = ?2 AND url = ?3",
                params![source, provider, url],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    pub fn source_project_storage(
        &self,
        source: &str,
        url: &str,
        project: &str,
    ) -> Result<Option<String>, IndexError> {
        self.source_project_storage_for_binding(source, "cadet", url, None, project)
    }

    pub fn source_project_storage_for_binding(
        &self,
        source: &str,
        provider: &str,
        url: &str,
        expected_account: Option<&str>,
        project: &str,
    ) -> Result<Option<String>, IndexError> {
        let Some((account_id, storage)): Option<(Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT sl.account_id, sp.storage
                 FROM source_projects sp
                 JOIN source_listings sl ON sl.source = sp.source
                 WHERE sp.source = ?1 AND sl.provider = ?2 AND sl.url = ?3 AND sp.project = ?4",
                params![source, provider, url, project],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };
        if account_id.as_deref() != expected_account {
            return Ok(None);
        }
        Ok(storage)
    }

    pub fn record_remote_storage(
        &self,
        project: &str,
        storage: Option<&str>,
    ) -> Result<(), IndexError> {
        self.conn.execute(
            "INSERT INTO remote_project_meta (project, storage) VALUES (?1, ?2)
             ON CONFLICT(project) DO UPDATE SET storage = excluded.storage",
            params![project, storage],
        )?;
        Ok(())
    }

    pub fn remote_storage(&self, project: &str) -> Result<Option<String>, IndexError> {
        let Some(storage): Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT storage FROM remote_project_meta WHERE project = ?1",
                params![project],
                |r| r.get(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        Ok(storage)
    }

    pub fn resolve_source_task_keys(
        &self,
        source_binding: &str,
        project: &str,
        items: &[(String, TaskUid)],
    ) -> Result<BTreeMap<String, u32>, IndexError> {
        let tx = begin_immediate(&self.conn)?;
        let mut existing = BTreeMap::new();
        {
            let mut st = tx.prepare(
                "SELECT provider_id, key_num FROM source_task_keys
                  WHERE source_binding = ?1 AND project = ?2",
            )?;
            let rows = st.query_map(params![source_binding, project], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (provider_id, key_num) = row?;
                let num = u32::try_from(key_num)
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or_else(|| {
                        IndexError::Malformed(format!("invalid source task key number {key_num}"))
                    })?;
                existing.insert(provider_id, num);
            }
        }
        let mut next_num = existing.values().copied().max().unwrap_or(0);
        let mut unseen: Vec<(&String, &TaskUid)> = items
            .iter()
            .filter(|(provider_id, _)| !existing.contains_key(provider_id))
            .map(|(provider_id, uid)| (provider_id, uid))
            .collect();
        unseen.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.as_str().cmp(b.1.as_str())));
        unseen.dedup_by(|a, b| a.0 == b.0);
        for (provider_id, uid) in unseen {
            next_num = next_num
                .checked_add(1)
                .ok_or_else(|| IndexError::Malformed("source task key space exhausted".into()))?;
            tx.execute(
                "INSERT INTO source_task_keys (source_binding, project, provider_id, uid, key_num)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    source_binding,
                    project,
                    provider_id,
                    uid.as_str(),
                    next_num as i64
                ],
            )?;
            existing.insert(provider_id.clone(), next_num);
        }
        let mut assigned = BTreeMap::new();
        for (provider_id, _) in items {
            if let Some(&num) = existing.get(provider_id) {
                assigned.insert(provider_id.clone(), num);
            }
        }
        tx.commit()?;
        Ok(assigned)
    }

    pub fn forget_source_task_keys(&self, source_binding: &str) -> Result<(), IndexError> {
        self.conn.execute(
            "DELETE FROM source_task_keys WHERE source_binding = ?1",
            params![source_binding],
        )?;
        Ok(())
    }

    pub fn forget_source_project_task_keys(
        &self,
        source_binding: &str,
        project: &str,
    ) -> Result<(), IndexError> {
        self.conn.execute(
            "DELETE FROM source_task_keys WHERE source_binding = ?1 AND project = ?2",
            params![source_binding, project],
        )?;
        Ok(())
    }

    // Every id with rows here under `<source>/`, also those from an address it had before.
    pub fn source_project_ids(&self, source: &str) -> Result<Vec<String>, IndexError> {
        let prefix = format!("{source}/");
        let mut st = self.conn.prepare(
            "SELECT project FROM sources WHERE substr(project, 1, length(?1)) = ?1
             UNION SELECT ?1 || project FROM source_projects WHERE source = ?2
             ORDER BY 1",
        )?;
        let ids = st
            .query_map(params![prefix, source], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(ids)
    }

    pub fn forget_listed(&self, source: &str, project: &str) -> Result<(), IndexError> {
        let tx = begin_immediate(&self.conn)?;
        tx.execute(
            "DELETE FROM source_projects WHERE source = ?1 AND project = ?2",
            params![source, project],
        )?;
        Self::forget_stream_project_in(&tx, source, project)?;
        tx.commit()?;
        Ok(())
    }

    pub fn forget_listing(&self, source: &str) -> Result<(), IndexError> {
        let tx = begin_immediate(&self.conn)?;
        for t in ["source_listings", "source_projects"] {
            tx.execute(
                &format!("DELETE FROM {t} WHERE source = ?1"),
                params![source],
            )?;
        }
        Self::forget_stream_in(&tx, source)?;
        tx.commit()?;
        Ok(())
    }

    pub fn record_snapshot(&self, project: &str, hash: &str) -> Result<i64, IndexError> {
        self.conn.execute(
            "INSERT INTO snapshots (project, snapshot_hash, change_seq) VALUES (?1, ?2, 1)
             ON CONFLICT(project) DO UPDATE
             SET snapshot_hash = excluded.snapshot_hash, change_seq = change_seq + 1
             WHERE snapshots.snapshot_hash != excluded.snapshot_hash",
            params![project, hash],
        )?;
        self.change_seq(project)
    }

    pub fn change_seq(&self, project: &str) -> Result<i64, IndexError> {
        Ok(self
            .conn
            .query_row(
                "SELECT change_seq FROM snapshots WHERE project = ?1",
                params![project],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }

    pub fn reserve_key(&self, project: &str, number: u32) -> Result<(), IndexError> {
        let tx = begin_immediate(&self.conn)?;
        Self::bump_high_water_in(&tx, project, number)?;
        tx.execute(
            "INSERT INTO key_reservations (project, key_num) VALUES (?1, ?2)",
            params![project, number as i64],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn reserve_key_with<E: From<IndexError>>(
        &self,
        project: &str,
        reserve: impl FnOnce(u32) -> Result<u32, E>,
    ) -> Result<u32, E> {
        let tx = begin_immediate(&self.conn).map_err(IndexError::from)?;
        let current = Self::high_water_in(&tx, project)?;
        let number = reserve(current)?;
        Self::bump_high_water_in(&tx, project, number)?;
        tx.execute(
            "INSERT INTO key_reservations (project, key_num) VALUES (?1, ?2)",
            params![project, number as i64],
        )
        .map_err(IndexError::from)?;
        tx.commit().map_err(IndexError::from)?;
        Ok(number)
    }

    pub fn is_key_reserved(&self, project: &str, number: u32) -> Result<bool, IndexError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM key_reservations WHERE project = ?1 AND key_num = ?2)",
            params![project, number as i64],
            |r| r.get(0),
        )?)
    }

    pub fn release_key(&self, project: &str, number: u32) -> Result<(), IndexError> {
        self.conn.execute(
            "DELETE FROM key_reservations WHERE project = ?1 AND key_num = ?2",
            params![project, number as i64],
        )?;
        Ok(())
    }

    /// One task's row-and-children insert, shared by `cache_tasks` (which
    /// deletes the whole project first) and `cache_upsert_tasks` (which
    /// deletes just this uid first). Clears this uid's `task_tags` and
    /// `task_fields` before re-inserting them — without that, a task that
    /// loses a tag or a field keeps it in the cache forever.
    fn insert_one(
        conn: &Connection,
        project: &str,
        t: &Task,
        updated: Option<&str>,
        priorities: &Priorities,
        clear_existing: bool,
    ) -> Result<(), IndexError> {
        if clear_existing {
            conn.execute(
                "DELETE FROM task_tags WHERE project = ?1 AND uid = ?2",
                params![project, t.uid.as_str()],
            )?;
            conn.execute(
                "DELETE FROM task_fields WHERE project = ?1 AND uid = ?2",
                params![project, t.uid.as_str()],
            )?;
            conn.execute(
                "DELETE FROM task_dependencies WHERE project = ?1 AND uid = ?2",
                params![project, t.uid.as_str()],
            )?;
            conn.execute(
                "DELETE FROM task_parents WHERE project = ?1 AND uid = ?2",
                params![project, t.uid.as_str()],
            )?;
        }
        for (i, prerequisite) in t.depends_on.iter().enumerate() {
            conn.execute("INSERT INTO task_dependencies (project, uid, ord, prerequisite) VALUES (?1, ?2, ?3, ?4)", params![project, t.uid.as_str(), i as i64, prerequisite])?;
        }
        if let Some(parent) = &t.parent {
            conn.execute(
                "INSERT OR REPLACE INTO task_parents (project, uid, parent_uid) VALUES (?1, ?2, ?3)",
                params![project, t.uid.as_str(), parent.as_str()],
            )?;
        }
        // A plain INSERT, not `INSERT OR REPLACE`: with `tasks_unique_key`
        // in place, `OR REPLACE` would silently delete whichever task
        // already held the key and put the duplicate in its place. Keys
        // are never reused, so a conflict here is a bug in the caller and
        // must surface as one.
        let legacy_priority = priority_to_legacy_i64(&t.priority, priorities);
        conn.execute(
            "INSERT INTO tasks
             (project, uid, key_num, key_prefix, title, state, due, priority,
              body, created, updated, renumbered_from, possible_duplicate_of)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                project,
                t.uid.as_str(),
                t.key.number as i64,
                t.key.prefix,
                t.title,
                t.state,
                t.due,
                legacy_priority,
                t.body,
                t.created.to_string(),
                updated,
                t.renumbered_from.as_ref().map(ToString::to_string),
                t.possible_duplicate_of
                    .as_ref()
                    .map(|u| u.as_str().to_string()),
            ],
        )?;
        if t.priority != priority_from_legacy_i64(legacy_priority) {
            conn.execute(
                "INSERT OR REPLACE INTO task_priorities (project, uid, priority_name, legacy_priority)
                 VALUES (?1, ?2, ?3, ?4)",
                params![project, t.uid.as_str(), t.priority.as_str(), legacy_priority],
            )?;
        } else if clear_existing {
            conn.execute(
                "DELETE FROM task_priorities WHERE project = ?1 AND uid = ?2",
                params![project, t.uid.as_str()],
            )?;
        }
        for (i, tag) in t.tags.iter().enumerate() {
            conn.execute(
                "INSERT INTO task_tags (project, uid, ord, tag) VALUES (?1, ?2, ?3, ?4)",
                params![project, t.uid.as_str(), i as i64, tag],
            )?;
        }
        for (name, value) in &t.fields {
            let (kind, encoded) = encode_field(value);
            conn.execute(
                "INSERT INTO task_fields (project, uid, name, kind, value) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![project, t.uid.as_str(), name, kind, encoded],
            )?;
        }
        Ok(())
    }

    /// Replaces the cached display data for a project. Called by reconcile with
    /// the tasks the scan already parsed — no extra file reads.
    pub fn cache_tasks(&self, project: &str, tasks: &[Task]) -> Result<(), IndexError> {
        self.cache_tasks_observed(
            project,
            tasks,
            &tasks.iter().map(|task| task.uid.clone()).collect(),
        )
    }

    pub fn cache_tasks_observed(
        &self,
        project: &str,
        tasks: &[Task],
        observed: &std::collections::BTreeSet<TaskUid>,
    ) -> Result<(), IndexError> {
        let tx = begin_immediate(&self.conn)?;
        let priorities = priorities_in(&tx, project)?;
        Self::replace_tasks_in(&tx, project, tasks, Some(observed), &priorities)?;
        tx.commit()?;
        Ok(())
    }

    fn replace_tasks_in(
        conn: &Connection,
        project: &str,
        tasks: &[Task],
        observed: Option<&std::collections::BTreeSet<TaskUid>>,
        priorities: &Priorities,
    ) -> Result<(), IndexError> {
        let saved: BTreeMap<String, Option<String>> = if observed.is_some() {
            let mut query = conn.prepare("SELECT uid, updated FROM tasks WHERE project = ?1")?;
            let rows = query.query_map(params![project], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<Result<_, _>>()?
        } else {
            BTreeMap::new()
        };
        conn.execute("DELETE FROM tasks WHERE project = ?1", params![project])?;
        conn.execute(
            "DELETE FROM task_priorities WHERE project = ?1",
            params![project],
        )?;
        conn.execute("DELETE FROM task_tags WHERE project = ?1", params![project])?;
        conn.execute(
            "DELETE FROM task_dependencies WHERE project = ?1",
            params![project],
        )?;
        conn.execute(
            "DELETE FROM task_parents WHERE project = ?1",
            params![project],
        )?;
        conn.execute(
            "DELETE FROM task_fields WHERE project = ?1",
            params![project],
        )?;
        for task in tasks {
            let updated = match observed {
                Some(ids) if !ids.contains(&task.uid) => {
                    saved.get(task.uid.as_str()).cloned().flatten()
                }
                _ => Some(task.updated.to_string()),
            };
            Self::insert_one(conn, project, task, updated.as_deref(), priorities, false)?;
        }
        Ok(())
    }

    /// Drops just these tasks from the cached view, leaving `entries` and the
    /// identity they record alone. The counterpart to `cache_upsert_tasks`
    /// for a delta pass that decided a row must not be listed.
    pub fn cache_forget_tasks(&self, project: &str, uids: &[TaskUid]) -> Result<(), IndexError> {
        let tx = begin_immediate(&self.conn)?;
        Self::forget_cached_tasks_in(&tx, project, uids)?;
        tx.commit()?;
        Ok(())
    }

    fn forget_cached_tasks_in(
        conn: &Connection,
        project: &str,
        uids: &[TaskUid],
    ) -> Result<(), IndexError> {
        for uid in uids {
            for table in [
                "tasks",
                "task_priorities",
                "task_tags",
                "task_fields",
                "task_dependencies",
                "task_parents",
            ] {
                conn.execute(
                    &format!("DELETE FROM {table} WHERE project = ?1 AND uid = ?2"),
                    params![project, uid.as_str()],
                )?;
            }
        }
        Ok(())
    }

    /// Replaces just these tasks in the cached view, leaving every other
    /// cached task alone. `cache_tasks` deletes the whole project first,
    /// which a delta must not do — it describes a change, not the store.
    pub fn cache_upsert_tasks(&self, project: &str, tasks: &[Task]) -> Result<(), IndexError> {
        let tx = begin_immediate(&self.conn)?;
        let priorities = priorities_in(&tx, project)?;
        Self::upsert_cached_tasks_in(&tx, project, tasks, &priorities)?;
        tx.commit()?;
        Ok(())
    }

    fn upsert_cached_tasks_in(
        conn: &Connection,
        project: &str,
        tasks: &[Task],
        priorities: &Priorities,
    ) -> Result<(), IndexError> {
        for t in tasks {
            // A plain INSERT would collide on the primary key for a task that
            // is merely being updated, which is the common case for a delta.
            // Delete every incoming uid before inserting so key swaps in one delta do not collide.
            conn.execute(
                "DELETE FROM tasks WHERE project = ?1 AND uid = ?2",
                params![project, t.uid.as_str()],
            )?;
        }
        for t in tasks {
            let updated = t.updated.to_string();
            Self::insert_one(conn, project, t, Some(&updated), priorities, true)?;
        }
        Ok(())
    }

    pub fn cache_project_config(&self, project: &str, config_toml: &str) -> Result<(), IndexError> {
        Self::upsert_project_config_in(&self.conn, project, config_toml)
    }

    fn upsert_project_config_in(
        conn: &Connection,
        project: &str,
        config_toml: &str,
    ) -> Result<(), IndexError> {
        conn.execute(
            "INSERT INTO project_configs (project, config_toml) VALUES (?1, ?2)
             ON CONFLICT(project) DO UPDATE SET config_toml = excluded.config_toml
             WHERE project_configs.config_toml != excluded.config_toml",
            params![project, config_toml],
        )?;
        Ok(())
    }

    pub fn cached_project_config(&self, project: &str) -> Result<Option<String>, IndexError> {
        match self.conn.query_row(
            "SELECT config_toml FROM project_configs WHERE project = ?1",
            params![project],
            |r| r.get(0),
        ) {
            Ok(toml) => Ok(Some(toml)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn has_synced_project(&self, project: &str) -> Result<bool, IndexError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM cursors WHERE project = ?1)
                 OR EXISTS (SELECT 1 FROM tasks WHERE project = ?1)",
            params![project],
            |r| r.get(0),
        )?)
    }

    pub fn mark_hierarchy_incomplete(&self, project: &str) -> Result<(), IndexError> {
        self.conn.execute(
            "INSERT INTO cached_hierarchy (project, supported, incomplete, unshared, hidden, peers)
             VALUES (?1, 1, 1, 0, '', '')
             ON CONFLICT(project) DO UPDATE SET incomplete = 1",
            [project],
        )?;
        Ok(())
    }

    pub fn cached_hierarchy(&self, project: &str) -> Result<Option<CachedHierarchy>, IndexError> {
        let row = self.conn.query_row(
            "SELECT supported, incomplete, unshared, hidden, peers FROM cached_hierarchy WHERE project = ?1",
            [project],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?)),
        ).optional()?;
        let Some((supported, incomplete, sub_tasks_incomplete, hidden, peers)) = row else {
            return Ok(None);
        };
        let hidden_sub_task_uids = hidden
            .lines()
            .map(|s| {
                TaskUid::parse(s)
                    .ok_or_else(|| IndexError::Malformed("invalid sub-task hint".into()))
            })
            .collect::<Result<_, _>>()?;
        Ok(Some(CachedHierarchy {
            supported,
            incomplete,
            meta: cadet_core::ScanSubTaskMeta {
                sub_tasks_incomplete,
                hidden_sub_task_uids,
                sub_task_projects: peers.lines().map(str::to_string).collect(),
            },
        }))
    }

    fn store_hierarchy(
        conn: &Connection,
        project: &str,
        hierarchy: CachedHierarchy,
    ) -> Result<(), IndexError> {
        let meta = hierarchy.meta;
        let hidden = meta
            .hidden_sub_task_uids
            .iter()
            .map(TaskUid::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        conn.execute(
            "INSERT OR REPLACE INTO cached_hierarchy (project, supported, incomplete, unshared, hidden, peers)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![project, hierarchy.supported, hierarchy.incomplete, meta.sub_tasks_incomplete,
                hidden, meta.sub_task_projects.join("\n")],
        )?;
        Ok(())
    }

    pub fn commit_snapshot(
        &self,
        project: &str,
        commit: SnapshotCommit<'_>,
    ) -> Result<(), IndexError> {
        let tx = begin_immediate(&self.conn)?;
        if commit.clear_pending {
            for table in [
                "pending",
                "pending_deletions",
                "pending_renumbers",
                "shown_keys",
            ] {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE project = ?1"),
                    params![project],
                )?;
            }
        }
        if let Some(hw) = commit.high_water {
            Self::bump_high_water_in(&tx, project, hw)?;
        }
        if let Some(entries) = commit.entries {
            tx.execute("DELETE FROM entries WHERE project = ?1", params![project])?;
            for e in entries {
                Self::upsert_entry_row(&tx, project, e)?;
            }
        }
        if !commit.clear_pending {
            Self::reap_orphans_in(&tx, project, commit.reap_live_paths)?;
        }
        let priorities = priorities_from_toml(commit.config_toml);
        if let Some(tasks) = commit.tasks {
            Self::replace_tasks_in(&tx, project, tasks, commit.observed_tasks, &priorities)?;
        }
        Self::upsert_project_config_in(&tx, project, commit.config_toml)?;
        if let Some(cursor) = commit.cursor {
            Self::set_cursor_in(&tx, project, cursor)?;
        } else if commit.clear_pending {
            tx.execute("DELETE FROM cursors WHERE project = ?1", [project])?;
        }
        if let Some(hierarchy) = commit.hierarchy {
            Self::store_hierarchy(&tx, project, hierarchy)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn commit_delta(&self, project: &str, commit: DeltaCommit<'_>) -> Result<(), IndexError> {
        let tx = begin_immediate(&self.conn)?;
        for uid in commit.deletes {
            Self::forget_in(&tx, project, uid)?;
        }
        for path in commit.settled_renumbers {
            Self::clear_pending_renumber_in(&tx, project, path)?;
        }
        if let Some(hw) = commit.high_water {
            Self::bump_high_water_in(&tx, project, hw)?;
        }
        for uid in commit.clear_pending_deletions {
            Self::clear_pending_deletion_in(&tx, project, uid)?;
        }
        for e in commit.entries {
            Self::upsert_entry_row(&tx, project, e)?;
        }
        let priorities = priorities_from_toml(commit.config_toml);
        Self::forget_cached_tasks_in(&tx, project, commit.forget_tasks)?;
        Self::upsert_cached_tasks_in(&tx, project, commit.upsert_tasks, &priorities)?;
        Self::reap_orphans_in(&tx, project, None)?;
        Self::upsert_project_config_in(&tx, project, commit.config_toml)?;
        if let Some(cursor) = commit.cursor {
            Self::set_cursor_in(&tx, project, cursor)?;
        }
        if let Some(hierarchy) = commit.hierarchy {
            Self::store_hierarchy(&tx, project, hierarchy)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn needs_timestamp_backfill(&self, project: &str) -> Result<bool, IndexError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE project = ?1 AND updated IS NULL)",
            params![project],
            |row| row.get(0),
        )?)
    }

    pub fn cursor(&self, project: &str) -> Result<Option<Cursor>, IndexError> {
        let mut st = self
            .conn
            .prepare("SELECT cursor FROM cursors WHERE project = ?1 AND NOT EXISTS (SELECT 1 FROM tasks WHERE project = ?1 AND updated IS NULL)")?;
        let mut rows = st.query_map(params![project], |r| r.get::<_, Vec<u8>>(0))?;
        match rows.next() {
            Some(v) => Ok(Some(Cursor(v?))),
            None => Ok(None),
        }
    }

    pub fn set_cursor(&self, project: &str, cursor: &Cursor) -> Result<(), IndexError> {
        Self::set_cursor_in(&self.conn, project, cursor)
    }

    fn set_cursor_in(conn: &Connection, project: &str, cursor: &Cursor) -> Result<(), IndexError> {
        conn.execute(
            "INSERT INTO cursors (project, cursor) VALUES (?1, ?2)
             ON CONFLICT(project) DO UPDATE SET cursor = excluded.cursor",
            params![project, cursor.0],
        )?;
        Ok(())
    }

    fn row_to_summary(
        r: &rusqlite::Row<'_>,
        priorities: &Priorities,
    ) -> rusqlite::Result<TaskSummary> {
        let custom_name: Option<String> = r.get(9)?;
        let custom_legacy: Option<i64> = r.get(10)?;
        Ok(TaskSummary {
            uid: r.get::<_, String>(0)?,
            key: TaskKey::new(r.get::<_, String>(3)?, r.get::<_, i64>(2)? as u32),
            title: r.get(4)?,
            state: r.get(5)?,
            updated: r.get(8)?,
            due: r.get(6)?,
            priority: resolve_stored_priority(
                r.get::<_, i64>(7)?,
                custom_name.as_deref().zip(custom_legacy),
                priorities,
            ),
            tags: Vec::new(),
            depends_on: Vec::new(),
            parent: None,
            fields: BTreeMap::new(),
        })
    }

    fn row_to_cached_task(
        r: &rusqlite::Row<'_>,
        allow_null_updated: bool,
        priorities: &Priorities,
    ) -> Result<CachedTask, IndexError> {
        let uid_str: String = r.get(0)?;
        let key_num: i64 = r.get(1)?;
        let key_prefix: String = r.get(2)?;
        let title: String = r.get(3)?;
        let state: String = r.get(4)?;
        let due: Option<String> = r.get(5)?;
        let priority: i64 = r.get(6)?;
        let body: String = r.get(7)?;
        let created_str: String = r.get(8)?;
        let updated_opt: Option<String> = r.get(9)?;
        let renumbered_from_str: Option<String> = r.get(10)?;
        let possible_dup_str: Option<String> = r.get(11)?;
        let custom_priority_name: Option<String> = r.get(12)?;
        let custom_priority_legacy: Option<i64> = r.get(13)?;

        let uid = TaskUid::parse(&uid_str)
            .ok_or_else(|| IndexError::Malformed(format!("invalid cached uid `{uid_str}`")))?;
        let key_number = u32::try_from(key_num)
            .map_err(|_| IndexError::Malformed(format!("invalid cached key number {key_num}")))?;
        let created = if allow_null_updated && created_str.is_empty() && updated_opt.is_none() {
            jiff::Timestamp::UNIX_EPOCH
        } else {
            created_str.parse::<jiff::Timestamp>().map_err(|e| {
                IndexError::Malformed(format!(
                    "invalid cached created timestamp `{created_str}`: {e}"
                ))
            })?
        };
        let (updated, updated_known) = match updated_opt {
            Some(updated_str) => (
                updated_str.parse::<jiff::Timestamp>().map_err(|e| {
                    IndexError::Malformed(format!(
                        "invalid cached updated timestamp `{updated_str}`: {e}"
                    ))
                })?,
                true,
            ),
            None if allow_null_updated => (jiff::Timestamp::UNIX_EPOCH, false),
            None => {
                return Err(IndexError::Malformed(
                    "missing cached updated timestamp".into(),
                ));
            }
        };
        let renumbered_from = match renumbered_from_str {
            None => None,
            Some(s) => Some(TaskKey::parse(&s).ok_or_else(|| {
                IndexError::Malformed(format!("invalid cached renumbered_from `{s}`"))
            })?),
        };
        let possible_duplicate_of = match possible_dup_str {
            None => None,
            Some(s) => Some(TaskUid::parse(&s).ok_or_else(|| {
                IndexError::Malformed(format!("invalid cached possible_duplicate_of `{s}`"))
            })?),
        };

        Ok(CachedTask {
            task: Task {
                uid,
                key: TaskKey::new(key_prefix, key_number),
                title,
                state,
                created,
                updated,
                due,
                priority: resolve_stored_priority(
                    priority,
                    custom_priority_name.as_deref().zip(custom_priority_legacy),
                    priorities,
                ),
                tags: Vec::new(),
                renumbered_from,
                possible_duplicate_of,
                depends_on: Vec::new(),
                parent: None,
                fields: BTreeMap::new(),
                body,
            },
            updated_known,
        })
    }

    fn row_to_task(r: &rusqlite::Row<'_>, priorities: &Priorities) -> Result<Task, IndexError> {
        Ok(Self::row_to_cached_task(r, false, priorities)?.task)
    }

    #[allow(clippy::too_many_arguments)]
    fn hydrate_children<T>(
        &self,
        project: &str,
        out: &mut [T],
        uid_of: impl Fn(&T) -> &str,
        mut push_tag: impl FnMut(&mut T, String),
        mut push_dep: impl FnMut(&mut T, String),
        mut set_parent: impl FnMut(&mut T, TaskUid),
        mut insert_field: impl FnMut(&mut T, String, FieldValue),
    ) -> Result<(), IndexError> {
        if out.is_empty() {
            return Ok(());
        }
        let mut by_uid: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for (i, item) in out.iter().enumerate() {
            by_uid.insert(uid_of(item).to_string(), i);
        }
        let mut st = self
            .conn
            .prepare("SELECT uid, tag FROM task_tags WHERE project = ?1 ORDER BY uid, ord")?;
        let rows = st.query_map(params![project], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (uid, tag) = row?;
            if let Some(&i) = by_uid.get(uid.as_str()) {
                push_tag(&mut out[i], tag);
            }
        }
        let mut st = self.conn.prepare(
            "SELECT uid, prerequisite FROM task_dependencies WHERE project = ?1 ORDER BY uid, ord",
        )?;
        let rows = st.query_map(params![project], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (uid, prerequisite) = row?;
            if let Some(&i) = by_uid.get(uid.as_str()) {
                push_dep(&mut out[i], prerequisite);
            }
        }
        let mut st = self
            .conn
            .prepare("SELECT uid, parent_uid FROM task_parents WHERE project = ?1")?;
        let rows = st.query_map(params![project], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (uid, parent_raw) = row?;
            if let Some(&i) = by_uid.get(uid.as_str())
                && let Some(parent) = TaskUid::parse(&parent_raw)
            {
                set_parent(&mut out[i], parent);
            }
        }
        let mut st = self
            .conn
            .prepare("SELECT uid, name, kind, value FROM task_fields WHERE project = ?1")?;
        let rows = st.query_map(params![project], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (uid, name, kind, value) = row?;
            if let Some(&i) = by_uid.get(uid.as_str()) {
                insert_field(&mut out[i], name, decode_field(&kind, &value));
            }
        }
        Ok(())
    }

    fn hydrate(&self, project: &str, out: &mut [TaskSummary]) -> Result<(), IndexError> {
        self.hydrate_children(
            project,
            out,
            |s| s.uid.as_str(),
            |s, tag| s.tags.push(tag),
            |s, dep| s.depends_on.push(dep),
            |s, parent| s.parent = Some(parent),
            |s, name, val| {
                s.fields.insert(name, val);
            },
        )
    }

    fn hydrate_tasks(&self, project: &str, out: &mut [Task]) -> Result<(), IndexError> {
        self.hydrate_children(
            project,
            out,
            |t| t.uid.as_str(),
            |t, tag| t.tags.push(tag),
            |t, dep| t.depends_on.push(dep),
            |t, parent| t.parent = Some(parent),
            |t, name, val| {
                t.fields.insert(name, val);
            },
        )
    }

    fn hydrate_one_task(&self, project: &str, task: &mut Task) -> Result<(), IndexError> {
        let uid = task.uid.as_str();
        let mut st = self
            .conn
            .prepare("SELECT tag FROM task_tags WHERE project = ?1 AND uid = ?2 ORDER BY ord")?;
        for row in st.query_map(params![project, uid], |r| r.get::<_, String>(0))? {
            task.tags.push(row?);
        }
        let mut st = self.conn.prepare(
            "SELECT prerequisite FROM task_dependencies WHERE project = ?1 AND uid = ?2 ORDER BY ord",
        )?;
        for row in st.query_map(params![project, uid], |r| r.get::<_, String>(0))? {
            task.depends_on.push(row?);
        }
        let parent_raw: Option<String> = self
            .conn
            .query_row(
                "SELECT parent_uid FROM task_parents WHERE project = ?1 AND uid = ?2",
                params![project, uid],
                |r| r.get(0),
            )
            .optional()?;
        task.parent = parent_raw.as_deref().and_then(TaskUid::parse);
        let mut st = self
            .conn
            .prepare("SELECT name, kind, value FROM task_fields WHERE project = ?1 AND uid = ?2")?;
        for row in st.query_map(params![project, uid], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })? {
            let (name, kind, value) = row?;
            task.fields.insert(name, decode_field(&kind, &value));
        }
        Ok(())
    }

    pub fn get_cached_task(
        &self,
        project: &str,
        uid: &TaskUid,
    ) -> Result<Option<Task>, IndexError> {
        let priorities = priorities_in(&self.conn, project)?;
        let mut st = self.conn.prepare(
            "SELECT t.uid, t.key_num, t.key_prefix, t.title, t.state, t.due, t.priority,
                    t.body, t.created, t.updated, t.renumbered_from, t.possible_duplicate_of,
                    tp.priority_name, tp.legacy_priority
             FROM tasks t
             LEFT JOIN task_priorities tp ON tp.project = t.project AND tp.uid = t.uid
             WHERE t.project = ?1 AND t.uid = ?2",
        )?;
        let mut rows = st.query(params![project, uid.as_str()])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let mut task = Self::row_to_task(row, &priorities)?;
        self.hydrate_one_task(project, &mut task)?;
        Ok(Some(task))
    }

    pub fn list_cached_tasks(&self, project: &str) -> Result<Vec<Task>, IndexError> {
        let priorities = priorities_in(&self.conn, project)?;
        let mut st = self.conn.prepare(
            "SELECT t.uid, t.key_num, t.key_prefix, t.title, t.state, t.due, t.priority,
                    t.body, t.created, t.updated, t.renumbered_from, t.possible_duplicate_of,
                    tp.priority_name, tp.legacy_priority
             FROM tasks t
             LEFT JOIN task_priorities tp ON tp.project = t.project AND tp.uid = t.uid
             WHERE t.project = ?1
             ORDER BY t.due IS NULL, t.due, t.key_num",
        )?;
        let mut rows = st.query(params![project])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(Self::row_to_task(row, &priorities)?);
        }
        sort_by_due_priority_key(&mut out, &priorities, |t| {
            (t.due.as_deref(), &t.priority, t.key.number)
        });
        self.hydrate_tasks(project, &mut out)?;
        Ok(out)
    }

    pub fn list_cached_entries(&self, project: &str) -> Result<Vec<CachedTask>, IndexError> {
        let priorities = priorities_in(&self.conn, project)?;
        let mut st = self.conn.prepare(
            "SELECT t.uid, t.key_num, t.key_prefix, t.title, t.state, t.due, t.priority,
                    t.body, t.created, t.updated, t.renumbered_from, t.possible_duplicate_of,
                    tp.priority_name, tp.legacy_priority
             FROM tasks t
             LEFT JOIN task_priorities tp ON tp.project = t.project AND tp.uid = t.uid
             WHERE t.project = ?1
             ORDER BY t.due IS NULL, t.due, t.key_num",
        )?;
        let mut rows = st.query(params![project])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(Self::row_to_cached_task(row, true, &priorities)?);
        }
        sort_by_due_priority_key(&mut out, &priorities, |c| {
            (c.task.due.as_deref(), &c.task.priority, c.task.key.number)
        });
        self.hydrate_children(
            project,
            &mut out,
            |c| c.task.uid.as_str(),
            |c, tag| c.task.tags.push(tag),
            |c, dep| c.task.depends_on.push(dep),
            |c, parent| c.task.parent = Some(parent),
            |c, name, val| {
                c.task.fields.insert(name, val);
            },
        )?;
        Ok(out)
    }

    /// The list view. One query — never touches the backend (spec §3).
    /// `terminal` names the states excluded unless `all` is set.
    pub fn list_tasks(
        &self,
        project: &str,
        all: bool,
        terminal: &[String],
    ) -> Result<Vec<TaskSummary>, IndexError> {
        let priorities = priorities_in(&self.conn, project)?;
        // Sorting `due` as text is a date sort only while it is canonical.
        let mut st = self.conn.prepare(
            "SELECT t.uid, t.project, t.key_num, t.key_prefix, t.title, t.state, t.due, t.priority,
                    t.updated, tp.priority_name, tp.legacy_priority
             FROM tasks t
             LEFT JOIN task_priorities tp ON tp.project = t.project AND tp.uid = t.uid
             WHERE t.project = ?1
             ORDER BY t.due IS NULL, t.due, t.key_num",
        )?;
        let rows = st.query_map(params![project], |r| Self::row_to_summary(r, &priorities))?;
        let mut out = Vec::new();
        for row in rows {
            let s = row?;
            if all || !terminal.iter().any(|t| t == &s.state) {
                out.push(s);
            }
        }
        sort_by_due_priority_key(&mut out, &priorities, |s| {
            (s.due.as_deref(), &s.priority, s.key.number)
        });
        self.hydrate(project, &mut out)?;
        Ok(out)
    }

    pub fn find_by_key(
        &self,
        project: &str,
        key: &TaskKey,
    ) -> Result<Option<TaskSummary>, IndexError> {
        let priorities = priorities_in(&self.conn, project)?;
        let mut st = self.conn.prepare(
            "SELECT t.uid, t.project, t.key_num, t.key_prefix, t.title, t.state, t.due, t.priority,
                    t.updated, tp.priority_name, tp.legacy_priority
             FROM tasks t
             LEFT JOIN task_priorities tp ON tp.project = t.project AND tp.uid = t.uid
             WHERE t.project = ?1 AND t.key_num = ?2 AND t.key_prefix = ?3",
        )?;
        let mut rows = st.query_map(params![project, key.number as i64, key.prefix], |r| {
            Self::row_to_summary(r, &priorities)
        })?;
        let found = rows.next().transpose()?;
        let Some(s) = found else {
            return Ok(None);
        };
        let mut v = vec![s];
        self.hydrate(project, &mut v)?;
        Ok(Some(v.remove(0)))
    }

    pub fn has_key_prefix(&self, project: &str, prefix: &str) -> Result<bool, IndexError> {
        let found: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE project = ?1 AND lower(key_prefix) = lower(?2))",
            params![project, prefix],
            |r| r.get(0),
        )?;
        Ok(found)
    }

    pub fn projects_with_key(&self, key: &TaskKey) -> Result<Vec<String>, IndexError> {
        let mut st = self.conn.prepare(
            "SELECT DISTINCT project FROM tasks WHERE key_num = ?1 AND key_prefix = ?2 ORDER BY project",
        )?;
        let rows = st.query_map(params![key.number as i64, key.prefix], |r| {
            r.get::<_, String>(0)
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn other_project_uids(
        &self,
        exclude_project: &str,
    ) -> Result<BTreeMap<String, Vec<String>>, IndexError> {
        let mut st = self
            .conn
            .prepare("SELECT uid, project FROM tasks WHERE project != ?1 ORDER BY uid, project")?;
        let rows = st.query_map(params![exclude_project], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for row in rows {
            let (uid, proj) = row?;
            map.entry(uid).or_default().push(proj);
        }
        Ok(map)
    }

    pub fn any_cached_parents(&self) -> Result<bool, IndexError> {
        Ok(self
            .conn
            .query_row("SELECT EXISTS(SELECT 1 FROM task_parents)", [], |r| {
                r.get(0)
            })?)
    }

    pub fn projects_with_cached_parents(&self) -> Result<Vec<String>, IndexError> {
        let mut st = self
            .conn
            .prepare("SELECT DISTINCT project FROM task_parents ORDER BY project")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn all_cached_parent_links(&self) -> Result<Vec<(String, TaskUid, TaskUid)>, IndexError> {
        let mut st = self
            .conn
            .prepare("SELECT project, uid, parent_uid FROM task_parents")?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (project, uid, parent_uid) = row?;
            if let (Some(uid), Some(parent_uid)) =
                (TaskUid::parse(&uid), TaskUid::parse(&parent_uid))
            {
                out.push((project, uid, parent_uid));
            }
        }
        Ok(out)
    }

    pub fn upsert_parent_link(
        &self,
        project: &str,
        uid: &TaskUid,
        parent: Option<&TaskUid>,
    ) -> Result<(), IndexError> {
        match parent {
            Some(parent_uid) => {
                self.conn.execute(
                    "INSERT OR REPLACE INTO task_parents (project, uid, parent_uid) VALUES (?1, ?2, ?3)",
                    params![project, uid.as_str(), parent_uid.as_str()],
                )?;
            }
            None => {
                self.conn.execute(
                    "DELETE FROM task_parents WHERE project = ?1 AND uid = ?2",
                    params![project, uid.as_str()],
                )?;
            }
        }
        Ok(())
    }

    pub fn indexed_projects(&self) -> Result<std::collections::HashSet<String>, IndexError> {
        let mut st = self.conn.prepare("SELECT project FROM project_configs")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = std::collections::HashSet::new();
        for row in rows {
            out.insert(row?);
        }
        Ok(out)
    }

    /// Removes a single uid from every table that names it — the narrow, uid-scoped
    /// counterpart to `clear` (which is project-wide). For when the caller
    /// already knows, with certainty, that this exact task is gone (an
    /// explicit delete): there is nothing left to infer, so nothing else in
    /// the project is touched.
    ///
    /// The uid's path has to be read out of `entries` first, because
    /// `pending` and `pending_renumbers` are keyed on path. Leaving those two
    /// behind is not just clutter: the path is reused, and whatever file
    /// appears there next inherits a countdown that is already satisfied.
    pub fn forget(&self, project: &str, uid: &TaskUid) -> Result<(), IndexError> {
        let tx = begin_immediate(&self.conn)?;
        Self::forget_in(&tx, project, uid)?;
        tx.commit()?;
        Ok(())
    }

    // The outer error means nothing was deleted; the inner one, that only the index missed it.
    pub fn forget_with<E: From<IndexError>>(
        &self,
        project: &str,
        uid: &TaskUid,
        delete: impl FnOnce() -> Result<(), E>,
    ) -> Result<Result<(), IndexError>, E> {
        self.forget_with_high_water(project, uid, None, delete)
    }

    pub fn forget_with_high_water<E: From<IndexError>>(
        &self,
        project: &str,
        uid: &TaskUid,
        high_water: Option<u32>,
        delete: impl FnOnce() -> Result<(), E>,
    ) -> Result<Result<(), IndexError>, E> {
        let tx = begin_immediate(&self.conn).map_err(IndexError::from)?;
        if let Some(hw) = high_water {
            Self::bump_high_water_in(&tx, project, hw)?;
        }
        Self::forget_in(&tx, project, uid)?;
        delete()?;
        Ok(tx.commit().map_err(IndexError::from))
    }

    fn forget_in(conn: &Connection, project: &str, uid: &TaskUid) -> Result<(), IndexError> {
        let path: Option<String> = conn
            .query_row(
                "SELECT path FROM entries WHERE project = ?1 AND uid = ?2",
                params![project, uid.as_str()],
                |r| r.get(0),
            )
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })?;
        for table in [
            "entries",
            "tasks",
            "task_priorities",
            "pending_deletions",
            "shown_keys",
            "task_tags",
            "task_fields",
            "task_dependencies",
            "task_parents",
        ] {
            conn.execute(
                &format!("DELETE FROM {table} WHERE project = ?1 AND uid = ?2"),
                params![project, uid.as_str()],
            )?;
        }
        if let Some(path) = path {
            for table in ["pending", "pending_renumbers"] {
                conn.execute(
                    &format!("DELETE FROM {table} WHERE project = ?1 AND path = ?2"),
                    params![project, path],
                )?;
            }
        }
        Ok(())
    }

    /// Wipes the derived view, including the tags and custom fields cached
    /// alongside `tasks` — they are as much a part of the derived view as the
    /// row they're keyed on. High-water marks deliberately survive.
    pub fn clear(&self, project: &str) -> Result<(), IndexError> {
        let tx = begin_immediate(&self.conn)?;
        Self::clear_in(&tx, project)?;
        tx.commit()?;
        Ok(())
    }

    fn clear_in(conn: &Connection, project: &str) -> Result<(), IndexError> {
        for t in [
            "entries",
            "pending",
            "pending_deletions",
            "pending_renumbers",
            "shown_keys",
            "tasks",
            "task_priorities",
            "task_tags",
            "task_fields",
            "task_dependencies",
            "task_parents",
            "cursors",
            "project_configs",
            "cached_hierarchy",
            "remote_project_meta",
            "syncs",
            "key_reservations",
        ] {
            conn.execute(
                &format!("DELETE FROM {t} WHERE project = ?1"),
                params![project],
            )?;
        }
        Ok(())
    }

    pub fn purge_project(&self, project: &str) -> Result<(), IndexError> {
        let tx = begin_immediate(&self.conn)?;
        for t in [
            "entries",
            "pending",
            "pending_deletions",
            "pending_renumbers",
            "shown_keys",
            "tasks",
            "task_priorities",
            "task_tags",
            "task_fields",
            "task_dependencies",
            "task_parents",
            "cursors",
            "high_water",
            "project_configs",
            "cached_hierarchy",
            "sources",
            "remote_project_meta",
            "syncs",
            "snapshots",
            "key_reservations",
        ] {
            tx.execute(
                &format!("DELETE FROM {t} WHERE project = ?1"),
                params![project],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cadet_core::{FieldValue, IndexEntry, Revision, TaskUid};
    use std::collections::BTreeMap;

    fn idx() -> SqliteIndex {
        SqliteIndex::open_in_memory().unwrap()
    }
    #[test]
    fn a_failed_first_read_marks_a_legacy_local_cache_incomplete() {
        let index = idx();
        index.mark_hierarchy_incomplete("p").unwrap();
        let hints = index.cached_hierarchy("p").unwrap().unwrap();
        assert!(hints.supported && hints.incomplete);
    }

    #[test]
    fn a_legacy_cursor_write_invalidates_the_server_hints_even_at_the_same_cursor() {
        let index = idx();
        let cursor = Cursor(b"7".to_vec());
        let hints = CachedHierarchy {
            supported: true,
            incomplete: false,
            meta: cadet_core::ScanSubTaskMeta {
                sub_task_projects: vec!["other".into()],
                hidden_sub_task_uids: [TaskUid::generate()].into(),
                sub_tasks_incomplete: true,
            },
        };
        index
            .commit_snapshot(
                "p",
                SnapshotCommit {
                    clear_pending: false,
                    high_water: None,
                    entries: None,
                    tasks: None,
                    observed_tasks: None,
                    reap_live_paths: None,
                    config_toml: "",
                    cursor: Some(&cursor),
                    hierarchy: Some(hints.clone()),
                },
            )
            .unwrap();
        assert_eq!(index.cached_hierarchy("p").unwrap(), Some(hints));
        index.set_cursor("p", &cursor).unwrap();
        assert_eq!(index.cached_hierarchy("p").unwrap(), None);
    }

    fn entry(path: &str) -> IndexEntry {
        IndexEntry {
            uid: TaskUid::generate(),
            path: path.into(),
            revision: Revision::from_raw("r1"),
            first_seen_ms: 0,
        }
    }

    fn warm(i: &SqliteIndex) {
        i.apply("p", &[entry("a.md")]).unwrap();
        i.set_cursor("p", &Cursor(b"7".to_vec())).unwrap();
        i.mark_pending("p", "b.md", &Revision::from_raw("r"), 0)
            .unwrap();
        i.reserve_key("p", 7).unwrap();
    }

    fn is_warm(i: &SqliteIndex) -> bool {
        let view = i.view("p").unwrap();
        let kept = [
            !view.entries.is_empty(),
            !view.pending.is_empty(),
            i.cursor("p").unwrap().is_some(),
            i.is_key_reserved("p", 7).unwrap(),
        ];
        assert!(
            kept.iter().all(|k| *k == kept[0]),
            "kept only partly: {kept:?}"
        );
        kept[0]
    }

    #[test]
    fn binding_a_source_clears_derived_rows_only_when_the_store_changed() {
        let cases = [
            (None, ("/a", None), true),
            (None, ("/a", Some("x")), true),
            (Some(("/a", None)), ("/a", Some("x")), true),
            (Some(("/a", Some("x"))), ("/a", Some("x")), true),
            (Some(("/a", Some("x"))), ("/a", None), true),
            (Some(("/a", Some("x"))), ("/a", Some("y")), false),
            (Some(("/a", Some("x"))), ("/b", Some("x")), false),
            (Some(("/a", None)), ("/b", None), false),
        ];
        for (before, (location, id), keeps) in cases {
            let i = idx();
            if let Some((location, id)) = before {
                i.bind_source("p", location, id).unwrap();
            }
            warm(&i);
            i.bind_source("p", location, id).unwrap();
            assert_eq!(is_warm(&i), keeps, "{before:?} -> {location} {id:?}");
            assert_eq!(i.high_water("p").unwrap(), 7);
        }
    }

    #[test]
    fn binding_an_unchanged_source_needs_no_write_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let i = SqliteIndex::open(&path).unwrap();
        i.bind_source("p", "/a", Some("x")).unwrap();
        i.conn.execute_batch("PRAGMA busy_timeout = 0;").unwrap();
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        i.bind_source("p", "/a", Some("x")).unwrap();
        assert!(i.bind_source("p", "/b", Some("x")).is_err());
        other.execute_batch("COMMIT").unwrap();
        i.bind_source("p", "/b", Some("x")).unwrap();
    }

    #[test]
    fn projects_rebound_at_the_same_time_wait_for_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        SqliteIndex::open(&path).unwrap();
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for n in 0..8 {
                let (path, start) = (&path, &start);
                scope.spawn(move || {
                    let project = format!("p{n}");
                    start.wait();
                    for round in 0..20 {
                        let index = SqliteIndex::open(path).unwrap();
                        index
                            .bind_source(&project, &format!("/{round}"), None)
                            .unwrap();
                    }
                });
            }
        });
    }

    #[test]
    fn a_missing_id_does_not_erase_the_one_on_record() {
        let i = idx();
        i.bind_source("p", "/a", Some("x")).unwrap();
        i.bind_source("p", "/a", None).unwrap();
        warm(&i);
        i.bind_source("p", "/a", Some("y")).unwrap();
        assert!(!is_warm(&i));
    }

    #[test]
    fn the_change_sequence_moves_only_with_the_snapshot() {
        let i = idx();
        assert_eq!(i.change_seq("p").unwrap(), 0);
        let seen = ["a", "a", "b", "a"].map(|hash| i.record_snapshot("p", hash).unwrap());
        assert_eq!(seen, [1, 1, 2, 3]);
    }

    #[test]
    fn round_trips_entries() {
        let i = idx();
        let e = entry("a.md");
        i.apply("p", std::slice::from_ref(&e)).unwrap();
        let v = i.view("p").unwrap();
        assert_eq!(v.entries.len(), 1);
        assert_eq!(v.entries[0].path, "a.md");
        assert_eq!(v.entries[0].uid, e.uid);
    }

    #[test]
    fn apply_replaces_the_whole_project_view() {
        let i = idx();
        i.apply("p", &[entry("a.md"), entry("b.md")]).unwrap();
        i.apply("p", &[entry("c.md")]).unwrap();
        assert_eq!(i.view("p").unwrap().entries.len(), 1);
    }

    /// The delta counterpart to `apply_replaces_the_whole_project_view`:
    /// `apply_upsert` must do the opposite — leave every uid it wasn't
    /// handed alone, including when the batch it's handed is empty (the
    /// no-op-delta case, which `apply` would treat as "wipe everything").
    #[test]
    fn apply_upsert_touches_only_the_given_entries() {
        let i = idx();
        i.apply("p", &[entry("a.md"), entry("b.md")]).unwrap();
        i.apply_upsert("p", &[entry("c.md")]).unwrap();
        assert_eq!(
            i.view("p").unwrap().entries.len(),
            3,
            "a and b must survive an upsert that only mentions c"
        );

        i.apply_upsert("p", &[]).unwrap();
        assert_eq!(
            i.view("p").unwrap().entries.len(),
            3,
            "an empty upsert batch (a no-op delta) must not wipe the project"
        );
    }

    #[test]
    fn legacy_replacement_forces_snapshot_until_timestamp_is_backfilled() {
        let i = idx();
        let a = task(1, "a", "todo", None);
        let b = task(2, "b", "todo", None);
        i.cache_tasks("p", &[a.clone(), b.clone()]).unwrap();
        i.bump_high_water("p", 9).unwrap();
        i.set_cursor("p", &Cursor(b"42".to_vec())).unwrap();
        i.conn
            .execute(
                "DELETE FROM tasks WHERE project = ?1 AND uid = ?2",
                params!["p", a.uid.as_str()],
            )
            .unwrap();
        i.conn.execute("INSERT INTO tasks (project, uid, key_num, key_prefix, title, state, due, priority) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)", params!["p", a.uid.as_str(), a.key.number, a.key.prefix, a.title, a.state, a.due, 1]).unwrap();
        i.set_cursor("p", &Cursor(b"43".to_vec())).unwrap();
        assert_eq!(i.cursor("p").unwrap(), None);
        assert_eq!(i.high_water("p").unwrap(), 9);
        i.cache_tasks_observed(
            "p",
            &[a.clone(), b.clone()],
            &[a.uid.clone()].into_iter().collect(),
        )
        .unwrap();
        let rows = i.list_tasks("p", true, &[]).unwrap();
        assert_eq!(
            rows[0].updated.as_deref(),
            Some(a.updated.to_string().as_str())
        );
        assert_eq!(
            rows[1].updated.as_deref(),
            Some(b.updated.to_string().as_str())
        );
        assert_eq!(i.cursor("p").unwrap(), Some(Cursor(b"43".to_vec())));
    }

    #[test]
    fn cache_rebuild_preserves_an_unobserved_unknown_timestamp() {
        let i = idx();
        let a = task(1, "a", "todo", None);
        let b = task(2, "b", "todo", None);
        i.cache_tasks("p", &[a.clone(), b.clone()]).unwrap();
        i.conn
            .execute(
                "UPDATE tasks SET updated = NULL WHERE project = ?1 AND uid = ?2",
                params!["p", b.uid.as_str()],
            )
            .unwrap();
        i.set_cursor("p", &Cursor(b"42".to_vec())).unwrap();
        i.cache_tasks_observed(
            "p",
            &[a.clone(), b.clone()],
            &[a.uid.clone()].into_iter().collect(),
        )
        .unwrap();
        assert_eq!(i.list_tasks("p", true, &[]).unwrap()[1].updated, None);
        assert_eq!(i.cursor("p").unwrap(), None);
        i.cache_upsert_tasks("p", std::slice::from_ref(&b)).unwrap();
        assert_eq!(i.cursor("p").unwrap(), Some(Cursor(b"42".to_vec())));
    }

    #[test]
    fn high_water_only_ever_increases() {
        let i = idx();
        assert_eq!(i.high_water("p").unwrap(), 0);
        i.bump_high_water("p", 7).unwrap();
        i.bump_high_water("p", 3).unwrap();
        assert_eq!(i.high_water("p").unwrap(), 7);
    }

    #[test]
    fn projects_are_isolated() {
        let i = idx();
        i.apply("a", &[entry("x.md")]).unwrap();
        i.bump_high_water("a", 5).unwrap();
        assert_eq!(i.view("b").unwrap().entries.len(), 0);
        assert_eq!(i.high_water("b").unwrap(), 0);
    }

    #[test]
    fn pending_adoptions_round_trip() {
        let i = idx();
        i.mark_pending("p", "new.md", &Revision::from_raw("r1"), 123)
            .unwrap();
        let v = i.view("p").unwrap();
        assert_eq!(v.pending.get("new.md").unwrap().1, 123);
    }

    #[test]
    fn marking_pending_again_with_the_same_revision_preserves_since_ms() {
        let i = idx();
        i.mark_pending("p", "new.md", &Revision::from_raw("r1"), 100)
            .unwrap();
        // Simulates a later poll (e.g. another `cadet ls`) observing the
        // same, unchanged file — must not restart the grace-period clock.
        i.mark_pending("p", "new.md", &Revision::from_raw("r1"), 999_000)
            .unwrap();
        let v = i.view("p").unwrap();
        assert_eq!(
            v.pending.get("new.md").unwrap().1,
            100,
            "an unchanged revision must not reset since_ms"
        );
    }

    #[test]
    fn marking_pending_with_a_changed_revision_resets_since_ms() {
        let i = idx();
        i.mark_pending("p", "new.md", &Revision::from_raw("r1"), 100)
            .unwrap();
        i.mark_pending("p", "new.md", &Revision::from_raw("r2"), 999_000)
            .unwrap();
        let v = i.view("p").unwrap();
        assert_eq!(
            v.pending.get("new.md").unwrap().1,
            999_000,
            "a genuinely changed revision must restart the grace period"
        );
        assert_eq!(v.pending.get("new.md").unwrap().0, Revision::from_raw("r2"));
    }

    #[test]
    fn clear_wipes_a_project_but_keeps_high_water() {
        let i = idx();
        i.apply("p", &[entry("a.md")]).unwrap();
        i.cache_tasks("p", &[task(1, "x", "todo", None)]).unwrap();
        i.bump_high_water("p", 9).unwrap();
        i.clear("p").unwrap();
        assert_eq!(i.view("p").unwrap().entries.len(), 0);
        assert_eq!(i.list_tasks("p", true, &[]).unwrap().len(), 0);
        assert_eq!(
            i.high_water("p").unwrap(),
            9,
            "high-water must survive an index rebuild"
        );
    }

    #[test]
    fn forget_removes_one_uid_from_every_table_but_leaves_others_untouched() {
        let i = idx();
        let gone = entry("gone.md");
        let other = entry("other.md");
        i.apply("p", &[gone.clone(), other.clone()]).unwrap();
        i.cache_tasks(
            "p",
            &[
                task_with_uid(gone.uid.clone(), 1, "gone"),
                task_with_uid(other.uid.clone(), 2, "other"),
            ],
        )
        .unwrap();
        i.mark_pending_deletion("p", &gone.uid, 100).unwrap();
        i.mark_pending_deletion("p", &other.uid, 100).unwrap();

        i.forget("p", &gone.uid).unwrap();

        let v = i.view("p").unwrap();
        assert!(
            !v.entries.iter().any(|e| e.uid == gone.uid),
            "forget must remove the entries row"
        );
        assert!(
            v.entries.iter().any(|e| e.uid == other.uid),
            "forget must not touch a different uid's entry"
        );
        assert!(!v.pending_deletions.contains_key(&gone.uid));
        assert!(v.pending_deletions.contains_key(&other.uid));

        let tasks = i.list_tasks("p", true, &[]).unwrap();
        assert!(!tasks.iter().any(|t| t.uid == gone.uid.as_str()));
        assert!(tasks.iter().any(|t| t.uid == other.uid.as_str()));
    }

    fn task(num: u32, title: &str, state: &str, due: Option<&str>) -> cadet_core::Task {
        cadet_core::Task {
            uid: TaskUid::generate(),
            key: TaskKey::new("P", num),
            title: title.into(),
            state: state.into(),
            created: jiff::Timestamp::UNIX_EPOCH,
            updated: jiff::Timestamp::UNIX_EPOCH,
            due: due.map(str::to_string),
            priority: Priority::Normal,
            tags: vec![],
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
            fields: Default::default(),
            body: String::new(),
        }
    }

    fn task_with_uid(uid: TaskUid, num: u32, title: &str) -> cadet_core::Task {
        cadet_core::Task {
            uid,
            ..task(num, title, "todo", None)
        }
    }

    #[test]
    fn list_tasks_hides_terminal_states_unless_all_is_set() {
        let i = idx();
        i.cache_tasks(
            "p",
            &[
                task(1, "open", "todo", None),
                task(2, "closed", "done", None),
            ],
        )
        .unwrap();
        let terminal = vec!["done".to_string()];
        assert_eq!(i.list_tasks("p", false, &terminal).unwrap().len(), 1);
        assert_eq!(i.list_tasks("p", true, &terminal).unwrap().len(), 2);
    }

    #[test]
    fn list_tasks_sorts_by_due_then_priority_then_key() {
        let i = idx();
        i.cache_tasks(
            "p",
            &[
                task(3, "no due", "todo", None),
                task(1, "later", "todo", Some("2026-09-01")),
                task(2, "sooner", "todo", Some("2026-08-01")),
            ],
        )
        .unwrap();
        let titles: Vec<_> = i
            .list_tasks("p", true, &[])
            .unwrap()
            .into_iter()
            .map(|t| t.title)
            .collect();
        assert_eq!(
            titles,
            vec!["sooner", "later", "no due"],
            "undated tasks sort last"
        );
    }

    /// Keys are never reused (spec §5), so two live tasks under one key is
    /// always a bug. Before the constraint it was a silent one: `find_by_key`
    /// returned whichever row SQLite yielded first and the other task was
    /// unreachable by `show`/`done`/`mv`/`rm` — the only interface there is.
    #[test]
    fn caching_two_tasks_under_one_key_is_rejected() {
        let i = idx();
        let err = i.cache_tasks(
            "p",
            &[
                task(4, "first", "todo", None),
                task(4, "second", "todo", None),
            ],
        );
        assert!(
            err.is_err(),
            "a duplicate key must be a loud error, not a silently unreachable task"
        );
    }

    #[test]
    fn the_same_key_in_two_projects_is_fine() {
        let i = idx();
        i.cache_tasks("a", &[task(1, "x", "todo", None)]).unwrap();
        i.cache_tasks("b", &[task(1, "y", "todo", None)]).unwrap();
        assert_eq!(i.list_tasks("a", true, &[]).unwrap().len(), 1);
        assert_eq!(i.list_tasks("b", true, &[]).unwrap().len(), 1);
    }

    #[test]
    fn pending_renumbers_round_trip_and_preserve_since_ms() {
        let i = idx();
        i.mark_pending_renumber("p", "a.md", &Revision::from_raw("r1"), 100)
            .unwrap();
        i.mark_pending_renumber("p", "a.md", &Revision::from_raw("r1"), 999_000)
            .unwrap();
        assert_eq!(i.pending_renumbers("p").unwrap()["a.md"].1, 100);
        i.mark_pending_renumber("p", "a.md", &Revision::from_raw("r2"), 999_000)
            .unwrap();
        assert_eq!(i.pending_renumbers("p").unwrap()["a.md"].1, 999_000);
        i.clear_pending_renumber("p", "a.md").unwrap();
        assert!(i.pending_renumbers("p").unwrap().is_empty());
    }

    /// A `pending_deletions` row for a uid `entries` no longer knows is worse
    /// than clutter: it reads as "already mid grace period", so if that uid
    /// ever reappears and vanishes again it is deleted with no grace period
    /// at all.
    #[test]
    fn orphaned_pending_deletions_are_reaped_and_live_ones_are_not() {
        let i = idx();
        let live = entry("live.md");
        let orphan = TaskUid::generate();
        i.apply("p", std::slice::from_ref(&live)).unwrap();
        i.mark_pending_deletion("p", &live.uid, 100).unwrap();
        i.mark_pending_deletion("p", &orphan, 100).unwrap();

        assert_eq!(i.reap_orphans("p", None).unwrap(), 1);
        let v = i.view("p").unwrap();
        assert!(v.pending_deletions.contains_key(&live.uid));
        assert!(!v.pending_deletions.contains_key(&orphan));
    }

    /// The reaper covers all three grace-period tables, not one. Three
    /// near-copies of this rule is how "one half of a symmetric pair fixed,
    /// the other left" kept reproducing in this codebase.
    #[test]
    fn reaping_covers_the_path_keyed_tables_too() {
        let i = idx();
        i.mark_pending("p", "live.md", &Revision::from_raw("r1"), 100)
            .unwrap();
        i.mark_pending("p", "gone.md", &Revision::from_raw("r1"), 100)
            .unwrap();
        i.mark_pending_renumber("p", "live.md", &Revision::from_raw("r1"), 100)
            .unwrap();
        i.mark_pending_renumber("p", "gone.md", &Revision::from_raw("r1"), 100)
            .unwrap();

        let live: std::collections::BTreeSet<String> =
            ["live.md".to_string()].into_iter().collect();
        i.reap_orphans("p", Some(&live)).unwrap();

        let v = i.view("p").unwrap();
        assert!(
            v.pending.contains_key("live.md"),
            "a live path must survive"
        );
        assert!(!v.pending.contains_key("gone.md"));
        let renumbers = i.pending_renumbers("p").unwrap();
        assert!(renumbers.contains_key("live.md"));
        assert!(!renumbers.contains_key("gone.md"));
    }

    /// `pending` holds paths that by definition have no `entries` row yet —
    /// they are awaiting adoption. An incomplete scan is not evidence a path
    /// is gone, and reaping on one would wipe every adoption countdown in
    /// the project, handing each note a fresh 60s wait on every command.
    #[test]
    fn an_incomplete_scan_reaps_nothing_path_keyed() {
        let i = idx();
        i.mark_pending("p", "awaiting.md", &Revision::from_raw("r1"), 100)
            .unwrap();
        i.mark_pending_renumber("p", "awaiting.md", &Revision::from_raw("r1"), 100)
            .unwrap();
        i.reap_orphans("p", None).unwrap();
        assert!(i.view("p").unwrap().pending.contains_key("awaiting.md"));
        assert!(
            i.pending_renumbers("p")
                .unwrap()
                .contains_key("awaiting.md")
        );
    }

    /// `forget` has to clear all five tables. `pending` and
    /// `pending_renumbers` are keyed on path, and a path is reused: leaving
    /// a row behind means whatever file appears there next inherits a
    /// countdown that is already satisfied.
    #[test]
    fn forget_clears_the_path_keyed_tables_for_that_uid_too() {
        let i = idx();
        let gone = entry("gone.md");
        let other = entry("other.md");
        i.apply("p", &[gone.clone(), other.clone()]).unwrap();
        i.mark_pending("p", "gone.md", &Revision::from_raw("r1"), 100)
            .unwrap();
        i.mark_pending("p", "other.md", &Revision::from_raw("r1"), 100)
            .unwrap();
        i.mark_pending_renumber("p", "gone.md", &Revision::from_raw("r1"), 100)
            .unwrap();
        i.mark_pending_renumber("p", "other.md", &Revision::from_raw("r1"), 100)
            .unwrap();

        i.forget("p", &gone.uid).unwrap();

        let v = i.view("p").unwrap();
        assert!(!v.pending.contains_key("gone.md"));
        assert!(
            v.pending.contains_key("other.md"),
            "a different uid's path must be untouched"
        );
        let renumbers = i.pending_renumbers("p").unwrap();
        assert!(!renumbers.contains_key("gone.md"));
        assert!(renumbers.contains_key("other.md"));
    }

    #[test]
    fn reaping_one_project_leaves_another_alone() {
        let i = idx();
        let orphan = TaskUid::generate();
        i.mark_pending_deletion("a", &orphan, 100).unwrap();
        i.mark_pending_deletion("b", &orphan, 100).unwrap();
        i.reap_orphans("a", None).unwrap();
        assert!(i.view("a").unwrap().pending_deletions.is_empty());
        assert!(i.view("b").unwrap().pending_deletions.contains_key(&orphan));
    }

    #[test]
    fn find_by_key_returns_one_task_or_none() {
        let i = idx();
        i.cache_tasks("p", &[task(4, "target", "todo", None)])
            .unwrap();
        assert_eq!(
            i.find_by_key("p", &TaskKey::new("P", 4))
                .unwrap()
                .unwrap()
                .title,
            "target"
        );
        assert!(i.find_by_key("p", &TaskKey::new("P", 9)).unwrap().is_none());
    }

    #[test]
    fn a_cursor_round_trips_and_is_absent_until_set() {
        let ix = SqliteIndex::open_in_memory().unwrap();
        assert_eq!(ix.cursor("p").unwrap(), None);
        ix.set_cursor("p", &Cursor(b"42".to_vec())).unwrap();
        assert_eq!(ix.cursor("p").unwrap(), Some(Cursor(b"42".to_vec())));
        ix.set_cursor("p", &Cursor(b"43".to_vec())).unwrap();
        assert_eq!(ix.cursor("p").unwrap(), Some(Cursor(b"43".to_vec())));
    }

    #[test]
    fn clearing_a_project_drops_its_cursor() {
        let ix = SqliteIndex::open_in_memory().unwrap();
        ix.set_cursor("p", &Cursor(b"42".to_vec())).unwrap();
        ix.clear("p").unwrap();
        assert_eq!(
            ix.cursor("p").unwrap(),
            None,
            "a cleared index must force a full snapshot, not resume from a stale cursor"
        );
    }

    #[test]
    fn cache_upsert_tasks_leaves_other_cached_tasks_alone() {
        let i = idx();
        i.cache_tasks(
            "p",
            &[task(1, "a", "todo", None), task(2, "b", "todo", None)],
        )
        .unwrap();
        let before = i.list_tasks("p", true, &[]).unwrap();
        // `cache_upsert_tasks` matches on uid, so it has to reuse the uid
        // already in the cache rather than minting a fresh one.
        let b_uid = TaskUid::parse(&before.iter().find(|t| t.title == "b").unwrap().uid).unwrap();
        let mut updated = task_with_uid(b_uid, 2, "b updated");
        updated.state = "doing".into();

        i.cache_upsert_tasks("p", &[updated]).unwrap();

        let after = i.list_tasks("p", true, &[]).unwrap();
        assert_eq!(after.len(), 2, "the untouched task must survive");
        assert!(after.iter().any(|t| t.title == "a"));
        let b_after = after.iter().find(|t| t.title == "b updated").unwrap();
        assert_eq!(b_after.state, "doing");
    }

    /// `insert_one` must clear a uid's tags before re-inserting, or a task
    /// that loses a tag keeps it in the cache forever.
    #[test]
    fn cache_upsert_tasks_drops_a_tag_the_task_no_longer_has() {
        let i = idx();
        let uid = TaskUid::generate();
        let mut first = task_with_uid(uid.clone(), 1, "t");
        first.tags = vec!["a".into(), "b".into()];
        i.cache_tasks("p", &[first]).unwrap();
        assert_eq!(i.list_tasks("p", true, &[]).unwrap()[0].tags.len(), 2);

        let mut second = task_with_uid(uid, 1, "t");
        second.tags = vec!["a".into()];
        i.cache_upsert_tasks("p", &[second]).unwrap();

        let after = i.list_tasks("p", true, &[]).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].tags, vec!["a".to_string()]);
    }

    #[test]
    fn cache_tasks_replaces_rather_than_accumulating() {
        let i = idx();
        i.cache_tasks(
            "p",
            &[task(1, "a", "todo", None), task(2, "b", "todo", None)],
        )
        .unwrap();
        i.cache_tasks("p", &[task(1, "a", "todo", None)]).unwrap();
        assert_eq!(i.list_tasks("p", true, &[]).unwrap().len(), 1);
    }

    #[test]
    fn a_failed_cache_replacement_keeps_the_previous_cache() {
        let i = idx();
        i.cache_tasks("p", &[task(1, "original", "todo", None)])
            .unwrap();
        let replacements = [
            task(2, "first replacement", "todo", None),
            task(2, "duplicate key", "todo", None),
        ];

        assert!(i.cache_tasks("p", &replacements).is_err());

        let tasks = i.list_tasks("p", true, &[]).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].title, "original");
    }

    #[test]
    fn high_water_propagates_a_real_error_instead_of_returning_zero() {
        let i = idx();
        i.conn.execute_batch("DROP TABLE high_water;").unwrap();
        assert!(
            i.high_water("p").is_err(),
            "a real SQL error must not be reported as high_water 0"
        );
    }

    #[test]
    fn clear_pending_removes_only_the_named_path() {
        let i = idx();
        i.mark_pending("p", "a.md", &Revision::from_raw("r1"), 100)
            .unwrap();
        i.mark_pending("p", "b.md", &Revision::from_raw("r1"), 100)
            .unwrap();
        i.clear_pending("p", "a.md").unwrap();
        let v = i.view("p").unwrap();
        assert!(!v.pending.contains_key("a.md"));
        assert!(v.pending.contains_key("b.md"));
    }

    #[test]
    fn a_reused_path_does_not_inherit_a_stale_pending_timestamp() {
        let i = idx();
        i.mark_pending("p", "new.md", &Revision::from_raw("r1"), 0)
            .unwrap();
        i.clear_pending("p", "new.md").unwrap();
        i.mark_pending("p", "new.md", &Revision::from_raw("r2"), 500_000)
            .unwrap();
        let v = i.view("p").unwrap();
        assert_eq!(v.pending.get("new.md").unwrap().1, 500_000);
    }

    #[test]
    fn opening_pre_dependency_index_and_upserting_links() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let ix = SqliteIndex::open(&path).unwrap();
        let mut item = task(1, "existing", "todo", None);
        ix.cache_tasks("p", &[item.clone()]).unwrap();
        ix.set_cursor("p", &Cursor(b"4".to_vec())).unwrap();
        ix.conn
            .execute_batch("DROP TABLE task_dependencies")
            .unwrap();
        drop(ix);

        let ix = SqliteIndex::open(&path).unwrap();
        assert_eq!(ix.cursor("p").unwrap(), None);
        let found = ix.find_by_key("p", &item.key).unwrap().unwrap();
        assert_eq!(found.uid, item.uid.as_str());
        assert!(found.depends_on.is_empty());
        item.depends_on = vec![TaskUid::generate().as_str().to_string()];
        ix.cache_upsert_tasks("p", &[item.clone()]).unwrap();
        assert_eq!(
            ix.find_by_key("p", &item.key).unwrap().unwrap().depends_on,
            item.depends_on
        );
        item.depends_on.clear();
        ix.cache_upsert_tasks("p", &[item.clone()]).unwrap();
        assert!(
            ix.find_by_key("p", &item.key)
                .unwrap()
                .unwrap()
                .depends_on
                .is_empty()
        );
    }

    #[test]
    fn cached_tasks_round_trip_tags_and_custom_fields() {
        let ix = SqliteIndex::open_in_memory().unwrap();
        let mut t = Task {
            uid: TaskUid::generate(),
            key: TaskKey::new("T", 1),
            title: "with extras".into(),
            state: "todo".into(),
            created: "2026-08-02T00:00:00Z".parse().unwrap(),
            updated: "2026-08-02T00:00:00Z".parse().unwrap(),
            due: None,
            priority: Priority::Normal,
            tags: vec!["home".into(), "errand".into()],
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
            fields: BTreeMap::new(),
            body: String::new(),
        };
        t.fields.insert("estimate".into(), FieldValue::Int(3));
        t.fields
            .insert("area".into(), FieldValue::Str("kitchen".into()));

        ix.cache_tasks("p", &[t.clone()]).unwrap();

        let got = ix.list_tasks("p", true, &[]).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].tags, vec!["home".to_string(), "errand".to_string()]);
        assert_eq!(got[0].fields.get("estimate"), Some(&FieldValue::Int(3)));
        assert_eq!(
            got[0].fields.get("area"),
            Some(&FieldValue::Str("kitchen".into()))
        );

        let one = ix.find_by_key("p", &TaskKey::new("T", 1)).unwrap().unwrap();
        assert_eq!(one.tags, vec!["home".to_string(), "errand".to_string()]);
        assert_eq!(one.fields.get("estimate"), Some(&FieldValue::Int(3)));
    }

    #[test]
    fn recaching_replaces_tags_and_fields_rather_than_accumulating() {
        let ix = SqliteIndex::open_in_memory().unwrap();
        let uid = TaskUid::generate();
        let mk = |tags: Vec<String>| Task {
            uid: uid.clone(),
            key: TaskKey::new("T", 1),
            title: "t".into(),
            state: "todo".into(),
            created: "2026-08-02T00:00:00Z".parse().unwrap(),
            updated: "2026-08-02T00:00:00Z".parse().unwrap(),
            due: None,
            priority: Priority::Normal,
            tags,
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
            fields: BTreeMap::new(),
            body: String::new(),
        };
        ix.cache_tasks("p", &[mk(vec!["a".into(), "b".into()])])
            .unwrap();
        ix.cache_tasks("p", &[mk(vec!["c".into()])]).unwrap();
        let got = ix.list_tasks("p", true, &[]).unwrap();
        assert_eq!(got[0].tags, vec!["c".to_string()]);
    }

    #[test]
    fn forget_clears_the_tag_and_field_tables_too() {
        let i = idx();
        let gone = entry("gone.md");
        i.apply("p", std::slice::from_ref(&gone)).unwrap();
        let mut t = task_with_uid(gone.uid.clone(), 1, "gone");
        t.tags = vec!["a".into(), "b".into()];
        t.fields.insert("x".into(), FieldValue::Int(1));
        i.cache_tasks("p", &[t]).unwrap();

        i.forget("p", &gone.uid).unwrap();

        let tag_count: i64 = i
            .conn
            .query_row(
                "SELECT COUNT(*) FROM task_tags WHERE project = 'p' AND uid = ?1",
                params![gone.uid.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        let field_count: i64 = i
            .conn
            .query_row(
                "SELECT COUNT(*) FROM task_fields WHERE project = 'p' AND uid = ?1",
                params![gone.uid.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tag_count, 0, "forget must remove the uid's tags too");
        assert_eq!(field_count, 0, "forget must remove the uid's fields too");
    }

    #[test]
    fn cache_forget_tasks_drops_the_cached_row_but_keeps_the_identity() {
        let i = idx();
        let kept = entry("kept.md");
        let forgotten = entry("forgotten.md");
        i.apply("p", &[kept.clone(), forgotten.clone()]).unwrap();
        let mut t = task_with_uid(forgotten.uid.clone(), 1, "forgotten");
        t.tags = vec!["a".into()];
        t.fields.insert("x".into(), FieldValue::Int(1));
        i.cache_tasks("p", &[t, task_with_uid(kept.uid.clone(), 2, "kept")])
            .unwrap();

        i.cache_forget_tasks("p", std::slice::from_ref(&forgotten.uid))
            .unwrap();

        let after = i.list_tasks("p", true, &[]).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].title, "kept");
        let tag_count: i64 = i
            .conn
            .query_row(
                "SELECT COUNT(*) FROM task_tags WHERE project = 'p' AND uid = ?1",
                params![forgotten.uid.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tag_count, 0);
        let entries = i.view("p").unwrap().entries;
        assert!(
            entries.iter().any(|e| e.uid == forgotten.uid),
            "forgetting a cached row must leave the identity record standing"
        );
    }

    #[test]
    fn cache_forget_tasks_leaves_another_projects_row_alone() {
        let i = idx();
        let shared = entry("shared.md");
        i.apply("p", std::slice::from_ref(&shared)).unwrap();
        i.apply("q", std::slice::from_ref(&shared)).unwrap();
        i.cache_tasks("p", &[task_with_uid(shared.uid.clone(), 1, "in p")])
            .unwrap();
        i.cache_tasks("q", &[task_with_uid(shared.uid.clone(), 1, "in q")])
            .unwrap();

        i.cache_forget_tasks("p", std::slice::from_ref(&shared.uid))
            .unwrap();

        assert_eq!(i.list_tasks("p", true, &[]).unwrap().len(), 0);
        let q = i.list_tasks("q", true, &[]).unwrap();
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].title, "in q");
    }

    #[test]
    fn clear_wipes_the_tag_and_field_tables_too() {
        let i = idx();
        let mut t = task(1, "x", "todo", None);
        t.tags = vec!["a".into()];
        t.fields.insert("y".into(), FieldValue::Str("z".into()));
        i.cache_tasks("p", &[t]).unwrap();

        i.clear("p").unwrap();

        let tag_count: i64 = i
            .conn
            .query_row(
                "SELECT COUNT(*) FROM task_tags WHERE project = 'p'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let field_count: i64 = i
            .conn
            .query_row(
                "SELECT COUNT(*) FROM task_fields WHERE project = 'p'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tag_count, 0, "clear must wipe tags too");
        assert_eq!(field_count, 0, "clear must wipe fields too");
    }

    #[test]
    fn list_field_round_trips_a_single_empty_string_element() {
        let (kind, encoded) = encode_field(&FieldValue::List(vec!["".into()]));
        assert_eq!(
            decode_field(kind, &encoded),
            FieldValue::List(vec!["".into()]),
            "a list containing exactly one empty string must not decode as an empty list"
        );
    }

    #[test]
    fn list_field_round_trips_empty_elements_interspersed_with_non_empty_ones() {
        let items = vec!["a".to_string(), "".to_string(), "b".to_string()];
        let (kind, encoded) = encode_field(&FieldValue::List(items.clone()));
        assert_eq!(decode_field(kind, &encoded), FieldValue::List(items));
    }

    #[test]
    fn list_field_round_trips_the_empty_list() {
        let (kind, encoded) = encode_field(&FieldValue::List(vec![]));
        assert_eq!(decode_field(kind, &encoded), FieldValue::List(vec![]));
    }

    #[test]
    fn migrates_legacy_tasks_table_clearing_tasks_and_cursors_but_keeping_high_water() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE tasks (
                 project TEXT NOT NULL,
                 uid TEXT NOT NULL,
                 key_num INTEGER NOT NULL,
                 key_prefix TEXT NOT NULL,
                 title TEXT NOT NULL,
                 state TEXT NOT NULL,
                 due TEXT,
                 priority INTEGER NOT NULL,
                 PRIMARY KEY (project, uid)
             );
             CREATE TABLE high_water (project TEXT PRIMARY KEY, value INTEGER NOT NULL);
             CREATE TABLE cursors (project TEXT PRIMARY KEY, cursor BLOB NOT NULL);
             INSERT INTO tasks VALUES ('p', '01ARZ3NDEKTSV4RRFFQ69G5FAV', 1, 'P', 'old', 'todo', NULL, 1);
             INSERT INTO high_water VALUES ('p', 42);
             INSERT INTO cursors VALUES ('p', X'31');",
        )
        .unwrap();
        drop(conn);

        let ix = SqliteIndex::open(&path).unwrap();
        let uid = TaskUid::parse("01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
        assert_eq!(ix.get_cached_task("p", &uid).unwrap(), None);
        assert!(ix.list_cached_tasks("p").unwrap().is_empty());
        assert_eq!(ix.cursor("p").unwrap(), None);
        assert_eq!(ix.high_water("p").unwrap(), 42);
    }

    #[test]
    fn full_task_and_project_config_round_trip_and_purge() {
        let ix = idx();
        let uid = TaskUid::generate();
        let dep = TaskUid::generate();
        let dup = TaskUid::generate();
        let mut t = Task {
            uid: uid.clone(),
            key: TaskKey::new("P", 7),
            title: "full task".into(),
            state: "doing".into(),
            created: "2026-08-01T10:20:30Z".parse().unwrap(),
            updated: "2026-08-02T11:22:33Z".parse().unwrap(),
            due: Some("2026-09-10".into()),
            priority: Priority::High,
            tags: vec!["alpha".into(), "beta".into()],
            renumbered_from: Some(TaskKey::new("OLD", 2)),
            possible_duplicate_of: Some(dup),
            depends_on: vec![dep.as_str().to_string()],
            parent: None,
            fields: BTreeMap::new(),
            body: "line 1\nline 2\n".into(),
        };
        t.fields
            .insert("owner".into(), FieldValue::Str("niels".into()));
        t.fields.insert("points".into(), FieldValue::Int(5));

        ix.cache_tasks("p", std::slice::from_ref(&t)).unwrap();
        ix.bump_high_water("p", 7).unwrap();
        ix.cache_project_config("p", "[project]\nid = \"p\"\n")
            .unwrap();
        ix.cache_project_config("q", "[project]\nid = \"q\"\n")
            .unwrap();

        assert_eq!(ix.get_cached_task("p", &uid).unwrap(), Some(t.clone()));
        assert_eq!(ix.list_cached_tasks("p").unwrap(), vec![t]);
        assert_eq!(
            ix.cached_project_config("p").unwrap().as_deref(),
            Some("[project]\nid = \"p\"\n")
        );

        ix.purge_project("p").unwrap();
        assert_eq!(ix.get_cached_task("p", &uid).unwrap(), None);
        assert_eq!(ix.high_water("p").unwrap(), 0);
        assert_eq!(ix.cached_project_config("p").unwrap(), None);
        assert_eq!(
            ix.cached_project_config("q").unwrap().as_deref(),
            Some("[project]\nid = \"q\"\n")
        );
    }

    #[test]
    fn migrates_partial_legacy_tasks_table_and_clears_child_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE tasks (
                 project TEXT NOT NULL,
                 uid TEXT NOT NULL,
                 key_num INTEGER NOT NULL,
                 key_prefix TEXT NOT NULL,
                 title TEXT NOT NULL,
                 state TEXT NOT NULL,
                 due TEXT,
                 priority INTEGER NOT NULL,
                 body TEXT NOT NULL DEFAULT '',
                 created TEXT NOT NULL DEFAULT '',
                 PRIMARY KEY (project, uid)
             );
             CREATE TABLE task_tags (
                 project TEXT NOT NULL,
                 uid TEXT NOT NULL,
                 ord INTEGER NOT NULL,
                 tag TEXT NOT NULL,
                 PRIMARY KEY (project, uid, ord)
             );
             CREATE TABLE task_fields (
                 project TEXT NOT NULL,
                 uid TEXT NOT NULL,
                 name TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 value TEXT NOT NULL,
                 PRIMARY KEY (project, uid, name)
             );
             CREATE TABLE task_dependencies (
                 project TEXT NOT NULL,
                 uid TEXT NOT NULL,
                 ord INTEGER NOT NULL,
                 prerequisite TEXT NOT NULL,
                 PRIMARY KEY (project, uid, ord)
             );
             CREATE TABLE high_water (project TEXT PRIMARY KEY, value INTEGER NOT NULL);
             CREATE TABLE cursors (project TEXT PRIMARY KEY, cursor BLOB NOT NULL);
             INSERT INTO tasks VALUES ('p', '01ARZ3NDEKTSV4RRFFQ69G5FAV', 1, 'P', 'old', 'todo', NULL, 1, '', '');
             INSERT INTO task_tags VALUES ('p', '01ARZ3NDEKTSV4RRFFQ69G5FAV', 0, 'ops');
             INSERT INTO task_fields VALUES ('p', '01ARZ3NDEKTSV4RRFFQ69G5FAV', 'area', 'str', 'api');
             INSERT INTO task_dependencies VALUES ('p', '01ARZ3NDEKTSV4RRFFQ69G5FAV', 0, '01ARZ3NDEKTSV4RRFFQ69G5FAW');
             INSERT INTO high_water VALUES ('p', 19);
             INSERT INTO cursors VALUES ('p', X'31');",
        )
        .unwrap();
        drop(conn);

        let ix = SqliteIndex::open(&path).unwrap();
        assert!(ix.list_cached_tasks("p").unwrap().is_empty());
        assert_eq!(ix.cursor("p").unwrap(), None);
        assert_eq!(ix.high_water("p").unwrap(), 19);
        for table in ["task_tags", "task_fields", "task_dependencies"] {
            let count: i64 = ix
                .conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE project = 'p'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 0, "{table} must be cleared on migration");
        }
    }

    #[test]
    fn cached_task_reads_return_malformed_on_corrupt_columns() {
        let valid_uid = TaskUid::generate();
        let cases = [
            (
                "bad-uid",
                1i64,
                "2026-08-01T10:20:30Z",
                "2026-08-01T10:20:30Z",
                None,
                None,
            ),
            (
                valid_uid.as_str(),
                -1i64,
                "2026-08-01T10:20:30Z",
                "2026-08-01T10:20:30Z",
                None,
                None,
            ),
            (
                valid_uid.as_str(),
                1i64,
                "not-a-timestamp",
                "2026-08-01T10:20:30Z",
                None,
                None,
            ),
            (
                valid_uid.as_str(),
                1i64,
                "2026-08-01T10:20:30Z",
                "not-a-timestamp",
                None,
                None,
            ),
            (
                valid_uid.as_str(),
                1i64,
                "2026-08-01T10:20:30Z",
                "2026-08-01T10:20:30Z",
                Some("bad-key"),
                None,
            ),
            (
                valid_uid.as_str(),
                1i64,
                "2026-08-01T10:20:30Z",
                "2026-08-01T10:20:30Z",
                None,
                Some("bad-dup-uid"),
            ),
        ];

        for (uid, key_num, created, updated, renumbered_from, possible_duplicate_of) in cases {
            let ix = idx();
            ix.conn
                .execute(
                    "INSERT INTO tasks (project, uid, key_num, key_prefix, title, state, due, priority,
                                        body, created, updated, renumbered_from, possible_duplicate_of)
                     VALUES ('p', ?1, ?2, 'P', 't', 'todo', NULL, 1, '', ?3, ?4, ?5, ?6)",
                    params![uid, key_num, created, updated, renumbered_from, possible_duplicate_of],
                )
                .unwrap();
            assert!(matches!(
                ix.list_cached_tasks("p"),
                Err(IndexError::Malformed(_))
            ));
            if let Some(parsed_uid) = TaskUid::parse(uid) {
                assert!(matches!(
                    ix.get_cached_task("p", &parsed_uid),
                    Err(IndexError::Malformed(_))
                ));
            }
        }
    }

    #[test]
    fn earliest_pending_since_ms_returns_minimum_across_pending_tables() {
        let i = idx();
        assert_eq!(i.earliest_pending_since_ms("p").unwrap(), None);

        let uid = TaskUid::generate();
        i.mark_pending("other", "x.md", &Revision::from_raw("r1"), 1)
            .unwrap();
        assert_eq!(i.earliest_pending_since_ms("p").unwrap(), None);

        i.mark_pending("p", "a.md", &Revision::from_raw("r1"), 500)
            .unwrap();
        assert_eq!(i.earliest_pending_since_ms("p").unwrap(), Some(500));

        i.mark_pending_renumber("p", "b.md", &Revision::from_raw("r1"), 300)
            .unwrap();
        assert_eq!(i.earliest_pending_since_ms("p").unwrap(), Some(300));

        i.mark_pending_deletion("p", &uid, 100).unwrap();
        assert_eq!(i.earliest_pending_since_ms("p").unwrap(), Some(100));

        i.clear_pending_deletion("p", &uid).unwrap();
        assert_eq!(i.earliest_pending_since_ms("p").unwrap(), Some(300));
    }

    #[test]
    fn file_backed_index_enables_wal_and_busy_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let ix = SqliteIndex::open(&dir.path().join("index.db")).unwrap();
        let mode: String = ix
            .conn
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .unwrap();
        let timeout: i64 = ix
            .conn
            .query_row("PRAGMA busy_timeout;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        assert_eq!(timeout, 5_000);
    }

    #[test]
    fn concurrent_opens_on_missing_index_succeed() {
        let dir = tempfile::tempdir().unwrap();
        for round in 0..50 {
            let path = dir.path().join(format!("index-{round}.db"));
            let start = std::sync::Barrier::new(8);
            std::thread::scope(|scope| {
                for _ in 0..8 {
                    let (path, start) = (&path, &start);
                    scope.spawn(move || {
                        start.wait();
                        let ix = SqliteIndex::open(path).unwrap();
                        let mode: String = ix
                            .conn
                            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
                            .unwrap();
                        let timeout: i64 = ix
                            .conn
                            .query_row("PRAGMA busy_timeout;", [], |r| r.get(0))
                            .unwrap();
                        assert_eq!(mode.to_ascii_lowercase(), "wal");
                        assert_eq!(timeout, 5_000);
                    });
                }
            });
        }
    }

    #[test]
    fn open_on_held_exclusive_lock_fails_within_busy_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locked.db");
        let holder = Connection::open(&path).unwrap();
        holder.execute_batch("BEGIN EXCLUSIVE;").unwrap();

        let started = Instant::now();
        let err = match SqliteIndex::open(&path) {
            Ok(_) => panic!("expected open to fail while exclusive lock is held"),
            Err(err) => err,
        };
        let elapsed = started.elapsed();

        assert!(
            matches!(
                err,
                IndexError::Sqlite(ref sqlite_err)
                    if sqlite_err.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
            ),
            "expected SQLITE_BUSY, got {err:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(4_500) && elapsed < Duration::from_millis(8_000),
            "expected wait near 5s busy_timeout, waited {elapsed:?}"
        );

        holder.execute_batch("COMMIT;").unwrap();
    }

    #[test]
    fn open_on_held_immediate_lock_fails_within_busy_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locked-immediate.db");
        let holder = Connection::open(&path).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let started = Instant::now();
        let err = match SqliteIndex::open(&path) {
            Ok(_) => panic!("expected open to fail while immediate lock is held"),
            Err(err) => err,
        };
        let elapsed = started.elapsed();

        assert!(
            matches!(
                err,
                IndexError::Sqlite(ref sqlite_err)
                    if sqlite_err.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
            ),
            "expected SQLITE_BUSY, got {err:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(4_500) && elapsed < Duration::from_millis(8_000),
            "expected wait near 5s busy_timeout, waited {elapsed:?}"
        );

        holder.execute_batch("COMMIT;").unwrap();
    }

    #[test]
    fn a_listing_remembers_projects_the_source_stopped_listing() {
        let index = SqliteIndex::open_in_memory().unwrap();
        let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        let saved = |id: &str, listed| SavedProject {
            id: id.into(),
            listed,
            storage: None,
            status: if listed {
                SavedProjectStatus::Listed
            } else {
                SavedProjectStatus::Unlisted
            },
            provider_id: Some(id.into()),
            display_name: None,
            capabilities: SourceCapabilities::full(),
        };
        assert_eq!(index.listing("studio", "http://a").unwrap(), None);

        index
            .record_listing("studio", "http://a", &ids(&["fleet", "notes"]), 1)
            .unwrap();
        index
            .record_listing("studio", "http://a", &ids(&["fleet"]), 2)
            .unwrap();
        index
            .record_listing("other", "http://b", &ids(&["fleet"]), 3)
            .unwrap();
        assert_eq!(
            index.listing("studio", "http://a").unwrap(),
            Some(SavedListing {
                synced_ms: 2,
                server_version: None,
                provider: "cadet".into(),
                account_id: None,
                completeness: SavedListingCompleteness::Complete,
                checkpoint: None,
                capabilities: SourceCapabilities::full(),
                projects: vec![saved("fleet", true), saved("notes", false)],
            })
        );

        assert_eq!(index.listing("studio", "http://c").unwrap(), None);
        index.record_sync("studio/work", 3).unwrap();
        index.record_sync("other/fleet", 3).unwrap();
        index
            .record_listing("studio", "http://c", &ids(&["work"]), 4)
            .unwrap();
        assert_eq!(index.last_sync("studio/work").unwrap(), None);
        assert_eq!(index.last_sync("other/fleet").unwrap(), Some(3));
        index.bind_source("studio/fleet", "remote:x", None).unwrap();
        index
            .bind_source("studio2/fleet", "remote:x", None)
            .unwrap();
        assert_eq!(
            index.source_project_ids("studio").unwrap(),
            ["studio/fleet", "studio/work"]
        );

        index.forget_listing("studio").unwrap();
        assert_eq!(index.listing("studio", "http://c").unwrap(), None);
        assert_eq!(index.source_project_ids("other").unwrap(), ["other/fleet"]);
    }

    #[test]
    fn migrates_pre_metadata_source_tables_without_losing_cached_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-index.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE source_listings (
                     source TEXT PRIMARY KEY,
                     url TEXT NOT NULL,
                     synced_ms INTEGER NOT NULL
                 );
                 CREATE TABLE source_projects (
                     source TEXT NOT NULL,
                     project TEXT NOT NULL,
                     listed INTEGER NOT NULL,
                     PRIMARY KEY (source, project)
                 );
                 INSERT INTO source_listings (source, url, synced_ms) VALUES ('studio', 'http://a', 10);
                 INSERT INTO source_projects (source, project, listed) VALUES ('studio', 'work', 1);",
            )
            .unwrap();
        }

        let index = SqliteIndex::open(&path).unwrap();
        assert_eq!(
            index.listing("studio", "http://a").unwrap(),
            Some(SavedListing {
                synced_ms: 10,
                server_version: None,
                provider: "cadet".into(),
                account_id: None,
                completeness: SavedListingCompleteness::Complete,
                checkpoint: None,
                capabilities: SourceCapabilities::full(),
                projects: vec![SavedProject {
                    id: "work".into(),
                    listed: true,
                    storage: None,
                    status: SavedProjectStatus::Listed,
                    provider_id: None,
                    display_name: None,
                    capabilities: SourceCapabilities::full(),
                }],
            })
        );

        index
            .record_source_listing(
                "studio",
                "http://a",
                Some("0.1.0+abc1234"),
                &[("work", Some("markdown")), ("base", Some("sqlite"))],
                20,
            )
            .unwrap();
        index
            .record_source_listing(
                "studio",
                "http://a",
                Some("0.1.0+abc1234"),
                &[("base", Some("sqlite"))],
                30,
            )
            .unwrap();
        assert_eq!(
            index.listing("studio", "http://a").unwrap(),
            Some(SavedListing {
                synced_ms: 30,
                server_version: Some("0.1.0+abc1234".into()),
                provider: "cadet".into(),
                account_id: None,
                completeness: SavedListingCompleteness::Complete,
                checkpoint: None,
                capabilities: SourceCapabilities::full(),
                projects: vec![
                    SavedProject {
                        id: "base".into(),
                        listed: true,
                        storage: Some("sqlite".into()),
                        status: SavedProjectStatus::Listed,
                        provider_id: Some("base".into()),
                        display_name: None,
                        capabilities: SourceCapabilities::full(),
                    },
                    SavedProject {
                        id: "work".into(),
                        listed: false,
                        storage: Some("markdown".into()),
                        status: SavedProjectStatus::Unlisted,
                        provider_id: Some("work".into()),
                        display_name: None,
                        capabilities: SourceCapabilities::full(),
                    },
                ],
            })
        );

        index
            .record_source_listing("studio", "http://b", None, &[("solo", None)], 40)
            .unwrap();
        assert_eq!(
            index.listing("studio", "http://b").unwrap(),
            Some(SavedListing {
                synced_ms: 40,
                server_version: None,
                provider: "cadet".into(),
                account_id: None,
                completeness: SavedListingCompleteness::Complete,
                checkpoint: None,
                capabilities: SourceCapabilities::full(),
                projects: vec![SavedProject {
                    id: "solo".into(),
                    listed: true,
                    storage: None,
                    status: SavedProjectStatus::Listed,
                    provider_id: Some("solo".into()),
                    display_name: None,
                    capabilities: SourceCapabilities::full(),
                }],
            })
        );
    }

    #[test]
    fn remote_storage_round_trips_and_clears_on_rebind_and_purge() {
        let index = SqliteIndex::open_in_memory().unwrap();
        index.bind_source("p", "remote:http://a", None).unwrap();
        index.record_remote_storage("p", Some("markdown")).unwrap();
        assert_eq!(
            index.remote_storage("p").unwrap().as_deref(),
            Some("markdown")
        );

        index.bind_source("p", "remote:http://b", None).unwrap();
        assert_eq!(index.remote_storage("p").unwrap(), None);

        index.record_remote_storage("p", Some("sqlite")).unwrap();
        index.purge_project("p").unwrap();
        assert_eq!(index.remote_storage("p").unwrap(), None);

        index
            .record_source_listing(
                "studio",
                "http://a",
                Some("0.1.0+abc"),
                &[("work", Some("markdown")), ("old", None)],
                10,
            )
            .unwrap();
        assert_eq!(
            index
                .source_project_storage("studio", "http://a", "work")
                .unwrap()
                .as_deref(),
            Some("markdown")
        );
        assert_eq!(
            index
                .source_project_storage("studio", "http://a", "old")
                .unwrap(),
            None
        );
        assert_eq!(
            index
                .source_project_storage("studio", "http://b", "work")
                .unwrap(),
            None
        );
    }

    #[test]
    fn a_project_bound_to_another_place_loses_its_cached_config_and_sync_time() {
        let index = SqliteIndex::open_in_memory().unwrap();
        index.bind_source("p", "remote:http://a", None).unwrap();
        index.cache_project_config("p", "old").unwrap();
        index.record_sync("p", 7).unwrap();
        index.bind_source("p", "remote:http://a", None).unwrap();
        assert_eq!(index.last_sync("p").unwrap(), Some(7));

        index.bind_source("p", "remote:http://b", None).unwrap();
        assert_eq!(index.last_sync("p").unwrap(), None);
        assert_eq!(index.cached_project_config("p").unwrap(), None);
    }

    #[test]
    fn has_key_prefix_matches_case_insensitively_within_project() {
        let index = SqliteIndex::open_in_memory().unwrap();
        let task = Task {
            uid: TaskUid::generate(),
            key: TaskKey::new("WRK", 1),
            title: "Work".into(),
            state: "todo".into(),
            created: jiff::Timestamp::UNIX_EPOCH,
            updated: jiff::Timestamp::UNIX_EPOCH,
            due: None,
            priority: Priority::Normal,
            tags: Vec::new(),
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
            fields: BTreeMap::new(),
            body: String::new(),
        };
        index.cache_tasks("work", &[task]).unwrap();
        assert!(index.has_key_prefix("work", "WRK").unwrap());
        assert!(index.has_key_prefix("work", "wrk").unwrap());
        assert!(!index.has_key_prefix("work", "OTH").unwrap());
        assert!(!index.has_key_prefix("other", "WRK").unwrap());
    }

    #[test]
    fn projects_with_key_returns_sorted_projects_holding_exact_key() {
        let index = SqliteIndex::open_in_memory().unwrap();
        let make = |prefix: &str, num: u32| Task {
            uid: TaskUid::generate(),
            key: TaskKey::new(prefix, num),
            title: "Task".into(),
            state: "todo".into(),
            created: jiff::Timestamp::UNIX_EPOCH,
            updated: jiff::Timestamp::UNIX_EPOCH,
            due: None,
            priority: Priority::Normal,
            tags: Vec::new(),
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
            fields: BTreeMap::new(),
            body: String::new(),
        };
        index.cache_tasks("zeta", &[make("OLD", 1)]).unwrap();
        index
            .cache_tasks("alpha", &[make("OLD", 1), make("OLD", 2)])
            .unwrap();
        index.cache_tasks("other", &[make("OLD", 2)]).unwrap();

        assert_eq!(
            index.projects_with_key(&TaskKey::new("OLD", 1)).unwrap(),
            vec!["alpha".to_string(), "zeta".to_string()]
        );
        assert_eq!(
            index.projects_with_key(&TaskKey::new("OLD", 2)).unwrap(),
            vec!["alpha".to_string(), "other".to_string()]
        );
        assert!(
            index
                .projects_with_key(&TaskKey::new("OLD", 9))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn custom_priorities_sort_by_live_config_rank_without_stale_sort_values() {
        let index = SqliteIndex::open_in_memory().unwrap();
        let make = |num: u32, prio: &str| Task {
            uid: TaskUid::generate(),
            key: TaskKey::new("P", num),
            title: format!("Task {num}"),
            state: "todo".into(),
            created: jiff::Timestamp::UNIX_EPOCH,
            updated: jiff::Timestamp::UNIX_EPOCH,
            due: None,
            priority: Priority::from(prio.to_string()),
            tags: Vec::new(),
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
            fields: BTreeMap::new(),
            body: String::new(),
        };
        let cfg_a = r#"
[project]
id = "p"
name = "P"
prefix = "P"
[workflow]
states = ["todo", "done"]
initial = "todo"
terminal = ["done"]
[priorities]
values = ["max", "high", "normal", "low"]
default = "normal"
"#;
        index.cache_project_config("p", cfg_a).unwrap();
        // Assign keys in ascending order of priority (low=1 .. max=4) so sorting by key would reverse the expected order.
        index
            .cache_tasks(
                "p",
                &[
                    make(1, "low"),
                    make(2, "normal"),
                    make(3, "high"),
                    make(4, "max"),
                ],
            )
            .unwrap();
        let listed = index.list_tasks("p", true, &[]).unwrap();
        let keys: Vec<u32> = listed.iter().map(|t| t.key.number).collect();
        assert_eq!(keys, vec![4, 3, 2, 1]);

        let cfg_b = cfg_a.replace(
            r#"values = ["max", "high", "normal", "low"]"#,
            r#"values = ["normal", "low", "max", "high"]"#,
        );
        index.cache_project_config("p", &cfg_b).unwrap();
        let reordered = index.list_tasks("p", true, &[]).unwrap();
        let keys_after: Vec<u32> = reordered.iter().map(|t| t.key.number).collect();
        assert_eq!(keys_after, vec![2, 1, 4, 3]);
    }

    #[test]
    fn migration_without_task_priorities_clears_cursors_and_undeclared_cached_priority_reads_as_default()
     {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(schema::DDL).unwrap();
        conn.execute("DROP TABLE task_priorities", []).unwrap();
        conn.execute(
            "INSERT INTO cursors (project, cursor) VALUES ('p', X'31')",
            [],
        )
        .unwrap();

        let index = SqliteIndex::from_connection(conn, false).unwrap();
        assert_eq!(
            index.cursor("p").unwrap(),
            None,
            "missing task_priorities table must clear cursors to force a full resync"
        );

        let cfg_toml = r#"
[project]
id = "p"
name = "P"
prefix = "P"
[workflow]
states = ["todo", "done"]
initial = "todo"
terminal = ["done"]
[priorities]
values = ["p0", "p1", "p2"]
default = "p1"
"#;
        index.cache_project_config("p", cfg_toml).unwrap();
        let uid = TaskUid::generate();
        let task = Task {
            uid: uid.clone(),
            key: TaskKey::new("P", 1),
            title: "Stale cached priority".into(),
            state: "todo".into(),
            created: jiff::Timestamp::UNIX_EPOCH,
            updated: jiff::Timestamp::UNIX_EPOCH,
            due: None,
            priority: Priority::from("ghost"),
            tags: Vec::new(),
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
            fields: BTreeMap::new(),
            body: String::new(),
        };
        index.cache_tasks("p", &[task]).unwrap();

        assert_eq!(
            index.list_tasks("p", true, &[]).unwrap()[0].priority,
            Priority::from("p1")
        );
        assert_eq!(
            index
                .find_by_key("p", &TaskKey::new("P", 1))
                .unwrap()
                .unwrap()
                .priority,
            Priority::from("p1")
        );
        assert_eq!(
            index.get_cached_task("p", &uid).unwrap().unwrap().priority,
            Priority::from("p1")
        );
        assert_eq!(
            index.list_cached_tasks("p").unwrap()[0].priority,
            Priority::from("p1")
        );
        assert_eq!(
            index.list_cached_entries("p").unwrap()[0].task.priority,
            Priority::from("p1")
        );
    }

    #[test]
    fn a_cache_with_duplicate_keys_still_opens_and_is_emptied() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(schema::DDL).unwrap();
        conn.execute_batch(
            "CREATE INDEX tasks_by_key ON tasks (project, key_num);
             INSERT INTO tasks (project, uid, key_num, key_prefix, title, state, priority) VALUES
                 ('p', 'u1', 7, 'P', 'first', 'todo', 2),
                 ('p', 'u2', 7, 'P', 'second', 'todo', 2);
             INSERT INTO task_priorities (project, uid, priority_name, legacy_priority) VALUES
                 ('p', 'u1', 'normal', 2),
                 ('p', 'u2', 'normal', 2);",
        )
        .unwrap();

        let index = SqliteIndex::from_connection(conn, false).unwrap();

        assert!(index.list_cached_tasks("p").unwrap().is_empty());
        assert_eq!(
            index
                .conn
                .query_row("SELECT COUNT(*) FROM task_priorities", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            index
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name = 'tasks_unique_key'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            1,
            "recovery must still install the unique index"
        );
        assert_eq!(
            index
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name = 'tasks_by_key'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            0,
            "recovery must leave the schema current so the next open short-circuits"
        );
    }

    #[test]
    fn an_index_failure_that_is_not_a_duplicate_key_is_returned_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let conn = Connection::open(&path).unwrap();
        // An index file whose `tasks` lacks a column the unique index needs:
        // the CREATE fails with SQLITE_ERROR, not a constraint violation.
        conn.execute_batch(
            "CREATE TABLE tasks (
                 project TEXT NOT NULL,
                 uid TEXT NOT NULL,
                 key_num INTEGER NOT NULL,
                 title TEXT NOT NULL,
                 state TEXT NOT NULL,
                 due TEXT,
                 priority INTEGER NOT NULL,
                 body TEXT NOT NULL DEFAULT '',
                 created TEXT NOT NULL DEFAULT '',
                 updated TEXT,
                 renumbered_from TEXT,
                 possible_duplicate_of TEXT,
                 PRIMARY KEY (project, uid));
             CREATE INDEX tasks_by_key ON tasks (project, key_num);
             INSERT INTO tasks (project, uid, key_num, title, state, priority) VALUES ('p', 'u1', 7, 'kept', 'todo', 2);
             CREATE TABLE task_priorities (
                 project TEXT NOT NULL,
                 uid TEXT NOT NULL,
                 priority_name TEXT NOT NULL,
                 legacy_priority INTEGER NOT NULL,
                 PRIMARY KEY (project, uid));
             INSERT INTO task_priorities VALUES ('p', 'u1', 'normal', 2);",
        )
        .unwrap();

        let error = match SqliteIndex::from_connection(conn, false) {
            Err(error) => error,
            Ok(_) => panic!("a non-constraint index failure must not open the index"),
        };
        assert!(
            error.to_string().contains("no such column"),
            "the original error must be returned unchanged, got: {error}"
        );

        let check = Connection::open(&path).unwrap();
        assert_eq!(
            check
                .query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1,
            "a failure unrelated to duplicate keys must not clear cached rows"
        );
        assert_eq!(
            check
                .query_row("SELECT COUNT(*) FROM task_priorities", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            1,
            "a failure unrelated to duplicate keys must not clear cached priorities"
        );
        assert_eq!(
            check
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name = 'tasks_by_key'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            1,
            "the failed attempt must not drop the index that was there before"
        );
    }

    #[test]
    fn migration_backfills_legacy_cadet_capabilities_and_fails_closed_on_corrupt_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("index.db");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE source_listings (
                     source TEXT PRIMARY KEY,
                     url TEXT NOT NULL,
                     synced_ms INTEGER NOT NULL
                 );
                 CREATE TABLE source_projects (
                     source TEXT NOT NULL,
                     project TEXT NOT NULL,
                     listed INTEGER NOT NULL,
                     PRIMARY KEY (source, project)
                 );
                 INSERT INTO source_listings (source, url, synced_ms)
                     VALUES ('studio', 'https://studio.example', 1234);
                 INSERT INTO source_projects (source, project, listed)
                     VALUES ('studio', 'work', 1);",
            )
            .unwrap();
        }

        let index = SqliteIndex::open(&db_path).unwrap();
        let saved = index
            .listing_for_binding("studio", "cadet", "https://studio.example", None)
            .unwrap()
            .expect("legacy cadet listing migrated");
        assert_eq!(saved.capabilities, SourceCapabilities::full());
        assert_eq!(saved.projects.len(), 1);
        assert_eq!(saved.projects[0].status, SavedProjectStatus::Listed);
        assert_eq!(saved.projects[0].capabilities, SourceCapabilities::full());
        drop(index);

        for corrupt in ["", "bogus", "create,unknown_bit", "create,create"] {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE source_listings SET capabilities = ?1 WHERE source = 'studio'",
                params![corrupt],
            )
            .unwrap();
            conn.execute(
                "UPDATE source_projects SET capabilities = ?1 WHERE source = 'studio'",
                params![corrupt],
            )
            .unwrap();
            drop(conn);

            let reopened = SqliteIndex::open(&db_path).unwrap();
            let saved = reopened
                .listing_for_binding("studio", "cadet", "https://studio.example", None)
                .unwrap()
                .expect("listing readable");
            assert_eq!(
                saved.capabilities,
                SourceCapabilities::read_only(),
                "corrupt listing token `{corrupt}` must fail closed"
            );
            assert_eq!(
                saved.projects[0].capabilities,
                SourceCapabilities::read_only(),
                "corrupt project token `{corrupt}` must fail closed"
            );
            assert_eq!(
                reopened
                    .has_empty_capabilities_for_binding(
                        "studio",
                        "cadet",
                        "https://studio.example",
                        None,
                        Some("work"),
                    )
                    .unwrap(),
                corrupt.is_empty(),
                "token `{corrupt}` empty-capabilities detection"
            );
        }
    }

    #[test]
    fn empty_capabilities_detection_distinguishes_legacy_empty_from_narrowed_corrupt_and_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("index.db");
        let index = SqliteIndex::open(&db_path).unwrap();
        let narrowed = SourceCapabilities {
            create: true,
            edit: true,
            outbox: true,
            ..SourceCapabilities::read_only()
        };
        index
            .record_discovery(DiscoveryRecord {
                source: "studio",
                provider: "cadet",
                url: "https://studio.example",
                account_id: None,
                server_version: Some("0.2.0"),
                capabilities: SourceCapabilities::full(),
                completeness: SavedListingCompleteness::Complete,
                checkpoint: None,
                projects: &[
                    DiscoveredProjectRecord {
                        id: "work".into(),
                        storage: Some("sqlite".into()),
                        status: SavedProjectStatus::Listed,
                        provider_id: Some("work".into()),
                        display_name: None,
                        capabilities: narrowed,
                    },
                    DiscoveredProjectRecord {
                        id: "gone".into(),
                        storage: Some("sqlite".into()),
                        status: SavedProjectStatus::LostAccess,
                        provider_id: Some("gone".into()),
                        display_name: None,
                        capabilities: SourceCapabilities::read_only(),
                    },
                ],
                now_ms: 100,
            })
            .unwrap();
        assert!(
            !index
                .has_empty_capabilities_for_binding(
                    "studio",
                    "cadet",
                    "https://studio.example",
                    None,
                    Some("work"),
                )
                .unwrap()
        );
        drop(index);

        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO source_projects (source, project, listed, storage)
             VALUES ('studio', 'work', 1, 'sqlite')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO source_listings (source, url, synced_ms, server_version)
             VALUES ('studio', 'https://studio.example', 200, '0.1.9')",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE source_projects SET capabilities = '' WHERE source = 'studio' AND project = 'gone'",
            [],
        )
        .unwrap();
        drop(conn);

        let reopened = SqliteIndex::open(&db_path).unwrap();
        assert!(
            reopened
                .has_empty_capabilities_for_binding(
                    "studio",
                    "cadet",
                    "https://studio.example",
                    None,
                    Some("work"),
                )
                .unwrap()
        );
        assert!(
            reopened
                .has_empty_capabilities_for_binding(
                    "studio",
                    "cadet",
                    "https://studio.example",
                    None,
                    None,
                )
                .unwrap()
        );
        assert!(
            !reopened
                .has_empty_capabilities_for_binding(
                    "studio",
                    "cadet",
                    "https://studio.example",
                    None,
                    Some("gone"),
                )
                .unwrap()
        );
        assert!(
            !reopened
                .has_empty_capabilities_for_binding(
                    "studio",
                    "cadet",
                    "https://other.example",
                    None,
                    Some("work"),
                )
                .unwrap()
        );
        assert!(
            !reopened
                .has_empty_capabilities_for_binding(
                    "studio",
                    "cadet",
                    "https://studio.example",
                    Some("acct-1"),
                    Some("work"),
                )
                .unwrap()
        );
        assert!(
            !reopened
                .has_empty_capabilities_for_binding(
                    "studio",
                    "fixture",
                    "https://studio.example",
                    None,
                    Some("work"),
                )
                .unwrap()
        );
    }

    #[test]
    fn partial_discovery_preserves_cached_projects_checkpoint_and_distinct_statuses() {
        let dir = tempfile::tempdir().unwrap();
        let index = SqliteIndex::open(&dir.path().join("index.db")).unwrap();

        let initial = [
            DiscoveredProjectRecord {
                id: "alpha".into(),
                storage: None,
                status: SavedProjectStatus::Listed,
                provider_id: Some("p-alpha".into()),
                display_name: Some("Alpha".into()),
                capabilities: SourceCapabilities::read_only(),
            },
            DiscoveredProjectRecord {
                id: "beta".into(),
                storage: None,
                status: SavedProjectStatus::Listed,
                provider_id: Some("p-beta".into()),
                display_name: Some("Beta".into()),
                capabilities: SourceCapabilities::read_only(),
            },
            DiscoveredProjectRecord {
                id: "gamma".into(),
                storage: None,
                status: SavedProjectStatus::Listed,
                provider_id: Some("p-gamma".into()),
                display_name: Some("Gamma".into()),
                capabilities: SourceCapabilities::read_only(),
            },
        ];
        index
            .record_discovery(DiscoveryRecord {
                source: "ext",
                provider: "fixture",
                url: "http://127.0.0.1:9000",
                account_id: Some("acct-1"),
                server_version: None,
                capabilities: SourceCapabilities::read_only(),
                completeness: SavedListingCompleteness::Complete,
                checkpoint: Some(b"cp-1"),
                projects: &initial,
                now_ms: 100,
            })
            .unwrap();

        let partial = [DiscoveredProjectRecord {
            id: "alpha".into(),
            storage: None,
            status: SavedProjectStatus::Listed,
            provider_id: Some("p-alpha".into()),
            display_name: Some("Alpha".into()),
            capabilities: SourceCapabilities::read_only(),
        }];
        index
            .record_discovery(DiscoveryRecord {
                source: "ext",
                provider: "fixture",
                url: "http://127.0.0.1:9000",
                account_id: Some("acct-1"),
                server_version: None,
                capabilities: SourceCapabilities::read_only(),
                completeness: SavedListingCompleteness::Partial {
                    reason: Some("page 2 truncated".into()),
                },
                checkpoint: Some(b"cp-2"),
                projects: &partial,
                now_ms: 200,
            })
            .unwrap();

        let saved = index
            .listing_for_binding("ext", "fixture", "http://127.0.0.1:9000", Some("acct-1"))
            .unwrap()
            .unwrap();
        assert_eq!(saved.server_version, None);
        assert_eq!(saved.checkpoint.as_deref(), Some(b"cp-1".as_slice()));
        assert_eq!(
            saved.completeness,
            SavedListingCompleteness::Partial {
                reason: Some("page 2 truncated".into()),
            }
        );
        assert_eq!(saved.projects.len(), 3);
        assert!(
            saved
                .projects
                .iter()
                .all(|p| p.listed && p.storage.is_none())
        );

        let next = [
            DiscoveredProjectRecord {
                id: "alpha".into(),
                storage: None,
                status: SavedProjectStatus::LostAccess,
                provider_id: Some("p-alpha".into()),
                display_name: Some("Alpha".into()),
                capabilities: SourceCapabilities::read_only(),
            },
            DiscoveredProjectRecord {
                id: "beta".into(),
                storage: None,
                status: SavedProjectStatus::Deleted,
                provider_id: Some("p-beta".into()),
                display_name: Some("Beta".into()),
                capabilities: SourceCapabilities::read_only(),
            },
        ];
        index
            .record_discovery(DiscoveryRecord {
                source: "ext",
                provider: "fixture",
                url: "http://127.0.0.1:9000",
                account_id: Some("acct-1"),
                server_version: None,
                capabilities: SourceCapabilities::read_only(),
                completeness: SavedListingCompleteness::Complete,
                checkpoint: Some(b"cp-3"),
                projects: &next,
                now_ms: 300,
            })
            .unwrap();

        let saved = index
            .listing_for_binding("ext", "fixture", "http://127.0.0.1:9000", Some("acct-1"))
            .unwrap()
            .unwrap();
        assert_eq!(saved.checkpoint.as_deref(), Some(b"cp-3".as_slice()));
        let statuses: BTreeMap<_, _> = saved
            .projects
            .iter()
            .map(|p| (p.id.as_str(), p.status))
            .collect();
        assert_eq!(statuses.get("alpha"), Some(&SavedProjectStatus::LostAccess));
        assert_eq!(statuses.get("beta"), Some(&SavedProjectStatus::Deleted));
        assert_eq!(statuses.get("gamma"), Some(&SavedProjectStatus::Unlisted));
    }

    #[test]
    fn source_task_keys_are_stable_and_isolated_by_binding() {
        let dir = tempfile::tempdir().unwrap();
        let index = SqliteIndex::open(&dir.path().join("index.db")).unwrap();
        let u1 = TaskUid::derived(&["b1", "alpha", "item-1"]);
        let u2 = TaskUid::derived(&["b1", "alpha", "item-2"]);
        let u3 = TaskUid::derived(&["b2", "alpha", "item-1"]);

        let first = index
            .resolve_source_task_keys(
                "b1",
                "alpha",
                &[("item-1".into(), u1.clone()), ("item-2".into(), u2.clone())],
            )
            .unwrap();
        assert_eq!(first.get("item-1"), Some(&1));
        assert_eq!(first.get("item-2"), Some(&2));

        let second = index
            .resolve_source_task_keys("b1", "alpha", &[("item-2".into(), u2.clone())])
            .unwrap();
        assert_eq!(second.get("item-2"), Some(&2));

        let other_binding = index
            .resolve_source_task_keys("b2", "alpha", &[("item-1".into(), u3.clone())])
            .unwrap();
        assert_eq!(other_binding.get("item-1"), Some(&1));

        for bad_num in [0_i64, -1_i64, i64::from(u32::MAX) + 1] {
            let bad_dir = tempfile::tempdir().unwrap();
            let bad_index = SqliteIndex::open(&bad_dir.path().join("index.db")).unwrap();
            bad_index
                .conn
                .execute(
                    "INSERT INTO source_task_keys (source_binding, project, provider_id, uid, key_num)
                     VALUES ('b1', 'alpha', 'corrupt', ?1, ?2)",
                    params![u1.as_str(), bad_num],
                )
                .unwrap();
            let err = bad_index
                .resolve_source_task_keys("b1", "alpha", &[("item-2".into(), u2.clone())])
                .unwrap_err();
            assert!(matches!(err, IndexError::Malformed(_)), "{bad_num}: {err}");
        }
    }

    #[test]
    fn migration_handles_storage_only_and_adapter_only_source_schemas() {
        let dir = tempfile::tempdir().unwrap();

        let storage_only_path = dir.path().join("storage-only.db");
        {
            let conn = Connection::open(&storage_only_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE source_listings (
                     source TEXT PRIMARY KEY,
                     url TEXT NOT NULL,
                     synced_ms INTEGER NOT NULL,
                     server_version TEXT
                 );
                 CREATE TABLE source_projects (
                     source TEXT NOT NULL,
                     project TEXT NOT NULL,
                     listed INTEGER NOT NULL,
                     storage TEXT,
                     PRIMARY KEY (source, project)
                 );
                 INSERT INTO source_listings (source, url, synced_ms, server_version)
                     VALUES ('studio', 'http://a', 11, '0.2.0+abc');
                 INSERT INTO source_projects (source, project, listed, storage)
                     VALUES ('studio', 'work', 1, 'markdown'),
                            ('studio', 'old', 0, 'sqlite');",
            )
            .unwrap();
        }
        let storage_only = SqliteIndex::open(&storage_only_path).unwrap();
        let saved = storage_only
            .listing("studio", "http://a")
            .unwrap()
            .expect("storage-only schema migrated");
        assert_eq!(saved.server_version.as_deref(), Some("0.2.0+abc"));
        assert_eq!(saved.provider, "cadet");
        assert_eq!(saved.capabilities, SourceCapabilities::full());
        assert_eq!(saved.projects.len(), 2);
        assert_eq!(saved.projects[0].id, "old");
        assert_eq!(saved.projects[0].status, SavedProjectStatus::Unlisted);
        assert_eq!(saved.projects[0].storage.as_deref(), Some("sqlite"));
        assert_eq!(saved.projects[0].capabilities, SourceCapabilities::full());
        assert_eq!(saved.projects[1].id, "work");
        assert_eq!(saved.projects[1].status, SavedProjectStatus::Listed);
        assert_eq!(saved.projects[1].storage.as_deref(), Some("markdown"));
        assert_eq!(saved.projects[1].capabilities, SourceCapabilities::full());

        let adapter_only_path = dir.path().join("adapter-only.db");
        {
            let conn = Connection::open(&adapter_only_path).unwrap();
            let ro_token = SourceCapabilities::read_only().encode_token();
            conn.execute_batch(
                "CREATE TABLE source_listings (
                     source TEXT PRIMARY KEY,
                     url TEXT NOT NULL,
                     synced_ms INTEGER NOT NULL,
                     provider TEXT NOT NULL DEFAULT 'cadet',
                     account_id TEXT,
                     completeness TEXT NOT NULL DEFAULT 'complete',
                     partial_reason TEXT,
                     checkpoint BLOB,
                     capabilities TEXT NOT NULL DEFAULT ''
                 );
                 CREATE TABLE source_projects (
                     source TEXT NOT NULL,
                     project TEXT NOT NULL,
                     listed INTEGER NOT NULL,
                     status TEXT NOT NULL DEFAULT 'listed',
                     provider_id TEXT,
                     display_name TEXT,
                     capabilities TEXT NOT NULL DEFAULT '',
                     PRIMARY KEY (source, project)
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO source_listings (source, url, synced_ms, provider, account_id, completeness, checkpoint, capabilities)
                 VALUES ('ext', 'http://ext', 22, 'fixture', 'acct-a', 'complete', X'7631', ?1)",
                params![ro_token],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO source_projects (source, project, listed, status, provider_id, display_name, capabilities)
                 VALUES ('ext', 'backlog', 1, 'listed', 'p-1', 'Backlog', ?1)",
                params![ro_token],
            )
            .unwrap();
        }
        let adapter_only = SqliteIndex::open(&adapter_only_path).unwrap();
        let saved = adapter_only
            .listing_for_binding("ext", "fixture", "http://ext", Some("acct-a"))
            .unwrap()
            .expect("adapter-only schema migrated");
        assert_eq!(saved.server_version, None);
        assert_eq!(saved.capabilities, SourceCapabilities::read_only());
        assert_eq!(saved.checkpoint.as_deref(), Some(b"v1".as_slice()));
        assert_eq!(saved.projects.len(), 1);
        assert_eq!(saved.projects[0].storage, None);
        assert_eq!(
            saved.projects[0].capabilities,
            SourceCapabilities::read_only()
        );
    }

    #[test]
    fn discovery_preserves_storage_and_version_across_partial_refresh_and_updates_on_change() {
        let index = SqliteIndex::open_in_memory().unwrap();
        let initial = [
            DiscoveredProjectRecord {
                id: "work".into(),
                storage: Some("markdown".into()),
                status: SavedProjectStatus::Listed,
                provider_id: Some("work".into()),
                display_name: Some("Work".into()),
                capabilities: SourceCapabilities::full(),
            },
            DiscoveredProjectRecord {
                id: "base".into(),
                storage: Some("sqlite".into()),
                status: SavedProjectStatus::Listed,
                provider_id: Some("base".into()),
                display_name: Some("Base".into()),
                capabilities: SourceCapabilities::full(),
            },
        ];
        index
            .record_discovery(DiscoveryRecord {
                source: "studio",
                provider: "cadet",
                url: "http://a",
                account_id: Some("acct-1"),
                server_version: Some("0.1.0+1111111"),
                capabilities: SourceCapabilities::full(),
                completeness: SavedListingCompleteness::Complete,
                checkpoint: Some(b"cp-1"),
                projects: &initial,
                now_ms: 100,
            })
            .unwrap();

        let partial = [DiscoveredProjectRecord {
            id: "work".into(),
            storage: None,
            status: SavedProjectStatus::Listed,
            provider_id: None,
            display_name: None,
            capabilities: SourceCapabilities::full(),
        }];
        index
            .record_discovery(DiscoveryRecord {
                source: "studio",
                provider: "cadet",
                url: "http://a",
                account_id: Some("acct-1"),
                server_version: None,
                capabilities: SourceCapabilities::full(),
                completeness: SavedListingCompleteness::Partial {
                    reason: Some("truncated".into()),
                },
                checkpoint: Some(b"cp-2"),
                projects: &partial,
                now_ms: 200,
            })
            .unwrap();

        let after_partial = index
            .listing_for_binding("studio", "cadet", "http://a", Some("acct-1"))
            .unwrap()
            .unwrap();
        assert_eq!(after_partial.synced_ms, 100);
        assert_eq!(
            after_partial.checkpoint.as_deref(),
            Some(b"cp-1".as_slice())
        );
        assert_eq!(
            after_partial.server_version.as_deref(),
            Some("0.1.0+1111111")
        );
        assert_eq!(after_partial.projects.len(), 2);
        assert_eq!(after_partial.projects[0].id, "base");
        assert_eq!(after_partial.projects[0].storage.as_deref(), Some("sqlite"));
        assert_eq!(after_partial.projects[0].status, SavedProjectStatus::Listed);
        assert_eq!(after_partial.projects[1].id, "work");
        assert_eq!(
            after_partial.projects[1].storage.as_deref(),
            Some("markdown")
        );
        assert_eq!(
            after_partial.projects[1].display_name.as_deref(),
            Some("Work")
        );

        let changed = [
            DiscoveredProjectRecord {
                id: "work".into(),
                storage: Some("sqlite".into()),
                status: SavedProjectStatus::Listed,
                provider_id: Some("work".into()),
                display_name: Some("Work".into()),
                capabilities: SourceCapabilities::full(),
            },
            DiscoveredProjectRecord {
                id: "base".into(),
                storage: None,
                status: SavedProjectStatus::LostAccess,
                provider_id: Some("base".into()),
                display_name: Some("Base".into()),
                capabilities: SourceCapabilities::read_only(),
            },
        ];
        index
            .record_discovery(DiscoveryRecord {
                source: "studio",
                provider: "cadet",
                url: "http://a",
                account_id: Some("acct-1"),
                server_version: Some("0.2.0+2222222"),
                capabilities: SourceCapabilities::full(),
                completeness: SavedListingCompleteness::Complete,
                checkpoint: Some(b"cp-3"),
                projects: &changed,
                now_ms: 300,
            })
            .unwrap();
        let after_change = index
            .listing_for_binding("studio", "cadet", "http://a", Some("acct-1"))
            .unwrap()
            .unwrap();
        assert_eq!(
            after_change.server_version.as_deref(),
            Some("0.2.0+2222222")
        );
        assert_eq!(after_change.checkpoint.as_deref(), Some(b"cp-3".as_slice()));
        assert_eq!(after_change.projects[0].id, "base");
        assert_eq!(
            after_change.projects[0].status,
            SavedProjectStatus::LostAccess
        );
        assert_eq!(after_change.projects[0].storage.as_deref(), Some("sqlite"));
        assert_eq!(after_change.projects[1].id, "work");
        assert_eq!(after_change.projects[1].storage.as_deref(), Some("sqlite"));

        assert_eq!(
            index
                .source_project_storage_for_binding(
                    "studio",
                    "cadet",
                    "http://a",
                    Some("acct-1"),
                    "work"
                )
                .unwrap()
                .as_deref(),
            Some("sqlite")
        );
        assert_eq!(
            index
                .source_project_storage_for_binding(
                    "studio",
                    "cadet",
                    "http://a",
                    Some("acct-2"),
                    "work"
                )
                .unwrap(),
            None
        );
        assert_eq!(
            index
                .source_project_storage_for_binding(
                    "studio",
                    "fixture",
                    "http://a",
                    Some("acct-1"),
                    "work"
                )
                .unwrap(),
            None
        );

        let cleared = [DiscoveredProjectRecord {
            id: "work".into(),
            storage: None,
            status: SavedProjectStatus::Listed,
            provider_id: Some("work".into()),
            display_name: None,
            capabilities: SourceCapabilities::full(),
        }];
        index
            .record_discovery(DiscoveryRecord {
                source: "studio",
                provider: "cadet",
                url: "http://a",
                account_id: Some("acct-1"),
                server_version: None,
                capabilities: SourceCapabilities::full(),
                completeness: SavedListingCompleteness::Complete,
                checkpoint: Some(b"cp-4"),
                projects: &cleared,
                now_ms: 400,
            })
            .unwrap();
        let after_clear = index
            .listing_for_binding("studio", "cadet", "http://a", Some("acct-1"))
            .unwrap()
            .unwrap();
        assert_eq!(after_clear.server_version, None);
        assert_eq!(after_clear.projects[1].id, "work");
        assert_eq!(after_clear.projects[1].storage, None);

        index
            .record_discovery(DiscoveryRecord {
                source: "studio",
                provider: "cadet",
                url: "http://a",
                account_id: Some("acct-2"),
                server_version: None,
                capabilities: SourceCapabilities::full(),
                completeness: SavedListingCompleteness::Complete,
                checkpoint: None,
                projects: &[],
                now_ms: 500,
            })
            .unwrap();
        assert_eq!(
            index
                .listing_for_binding("studio", "cadet", "http://a", Some("acct-1"))
                .unwrap(),
            None
        );
        let rebound = index
            .listing_for_binding("studio", "cadet", "http://a", Some("acct-2"))
            .unwrap()
            .unwrap();
        assert_eq!(rebound.server_version, None);
        assert!(rebound.projects.is_empty());
        assert_eq!(
            index
                .listing_for_binding("studio", "cadet", "http://a", None)
                .unwrap(),
            None
        );
        assert_eq!(index.listing("studio", "http://a").unwrap(), None);
        assert_eq!(
            index
                .source_project_storage_for_binding("studio", "cadet", "http://a", None, "work")
                .unwrap(),
            None
        );
    }

    #[test]
    fn readonly_open_rejects_pre_migration_source_columns_until_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("index.db");
        drop(SqliteIndex::open(&db_path).unwrap());
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "DROP TABLE source_projects;
             DROP TABLE source_listings;
             CREATE TABLE source_listings (
                 source TEXT PRIMARY KEY,
                 url TEXT NOT NULL,
                 synced_ms INTEGER NOT NULL
             );
             CREATE TABLE source_projects (
                 source TEXT NOT NULL,
                 project TEXT NOT NULL,
                 listed INTEGER NOT NULL,
                 PRIMARY KEY (source, project)
             );",
        )
        .unwrap();
        drop(conn);

        assert!(
            SqliteIndex::open_read_only_if_current(&db_path)
                .unwrap()
                .is_none()
        );

        let migrated = SqliteIndex::open(&db_path).unwrap();
        migrated
            .record_discovery(DiscoveryRecord {
                source: "ext",
                provider: "fixture",
                url: "https://example.test",
                account_id: Some("acct-1"),
                server_version: None,
                capabilities: SourceCapabilities::read_only(),
                completeness: SavedListingCompleteness::Complete,
                checkpoint: Some(b"cp-1"),
                projects: &[DiscoveredProjectRecord {
                    id: "alpha".into(),
                    storage: Some("sqlite".into()),
                    status: SavedProjectStatus::Listed,
                    provider_id: Some("p-alpha".into()),
                    display_name: Some("Alpha".into()),
                    capabilities: SourceCapabilities::read_only(),
                }],
                now_ms: 100,
            })
            .unwrap();
        drop(migrated);

        let ro = SqliteIndex::open_read_only_if_current(&db_path)
            .unwrap()
            .expect("migrated index should open read-only");
        let saved = ro
            .listing_for_binding("ext", "fixture", "https://example.test", Some("acct-1"))
            .unwrap()
            .expect("migrated listing should be readable");
        assert_eq!(saved.projects.len(), 1);
        assert_eq!(saved.projects[0].id, "alpha");
    }

    #[test]
    fn binding_reads_require_exact_account_match() {
        let index = SqliteIndex::open_in_memory().unwrap();
        index
            .record_discovery(DiscoveryRecord {
                source: "ext",
                provider: "fixture",
                url: "https://example.test",
                account_id: Some("acct-1"),
                server_version: None,
                capabilities: SourceCapabilities::read_only(),
                completeness: SavedListingCompleteness::Complete,
                checkpoint: Some(b"cp-1"),
                projects: &[DiscoveredProjectRecord {
                    id: "alpha".into(),
                    storage: Some("sqlite".into()),
                    status: SavedProjectStatus::Listed,
                    provider_id: Some("p-alpha".into()),
                    display_name: Some("Alpha".into()),
                    capabilities: SourceCapabilities::read_only(),
                }],
                now_ms: 100,
            })
            .unwrap();
        assert!(
            index
                .listing_for_binding("ext", "fixture", "https://example.test", Some("acct-1"))
                .unwrap()
                .is_some()
        );
        assert_eq!(
            index
                .listing_for_binding("ext", "fixture", "https://example.test", None)
                .unwrap(),
            None
        );
        assert_eq!(
            index
                .listing_for_binding("ext", "fixture", "https://example.test", Some("acct-2"))
                .unwrap(),
            None
        );
        assert_eq!(
            index
                .source_project_storage_for_binding(
                    "ext",
                    "fixture",
                    "https://example.test",
                    Some("acct-1"),
                    "alpha",
                )
                .unwrap()
                .as_deref(),
            Some("sqlite")
        );
        assert_eq!(
            index
                .source_project_storage_for_binding(
                    "ext",
                    "fixture",
                    "https://example.test",
                    None,
                    "alpha",
                )
                .unwrap(),
            None
        );

        index
            .record_discovery(DiscoveryRecord {
                source: "legacy",
                provider: "cadet",
                url: "https://legacy.test",
                account_id: None,
                server_version: Some("0.2.0"),
                capabilities: SourceCapabilities::full(),
                completeness: SavedListingCompleteness::Complete,
                checkpoint: None,
                projects: &[DiscoveredProjectRecord {
                    id: "work".into(),
                    storage: Some("markdown".into()),
                    status: SavedProjectStatus::Listed,
                    provider_id: Some("work".into()),
                    display_name: None,
                    capabilities: SourceCapabilities::full(),
                }],
                now_ms: 200,
            })
            .unwrap();
        assert!(
            index
                .listing_for_binding("legacy", "cadet", "https://legacy.test", None)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            index
                .listing_for_binding("legacy", "cadet", "https://legacy.test", Some("acct-1"))
                .unwrap(),
            None
        );
        assert_eq!(
            index
                .source_project_storage_for_binding(
                    "legacy",
                    "cadet",
                    "https://legacy.test",
                    None,
                    "work",
                )
                .unwrap()
                .as_deref(),
            Some("markdown")
        );
        assert_eq!(
            index
                .source_project_storage_for_binding(
                    "legacy",
                    "cadet",
                    "https://legacy.test",
                    Some("acct-1"),
                    "work",
                )
                .unwrap(),
            None
        );
    }
}
