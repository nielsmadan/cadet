use super::store::{Attempt, Entry, Phase, Problem, ProblemKind, creation, project_entries};
use super::{EditOperation, Outbox, OutboxError, OutboxProject, SavedTask, TaskChange};
use cadet_core::merge::{
    TaskField, TaskMerge, apply_task_edit, has_other_task_changes, merge_task,
};
use cadet_core::{
    Backend, BackendError, ProjectConfig, PutOptions, Revision, Task, TaskKey, TaskUid, revision,
};
use jiff::Timestamp;
use rusqlite::{Connection, Transaction, TransactionBehavior};
use std::collections::{BTreeMap, BTreeSet};

const REFRESH_BATCH_SIZE: usize = 16;
const WRITE_FAILURE_LIMIT: u32 = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncStep {
    Idle,
    Busy,
    Progress,
    RetryAt(i64),
    Blocked { reason: String, retry_at: i64 },
    WaitingForLink,
}

enum Selection<'a> {
    Next(&'a Entry),
    BadLink(&'a Entry, String),
    Idle(SyncStep),
}

enum LinkStatus {
    Ready,
    Waiting,
    Refused(String),
}

enum Plan {
    Send(Box<Attempt>),
    Refresh(Option<Box<Problem>>),
    Created(TaskKey),
    Refuse(Box<Problem>),
}

impl Outbox {
    pub fn sync_project<B: Backend>(
        &self,
        project: &OutboxProject,
        now: Timestamp,
        open: impl FnOnce(&TaskUid) -> Result<B, BackendError>,
        publish: impl FnOnce(B) -> Result<(), BackendError>,
        warn: &dyn Fn(&str),
    ) -> Result<SyncStep, OutboxError> {
        let now_ms = now.as_millisecond();
        if let Some(time) = self
            .project_retry_at(project)?
            .filter(|time| *time > now_ms)
        {
            return Ok(SyncStep::RetryAt(time));
        }
        let _lock = match self.lock_project(project) {
            Ok(Some(lock)) => lock,
            Ok(None) => return Ok(SyncStep::Busy),
            Err(error) => return self.defer_project(project, now_ms, Some(error.to_string())),
        };
        if let Some(time) = self
            .project_retry_at(project)?
            .filter(|time| *time > now_ms)
        {
            return Ok(SyncStep::RetryAt(time));
        }
        let snapshot = Transaction::new_unchecked(&self.db, TransactionBehavior::Deferred)?;
        let entries = project_entries(&snapshot, project)?;
        let ready = receipts(&entries)
            .filter(|entry| is_due(entry, now_ms))
            .collect::<Vec<_>>();
        let selection = if ready.len() >= REFRESH_BATCH_SIZE {
            Selection::Idle(SyncStep::Idle)
        } else {
            Self::choose(&snapshot, &entries, project, now_ms)?
        };
        snapshot.commit()?;
        let entry = match selection {
            Selection::Next(entry) => entry,
            Selection::BadLink(entry, reason) => {
                self.finish([(
                    entry,
                    Some(problem(&entry.change, reason, ProblemKind::UnsafeRetry)),
                )])?;
                return Ok(SyncStep::Progress);
            }
            Selection::Idle(_) if !ready.is_empty() => {
                let backend = open(&ready[0].id.0);
                return self.publish_receipts(project, &entries, now_ms, backend.and_then(publish));
            }
            Selection::Idle(step) => {
                self.clear_project_retry(project)?;
                return Ok(step);
            }
        };
        let backend = match open(&entry.id.0) {
            Ok(backend) => backend,
            Err(error) => return self.failed(entry, now_ms, error, None),
        };
        let plan = match &entry.phase {
            Phase::Waiting { force } => prepare(entry, &backend, now, *force),
            Phase::Sending(attempt) => recover(entry, attempt, &backend, now),
            Phase::Refresh(_) | Phase::Problem(_) => unreachable!("only waiting changes are sent"),
        };
        for warning in backend.drain_warnings() {
            warn(&warning);
        }
        let plan = match plan {
            Ok(plan) => plan,
            Err(error) => return self.failed(entry, now_ms, error, None),
        };
        let (problem, key) = match plan {
            Plan::Send(mut attempt) => {
                let unsent_force = entry.phase.unsent_force();
                attempt.unsent_force = None;
                if !self.begin_send(entry, &attempt)? {
                    return Ok(SyncStep::Progress);
                }
                let result = send(&attempt, &backend);
                for warning in backend.drain_warnings() {
                    warn(&warning);
                }
                match result {
                    Ok(()) => {
                        let key = attempt
                            .sent
                            .is_create()
                            .then(|| attempt.sent.task().key.clone());
                        (attempt.conflict, key)
                    }
                    Err(BackendError::NotFound) if attempt.sent.after().is_none() => (None, None),
                    Err(error) => {
                        if let Some(force) = unsent_force
                            && matches!(
                                error,
                                BackendError::RevisionMismatch | BackendError::ProjectBusy
                            )
                        {
                            if attempt.sent.is_create() {
                                attempt.unsent_force = Some(force);
                                self.phase(entry, &Phase::Sending(attempt))?;
                            } else {
                                self.phase(entry, &Phase::Waiting { force })?;
                            }
                            return self.failed(entry, now_ms, error, None);
                        }
                        if project_failure(&error)
                            && !matches!(
                                error,
                                BackendError::ProjectBusy
                                    | BackendError::TokenRejected
                                    | BackendError::RateLimited { .. }
                            )
                        {
                            return self.failed_write(entry, now_ms, attempt, error, unsent_force);
                        }
                        return self.failed(entry, now_ms, error, Some(attempt));
                    }
                }
            }
            Plan::Refresh(problem) => (problem, None),
            Plan::Created(key) => (None, Some(key)),
            Plan::Refuse(problem) => {
                self.clear_project_retry(project)?;
                self.finish([(entry, Some(*problem))])?;
                return Ok(SyncStep::Progress);
            }
        };
        let defer_refresh = problem.is_none()
            && ready.len() + 1 < REFRESH_BATCH_SIZE
            && entries.iter().any(|other| {
                other.id != entry.id
                    && matches!(other.phase, Phase::Waiting { .. } | Phase::Sending(_))
                    && other.retry_ms.is_none_or(|time| time <= now_ms)
            });
        self.refresh(entry, problem, key.as_ref())?;
        if defer_refresh {
            self.clear_project_retry(project)?;
            return Ok(SyncStep::Progress);
        }
        let entries = project_entries(&self.db, project)?;
        self.publish_receipts(project, &entries, now_ms, publish(backend))
    }

    fn publish_receipts(
        &self,
        project: &OutboxProject,
        entries: &[Entry],
        now_ms: i64,
        result: Result<(), BackendError>,
    ) -> Result<SyncStep, OutboxError> {
        let error = match result {
            Ok(()) => None,
            Err(BackendError::ProjectBusy) => {
                self.clear_project_retry(project)?;
                let next = receipts(entries)
                    .filter(|entry| is_due(entry, now_ms))
                    .try_fold(i64::MAX, |earliest, entry| {
                        self.retry(entry, now_ms).map(|time| earliest.min(time))
                    })?;
                return Ok(SyncStep::RetryAt(next));
            }
            Err(error) if project_failure(&error) => {
                return self.defer_project_for_error(project, now_ms, error);
            }
            Err(error) => Some(error),
        };
        self.clear_project_retry(project)?;
        self.finish(receipts(entries).map(|entry| {
            let Phase::Refresh(issue) = &entry.phase else {
                unreachable!("only receipts are published")
            };
            let issue =
                issue.as_deref().cloned().or_else(|| {
                    error.as_ref().map(|error| problem(
                    &entry.change,
                    format!("the server state could not be published to the local cache: {error}"),
                    ProblemKind::Cache,
                ))
                });
            (entry, issue)
        }))?;
        Ok(SyncStep::Progress)
    }

    fn choose<'a>(
        db: &Connection,
        entries: &'a [Entry],
        project: &OutboxProject,
        now_ms: i64,
    ) -> Result<Selection<'a>, OutboxError> {
        let mut seen = BTreeSet::new();
        let mut retry_at = None;
        let mut waiting_for_link = false;
        for entry in entries.iter().filter(|entry| !entry.phase.is_problem()) {
            let refreshing = matches!(entry.phase, Phase::Refresh(_));
            if !refreshing && !seen.insert(&entry.change.task().uid) {
                continue;
            }
            if let Some(time) = entry.retry_ms.filter(|time| *time > now_ms) {
                retry_at = Some(retry_at.map_or(time, |old: i64| old.min(time)));
                continue;
            }
            if refreshing {
                continue;
            }
            if matches!(entry.phase, Phase::Waiting { .. }) {
                match Self::link_status(db, entry, project)? {
                    LinkStatus::Refused(reason) => return Ok(Selection::BadLink(entry, reason)),
                    LinkStatus::Waiting => {
                        waiting_for_link = true;
                        continue;
                    }
                    LinkStatus::Ready => {}
                }
            }
            return Ok(Selection::Next(entry));
        }
        Ok(Selection::Idle(retry_at.map_or(
            if waiting_for_link {
                SyncStep::WaitingForLink
            } else {
                SyncStep::Idle
            },
            SyncStep::RetryAt,
        )))
    }

    fn link_status(
        db: &Connection,
        entry: &Entry,
        project: &OutboxProject,
    ) -> Result<LinkStatus, OutboxError> {
        let own = (!entry.change.is_create()).then(|| entry.change.task().uid.as_str());
        let roots: Vec<_> = own.into_iter().chain(entry.change.added_links()).collect();
        let mut seen = BTreeSet::new();
        let mut creates = BTreeMap::new();
        let mut pending = roots
            .iter()
            .map(|uid| (*uid).to_string())
            .collect::<Vec<_>>();
        while let Some(uid) = pending.pop() {
            if !seen.insert(uid.clone()) {
                continue;
            }
            if let Some(target) =
                creation(db, project, &uid)?.filter(|target| !target.creation_arrived())
            {
                if matches!(target.phase, Phase::Waiting { .. }) {
                    pending.extend(target.change.added_links().map(str::to_string));
                }
                creates.insert(uid, target);
            }
        }
        let links: Vec<_> = roots
            .into_iter()
            .filter_map(|uid| creates.get(uid))
            .collect();
        if let Some(target) = links.iter().find(
            |target| matches!(&target.phase, Phase::Problem(issue) if issue.attempt.is_none()),
        ) {
            return Ok(LinkStatus::Refused(format!(
                "linked task \"{}\" ({}) could not be created in project {}",
                target.change.task().title,
                target.change.task().uid.as_str(),
                target.project.project(),
            )));
        }
        if entry.change.is_create() && link_cycle(entry, &links, &creates) {
            return Ok(LinkStatus::Refused(
                "the new tasks' prerequisites or parents form a cycle".into(),
            ));
        }
        Ok(if links.is_empty() {
            LinkStatus::Ready
        } else {
            LinkStatus::Waiting
        })
    }

    fn failed(
        &self,
        entry: &Entry,
        now_ms: i64,
        error: BackendError,
        sent: Option<Box<Attempt>>,
    ) -> Result<SyncStep, OutboxError> {
        if project_failure(&error) {
            return self.defer_project_for_error(&entry.project, now_ms, error);
        }
        self.clear_project_retry(&entry.project)?;
        if matches!(error, BackendError::RevisionMismatch) {
            return Ok(SyncStep::RetryAt(self.retry(entry, now_ms)?));
        }
        let earlier = match &entry.phase {
            Phase::Sending(attempt) => Some(attempt),
            _ => None,
        };
        let unshared = matches!(error, BackendError::ProjectNotShared);
        let ambiguous = earlier.is_some_and(|attempt| attempt.unsent_force.is_none());
        let issue = if ambiguous && sent.is_some() && entry.change.is_create() && !unshared {
            problem(
                &entry.change,
                format!("{error}; this task may have arrived and then been deleted"),
                ProblemKind::UnsafeRetry,
            )
        } else {
            let mut issue = problem(&entry.change, error.to_string(), ProblemKind::Refusal);
            if unshared || earlier.is_some() {
                issue.attempt = sent
                    .map(|mut attempt| {
                        attempt.unsent_force = entry.phase.unsent_force();
                        attempt
                    })
                    .or_else(|| earlier.cloned());
            }
            issue
        };
        self.finish([(entry, Some(issue))])?;
        Ok(SyncStep::Progress)
    }

    fn failed_write(
        &self,
        entry: &Entry,
        now_ms: i64,
        mut attempt: Box<Attempt>,
        error: BackendError,
        unsent_force: Option<bool>,
    ) -> Result<SyncStep, OutboxError> {
        self.clear_project_retry(&entry.project)?;
        let cost = if matches!(error, BackendError::WriteUnsent(_)) {
            attempt.unsent_force = unsent_force;
            3
        } else {
            1
        };
        let failures = entry.write_failures.saturating_add(cost);
        if failures < WRITE_FAILURE_LIMIT {
            self.retry_write(entry, attempt, now_ms, failures)?;
        } else {
            let mut issue = problem(
                &entry.change,
                format!(
                    "the server did not confirm this change after several attempts. The last error was {error}"
                ),
                ProblemKind::Refusal,
            );
            issue.attempt = Some(attempt);
            self.finish([(entry, Some(issue))])?;
        }
        Ok(SyncStep::Progress)
    }

    fn defer_project(
        &self,
        project: &OutboxProject,
        now_ms: i64,
        reason: Option<String>,
    ) -> Result<SyncStep, OutboxError> {
        let retry_at = self.retry_project(project, now_ms)?;
        Ok(match reason {
            Some(reason) => SyncStep::Blocked { reason, retry_at },
            None => SyncStep::RetryAt(retry_at),
        })
    }

    fn defer_project_for_error(
        &self,
        project: &OutboxProject,
        now_ms: i64,
        error: BackendError,
    ) -> Result<SyncStep, OutboxError> {
        let min_delay_ms = match &error {
            BackendError::RateLimited { retry_after_ms, .. } => *retry_after_ms,
            _ => None,
        };
        let retry_at = self.retry_project_with_floor(project, now_ms, min_delay_ms)?;
        Ok(match project_reason(error) {
            Some(reason) => SyncStep::Blocked { reason, retry_at },
            None => SyncStep::RetryAt(retry_at),
        })
    }
}

fn project_failure(error: &BackendError) -> bool {
    matches!(
        error,
        BackendError::Unavailable(_)
            | BackendError::WriteUnsent(_)
            | BackendError::WriteUncertain(_)
            | BackendError::ProjectBusy
            | BackendError::ProjectUnavailable(_)
            | BackendError::RateLimited { .. }
            | BackendError::TokenRejected
            | BackendError::Io(_)
            | BackendError::Malformed { .. }
            | BackendError::MalformedProjectConfig { .. }
            | BackendError::MalformedHighWater { .. }
    )
}

fn project_reason(error: BackendError) -> Option<String> {
    match error {
        BackendError::Unavailable(_) | BackendError::WriteUnsent(_) | BackendError::ProjectBusy => {
            None
        }
        other => Some(other.to_string()),
    }
}

fn problem(change: &TaskChange, reason: impl Into<String>, kind: ProblemKind) -> Problem {
    Problem {
        change: change.clone(),
        reason: reason.into(),
        kind,
        attempt: None,
    }
}

fn receipts(entries: &[Entry]) -> impl Iterator<Item = &Entry> {
    entries
        .iter()
        .filter(|entry| matches!(entry.phase, Phase::Refresh(_)))
}

fn is_due(entry: &Entry, now_ms: i64) -> bool {
    entry.retry_ms.is_none_or(|time| time <= now_ms)
}

fn link_cycle(entry: &Entry, links: &[&Entry], creates: &BTreeMap<String, Entry>) -> bool {
    let mut links = links.to_vec();
    let mut seen = BTreeSet::new();
    while let Some(target) = links.pop() {
        if target.id == entry.id {
            return true;
        }
        if matches!(target.phase, Phase::Waiting { .. }) && seen.insert(&target.id) {
            links.extend(
                target
                    .change
                    .added_links()
                    .filter_map(|uid| creates.get(uid)),
            );
        }
    }
    false
}

fn check_change_capabilities(
    backend: &impl Backend,
    change: &TaskChange,
) -> Result<(), BackendError> {
    let caps = backend.capabilities();
    for required in change.required_capabilities() {
        if !caps.supports(required) {
            return Err(BackendError::Unsupported {
                capability: required.label().to_string(),
            });
        }
    }
    Ok(())
}

fn prepare(
    entry: &Entry,
    backend: &impl Backend,
    now: Timestamp,
    force: bool,
) -> Result<Plan, BackendError> {
    check_change_capabilities(backend, &entry.change)?;
    let config = writable_project(backend)?;
    let change = &entry.change;
    let current = read_task(backend, &change.task().uid)?;
    match (change.before(), change.after(), current) {
        (None, Some(task), None) => {
            let number = backend
                .allocate_key_number(config.prefix.clone())?
                .ok_or_else(|| {
                    BackendError::Refused("the server cannot reserve a task number".into())
                })?;
            let mut task = task.clone();
            task.key = TaskKey::new(config.prefix, number);
            Ok(Plan::Send(Attempt::new(
                TaskChange {
                    before: None,
                    after: Some(SavedTask(task)),
                    options: change.options,
                },
                None,
            )))
        }
        (None, Some(_), Some(_)) => Ok(Plan::Refuse(Box::new(problem(
            change,
            "a task with this UID already exists on the server",
            ProblemKind::UnsafeRetry,
        )))),
        (Some(base), Some(mine), Some(current)) => {
            if let Some(reason) = terminal_refusal(&config, entry.project.project(), change, mine) {
                return Ok(Plan::Refresh(Some(Box::new(problem(
                    change,
                    reason,
                    ProblemKind::Refusal,
                )))));
            }
            let merged = if force {
                apply_task_edit(base, mine, &current)
            } else {
                merge_task(base, mine, &current)
            };
            Ok(prepare_edit(
                &config, change, current, merged, force, None, now,
            ))
        }
        (Some(_), Some(_), None) => Ok(Plan::Refresh(Some(Box::new(problem(
            change,
            "the task was deleted on the server",
            ProblemKind::UnsafeRetry,
        ))))),
        (Some(_), None, None) => Ok(Plan::Refresh(None)),
        (Some(base), None, Some(current))
            if force
                || (revision(base) == revision(&current)
                    && merge_task(base, &current, base).changed.is_empty()) =>
        {
            Ok(Plan::Send(Attempt::new(TaskChange::delete(current), None)))
        }
        (Some(_), None, Some(_)) => Ok(Plan::Refresh(Some(Box::new(problem(
            change,
            "the task changed on the server before it could be deleted",
            ProblemKind::Conflict,
        ))))),
        (None, None, _) => unreachable!("validated task change"),
    }
}

fn terminal_refusal(
    config: &ProjectConfig,
    project: &str,
    change: &TaskChange,
    target: &Task,
) -> Option<String> {
    if !change.options.require_terminal {
        return None;
    }
    if !config.workflow.states.iter().any(|s| s == &target.state) {
        return Some(cadet_core::CoreError::UnknownState(target.state.clone()).to_string());
    }
    if !config.workflow.terminal.iter().any(|s| s == &target.state) {
        return Some(format!(
            "state `{}` is not a terminal state in project `{project}`",
            target.state
        ));
    }
    None
}

fn writable_project(backend: &impl Backend) -> Result<ProjectConfig, BackendError> {
    let config = backend.load_project().map_err(|error| {
        if matches!(error, BackendError::NotFound) {
            BackendError::ProjectNotShared
        } else {
            error
        }
    })?;
    if !backend.rechecks_claims() {
        return Err(BackendError::Refused(
            "this server does not enforce configured project workflow rules for queued writes"
                .into(),
        ));
    }
    Ok(config)
}

fn read_task(backend: &impl Backend, uid: &TaskUid) -> Result<Option<Task>, BackendError> {
    let task = backend.get(uid.clone())?;
    if task.as_ref().is_some_and(|task| task.uid != *uid) {
        return Err(BackendError::Refused(
            "the server returned a different task UID".into(),
        ));
    }
    Ok(task)
}

fn owner_change_problem(
    config: &ProjectConfig,
    change: &TaskChange,
    current: &Task,
    target: &Task,
) -> Option<Box<Problem>> {
    if change.options.operation == EditOperation::Edit {
        return None;
    }
    let operation = change.options.operation.into();
    let Err(err) = crate::serve::check_owner_change(config, current, target, operation) else {
        return None;
    };
    let (reason, kind) = match err {
        crate::reconcile::AppError::ClaimConflict => {
            if let Some((before, after)) = change.before().zip(change.after()) {
                if before.state == after.state {
                    (
                        "claim and release must change the task state".to_string(),
                        ProblemKind::Refusal,
                    )
                } else if crate::serve::check_owner_change(config, before, after, operation)
                    .is_err()
                {
                    (err.to_string(), ProblemKind::Refusal)
                } else {
                    (
                        "the task changed on the server before ownership could change".to_string(),
                        ProblemKind::Conflict,
                    )
                }
            } else {
                (err.to_string(), ProblemKind::Refusal)
            }
        }
        other => (other.to_string(), ProblemKind::Refusal),
    };
    Some(Box::new(problem(change, reason, kind)))
}

fn prepare_edit(
    config: &ProjectConfig,
    change: &TaskChange,
    current: Task,
    mut merged: TaskMerge,
    force: bool,
    conflict: Option<Box<Problem>>,
    now: Timestamp,
) -> Plan {
    if !force && !merged.conflicts.is_empty() && change.options.operation != EditOperation::Edit {
        return Plan::Refresh(Some(Box::new(problem(
            change,
            "the task changed on the server before ownership could change",
            ProblemKind::Conflict,
        ))));
    }
    let conflict = if force || merged.conflicts.is_empty() {
        conflict
    } else {
        Some(field_problem(
            change,
            merged.conflicts,
            conflict,
            "the same fields changed on the server",
        ))
    };
    if merged.changed.is_empty() {
        return Plan::Refresh(conflict);
    }
    if let Some(issue) = owner_change_problem(config, change, &current, &merged.task) {
        return Plan::Refresh(Some(issue));
    }
    merged.task.updated = now;
    let mut options = change.options;
    if !merged.changed.contains(&TaskField::State) {
        options.require_terminal = false;
    }
    Plan::Send(Attempt::new(
        TaskChange::edit(current, merged.task, options),
        conflict,
    ))
}

fn field_problem(
    change: &TaskChange,
    mut fields: BTreeSet<TaskField>,
    previous: Option<Box<Problem>>,
    reason: &str,
) -> Box<Problem> {
    if let Some(previous) = &previous {
        fields.extend(previous.change.fields());
    }
    Box::new(Problem {
        change: change.restrict(&fields),
        reason: previous.map_or_else(
            || reason.to_string(),
            |previous| {
                if previous.reason == reason {
                    previous.reason
                } else {
                    format!("{}; {reason}", previous.reason)
                }
            },
        ),
        kind: ProblemKind::FieldConflict,
        attempt: None,
    })
}

fn recover(
    entry: &Entry,
    attempt: &Attempt,
    backend: &impl Backend,
    now: Timestamp,
) -> Result<Plan, BackendError> {
    check_change_capabilities(backend, &entry.change)?;
    if let Some(force) = attempt.unsent_force
        && !attempt.sent.is_create()
    {
        return prepare(entry, backend, now, force);
    }
    let config = writable_project(backend)?;
    let current = read_task(backend, &entry.change.task().uid)?;
    Ok(
        match (attempt.sent.before(), attempt.sent.after(), current) {
            (None, Some(sent), Some(current))
                if attempt.unsent_force.is_none() && sent.created == current.created =>
            {
                Plan::Created(current.key)
            }
            (None, Some(_), None) => Plan::Send(Box::new(attempt.clone())),
            (None, Some(_), Some(_)) => Plan::Refresh(Some(Box::new(problem(
                &entry.change,
                "a different task with this UID exists on the server",
                ProblemKind::UnsafeRetry,
            )))),
            (Some(base), Some(sent), Some(current)) => {
                recover_edit(entry, attempt, &config, base, sent, current, now)
            }
            (Some(_), Some(_), None) => Plan::Refresh(Some(Box::new(problem(
                &entry.change,
                "the task was deleted on the server",
                ProblemKind::UnsafeRetry,
            )))),
            (Some(_), None, None) => Plan::Refresh(None),
            (Some(base), None, Some(current)) if *base == current => {
                Plan::Send(Box::new(attempt.clone()))
            }
            (Some(_), None, Some(_)) => Plan::Refresh(Some(Box::new(problem(
                &entry.change,
                "the task changed or may have been restored after the deletion was sent",
                ProblemKind::Conflict,
            )))),
            (None, None, _) => unreachable!("validated task change"),
        },
    )
}

fn recover_edit(
    entry: &Entry,
    attempt: &Attempt,
    config: &ProjectConfig,
    base: &Task,
    sent: &Task,
    current: Task,
    now: Timestamp,
) -> Plan {
    let conflict = attempt.conflict.as_ref().and_then(|issue| {
        let (base, mine) = issue.change.before().zip(issue.change.after())?;
        let fields = apply_task_edit(base, mine, &current).changed;
        if fields.is_empty() {
            return None;
        }
        let mut remaining = (**issue).clone();
        remaining.change = issue.change.restrict(&fields);
        Some(Box::new(remaining))
    });
    if sent.updated != base.updated
        && current.updated == sent.updated
        && revision(sent) == revision(&current)
    {
        return Plan::Refresh(conflict);
    }
    if let Some(reason) = terminal_refusal(config, entry.project.project(), &attempt.sent, sent) {
        return Plan::Refresh(Some(Box::new(problem(
            &entry.change,
            reason,
            ProblemKind::Refusal,
        ))));
    }
    let merged = merge_task(base, sent, &current);
    if current.updated != base.updated
        && !merged.changed.is_empty()
        && !has_other_task_changes(base, sent, &current)
    {
        let reason = "the task may have been reverted after this change was sent";
        if entry.change.options.operation != EditOperation::Edit {
            return Plan::Refresh(Some(Box::new(problem(
                &entry.change,
                reason,
                ProblemKind::Conflict,
            ))));
        }
        let fields = merged.changed.union(&merged.conflicts).cloned().collect();
        return Plan::Refresh(Some(field_problem(&entry.change, fields, conflict, reason)));
    }
    if !merged.changed.is_empty() && current == *base {
        if let Some(issue) = owner_change_problem(config, &entry.change, &current, sent) {
            return Plan::Refresh(Some(issue));
        }
        return Plan::Send(Box::new(attempt.clone()));
    }
    prepare_edit(config, &entry.change, current, merged, false, conflict, now)
}

impl Attempt {
    fn new(sent: TaskChange, conflict: Option<Box<Problem>>) -> Box<Self> {
        let fields = sent.fields();
        let set = fields
            .iter()
            .filter(|field| !matches!(field, TaskField::Description | TaskField::Prerequisites))
            .map(|field| field.name().to_string())
            .collect();
        Box::new(Self {
            expected: sent
                .before()
                .map(|task| revision(task).as_str().to_string()),
            normalize_due_spelling: sent.is_create() || fields.contains(&TaskField::Due),
            set,
            sent,
            conflict,
            unsent_force: None,
        })
    }
}

fn send(attempt: &Attempt, backend: &impl Backend) -> Result<(), BackendError> {
    let change = &attempt.sent;
    let expected = attempt.expected.as_ref().map(Revision::from_raw);
    match change.after() {
        Some(next) => {
            backend.put(
                next.clone(),
                expected,
                PutOptions {
                    normalize_due_spelling: attempt.normalize_due_spelling,
                    set: attempt.set.clone(),
                    operation: change.options.operation.into(),
                    allow_open_sub_tasks: change.options.allow_open_sub_tasks,
                    ..PutOptions::default()
                },
            )?;
        }
        None => {
            let task = change.task();
            backend.delete_with_expected_key(task.uid.clone(), expected, Some(task.key.clone()))?;
        }
    }
    Ok(())
}
