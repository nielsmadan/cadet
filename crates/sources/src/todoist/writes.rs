use super::projection::provider_priority;
use cadet_core::{BackendError, Revision, TaskUid};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DEDUP_WINDOW_MS: i64 = 14 * 24 * 60 * 60 * 1000;
pub const RETRY_WINDOW_MARGIN_MS: i64 = 60 * 60 * 1000;
pub const MAX_SAFE_RETRY_AGE_MS: i64 = DEDUP_WINDOW_MS - RETRY_WINDOW_MARGIN_MS;

const _: () = assert!(RETRY_WINDOW_MARGIN_MS > super::api::REQUEST_TIMEOUT_MS);
const _: () = assert!(MAX_SAFE_RETRY_AGE_MS > 0 && MAX_SAFE_RETRY_AGE_MS < DEDUP_WINDOW_MS);

const DB_NAME: &str = "writes.sqlite3";
const LOCK_DIR: &str = "locks";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteState {
    InFlight,
    Uncertain,
    NeedsReconciliation,
}

impl WriteState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InFlight => "in_flight",
            Self::Uncertain => "uncertain",
            Self::NeedsReconciliation => "needs_reconciliation",
        }
    }

    fn parse(raw: &str) -> Result<Self, BackendError> {
        match raw {
            "in_flight" => Ok(Self::InFlight),
            "uncertain" => Ok(Self::Uncertain),
            "needs_reconciliation" => Ok(Self::NeedsReconciliation),
            other => Err(BackendError::Io(format!(
                "unknown Todoist write journal state `{other}`"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteField {
    Title,
    Description,
    Priority,
    Labels,
}

impl WriteField {
    pub const ALL: [Self; 4] = [Self::Title, Self::Description, Self::Priority, Self::Labels];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Title => "title",
            Self::Description => "description",
            Self::Priority => "priority",
            Self::Labels => "labels",
        }
    }

    pub const fn api_arg(self) -> &'static str {
        match self {
            Self::Title => "content",
            Self::Description => "description",
            Self::Priority => "priority",
            Self::Labels => "labels",
        }
    }

    pub const fn label(self) -> &'static str {
        self.as_str()
    }

    pub(super) fn api_value(self, value: &str) -> Result<Value, BackendError> {
        match self {
            Self::Title | Self::Description => Ok(Value::String(value.to_string())),
            Self::Priority => provider_priority(value).map(Value::from).ok_or_else(|| {
                BackendError::Refused(format!(
                    "`{value}` is not a Todoist priority; use p1, p2, p3 or p4"
                ))
            }),
            Self::Labels => decode_labels(value).map(Value::from).ok_or_else(|| {
                BackendError::Io(format!("`{value}` is not a list of Todoist label names"))
            }),
        }
    }

    // Todoist's labels are a set: their order and repeated names mean nothing.
    pub(super) fn is_same(self, a: &str, b: &str) -> bool {
        let names = |value| decode_labels(value).map(BTreeSet::from_iter);
        a == b || (self == Self::Labels && names(a).is_some() && names(a) == names(b))
    }

    fn parse(raw: &str) -> Result<Self, BackendError> {
        match raw {
            "title" => Ok(Self::Title),
            "description" => Ok(Self::Description),
            "priority" => Ok(Self::Priority),
            "labels" => Ok(Self::Labels),
            other => Err(BackendError::Io(format!(
                "unknown Todoist write journal field `{other}`"
            ))),
        }
    }
}

pub(super) fn encode_labels(names: &[String]) -> String {
    Value::from(names.to_vec()).to_string()
}

fn decode_labels(value: &str) -> Option<Vec<String>> {
    serde_json::from_str(value).ok()
}

// Kept labels stay in Todoist's order and new ones follow, each name once.
pub(super) fn labels_to_send(live: &[String], wanted: &[String]) -> Vec<String> {
    let kept = live.iter().filter(|name| wanted.contains(name));
    let mut seen = BTreeSet::new();
    kept.chain(wanted)
        .filter(|name| seen.insert(*name))
        .cloned()
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingWrite {
    pub binding_key: String,
    pub task_uid: String,
    pub account_id: String,
    pub source: String,
    pub project_id: String,
    pub provider_task_id: String,
    pub uuid: String,
    pub field: WriteField,
    pub base_value: String,
    pub base_revision: String,
    pub target_value: String,
    pub command_json: String,
    pub earliest_send_ms: i64,
    pub last_synced_ms: i64,
    pub state: WriteState,
    pub reason: Option<String>,
    pub observed_value: Option<String>,
    pub observed_revision: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryDecision {
    Replay,
    DifferentField {
        reason: String,
    },
    NeedsReconciliation {
        reason: String,
        observed_value: Option<String>,
        observed_revision: Option<String>,
    },
}

pub fn generate_uuid_v4() -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(TaskUid::generate().as_str().as_bytes());
    hasher.update(TaskUid::generate().as_str().as_bytes());
    let hash = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash.as_bytes()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

pub fn item_update_command_json(
    field: WriteField,
    uuid: &str,
    provider_task_id: &str,
    value: &str,
) -> Result<String, BackendError> {
    let mut args = serde_json::Map::new();
    args.insert("id".into(), Value::String(provider_task_id.to_string()));
    args.insert(field.api_arg().into(), field.api_value(value)?);
    let commands = json!([{
        "type": "item_update",
        "uuid": uuid,
        "args": Value::Object(args),
    }]);
    serde_json::to_string(&commands).map_err(|err| BackendError::Io(err.to_string()))
}

pub fn verify_immutable_command(
    field: WriteField,
    command_json: &str,
    uuid: &str,
    provider_task_id: &str,
    value: &str,
) -> bool {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(command_json) else {
        return false;
    };
    let [Value::Object(cmd)] = items.as_slice() else {
        return false;
    };
    if cmd.len() != 3
        || cmd.get("type").and_then(Value::as_str) != Some("item_update")
        || cmd.get("uuid").and_then(Value::as_str) != Some(uuid)
    {
        return false;
    }
    let Some(Value::Object(args)) = cmd.get("args") else {
        return false;
    };
    args.len() == 2
        && args.get("id").and_then(Value::as_str) == Some(provider_task_id)
        && field
            .api_value(value)
            .is_ok_and(|expected| args.get(field.api_arg()) == Some(&expected))
}

#[derive(Debug, Clone, Copy)]
pub struct RetryCheck<'a> {
    pub binding_key: &'a str,
    pub account_id: &'a str,
    pub source: &'a str,
    pub project_id: &'a str,
    pub provider_task_id: &'a str,
    pub desired_field: WriteField,
    pub desired_value: &'a str,
    pub live_value: &'a str,
    pub live_revision: &'a Revision,
    pub now_ms: i64,
    pub live_synced_ms: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct StateUpdate<'a> {
    pub state: WriteState,
    pub reason: Option<&'a str>,
    pub observed_value: Option<&'a str>,
    pub observed_revision: Option<&'a str>,
    pub observed_time_ms: Option<i64>,
}

pub fn retry_clock_rejection(
    earliest_send_ms: i64,
    last_observed_ms: i64,
    live_synced_ms: i64,
    now_ms: i64,
) -> Option<&'static str> {
    if now_ms <= 0
        || earliest_send_ms <= 0
        || now_ms < earliest_send_ms
        || now_ms < last_observed_ms
        || (live_synced_ms > 0 && now_ms < live_synced_ms)
    {
        return Some(
            "clock is uncertain or moved backward since the previous Todoist write; automatic retry refused — reconcile first",
        );
    }
    if now_ms.saturating_sub(earliest_send_ms) >= MAX_SAFE_RETRY_AGE_MS {
        return Some(
            "Todoist's 14-day command UUID deduplication safety margin has expired; automatic retry refused — reconcile first",
        );
    }
    None
}

pub fn evaluate_pending_retry(pending: &PendingWrite, check: &RetryCheck<'_>) -> RetryDecision {
    let live_rev = check.live_revision.as_str().to_string();
    let label = pending.field.label();
    let blocked = |reason: String| RetryDecision::NeedsReconciliation {
        reason,
        observed_value: Some(check.live_value.to_string()),
        observed_revision: Some(live_rev.clone()),
    };

    if pending.binding_key != check.binding_key
        || pending.account_id != check.account_id
        || pending.source != check.source
        || pending.project_id != check.project_id
        || pending.provider_task_id != check.provider_task_id
    {
        return blocked(format!(
            "pending Todoist {label} edit belongs to a different binding or task; reconcile before writing"
        ));
    }

    if pending.state == WriteState::NeedsReconciliation {
        return blocked(
            pending
                .reason
                .clone()
                .unwrap_or_else(|| format!("pending Todoist {label} edit requires reconciliation")),
        );
    }

    if check.desired_field != pending.field {
        return RetryDecision::DifferentField {
            reason: format!(
                "previous Todoist {label} edit outcome is uncertain for a different field; reconcile or retry that {label} edit first"
            ),
        };
    }

    if !pending
        .field
        .is_same(check.desired_value, &pending.target_value)
    {
        return blocked(format!(
            "previous Todoist {label} edit outcome is uncertain for a different {label}; never reusing its UUID — reconcile first"
        ));
    }

    if !verify_immutable_command(
        pending.field,
        &pending.command_json,
        &pending.uuid,
        &pending.provider_task_id,
        &pending.target_value,
    ) {
        return blocked(
            "persisted Todoist command bytes failed integrity verification; reconcile before writing"
                .into(),
        );
    }

    if let Some(reason) = retry_clock_rejection(
        pending.earliest_send_ms,
        pending.last_synced_ms,
        check.live_synced_ms,
        check.now_ms,
    ) {
        return blocked(reason.into());
    }

    if pending
        .field
        .is_same(check.live_value, &pending.target_value)
    {
        return blocked(format!(
            "Todoist already shows the requested {label} after an uncertain write; Cadet cannot confirm authorship and will not replay — reconcile to continue"
        ));
    }

    if !pending.field.is_same(check.live_value, &pending.base_value)
        || live_rev != pending.base_revision
    {
        return blocked(
            "Todoist task changed after an uncertain write; automatic retry refused even inside the deduplication window — reconcile and decide again"
                .into(),
        );
    }

    RetryDecision::Replay
}

pub struct TaskWriteLock {
    file: File,
}

impl Drop for TaskWriteLock {
    fn drop(&mut self) {
        // A child between fork and exec can still hold the same open file description.
        let _ = self.file.unlock();
    }
}

pub struct WriteJournal {
    root: PathBuf,
    conn: Connection,
}

impl WriteJournal {
    pub fn open(cadet_home: &Path) -> Result<Self, BackendError> {
        let dir = cadet_home.join("todoist");
        create_private_dir(&dir)?;
        let db_path = dir.join(DB_NAME);
        let mut conn = Connection::open(&db_path).map_err(sqlite_err)?;
        set_private_file(&db_path)?;
        cadet_store_sqlite::enable_wal(&conn, Duration::from_secs(5)).map_err(sqlite_err)?;
        conn.execute_batch(
            "PRAGMA synchronous = FULL;
             PRAGMA secure_delete = ON;",
        )
        .map_err(sqlite_err)?;
        migrate_schema(&mut conn)?;
        Ok(Self { root: dir, conn })
    }

    pub fn db_path(cadet_home: &Path) -> PathBuf {
        cadet_home.join("todoist").join(DB_NAME)
    }

    pub fn try_lock_task(
        &self,
        binding_key: &str,
        task_uid: &TaskUid,
    ) -> Result<TaskWriteLock, BackendError> {
        let lock_dir = self.root.join(LOCK_DIR);
        create_private_dir(&lock_dir)?;
        let mut hasher = blake3::Hasher::new();
        hasher.update(binding_key.as_bytes());
        hasher.update(b"\0");
        hasher.update(task_uid.as_str().as_bytes());
        let name = format!("{}.lock", hasher.finalize().to_hex());
        let path = lock_dir.join(name);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|err| BackendError::Io(format!("could not open Todoist write lock: {err}")))?;
        set_private_file(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(TaskWriteLock { file }),
            Err(std::fs::TryLockError::WouldBlock) => Err(BackendError::ProjectBusy),
            Err(std::fs::TryLockError::Error(err)) => Err(BackendError::Io(format!(
                "could not lock Todoist task write: {err}"
            ))),
        }
    }

    pub fn get(
        &self,
        binding_key: &str,
        task_uid: &TaskUid,
    ) -> Result<Option<PendingWrite>, BackendError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT binding_key, task_uid, account_id, source, project_id, provider_task_id,
                        uuid, base_title, base_revision, target_title, command_json,
                        earliest_send_ms, last_synced_ms, state, reason, observed_title,
                        observed_revision, field, base_value, target_value, observed_value
                 FROM pending_writes
                 WHERE binding_key = ?1 AND task_uid = ?2",
            )
            .map_err(sqlite_err)?;
        stmt.query_row(params![binding_key, task_uid.as_str()], read_pending_row)
            .optional()
            .map_err(sqlite_err)?
            .map(decode_pending_row)
            .transpose()
    }

    pub fn list_all(&self) -> Result<Vec<PendingWrite>, BackendError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT binding_key, task_uid, account_id, source, project_id, provider_task_id,
                        uuid, base_title, base_revision, target_title, command_json,
                        earliest_send_ms, last_synced_ms, state, reason, observed_title,
                        observed_revision, field, base_value, target_value, observed_value
                 FROM pending_writes
                 ORDER BY earliest_send_ms, binding_key, task_uid",
            )
            .map_err(sqlite_err)?;
        let rows = stmt.query_map([], read_pending_row).map_err(sqlite_err)?;
        rows.map(|row| decode_pending_row(row.map_err(sqlite_err)?))
            .collect()
    }

    pub fn insert_in_flight(&mut self, record: &PendingWrite) -> Result<(), BackendError> {
        let (base_title, target_title, observed_title, base_value, target_value, observed_value) =
            match record.field {
                WriteField::Title => (
                    record.base_value.as_str(),
                    record.target_value.as_str(),
                    record.observed_value.as_deref(),
                    None,
                    None,
                    None,
                ),
                WriteField::Description | WriteField::Priority | WriteField::Labels => (
                    "",
                    "",
                    None,
                    Some(record.base_value.as_str()),
                    Some(record.target_value.as_str()),
                    record.observed_value.as_deref(),
                ),
            };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        let inserted = tx
            .execute(
                "INSERT INTO pending_writes (
                     binding_key, task_uid, account_id, source, project_id, provider_task_id,
                     uuid, base_title, base_revision, target_title, command_json,
                     earliest_send_ms, last_synced_ms, state, reason, observed_title,
                     observed_revision, field, base_value, target_value, observed_value
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)",
                params![
                    record.binding_key,
                    record.task_uid,
                    record.account_id,
                    record.source,
                    record.project_id,
                    record.provider_task_id,
                    record.uuid,
                    base_title,
                    record.base_revision,
                    target_title,
                    record.command_json,
                    record.earliest_send_ms,
                    record.last_synced_ms,
                    record.state.as_str(),
                    record.reason,
                    observed_title,
                    record.observed_revision,
                    record.field.as_str(),
                    base_value,
                    target_value,
                    observed_value,
                ],
            )
            .map_err(sqlite_err)?;
        if inserted != 1 {
            return Err(BackendError::Io(
                "failed to persist Todoist pending write".into(),
            ));
        }
        tx.commit().map_err(sqlite_err)
    }

    pub fn mark_state(
        &mut self,
        binding_key: &str,
        task_uid: &TaskUid,
        uuid: &str,
        update: StateUpdate<'_>,
    ) -> Result<(), BackendError> {
        let observed = update.observed_time_ms.filter(|ms| *ms > 0);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        tx.execute(
            "UPDATE pending_writes
             SET state = ?1,
                 reason = ?2,
                 observed_title = CASE WHEN field = 'title' THEN ?3 ELSE observed_title END,
                 observed_value = CASE WHEN field <> 'title' THEN ?3 ELSE observed_value END,
                 observed_revision = ?4,
                 last_synced_ms = MAX(last_synced_ms, COALESCE(?5, last_synced_ms))
             WHERE binding_key = ?6 AND task_uid = ?7 AND uuid = ?8",
            params![
                update.state.as_str(),
                update.reason,
                update.observed_value,
                update.observed_revision,
                observed,
                binding_key,
                task_uid.as_str(),
                uuid,
            ],
        )
        .map_err(sqlite_err)?;
        tx.commit().map_err(sqlite_err)
    }

    pub fn record_observed_time(
        &mut self,
        binding_key: &str,
        task_uid: &TaskUid,
        uuid: &str,
        observed_ms: i64,
    ) -> Result<(), BackendError> {
        if observed_ms <= 0 {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        tx.execute(
            "UPDATE pending_writes
             SET last_synced_ms = MAX(last_synced_ms, ?1)
             WHERE binding_key = ?2 AND task_uid = ?3 AND uuid = ?4",
            params![observed_ms, binding_key, task_uid.as_str(), uuid],
        )
        .map_err(sqlite_err)?;
        tx.commit().map_err(sqlite_err)
    }

    pub fn record_retry_send(
        &mut self,
        binding_key: &str,
        task_uid: &TaskUid,
        uuid: &str,
        send_now_ms: i64,
    ) -> Result<(), BackendError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        tx.execute(
            "UPDATE pending_writes
             SET state = ?1,
                 last_synced_ms = MAX(last_synced_ms, ?2)
             WHERE binding_key = ?3 AND task_uid = ?4 AND uuid = ?5",
            params![
                WriteState::InFlight.as_str(),
                send_now_ms,
                binding_key,
                task_uid.as_str(),
                uuid,
            ],
        )
        .map_err(sqlite_err)?;
        tx.commit().map_err(sqlite_err)
    }

    pub fn resolve_and_scrub(
        &mut self,
        binding_key: &str,
        task_uid: &TaskUid,
        expected_uuid: &str,
    ) -> Result<bool, BackendError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        let removed = tx
            .execute(
                "DELETE FROM pending_writes
                 WHERE binding_key = ?1 AND task_uid = ?2 AND uuid = ?3",
                params![binding_key, task_uid.as_str(), expected_uuid],
            )
            .map_err(sqlite_err)?;
        tx.commit().map_err(sqlite_err)?;
        Ok(removed > 0)
    }
}

pub(crate) fn journal_exists(cadet_home: &Path) -> Result<bool, BackendError> {
    let path = WriteJournal::db_path(cadet_home);
    match std::fs::symlink_metadata(&path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(BackendError::Io(format!(
            "could not inspect Todoist write journal at `{}`: {err}",
            path.display()
        ))),
    }
}

pub fn pending_writes(cadet_home: &Path) -> Result<Vec<PendingWrite>, BackendError> {
    if !journal_exists(cadet_home)? {
        return Ok(Vec::new());
    }
    WriteJournal::open(cadet_home)?.list_all()
}

pub fn reconcile_pending_write(
    cadet_home: &Path,
    binding_key: &str,
    task_uid: &TaskUid,
    expected_uuid: &str,
) -> Result<bool, BackendError> {
    let mut journal = WriteJournal::open(cadet_home)?;
    let _lock = journal.try_lock_task(binding_key, task_uid)?;
    journal.resolve_and_scrub(binding_key, task_uid, expected_uuid)
}

type PendingRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    i64,
    i64,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn read_pending_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PendingRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
        row.get(13)?,
        row.get(14)?,
        row.get(15)?,
        row.get(16)?,
        row.get(17)?,
        row.get(18)?,
        row.get(19)?,
        row.get(20)?,
    ))
}

fn decode_pending_row(row: PendingRow) -> Result<PendingWrite, BackendError> {
    let (
        binding_key,
        task_uid,
        account_id,
        source,
        project_id,
        provider_task_id,
        uuid,
        base_title,
        base_revision,
        target_title,
        command_json,
        earliest_send_ms,
        last_synced_ms,
        state,
        reason,
        observed_title,
        observed_revision,
        field,
        base_value,
        target_value,
        observed_value,
    ) = row;
    let field = WriteField::parse(&field)?;
    let (base_value, target_value, observed_value) = match field {
        WriteField::Title => (base_title, target_title, observed_title),
        WriteField::Description | WriteField::Priority | WriteField::Labels => {
            let missing = |column: &str| {
                BackendError::Io(format!(
                    "Todoist {} write journal entry is missing {column}",
                    field.label()
                ))
            };
            (
                base_value.ok_or_else(|| missing("base_value"))?,
                target_value.ok_or_else(|| missing("target_value"))?,
                observed_value,
            )
        }
    };
    Ok(PendingWrite {
        binding_key,
        task_uid,
        account_id,
        source,
        project_id,
        provider_task_id,
        uuid,
        field,
        base_value,
        base_revision,
        target_value,
        command_json,
        earliest_send_ms,
        last_synced_ms,
        state: WriteState::parse(&state)?,
        reason,
        observed_value,
        observed_revision,
    })
}

fn migrate_schema(conn: &mut Connection) -> Result<(), BackendError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sqlite_err)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS pending_writes (
             binding_key       TEXT NOT NULL,
             task_uid          TEXT NOT NULL,
             account_id        TEXT NOT NULL,
             source            TEXT NOT NULL,
             project_id        TEXT NOT NULL,
             provider_task_id  TEXT NOT NULL,
             uuid              TEXT NOT NULL UNIQUE,
             base_title        TEXT NOT NULL,
             base_revision     TEXT NOT NULL,
             target_title      TEXT NOT NULL,
             command_json      TEXT NOT NULL,
             earliest_send_ms  INTEGER NOT NULL,
             last_synced_ms    INTEGER NOT NULL,
             state             TEXT NOT NULL,
             reason            TEXT,
             observed_title    TEXT,
             observed_revision TEXT,
             field             TEXT NOT NULL DEFAULT 'title',
             base_value        TEXT,
             target_value      TEXT,
             observed_value    TEXT,
             PRIMARY KEY (binding_key, task_uid)
         ) STRICT;",
    )
    .map_err(sqlite_err)?;
    let existing: BTreeSet<String> = {
        let mut stmt = tx
            .prepare("PRAGMA table_info(pending_writes)")
            .map_err(sqlite_err)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(sqlite_err)?;
        rows.collect::<Result<BTreeSet<_>, _>>()
            .map_err(sqlite_err)?
    };
    for (col, ddl) in [
        (
            "field",
            "ALTER TABLE pending_writes ADD COLUMN field TEXT NOT NULL DEFAULT 'title'",
        ),
        (
            "base_value",
            "ALTER TABLE pending_writes ADD COLUMN base_value TEXT",
        ),
        (
            "target_value",
            "ALTER TABLE pending_writes ADD COLUMN target_value TEXT",
        ),
        (
            "observed_value",
            "ALTER TABLE pending_writes ADD COLUMN observed_value TEXT",
        ),
    ] {
        if !existing.contains(col) {
            tx.execute_batch(ddl).map_err(sqlite_err)?;
        }
    }
    tx.commit().map_err(sqlite_err)
}

fn sqlite_err(err: rusqlite::Error) -> BackendError {
    BackendError::Io(format!("Todoist write journal error: {err}"))
}

fn create_private_dir(path: &Path) -> Result<(), BackendError> {
    std::fs::create_dir_all(path)
        .map_err(|err| BackendError::Io(format!("could not create {}: {err}", path.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(|err| {
            BackendError::Io(format!("could not secure {}: {err}", path.display()))
        })?;
    }
    Ok(())
}

fn set_private_file(path: &Path) -> Result<(), BackendError> {
    #[cfg(unix)]
    if path.exists() {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|err| {
            BackendError::Io(format!("could not secure {}: {err}", path.display()))
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_pending() -> PendingWrite {
        let uuid = "11111111-2222-4333-8444-555555555555".to_string();
        let command_json =
            item_update_command_json(WriteField::Title, &uuid, "t-01", "New title").unwrap();
        PendingWrite {
            binding_key: "source:v1:todo:todoist:http://127.0.0.1:1:u-alpha".into(),
            task_uid: TaskUid::derived(&["test", "t-01"]).as_str().into(),
            account_id: "u-alpha".into(),
            source: "todo".into(),
            project_id: "p-A".into(),
            provider_task_id: "t-01".into(),
            uuid,
            field: WriteField::Title,
            base_value: "Old title".into(),
            base_revision: "rev-1".into(),
            target_value: "New title".into(),
            command_json,
            earliest_send_ms: 1_000_000,
            last_synced_ms: 1_000_000,
            state: WriteState::Uncertain,
            reason: None,
            observed_value: None,
            observed_revision: None,
        }
    }

    #[test]
    fn uuid_v4_has_valid_rfc4122_version_and_variant() {
        let first = generate_uuid_v4();
        let second = generate_uuid_v4();
        assert_ne!(first, second);
        let parts: Vec<_> = first.split('-').collect();
        assert_eq!(parts.len(), 5);
        assert_eq!(parts[0].len(), 8);
        assert_eq!(parts[1].len(), 4);
        assert_eq!(parts[2].len(), 4);
        assert_eq!(parts[3].len(), 4);
        assert_eq!(parts[4].len(), 12);
        assert!(parts[2].starts_with('4'), "{first}");
        assert!(
            matches!(parts[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b'),
            "{first}"
        );
    }

    #[test]
    fn retry_decision_allows_only_exact_match_inside_window_with_unchanged_remote() {
        let p = sample_pending();
        let rev1 = Revision::from_raw("rev-1");
        let rev2 = Revision::from_raw("rev-2");

        let base_check = RetryCheck {
            binding_key: &p.binding_key,
            account_id: "u-alpha",
            source: "todo",
            project_id: "p-A",
            provider_task_id: "t-01",
            desired_field: WriteField::Title,
            desired_value: "New title",
            live_value: "Old title",
            live_revision: &rev1,
            now_ms: 1_000_000 + MAX_SAFE_RETRY_AGE_MS - 1,
            live_synced_ms: 1_000_000,
        };

        assert_eq!(
            evaluate_pending_retry(&p, &base_check),
            RetryDecision::Replay
        );

        for rejected_age in [
            MAX_SAFE_RETRY_AGE_MS,
            DEDUP_WINDOW_MS - super::super::api::REQUEST_TIMEOUT_MS,
            DEDUP_WINDOW_MS - 1,
            DEDUP_WINDOW_MS,
        ] {
            assert!(
                matches!(
                    evaluate_pending_retry(
                        &p,
                        &RetryCheck {
                            now_ms: 1_000_000 + rejected_age,
                            ..base_check
                        },
                    ),
                    RetryDecision::NeedsReconciliation { .. }
                ),
                "age {rejected_age} should require reconciliation"
            );
        }

        assert!(matches!(
            evaluate_pending_retry(
                &p,
                &RetryCheck {
                    now_ms: 999_999,
                    ..base_check
                },
            ),
            RetryDecision::NeedsReconciliation { .. }
        ));

        assert!(matches!(
            evaluate_pending_retry(
                &p,
                &RetryCheck {
                    desired_field: WriteField::Description,
                    desired_value: "New description",
                    live_value: "",
                    now_ms: 1_001_000,
                    ..base_check
                },
            ),
            RetryDecision::DifferentField { .. }
        ));

        assert!(matches!(
            evaluate_pending_retry(
                &p,
                &RetryCheck {
                    desired_value: "Changed intent",
                    now_ms: 1_001_000,
                    ..base_check
                },
            ),
            RetryDecision::NeedsReconciliation { .. }
        ));

        assert!(matches!(
            evaluate_pending_retry(
                &p,
                &RetryCheck {
                    live_value: "New title",
                    live_revision: &rev2,
                    now_ms: 1_001_000,
                    ..base_check
                },
            ),
            RetryDecision::NeedsReconciliation { .. }
        ));

        assert!(matches!(
            evaluate_pending_retry(
                &p,
                &RetryCheck {
                    live_value: "Competing title",
                    live_revision: &rev2,
                    now_ms: 1_001_000,
                    ..base_check
                },
            ),
            RetryDecision::NeedsReconciliation { .. }
        ));
    }

    #[test]
    fn a_dropped_task_lock_is_free_while_its_descriptor_is_still_inherited() {
        let dir = tempfile::tempdir().unwrap();
        let journal = WriteJournal::open(dir.path()).unwrap();
        let pending = sample_pending();
        let uid = TaskUid::parse(&pending.task_uid).unwrap();

        let lock = journal.try_lock_task(&pending.binding_key, &uid).unwrap();
        let _inherited = lock.file.try_clone().unwrap();
        drop(lock);

        journal.try_lock_task(&pending.binding_key, &uid).unwrap();
    }

    #[test]
    fn journal_persists_locks_and_scrubs_title_text_on_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = WriteJournal::open(dir.path()).unwrap();
        let pending = sample_pending();
        let uid = TaskUid::parse(&pending.task_uid).unwrap();

        let lock = journal.try_lock_task(&pending.binding_key, &uid).unwrap();
        assert!(matches!(
            journal.try_lock_task(&pending.binding_key, &uid),
            Err(BackendError::ProjectBusy)
        ));

        journal.insert_in_flight(&pending).unwrap();
        assert_eq!(
            journal.get(&pending.binding_key, &uid).unwrap(),
            Some(pending.clone())
        );

        journal
            .record_observed_time(&pending.binding_key, &uid, &pending.uuid, 1_050_000)
            .unwrap();
        journal
            .record_observed_time(&pending.binding_key, &uid, &pending.uuid, 1_020_000)
            .unwrap();
        let observed = journal.get(&pending.binding_key, &uid).unwrap().unwrap();
        assert_eq!(observed.earliest_send_ms, 1_000_000);
        assert_eq!(observed.last_synced_ms, 1_050_000);

        journal
            .record_retry_send(&pending.binding_key, &uid, &pending.uuid, 1_090_000)
            .unwrap();
        let retried = journal.get(&pending.binding_key, &uid).unwrap().unwrap();
        assert_eq!(retried.earliest_send_ms, 1_000_000);
        assert_eq!(retried.last_synced_ms, 1_090_000);
        assert_eq!(retried.state, WriteState::InFlight);

        journal
            .mark_state(
                &pending.binding_key,
                &uid,
                &pending.uuid,
                StateUpdate {
                    state: WriteState::NeedsReconciliation,
                    reason: Some("expired"),
                    observed_value: Some("Other"),
                    observed_revision: Some("rev-2"),
                    observed_time_ms: Some(1_010_000),
                },
            )
            .unwrap();
        let loaded = journal.get(&pending.binding_key, &uid).unwrap().unwrap();
        assert_eq!(loaded.state, WriteState::NeedsReconciliation);
        assert_eq!(loaded.reason.as_deref(), Some("expired"));
        assert_eq!(loaded.earliest_send_ms, 1_000_000);
        assert_eq!(loaded.last_synced_ms, 1_090_000);

        assert!(
            !journal
                .resolve_and_scrub(&pending.binding_key, &uid, "wrong-uuid")
                .unwrap()
        );
        assert!(
            journal
                .resolve_and_scrub(&pending.binding_key, &uid, &pending.uuid)
                .unwrap()
        );
        assert!(journal.list_all().unwrap().is_empty());
        drop(lock);
    }

    #[test]
    fn command_verification_distinguishes_title_and_description_bytes() {
        let uuid = "11111111-2222-4333-8444-555555555555";
        let desc = "Line 1\r\n  indented\n\n";
        let desc_cmd =
            item_update_command_json(WriteField::Description, uuid, "t-01", desc).unwrap();
        assert!(verify_immutable_command(
            WriteField::Description,
            &desc_cmd,
            uuid,
            "t-01",
            desc
        ));
        assert!(!verify_immutable_command(
            WriteField::Description,
            &desc_cmd,
            uuid,
            "t-01",
            "Line 1\n  indented\n\n"
        ));
        assert!(!verify_immutable_command(
            WriteField::Title,
            &desc_cmd,
            uuid,
            "t-01",
            desc
        ));
        let empty_cmd =
            item_update_command_json(WriteField::Description, uuid, "t-01", "").unwrap();
        assert!(verify_immutable_command(
            WriteField::Description,
            &empty_cmd,
            uuid,
            "t-01",
            ""
        ));
        assert!(!verify_immutable_command(
            WriteField::Title,
            &empty_cmd,
            uuid,
            "t-01",
            ""
        ));
        assert!(!verify_immutable_command(
            WriteField::Description,
            &format!(
                r#"[{{"type":"item_update","uuid":"{uuid}","args":{{"id":"t-01","description":"","content":"x"}}}}]"#
            ),
            uuid,
            "t-01",
            ""
        ));
    }

    #[test]
    fn a_priority_command_carries_a_number_and_verifies_only_that_number() {
        let uuid = "11111111-2222-4333-8444-555555555555";
        let field = WriteField::Priority;
        for (name, number) in [("p1", 4), ("p2", 3), ("p3", 2), ("p4", 1)] {
            let command = item_update_command_json(field, uuid, "t-01", name).unwrap();
            let parsed: Value = serde_json::from_str(&command).unwrap();
            assert_eq!(parsed[0]["args"], json!({"id": "t-01", "priority": number}));
            assert!(verify_immutable_command(
                field, &command, uuid, "t-01", name
            ));
            let as_text = command.replace(&format!(":{number}"), &format!(":\"{number}\""));
            assert_ne!(as_text, command);
            for (command, value) in [(&as_text, name), (&command, "p9"), (&command, "4")] {
                assert!(
                    !verify_immutable_command(field, command, uuid, "t-01", value),
                    "{command} {value}"
                );
            }
        }
        assert!(matches!(
            item_update_command_json(field, uuid, "t-01", "urgent"),
            Err(BackendError::Refused(_))
        ));
    }

    fn labels(names: &[&str]) -> String {
        encode_labels(
            &names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn a_labels_command_carries_every_exact_name_and_verifies_only_that_list() {
        let uuid = "11111111-2222-4333-8444-555555555555";
        let field = WriteField::Labels;
        let names = [
            "a, b",
            "a",
            " padded ",
            "say \"hi\"",
            "café ☕",
            "Home",
            "home",
        ];
        let command = item_update_command_json(field, uuid, "t-01", &labels(&names)).unwrap();
        let parsed: Value = serde_json::from_str(&command).unwrap();
        assert_eq!(parsed[0]["args"], json!({"id": "t-01", "labels": names}));
        assert!(verify_immutable_command(
            field,
            &command,
            uuid,
            "t-01",
            &labels(&names)
        ));
        for other in [
            labels(&[
                "a",
                "b",
                "a",
                " padded ",
                "say \"hi\"",
                "café ☕",
                "Home",
                "home",
            ]),
            labels(&names[1..]),
            "a, b".into(),
        ] {
            assert!(
                !verify_immutable_command(field, &command, uuid, "t-01", &other),
                "{other}"
            );
        }
    }

    #[test]
    fn labels_are_the_same_whatever_their_order_and_repeats_but_not_their_spelling() {
        let field = WriteField::Labels;
        for (a, b, same) in [
            (labels(&["a", "b"]), labels(&["b", "a", "b"]), true),
            (labels(&[]), labels(&[]), true),
            (labels(&["a", "b"]), labels(&["a"]), false),
            (labels(&["a,b"]), labels(&["a", "b"]), false),
            (labels(&["home"]), labels(&["home "]), false),
            (labels(&["home"]), labels(&["Home"]), false),
            (labels(&[]), "not json".into(), false),
        ] {
            assert_eq!(field.is_same(&a, &b), same, "{a} {b}");
        }
        assert!(!WriteField::Title.is_same(r#"["a","b"]"#, r#"["b","a"]"#));
    }

    #[test]
    fn labels_to_send_keep_todoists_order_and_append_each_new_name_once() {
        for (live, wanted, sent) in [
            (&["b", "a"][..], &["a", "c", "b"][..], &["b", "a", "c"][..]),
            (&["b", "a"], &["a"], &["a"]),
            (&["b", "a"], &[], &[]),
            (&[], &["z", "y", "z"], &["z", "y"]),
            (&["a", "a"], &["a", "b"], &["a", "b"]),
        ] {
            let owned = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
            assert_eq!(labels_to_send(&owned(live), &owned(wanted)), sent);
        }
    }

    fn write_legacy_journal(home: &Path) -> (&'static str, String) {
        let db_path = WriteJournal::db_path(home);
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let uuid = "11111111-2222-4333-8444-555555555555";
        let cmd_json =
            item_update_command_json(WriteField::Title, uuid, "t-01", "Legacy new").unwrap();
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE pending_writes (
                 binding_key       TEXT NOT NULL,
                 task_uid          TEXT NOT NULL,
                 account_id        TEXT NOT NULL,
                 source            TEXT NOT NULL,
                 project_id        TEXT NOT NULL,
                 provider_task_id  TEXT NOT NULL,
                 uuid              TEXT NOT NULL UNIQUE,
                 base_title        TEXT NOT NULL,
                 base_revision     TEXT NOT NULL,
                 target_title      TEXT NOT NULL,
                 command_json      TEXT NOT NULL,
                 earliest_send_ms  INTEGER NOT NULL,
                 last_synced_ms    INTEGER NOT NULL,
                 state             TEXT NOT NULL,
                 reason            TEXT,
                 observed_title    TEXT,
                 observed_revision TEXT,
                 PRIMARY KEY (binding_key, task_uid)
             ) STRICT;",
        )
        .unwrap();
        let uid = TaskUid::derived(&["test", "t-01"]);
        let binding = "source:v1:todo:todoist:http://127.0.0.1:1:u-alpha";
        conn.execute(
            "INSERT INTO pending_writes VALUES (?1,?2,'u-alpha','todo','p-A','t-01',?3,'Legacy old','rev-1','Legacy new',?4,1000,2000,'uncertain','lost',NULL,NULL)",
            params![binding, uid.as_str(), uuid, cmd_json],
        )
        .unwrap();
        (binding, cmd_json)
    }

    fn open_concurrently(home: &Path) -> Vec<Vec<PendingWrite>> {
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            let readers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        let journal = WriteJournal::open(home).unwrap();
                        let pragma = |name: &str| -> String {
                            journal
                                .conn
                                .query_row(
                                    &format!("SELECT CAST({name} AS TEXT) FROM pragma_{name}"),
                                    [],
                                    |row| row.get(0),
                                )
                                .unwrap()
                        };
                        assert_eq!(pragma("journal_mode"), "wal");
                        assert_eq!(pragma("synchronous"), "2");
                        assert_eq!(pragma("secure_delete"), "1");
                        journal.list_all().unwrap()
                    })
                })
                .collect();
            readers
                .into_iter()
                .map(|reader| reader.join().unwrap())
                .collect()
        })
    }

    #[test]
    fn concurrent_opens_on_a_missing_journal_succeed() {
        for _ in 0..25 {
            let dir = tempfile::tempdir().unwrap();
            assert_eq!(open_concurrently(dir.path()), vec![Vec::new(); 8]);
        }
    }

    #[test]
    fn concurrent_opens_on_a_legacy_journal_read_the_same_intact_row() {
        for _ in 0..25 {
            let dir = tempfile::tempdir().unwrap();
            let (binding, command_json) = write_legacy_journal(dir.path());
            let legacy = PendingWrite {
                binding_key: binding.into(),
                task_uid: TaskUid::derived(&["test", "t-01"]).as_str().into(),
                account_id: "u-alpha".into(),
                source: "todo".into(),
                project_id: "p-A".into(),
                provider_task_id: "t-01".into(),
                uuid: "11111111-2222-4333-8444-555555555555".into(),
                field: WriteField::Title,
                base_value: "Legacy old".into(),
                base_revision: "rev-1".into(),
                target_value: "Legacy new".into(),
                command_json,
                earliest_send_ms: 1000,
                last_synced_ms: 2000,
                state: WriteState::Uncertain,
                reason: Some("lost".into()),
                observed_value: None,
                observed_revision: None,
            };
            assert_eq!(open_concurrently(dir.path()), vec![vec![legacy]; 8]);
        }
    }

    #[test]
    fn legacy_title_journal_migrates_concurrently_and_rolls_back_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let (binding, cmd_json) = write_legacy_journal(dir.path());
        let db_path = WriteJournal::db_path(dir.path());

        {
            let mut conn = Connection::open(&db_path).unwrap();
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            tx.execute_batch(
                "ALTER TABLE pending_writes ADD COLUMN field TEXT NOT NULL DEFAULT 'title'",
            )
            .unwrap();
            drop(tx);
        }
        let check_conn = Connection::open(&db_path).unwrap();
        let col_count: usize = check_conn
            .prepare("PRAGMA table_info(pending_writes)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .count();
        assert_eq!(col_count, 17);
        drop(check_conn);

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let path = dir.path().to_path_buf();
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    let journal = WriteJournal::open(&path).unwrap();
                    journal.list_all().unwrap()
                })
            })
            .collect();
        for handle in handles {
            let rows = handle.join().unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].field, WriteField::Title);
            assert_eq!(rows[0].base_value, "Legacy old");
            assert_eq!(rows[0].target_value, "Legacy new");
            assert_eq!(rows[0].command_json, cmd_json);
            assert_eq!(rows[0].earliest_send_ms, 1000);
            assert_eq!(rows[0].last_synced_ms, 2000);
            assert_eq!(rows[0].state, WriteState::Uncertain);
        }

        let mut journal = WriteJournal::open(dir.path()).unwrap();
        let desc_uid = TaskUid::derived(&["test", "t-02"]);
        let desc_uuid = "22222222-3333-4444-8555-666666666666";
        let desc_cmd =
            item_update_command_json(WriteField::Description, desc_uuid, "t-02", "Body\r\nline")
                .unwrap();
        journal
            .insert_in_flight(&PendingWrite {
                binding_key: binding.into(),
                task_uid: desc_uid.as_str().into(),
                account_id: "u-alpha".into(),
                source: "todo".into(),
                project_id: "p-A".into(),
                provider_task_id: "t-02".into(),
                uuid: desc_uuid.into(),
                field: WriteField::Description,
                base_value: "Old\n".into(),
                base_revision: "rev-d".into(),
                target_value: "Body\r\nline".into(),
                command_json: desc_cmd,
                earliest_send_ms: 3000,
                last_synced_ms: 3000,
                state: WriteState::Uncertain,
                reason: None,
                observed_value: None,
                observed_revision: None,
            })
            .unwrap();
        let raw_conn = Connection::open(&db_path).unwrap();
        let (bt, tt, ot): (String, String, Option<String>) = raw_conn
            .query_row(
                "SELECT base_title, target_title, observed_title FROM pending_writes WHERE uuid = ?1",
                params![desc_uuid],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((bt.as_str(), tt.as_str(), ot), ("", "", None));
        journal
            .mark_state(
                binding,
                &desc_uid,
                desc_uuid,
                StateUpdate {
                    state: WriteState::NeedsReconciliation,
                    reason: Some("changed"),
                    observed_value: Some("Remote\nbody"),
                    observed_revision: Some("rev-d2"),
                    observed_time_ms: Some(4000),
                },
            )
            .unwrap();
        let loaded = journal.get(binding, &desc_uid).unwrap().unwrap();
        assert_eq!(loaded.observed_value.as_deref(), Some("Remote\nbody"));
        assert_eq!(loaded.last_synced_ms, 4000);
        raw_conn
            .execute(
                "UPDATE pending_writes SET base_value = NULL WHERE uuid = ?1",
                params![desc_uuid],
            )
            .unwrap();
        assert!(matches!(
            journal.get(binding, &desc_uid),
            Err(BackendError::Io(_))
        ));
    }
}
