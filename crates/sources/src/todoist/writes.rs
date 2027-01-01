use cadet_core::{BackendError, Revision, TaskUid};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingWrite {
    pub binding_key: String,
    pub task_uid: String,
    pub account_id: String,
    pub source: String,
    pub project_id: String,
    pub provider_task_id: String,
    pub uuid: String,
    pub base_title: String,
    pub base_revision: String,
    pub target_title: String,
    pub command_json: String,
    pub earliest_send_ms: i64,
    pub last_synced_ms: i64,
    pub state: WriteState,
    pub reason: Option<String>,
    pub observed_title: Option<String>,
    pub observed_revision: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryDecision {
    Replay,
    NeedsReconciliation {
        reason: String,
        observed_title: Option<String>,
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

pub fn item_update_title_command_json(
    uuid: &str,
    provider_task_id: &str,
    content: &str,
) -> Result<String, BackendError> {
    let commands = json!([{
        "type": "item_update",
        "uuid": uuid,
        "args": {
            "id": provider_task_id,
            "content": content,
        }
    }]);
    serde_json::to_string(&commands).map_err(|err| BackendError::Io(err.to_string()))
}

pub fn verify_immutable_title_command(
    command_json: &str,
    uuid: &str,
    provider_task_id: &str,
    content: &str,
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
        && args.get("content").and_then(Value::as_str) == Some(content)
}

#[derive(Debug, Clone, Copy)]
pub struct RetryCheck<'a> {
    pub binding_key: &'a str,
    pub account_id: &'a str,
    pub source: &'a str,
    pub project_id: &'a str,
    pub provider_task_id: &'a str,
    pub desired_title: &'a str,
    pub live_title: &'a str,
    pub live_revision: &'a Revision,
    pub now_ms: i64,
    pub live_synced_ms: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct StateUpdate<'a> {
    pub state: WriteState,
    pub reason: Option<&'a str>,
    pub observed_title: Option<&'a str>,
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
    let blocked = |reason: String| RetryDecision::NeedsReconciliation {
        reason,
        observed_title: Some(check.live_title.to_string()),
        observed_revision: Some(live_rev.clone()),
    };

    if pending.binding_key != check.binding_key
        || pending.account_id != check.account_id
        || pending.source != check.source
        || pending.project_id != check.project_id
        || pending.provider_task_id != check.provider_task_id
    {
        return blocked(
            "pending Todoist title edit belongs to a different binding or task; reconcile before writing"
                .into(),
        );
    }

    if pending.state == WriteState::NeedsReconciliation {
        return blocked(
            pending
                .reason
                .clone()
                .unwrap_or_else(|| "pending Todoist title edit requires reconciliation".into()),
        );
    }

    if check.desired_title != pending.target_title {
        return blocked(
            "previous Todoist title edit outcome is uncertain for a different title; never reusing its UUID — reconcile first"
                .into(),
        );
    }

    if !verify_immutable_title_command(
        &pending.command_json,
        &pending.uuid,
        &pending.provider_task_id,
        &pending.target_title,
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

    if check.live_title == pending.target_title {
        return blocked(
            "Todoist already shows the requested title after an uncertain write; Cadet cannot confirm authorship and will not replay — reconcile to continue"
                .into(),
        );
    }

    if check.live_title != pending.base_title || live_rev != pending.base_revision {
        return blocked(
            "Todoist task changed after an uncertain write; automatic retry refused even inside the deduplication window — reconcile and decide again"
                .into(),
        );
    }

    RetryDecision::Replay
}

pub struct TaskWriteLock {
    _file: File,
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
        let conn = Connection::open(&db_path).map_err(sqlite_err)?;
        set_private_file(&db_path)?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(sqlite_err)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA secure_delete = ON;
             CREATE TABLE IF NOT EXISTS pending_writes (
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
        .map_err(sqlite_err)?;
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
            Ok(()) => Ok(TaskWriteLock { _file: file }),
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
                        observed_revision
                 FROM pending_writes
                 WHERE binding_key = ?1 AND task_uid = ?2",
            )
            .map_err(sqlite_err)?;
        let row = stmt
            .query_row(params![binding_key, task_uid.as_str()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, String>(9)?,
                    row.get::<_, String>(10)?,
                    row.get::<_, i64>(11)?,
                    row.get::<_, i64>(12)?,
                    row.get::<_, String>(13)?,
                    row.get::<_, Option<String>>(14)?,
                    row.get::<_, Option<String>>(15)?,
                    row.get::<_, Option<String>>(16)?,
                ))
            })
            .optional()
            .map_err(sqlite_err)?;
        row.map(
            |(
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
            )| {
                Ok(PendingWrite {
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
                    state: WriteState::parse(&state)?,
                    reason,
                    observed_title,
                    observed_revision,
                })
            },
        )
        .transpose()
    }

    pub fn list_all(&self) -> Result<Vec<PendingWrite>, BackendError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT binding_key, task_uid, account_id, source, project_id, provider_task_id,
                        uuid, base_title, base_revision, target_title, command_json,
                        earliest_send_ms, last_synced_ms, state, reason, observed_title,
                        observed_revision
                 FROM pending_writes
                 ORDER BY earliest_send_ms, binding_key, task_uid",
            )
            .map_err(sqlite_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, String>(9)?,
                    row.get::<_, String>(10)?,
                    row.get::<_, i64>(11)?,
                    row.get::<_, i64>(12)?,
                    row.get::<_, String>(13)?,
                    row.get::<_, Option<String>>(14)?,
                    row.get::<_, Option<String>>(15)?,
                    row.get::<_, Option<String>>(16)?,
                ))
            })
            .map_err(sqlite_err)?;
        rows.map(|row| {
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
            ) = row.map_err(sqlite_err)?;
            Ok(PendingWrite {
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
                state: WriteState::parse(&state)?,
                reason,
                observed_title,
                observed_revision,
            })
        })
        .collect()
    }

    pub fn insert_in_flight(&mut self, record: &PendingWrite) -> Result<(), BackendError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        let inserted = tx
            .execute(
                "INSERT INTO pending_writes (
                     binding_key, task_uid, account_id, source, project_id, provider_task_id,
                     uuid, base_title, base_revision, target_title, command_json,
                     earliest_send_ms, last_synced_ms, state, reason, observed_title,
                     observed_revision
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                params![
                    record.binding_key,
                    record.task_uid,
                    record.account_id,
                    record.source,
                    record.project_id,
                    record.provider_task_id,
                    record.uuid,
                    record.base_title,
                    record.base_revision,
                    record.target_title,
                    record.command_json,
                    record.earliest_send_ms,
                    record.last_synced_ms,
                    record.state.as_str(),
                    record.reason,
                    record.observed_title,
                    record.observed_revision,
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
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        tx.execute(
            "UPDATE pending_writes
             SET state = ?1,
                 reason = ?2,
                 observed_title = ?3,
                 observed_revision = ?4,
                 last_synced_ms = MAX(last_synced_ms, COALESCE(?5, last_synced_ms))
             WHERE binding_key = ?6 AND task_uid = ?7 AND uuid = ?8",
            params![
                update.state.as_str(),
                update.reason,
                update.observed_title,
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

pub fn pending_writes(cadet_home: &Path) -> Result<Vec<PendingWrite>, BackendError> {
    if !WriteJournal::db_path(cadet_home).exists() {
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
        let command_json = item_update_title_command_json(&uuid, "t-01", "New title").unwrap();
        PendingWrite {
            binding_key: "source:v1:todo:todoist:http://127.0.0.1:1:u-alpha".into(),
            task_uid: TaskUid::derived(&["test", "t-01"]).as_str().into(),
            account_id: "u-alpha".into(),
            source: "todo".into(),
            project_id: "p-A".into(),
            provider_task_id: "t-01".into(),
            uuid,
            base_title: "Old title".into(),
            base_revision: "rev-1".into(),
            target_title: "New title".into(),
            command_json,
            earliest_send_ms: 1_000_000,
            last_synced_ms: 1_000_000,
            state: WriteState::Uncertain,
            reason: None,
            observed_title: None,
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
            desired_title: "New title",
            live_title: "Old title",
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
                    desired_title: "Changed intent",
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
                    live_title: "New title",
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
                    live_title: "Competing title",
                    live_revision: &rev2,
                    now_ms: 1_001_000,
                    ..base_check
                },
            ),
            RetryDecision::NeedsReconciliation { .. }
        ));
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
                    observed_title: Some("Other"),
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
}
