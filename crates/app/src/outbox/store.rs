use super::{
    ChangeId, Outbox, OutboxError, OutboxProblem, OutboxProject, PendingProjectChanges,
    ProblemResolution, TaskChange, WaitingChange,
};
use cadet_core::merge::TaskField;
use cadet_core::{Task, TaskKey, TaskUid};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::Path;
use std::time::Duration;

#[cfg(test)]
mod tests;

const SCHEMA: &str = "
    BEGIN IMMEDIATE;
    CREATE TABLE changes (
        seq INTEGER PRIMARY KEY,
        id TEXT NOT NULL UNIQUE,
        source TEXT NOT NULL,
        endpoint TEXT NOT NULL,
        project TEXT NOT NULL,
        uid TEXT NOT NULL,
        change TEXT NOT NULL,
        phase TEXT NOT NULL,
        problem INTEGER NOT NULL CHECK (problem IN (0, 1)),
        creation INTEGER NOT NULL CHECK (creation IN (0, 1)),
        failures INTEGER NOT NULL DEFAULT 0,
        retry_ms INTEGER,
        write_failures INTEGER NOT NULL DEFAULT 0
    ) STRICT;
    CREATE INDEX changes_by_project ON changes (source, endpoint, project, seq);
    CREATE INDEX changes_by_task ON changes (source, endpoint, project, uid, seq);
    CREATE UNIQUE INDEX changes_by_creation ON changes (source, endpoint, uid) WHERE creation = 1;
    CREATE TABLE project_retries (
        source TEXT NOT NULL,
        endpoint TEXT NOT NULL,
        project TEXT NOT NULL,
        failures INTEGER NOT NULL,
        retry_ms INTEGER NOT NULL,
        PRIMARY KEY (source, endpoint, project)
    ) STRICT;
    CREATE TABLE project_capabilities (
        source TEXT NOT NULL,
        endpoint TEXT NOT NULL,
        project TEXT NOT NULL,
        queued_writes INTEGER NOT NULL CHECK (queued_writes IN (0, 1)),
        PRIMARY KEY (source, endpoint, project)
    ) STRICT;
    CREATE TABLE active_targets (
        source TEXT NOT NULL,
        address_endpoint TEXT NOT NULL,
        project TEXT NOT NULL,
        endpoint TEXT NOT NULL,
        PRIMARY KEY (source, address_endpoint, project)
    ) STRICT;
    PRAGMA user_version = 1;
    COMMIT;";

const COLUMNS: &str = "seq, id, source, endpoint, project, uid, change, phase, failures, retry_ms, problem, creation, write_failures";
const PROJECT_CAPABILITIES: &str = "CREATE TABLE IF NOT EXISTS project_capabilities (
    source TEXT NOT NULL,
    endpoint TEXT NOT NULL,
    project TEXT NOT NULL,
    queued_writes INTEGER NOT NULL CHECK (queued_writes IN (0, 1)),
    PRIMARY KEY (source, endpoint, project)
) STRICT";
const ACTIVE_TARGETS: &str = "CREATE TABLE IF NOT EXISTS active_targets (
        source TEXT NOT NULL,
        address_endpoint TEXT NOT NULL,
        project TEXT NOT NULL,
        endpoint TEXT NOT NULL,
        PRIMARY KEY (source, address_endpoint, project)
    ) STRICT;
    INSERT OR IGNORE INTO active_targets (source, address_endpoint, project, endpoint)
    SELECT source, endpoint, project, endpoint
    FROM project_capabilities
    WHERE instr(endpoint, ':') = 0;";

#[derive(Debug, Serialize, Deserialize)]
pub(super) enum Phase {
    Waiting { force: bool },
    Sending(Box<Attempt>),
    Refresh(Option<Box<Problem>>),
    Problem(Box<Problem>),
}

impl Phase {
    pub(super) fn is_problem(&self) -> bool {
        matches!(self, Self::Problem(_))
    }

    pub(super) fn unsent_force(&self) -> Option<bool> {
        match self {
            Self::Waiting { force } => Some(*force),
            Self::Sending(attempt) => attempt.unsent_force,
            _ => None,
        }
    }

    fn validate(&self, uid: &TaskUid, problem: bool) -> Result<(), OutboxError> {
        let valid_change = |change: &TaskChange| {
            change.validate()?;
            if change.task().uid != *uid {
                return Err(OutboxError::Change(
                    "task outbox state refers to a different task".into(),
                ));
            }
            Ok(())
        };
        if self.is_problem() != problem {
            return Err(OutboxError::Change(
                "task outbox row has a mismatched status".into(),
            ));
        }
        let valid_attempt = |attempt: &Attempt| {
            valid_change(&attempt.sent)?;
            if attempt.sent.before().is_some() != attempt.expected.is_some() {
                return Err(OutboxError::Change(
                    "task outbox request has a mismatched precondition".into(),
                ));
            }
            if let Some(issue) = &attempt.conflict {
                valid_change(&issue.change)?;
            }
            Ok(())
        };
        match self {
            Phase::Sending(attempt) => valid_attempt(attempt)?,
            Phase::Refresh(Some(issue)) | Phase::Problem(issue) => {
                valid_change(&issue.change)?;
                if let Some(attempt) = &issue.attempt {
                    valid_attempt(attempt)?;
                }
            }
            Phase::Waiting { .. } | Phase::Refresh(None) => {}
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Attempt {
    pub(super) sent: TaskChange,
    pub(super) expected: Option<String>,
    pub(super) set: BTreeSet<String>,
    pub(super) normalize_due_spelling: bool,
    pub(super) conflict: Option<Box<Problem>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) unsent_force: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Problem {
    pub(super) change: TaskChange,
    pub(super) reason: String,
    pub(super) kind: ProblemKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) attempt: Option<Box<Attempt>>,
}

impl Problem {
    fn retry_action(&self) -> Option<ProblemResolution> {
        if self.kind == ProblemKind::Refusal
            && !self.change.options.allow_open_sub_tasks
            && self.reason.starts_with("cannot close ")
            && self.reason.ends_with(" --force` to close anyway")
        {
            return Some(ProblemResolution::CloseAnyway);
        }
        self.kind.retry_action()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum ProblemKind {
    FieldConflict,
    Conflict,
    Refusal,
    UnsafeRetry,
    Cache,
}

impl ProblemKind {
    fn retry_action(self) -> Option<ProblemResolution> {
        match self {
            Self::Refusal => Some(ProblemResolution::Retry),
            Self::FieldConflict | Self::Conflict => Some(ProblemResolution::UseMine),
            Self::UnsafeRetry | Self::Cache => None,
        }
    }
}

pub(super) struct Entry {
    pub(super) seq: i64,
    pub(super) id: ChangeId,
    pub(super) project: OutboxProject,
    pub(super) change: TaskChange,
    pub(super) phase: Phase,
    pub(super) failures: u32,
    pub(super) retry_ms: Option<i64>,
    pub(super) write_failures: u32,
}

impl Entry {
    pub(super) fn creation_arrived(&self) -> bool {
        self.change.is_create() && self.change.task().key.number != 0
    }
}

pub(super) struct ProjectLock(File);

impl Drop for ProjectLock {
    fn drop(&mut self) {
        // A child between fork and exec can still hold the same open file description.
        let _ = self.0.unlock();
    }
}

impl Outbox {
    pub fn open(home: &Path) -> Result<Self, OutboxError> {
        let directory = home.join("outbox");
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(&directory)
            .map_err(|error| located(&directory, error))?;
        #[cfg(unix)]
        require_private(&directory)?;
        let path = directory.join("changes.sqlite3");
        if !path.try_exists()? {
            initialize(&directory, &path).map_err(|error| located(&path, error))?;
        }
        #[cfg(unix)]
        require_private(&path)?;
        let db = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(|error| located(&path, error))?;
        db.busy_timeout(Duration::from_secs(5))?;
        let version = db
            .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .map_err(|error| located(&path, error))?;
        if version != 1 {
            return Err(OutboxError::Version { path, version });
        }
        db.execute_batch(
            "PRAGMA synchronous = FULL; PRAGMA fullfsync = ON; PRAGMA checkpoint_fullfsync = ON;",
        )?;
        let has_capabilities: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'project_capabilities')",
            [],
            |row| row.get(0),
        )?;
        let has_active_targets: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'active_targets')",
            [],
            |row| row.get(0),
        )?;
        if !has_capabilities || !has_active_targets {
            let tx = transaction(&db)?;
            if !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'project_capabilities')",
                [],
                |row| row.get::<_, bool>(0),
            )? {
                tx.execute_batch(PROJECT_CAPABILITIES)?;
            }
            if !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'active_targets')",
                [],
                |row| row.get::<_, bool>(0),
            )? {
                tx.execute_batch(ACTIVE_TARGETS)?;
            }
            tx.commit()?;
        }
        Ok(Self { directory, db })
    }

    pub fn data_version(&self) -> Result<i64, OutboxError> {
        Ok(self
            .db
            .pragma_query_value(None, "data_version", |row| row.get(0))?)
    }

    pub fn queued_writes_supported(
        &self,
        project: &OutboxProject,
    ) -> Result<Option<bool>, OutboxError> {
        Ok(self
            .db
            .query_row(
                "SELECT queued_writes FROM project_capabilities
             WHERE source = ?1 AND endpoint = ?2 AND project = ?3",
                params![project.source, project.endpoint, project.project],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn record_queued_write_support(
        &self,
        project: &OutboxProject,
        supported: bool,
    ) -> Result<(), OutboxError> {
        self.db.execute(
            "INSERT INTO project_capabilities (source, endpoint, project, queued_writes)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (source, endpoint, project) DO UPDATE SET queued_writes = excluded.queued_writes
             WHERE queued_writes != excluded.queued_writes",
            params![project.source, project.endpoint, project.project, supported],
        )?;
        Ok(())
    }

    pub fn record_project_target(
        &self,
        project: &OutboxProject,
        supported: bool,
    ) -> Result<(), OutboxError> {
        let tx = transaction(&self.db)?;
        tx.execute(
            "INSERT INTO project_capabilities (source, endpoint, project, queued_writes)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (source, endpoint, project) DO UPDATE SET queued_writes = excluded.queued_writes
             WHERE queued_writes != excluded.queued_writes",
            params![project.source, project.endpoint, project.project, supported],
        )?;
        tx.execute(
            "INSERT INTO active_targets (source, address_endpoint, project, endpoint)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (source, address_endpoint, project) DO UPDATE SET endpoint = excluded.endpoint
             WHERE endpoint != excluded.endpoint",
            params![
                project.source,
                project.address_endpoint(),
                project.project,
                project.endpoint
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn project_target_state(
        &self,
        base: &OutboxProject,
    ) -> Result<Option<(OutboxProject, bool)>, OutboxError> {
        active_target_state(&self.db, base)
    }

    pub fn clear_active_targets_for_source(&self, source: &str) -> Result<(), OutboxError> {
        self.db.execute(
            "DELETE FROM active_targets WHERE source = ?1",
            params![source],
        )?;
        Ok(())
    }

    pub fn clear_active_target_for_project(
        &self,
        source: &str,
        project: &str,
    ) -> Result<(), OutboxError> {
        self.db.execute(
            "DELETE FROM active_targets WHERE source = ?1 AND project = ?2",
            params![source, project],
        )?;
        Ok(())
    }

    pub fn enqueue(
        &self,
        project: &OutboxProject,
        mut change: TaskChange,
    ) -> Result<ChangeId, OutboxError> {
        change.validate()?;
        change.normalize_due();
        let tx = transaction(&self.db)?;
        let id = enqueue_in_tx(&tx, project, &change)?;
        tx.commit()?;
        Ok(id)
    }

    pub fn enqueue_for_active_target(
        &self,
        base: &OutboxProject,
        expected: &OutboxProject,
        mut change: TaskChange,
    ) -> Result<Option<ChangeId>, OutboxError> {
        change.validate()?;
        change.normalize_due();
        let tx = transaction(&self.db)?;
        let active = active_target_state(&tx, base)?
            .and_then(|(target, supported)| supported.then_some(target));
        if active.as_ref() != Some(expected) {
            return Ok(None);
        }
        let id = enqueue_in_tx(&tx, expected, &change)?;
        tx.commit()?;
        Ok(Some(id))
    }

    pub fn projects(&self) -> Result<Vec<OutboxProject>, OutboxError> {
        let mut stmt = self.db.prepare(
            "SELECT DISTINCT source, endpoint, project FROM changes WHERE problem = 0
             ORDER BY source, endpoint, project",
        )?;
        Ok(stmt
            .query_map([], |row| project_at(row, 0))?
            .collect::<Result<_, _>>()?)
    }

    pub fn pending_for_project(
        &self,
        project: &OutboxProject,
    ) -> Result<PendingProjectChanges, OutboxError> {
        let (waiting, problems): (bool, bool) = self.db.query_row(
            "SELECT
                EXISTS(SELECT 1 FROM changes WHERE source = ?1 AND endpoint = ?2 AND project = ?3 AND problem = 0),
                EXISTS(SELECT 1 FROM changes WHERE source = ?1 AND endpoint = ?2 AND project = ?3 AND problem = 1)",
            params![project.source, project.endpoint, project.project],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(PendingProjectChanges { waiting, problems })
    }

    pub fn waiting_changes(&self) -> Result<Vec<WaitingChange>, OutboxError> {
        Ok(query(
            &self.db,
            &format!("SELECT {COLUMNS} FROM changes WHERE problem = 0 ORDER BY seq"),
            [],
        )?
        .into_iter()
        .map(|entry| WaitingChange {
            id: entry.id,
            project: entry.project,
            change: entry.change,
            can_take_back: entry.phase.unsent_force().is_some(),
        })
        .collect())
    }

    pub fn take_back(&self, id: &ChangeId) -> Result<(), OutboxError> {
        let tx = transaction(&self.db)?;
        let entry = query(
            &tx,
            &format!("SELECT {COLUMNS} FROM changes WHERE id = ?1 AND problem = 0"),
            [id.as_str()],
        )?
        .pop()
        .ok_or_else(|| OutboxError::Change("that change is no longer waiting".into()))?;
        if entry.phase.unsent_force().is_none() {
            return Err(OutboxError::Change(
                "this change may already have reached the server".into(),
            ));
        }
        if entry.change.is_create() {
            cancel_links_to_creation(&tx, &entry.project, &entry.change)?;
        }
        remove(&tx, id)?;
        tx.commit()?;
        Ok(())
    }

    pub fn try_now(&self, project: &OutboxProject) -> Result<(), OutboxError> {
        let tx = transaction(&self.db)?;
        let key = params![project.source, project.endpoint, project.project];
        tx.execute(
            "UPDATE project_retries SET retry_ms = 0
             WHERE source = ?1 AND endpoint = ?2 AND project = ?3 AND retry_ms != 0",
            key,
        )?;
        tx.execute(
            "UPDATE changes SET retry_ms = NULL
             WHERE source = ?1 AND endpoint = ?2 AND project = ?3
             AND problem = 0 AND retry_ms IS NOT NULL",
            key,
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn problems(&self) -> Result<Vec<OutboxProblem>, OutboxError> {
        let entries = query(
            &self.db,
            &format!("SELECT {COLUMNS} FROM changes WHERE problem = 1 ORDER BY seq"),
            [],
        )?;
        Ok(entries
            .into_iter()
            .filter_map(|entry| {
                let Phase::Problem(problem) = entry.phase else {
                    return None;
                };
                let retry_action = problem.retry_action();
                let reason = if problem.kind == ProblemKind::FieldConflict {
                    let fields = problem
                        .change
                        .fields()
                        .iter()
                        .map(TaskField::name)
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("{} ({fields})", problem.reason)
                } else {
                    problem.reason
                };
                Some(OutboxProblem {
                    id: entry.id,
                    project: entry.project,
                    change: problem.change,
                    reason,
                    retry_action,
                })
            })
            .collect())
    }

    pub fn resolve(
        &self,
        id: &ChangeId,
        resolution: ProblemResolution,
    ) -> Result<Option<ChangeId>, OutboxError> {
        self.resolve_problem(id, resolution, None)
    }

    pub fn use_mine_against(
        &self,
        id: &ChangeId,
        shown: &Task,
    ) -> Result<Option<ChangeId>, OutboxError> {
        self.resolve_problem(id, ProblemResolution::UseMine, Some(shown))
    }

    fn resolve_problem(
        &self,
        id: &ChangeId,
        resolution: ProblemResolution,
        shown: Option<&Task>,
    ) -> Result<Option<ChangeId>, OutboxError> {
        let tx = transaction(&self.db)?;
        let entry = query(
            &tx,
            &format!("SELECT {COLUMNS} FROM changes WHERE id = ?1 AND problem = 1"),
            [id.as_str()],
        )?
        .pop()
        .ok_or_else(|| OutboxError::Change("that task change no longer has a problem".into()))?;
        let Phase::Problem(problem) = entry.phase else {
            return Err(OutboxError::Change("invalid task outbox problem".into()));
        };
        let retry_action = problem.retry_action();
        if retry_action == Some(ProblemResolution::Retry)
            && resolution == ProblemResolution::Retry
            && let Some(attempt) = problem.attempt
        {
            restart_change(&tx, id, &Phase::Sending(attempt))?;
            tx.commit()?;
            return Ok(Some(id.clone()));
        }
        if retry_action == Some(resolution) && problem.change.is_create() {
            restart_change(&tx, id, &Phase::Waiting { force: false })?;
            tx.commit()?;
            return Ok(Some(id.clone()));
        }
        let next = match resolution {
            ProblemResolution::Drop => {
                if problem.change.is_create() && problem.kind != ProblemKind::Cache {
                    cancel_links_to_creation(&tx, &entry.project, &problem.change)?;
                }
                None
            }
            action if retry_action == Some(action) => {
                let mut change = problem.change;
                if let Some(shown) = shown {
                    let Some(base) = change.before().filter(|base| base.uid == shown.uid) else {
                        return Err(OutboxError::Change(
                            "the task comparison has changed".into(),
                        ));
                    };
                    change = match change.after() {
                        Some(mine) => TaskChange::edit(
                            shown.clone(),
                            cadet_core::merge::apply_task_edit(base, mine, shown).task,
                            change.options,
                        ),
                        None => TaskChange::delete(shown.clone()),
                    };
                }
                if action == ProblemResolution::CloseAnyway {
                    change.options.allow_open_sub_tasks = true;
                }
                Some(insert(
                    &tx,
                    &entry.project,
                    &change,
                    action == ProblemResolution::UseMine && shown.is_none(),
                )?)
            }
            ProblemResolution::UseMine
            | ProblemResolution::Retry
            | ProblemResolution::CloseAnyway => {
                return Err(OutboxError::Change(
                    "this task change cannot safely be sent again".into(),
                ));
            }
        };
        remove(&tx, id)?;
        tx.commit()?;
        Ok(next)
    }

    pub(super) fn lock_project(
        &self,
        project: &OutboxProject,
    ) -> Result<Option<ProjectLock>, OutboxError> {
        let key = format!(
            "{}\0{}\0{}",
            project.source, project.endpoint, project.project
        );
        let path = self
            .directory
            .join(blake3::hash(key.as_bytes()).to_hex().as_str());
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&path).map_err(|error| located(&path, error))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(ProjectLock(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => Err(located(&path, err)),
        }
    }

    pub(super) fn phase(&self, entry: &Entry, phase: &Phase) -> Result<(), OutboxError> {
        save_phase(&self.db, &entry.id, phase)
    }

    pub(super) fn begin_send(&self, entry: &Entry, attempt: &Attempt) -> Result<bool, OutboxError> {
        Ok(self.db.execute(
            "UPDATE changes SET phase = ?2, retry_ms = NULL WHERE id = ?1 AND problem = 0",
            params![
                entry.id.as_str(),
                serde_json::to_string(&Phase::Sending(Box::new(attempt.clone())))?
            ],
        )? == 1)
    }

    pub(super) fn retry(&self, entry: &Entry, now_ms: i64) -> Result<i64, OutboxError> {
        let next = retry_deadline(now_ms, entry.failures);
        self.db.execute(
            "UPDATE changes SET failures = ?2, retry_ms = ?3 WHERE id = ?1",
            params![entry.id.as_str(), entry.failures.saturating_add(1), next],
        )?;
        Ok(next)
    }

    pub(super) fn retry_write(
        &self,
        entry: &Entry,
        attempt: Box<Attempt>,
        now_ms: i64,
        failures: u32,
    ) -> Result<(), OutboxError> {
        self.db.execute(
            "UPDATE changes SET phase = ?2, write_failures = ?3, retry_ms = ?4 WHERE id = ?1",
            params![
                entry.id.as_str(),
                serde_json::to_string(&Phase::Sending(attempt))?,
                failures,
                retry_deadline(now_ms, entry.write_failures),
            ],
        )?;
        Ok(())
    }

    pub(super) fn project_retry_at(
        &self,
        project: &OutboxProject,
    ) -> Result<Option<i64>, OutboxError> {
        Ok(self.db.query_row(
            "SELECT retry_ms FROM project_retries WHERE source = ?1 AND endpoint = ?2 AND project = ?3",
            params![project.source, project.endpoint, project.project],
            |row| row.get(0),
        ).optional()?)
    }

    pub(super) fn retry_project(
        &self,
        project: &OutboxProject,
        now_ms: i64,
    ) -> Result<i64, OutboxError> {
        self.retry_project_with_floor(project, now_ms, None)
    }

    pub(super) fn retry_project_with_floor(
        &self,
        project: &OutboxProject,
        now_ms: i64,
        min_delay_ms: Option<u64>,
    ) -> Result<i64, OutboxError> {
        let tx = transaction(&self.db)?;
        let previous = tx.query_row(
            "SELECT failures, retry_ms FROM project_retries WHERE source = ?1 AND endpoint = ?2 AND project = ?3",
            params![project.source, project.endpoint, project.project],
            |row| Ok((row.get::<_, u32>(0)?, row.get::<_, i64>(1)?)),
        ).optional()?;
        let floor_deadline = min_delay_ms.map(|delay_ms| {
            let capped = i64::try_from(delay_ms).unwrap_or(i64::MAX).min(300_000);
            now_ms.saturating_add(capped)
        });
        if let Some((_, deadline)) = previous
            && deadline > now_ms
            && floor_deadline.is_none_or(|floor| deadline >= floor)
        {
            return Ok(deadline);
        }
        let failures = previous.map_or(0, |(failures, _)| failures);
        let mut next = retry_deadline(now_ms, failures);
        if let Some(floor) = floor_deadline {
            next = next.max(floor);
        }
        tx.execute(
            "INSERT INTO project_retries (source, endpoint, project, failures, retry_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (source, endpoint, project) DO UPDATE SET
               failures = excluded.failures, retry_ms = excluded.retry_ms",
            params![
                project.source,
                project.endpoint,
                project.project,
                failures.saturating_add(1),
                next
            ],
        )?;
        tx.commit()?;
        Ok(next)
    }

    pub(super) fn clear_project_retry(&self, project: &OutboxProject) -> Result<(), OutboxError> {
        self.db.execute(
            "DELETE FROM project_retries WHERE source = ?1 AND endpoint = ?2 AND project = ?3",
            params![project.source, project.endpoint, project.project],
        )?;
        Ok(())
    }

    pub(super) fn refresh(
        &self,
        entry: &Entry,
        problem: Option<Box<Problem>>,
        key: Option<&TaskKey>,
    ) -> Result<(), OutboxError> {
        let phase = Phase::Refresh(problem);
        let Some(key) = key else {
            return self.phase(entry, &phase);
        };
        let tx = transaction(&self.db)?;
        for later in task_entries(&tx, &entry.project, &entry.change.task().uid)?
            .into_iter()
            .filter(|later| later.seq >= entry.seq)
        {
            let mut change = later.change;
            for task in change.before.iter_mut().chain(change.after.iter_mut()) {
                task.0.key = key.clone();
            }
            tx.execute(
                "UPDATE changes SET change = ?2 WHERE id = ?1",
                params![later.id.as_str(), serde_json::to_string(&change)?],
            )?;
        }
        save_phase(&tx, &entry.id, &phase)?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn finish<'a>(
        &self,
        entries: impl IntoIterator<Item = (&'a Entry, Option<Problem>)>,
    ) -> Result<(), OutboxError> {
        let tx = transaction(&self.db)?;
        for (entry, problem) in entries {
            match problem {
                Some(problem) if problem.kind == ProblemKind::FieldConflict => {
                    let later = task_entries(&tx, &entry.project, &entry.change.task().uid)?;
                    retain_problem(
                        &tx,
                        &entry.id,
                        problem,
                        later
                            .iter()
                            .filter(|later| later.seq > entry.seq)
                            .map(|later| &later.change),
                    )?;
                }
                Some(problem) => save_phase(&tx, &entry.id, &Phase::Problem(Box::new(problem)))?,
                None => remove(&tx, &entry.id)?,
            }
        }
        tx.commit()?;
        Ok(())
    }
}

fn cancel_links_to_creation(
    db: &Connection,
    project: &OutboxProject,
    creation: &TaskChange,
) -> Result<(), OutboxError> {
    let task = creation.task();
    for entry in source_entries(db, project)?.into_iter().filter(|entry| {
        matches!(entry.phase, Phase::Waiting { .. })
            && (entry.change.task().uid == task.uid
                || entry
                    .change
                    .added_links()
                    .any(|uid| uid == task.uid.as_str()))
    }) {
        let phase = Phase::Problem(Box::new(Problem {
            change: entry.change,
            reason: format!(
                "creation of linked task \"{}\" ({}) was dropped",
                task.title,
                task.uid.as_str()
            ),
            kind: ProblemKind::UnsafeRetry,
            attempt: None,
        }));
        save_phase(db, &entry.id, &phase)?;
    }
    Ok(())
}

fn retry_deadline(now_ms: i64, failures: u32) -> i64 {
    let pause = (1000_i64 << failures.min(6)).min(60_000);
    now_ms.saturating_add(pause)
}

fn located(path: &Path, error: impl Into<OutboxError>) -> OutboxError {
    OutboxError::Located {
        path: path.to_path_buf(),
        source: Box::new(error.into()),
    }
}

#[cfg(unix)]
fn require_private(path: &Path) -> Result<(), OutboxError> {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(path)
        .map_err(|error| located(path, error))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(located(
            path,
            OutboxError::Change("task outbox permissions allow access by other users".into()),
        ));
    }
    Ok(())
}

fn initialize(directory: &Path, path: &Path) -> Result<(), OutboxError> {
    let temp = tempfile::NamedTempFile::new_in(directory)?;
    let connection = Connection::open(temp.path())?;
    connection.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL; PRAGMA fullfsync = ON;",
    )?;
    connection.execute_batch(SCHEMA)?;
    drop(connection);
    temp.as_file().sync_all()?;
    match temp.persist_noclobber(path) {
        Ok(_) => {
            #[cfg(unix)]
            {
                File::open(directory)?.sync_all()?;
                if let Some(home) = directory
                    .parent()
                    .filter(|path| !path.as_os_str().is_empty())
                {
                    File::open(home)?.sync_all()?;
                }
            }
        }
        Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.error.into()),
    }
    Ok(())
}

fn active_target_state(
    db: &Connection,
    base: &OutboxProject,
) -> Result<Option<(OutboxProject, bool)>, OutboxError> {
    let address = base.address_endpoint();
    let Some((endpoint, supported)): Option<(String, Option<bool>)> = db
        .query_row(
            "SELECT a.endpoint, c.queued_writes
             FROM active_targets a
             LEFT JOIN project_capabilities c
               ON c.source = a.source AND c.endpoint = a.endpoint AND c.project = a.project
             WHERE a.source = ?1 AND a.address_endpoint = ?2 AND a.project = ?3",
            params![base.source, address, base.project],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let valid = endpoint == address
        || (!address.contains(':')
            && endpoint
                .strip_prefix("v1:")
                .and_then(|rest| rest.strip_prefix(address))
                .and_then(|rest| rest.strip_prefix(':'))
                .is_some_and(|suffix| !suffix.is_empty() && !suffix.contains(':')));
    if !valid {
        return Err(OutboxError::Change(
            "stored active target does not match project address".into(),
        ));
    }
    let active = OutboxProject {
        source: base.source.clone(),
        endpoint,
        project: base.project.clone(),
    };
    Ok(supported.map(|supported| (active, supported)))
}

fn enqueue_in_tx(
    tx: &Transaction<'_>,
    project: &OutboxProject,
    change: &TaskChange,
) -> Result<ChangeId, OutboxError> {
    let earlier = task_entries(tx, project, &change.task().uid)?;
    if change.is_create()
        && (!earlier.is_empty() || creation(tx, project, change.task().uid.as_str())?.is_some())
    {
        return Err(OutboxError::Change(
            "this task UID is already in the outbox".into(),
        ));
    }
    for entry in earlier {
        if let Phase::Problem(problem) = entry.phase
            && problem.kind == ProblemKind::FieldConflict
        {
            retain_problem(tx, &entry.id, *problem, [change])?;
        }
    }
    insert(tx, project, change, false)
}

fn transaction(db: &Connection) -> Result<Transaction<'_>, OutboxError> {
    Ok(Transaction::new_unchecked(
        db,
        TransactionBehavior::Immediate,
    )?)
}

fn insert(
    db: &Connection,
    project: &OutboxProject,
    change: &TaskChange,
    force: bool,
) -> Result<ChangeId, OutboxError> {
    let id = ChangeId(TaskUid::generate());
    db.execute(
        "INSERT INTO changes (id, source, endpoint, project, uid, change, phase, problem, creation)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8)",
        params![
            id.as_str(),
            project.source,
            project.endpoint,
            project.project,
            change.task().uid.as_str(),
            serde_json::to_string(change)?,
            serde_json::to_string(&Phase::Waiting { force })?,
            change.is_create(),
        ],
    )?;
    Ok(id)
}

fn remove(db: &Connection, id: &ChangeId) -> Result<(), OutboxError> {
    db.execute("DELETE FROM changes WHERE id = ?1", [id.as_str()])?;
    Ok(())
}

fn save_phase(db: &Connection, id: &ChangeId, phase: &Phase) -> Result<(), OutboxError> {
    db.execute(
        "UPDATE changes SET phase = ?2, problem = ?3, retry_ms = NULL,
         write_failures = CASE WHEN ?4 THEN 0 ELSE write_failures END WHERE id = ?1",
        params![
            id.as_str(),
            serde_json::to_string(phase)?,
            phase.is_problem(),
            matches!(phase, Phase::Refresh(_)),
        ],
    )?;
    Ok(())
}

fn restart_change(db: &Connection, id: &ChangeId, phase: &Phase) -> Result<(), OutboxError> {
    db.execute(
        "UPDATE changes SET failures = 0, write_failures = 0 WHERE id = ?1",
        [id.as_str()],
    )?;
    save_phase(db, id, phase)
}

fn retain_problem<'a>(
    db: &Connection,
    id: &ChangeId,
    mut problem: Problem,
    later: impl IntoIterator<Item = &'a TaskChange>,
) -> Result<(), OutboxError> {
    problem.change = later.into_iter().fold(problem.change, |change, later| {
        change.after_superseding_edit(later)
    });
    if problem.change.fields().is_empty() {
        return remove(db, id);
    }
    save_phase(db, id, &Phase::Problem(Box::new(problem)))
}

pub(super) fn creation(
    db: &Connection,
    project: &OutboxProject,
    uid: &str,
) -> Result<Option<Entry>, OutboxError> {
    Ok(query(
        db,
        &format!("SELECT {COLUMNS} FROM changes WHERE source = ?1 AND endpoint = ?2 AND uid = ?3 AND creation = 1"),
        params![project.source, project.endpoint, uid],
    )?.pop())
}

pub(super) fn project_entries(
    db: &Connection,
    project: &OutboxProject,
) -> Result<Vec<Entry>, OutboxError> {
    query(
        db,
        &format!(
            "SELECT {COLUMNS} FROM changes
            WHERE source = ?1 AND endpoint = ?2 AND project = ?3 ORDER BY seq"
        ),
        params![project.source, project.endpoint, project.project],
    )
}

pub(super) fn task_entries(
    db: &Connection,
    project: &OutboxProject,
    uid: &TaskUid,
) -> Result<Vec<Entry>, OutboxError> {
    query(
        db,
        &format!(
            "SELECT {COLUMNS} FROM changes
            WHERE source = ?1 AND endpoint = ?2 AND project = ?3 AND uid = ?4 ORDER BY seq"
        ),
        params![
            project.source,
            project.endpoint,
            project.project,
            uid.as_str()
        ],
    )
}

fn source_entries(db: &Connection, project: &OutboxProject) -> Result<Vec<Entry>, OutboxError> {
    query(
        db,
        &format!("SELECT {COLUMNS} FROM changes WHERE source = ?1 AND endpoint = ?2 ORDER BY seq"),
        params![project.source, project.endpoint],
    )
}

fn project_at(row: &Row<'_>, start: usize) -> rusqlite::Result<OutboxProject> {
    Ok(OutboxProject {
        source: row.get(start)?,
        endpoint: row.get(start + 1)?,
        project: row.get(start + 2)?,
    })
}

fn query(
    db: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<Entry>, OutboxError> {
    let mut stmt = db.prepare_cached(sql)?;
    let mut rows = stmt.query(params)?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        let change: TaskChange = serde_json::from_str(&row.get::<_, String>(6)?)?;
        change.validate()?;
        if change.task().uid.as_str() != row.get::<_, String>(5)? {
            return Err(OutboxError::Change(
                "task outbox row has a mismatched task UID".into(),
            ));
        }
        let phase: Phase = serde_json::from_str(&row.get::<_, String>(7)?)?;
        phase.validate(&change.task().uid, row.get(10)?)?;
        if change.is_create() != row.get::<_, bool>(11)? {
            return Err(OutboxError::Change(
                "task outbox row has a mismatched change type".into(),
            ));
        }
        let id = TaskUid::parse(&row.get::<_, String>(1)?)
            .ok_or_else(|| OutboxError::Change("invalid task outbox change ID".into()))?;
        entries.push(Entry {
            seq: row.get(0)?,
            id: ChangeId(id),
            project: project_at(row, 2)?,
            change,
            phase,
            failures: row.get(8)?,
            retry_ms: row.get(9)?,
            write_failures: row.get(12)?,
        });
    }
    Ok(entries)
}
