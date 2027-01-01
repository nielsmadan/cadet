use super::{
    CadetService, CreateOutcome, MoveOutcome, ProjectSnapshot, ServiceError, TaskDetailData,
    TaskEligibility, TaskRef, TaskRow, UpdateOutcome, WorkerCommand, WorkerEvent, build_task_row,
    cached_snapshot, detail_data,
};
use crate::worker::CommandReply;
use cadet_app::App;
use cadet_app::outbox::{Outbox, OutboxError, OutboxProject, ProjectedTask, TaskChange};
use cadet_core::{Capability, ProjectConfig, Task, TaskUid, revision};
use cadet_registry::{BackendKind, CADET_SOURCE, Project, Registry};
use cadet_sources::{
    AdapterRegistry, ProjectNames, TokenFingerprint, outbox, project_capabilities_with_adapters,
    token_fingerprint,
};
use cadet_store_sqlite::TaskSummary;
use jiff::civil::Date;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

#[derive(Debug, Clone, Default, PartialEq)]
pub enum TaskQueue {
    #[default]
    Unknown,
    Unsupported,
    Ready(Arc<QueuedTasks>),
    Unavailable(String),
}

#[derive(Debug, PartialEq)]
pub struct QueuedTasks {
    target: OutboxProject,
    tasks: HashMap<TaskUid, Task>,
    waiting: HashSet<String>,
    projected: bool,
}

pub struct QueuedMutation {
    pub(crate) command: WorkerCommand,
    pub(crate) target: OutboxProject,
    pub(crate) expected_binding: Option<String>,
    pub(crate) expected_token_fingerprint: Option<TokenFingerprint>,
    pub(crate) change: TaskChange,
    pub(crate) preview: Arc<ProjectSnapshot>,
    pub(crate) today: Date,
}

fn resolve_base_target(
    reg: &Registry,
    project: &Project,
    adapters: &AdapterRegistry,
) -> Result<Option<OutboxProject>, OutboxError> {
    let caps = project_capabilities_with_adapters(reg, project, adapters)
        .map_err(|err| OutboxError::Change(err.to_string()))?;
    if !caps.supports(Capability::Outbox) {
        return Ok(None);
    }
    outbox::target_for_registry(reg, project, adapters).map(Some)
}

fn resolve_observed_target(
    reg: &Registry,
    project: &Project,
    identity: Option<&str>,
    adapters: &AdapterRegistry,
) -> Result<Option<OutboxProject>, OutboxError> {
    let caps = project_capabilities_with_adapters(reg, project, adapters)
        .map_err(|err| OutboxError::Change(err.to_string()))?;
    if !caps.supports(Capability::Outbox) {
        return Ok(None);
    }
    let is_cadet_source = project
        .source
        .as_deref()
        .and_then(|name| reg.source(name).ok())
        .is_none_or(|cfg| cfg.kind == CADET_SOURCE);
    if is_cadet_source {
        outbox::target_for_identity(project, identity).map(Some)
    } else {
        outbox::target_for_registry(reg, project, adapters).map(Some)
    }
}

pub(super) fn store(service: &CadetService, mutation: QueuedMutation) -> WorkerEvent {
    let reply = CommandReply::from_command(&mutation.command);
    let project_id = mutation.preview.project.id.clone();
    let saved = (|| {
        let (reg, project) = service.find_project(&project_id)?;
        if mutation
            .expected_binding
            .as_deref()
            .is_some_and(|expected| reg.project_location(&project) != expected)
            || mutation
                .expected_token_fingerprint
                .is_some_and(|expected| token_fingerprint(&reg, &project).ok() != Some(expected))
        {
            return Err(ServiceError::TaskTargetChanged);
        }
        let caps = project_capabilities_with_adapters(&reg, &project, service.adapters())
            .map_err(|err| ServiceError::Message(err.to_string()))?;
        for required in mutation.change.required_capabilities() {
            if !caps.supports(required) {
                return Err(ServiceError::Message(format!(
                    "project `{}` does not support {}",
                    project.id,
                    required.label()
                )));
            }
        }
        let Some(base) =
            resolve_base_target(&reg, &project, service.adapters()).map_err(queue_error)?
        else {
            return Err(ServiceError::Message(format!(
                "project `{}` does not support {}",
                project.id,
                Capability::Outbox.label()
            )));
        };
        let queue = Outbox::open(&reg.root).map_err(queue_error)?;
        let enqueued = queue
            .enqueue_for_active_target(&base, &mutation.target, mutation.change.clone())
            .map_err(queue_error)?;
        if enqueued.is_none() {
            return Err(ServiceError::TaskTargetChanged);
        }
        super::mark_write_started();
        service.note_queued_write(&project.id);
        let (listed, access, capabilities) = service.cached_remote_meta(&reg, &project);
        Ok(cached_snapshot(
            &reg,
            &project,
            listed,
            super::cached_project_storage(&reg, &project),
            access,
            capabilities,
            Some(reg.project_location(&project)),
            service.adapters(),
            mutation.today,
        ))
    })();
    match saved {
        Err(error) => reply
            .into_service_error(error)
            .expect("a queued mutation has a reply"),
        Ok(snapshot) => queued_reply(service, reply, mutation, snapshot),
    }
}

fn queue_error(error: OutboxError) -> ServiceError {
    ServiceError::Message(error.to_string())
}

fn queued_reply(
    service: &CadetService,
    reply: CommandReply,
    mutation: QueuedMutation,
    snapshot: ProjectSnapshot,
) -> WorkerEvent {
    let QueuedMutation {
        target,
        change,
        preview,
        ..
    } = mutation;
    let preview_can_undo = preview.can_undo;
    let mut snapshot = if snapshot.error.is_some()
        || !snapshot.remote.as_ref().is_some_and(|r| r.queue.enabled())
    {
        Arc::unwrap_or_clone(preview)
    } else {
        snapshot
    };
    if snapshot
        .remote
        .as_ref()
        .is_some_and(|r| r.queue.target() == Some(&target))
    {
        snapshot.can_undo = preview_can_undo;
    }
    let project_id = snapshot.project.id.clone();
    let task = change.task();
    let uid = task.uid.as_str().to_owned();
    let detail = || {
        service
            .load_cached_detail(&project_id, &uid)
            .ok()
            .filter(|detail| detail.matches_snapshot(&snapshot))
            .map(|mut detail| {
                detail.can_undo = snapshot.can_undo;
                detail
            })
            .unwrap_or_else(|| {
                let mut shown = task.clone();
                if let Some(remote) = snapshot.remote.as_ref() {
                    remote.names.display_task(&mut shown);
                }
                TaskDetailData {
                    hierarchy: Default::default(),
                    parent_support: None,
                    project: snapshot.project.clone(),
                    binding: snapshot.binding().map(str::to_owned),
                    token_fingerprint: snapshot.token_fingerprint(),
                    outbox_target: snapshot.outbox_target(),
                    config: snapshot
                        .config
                        .clone()
                        .expect("a preview has a project configuration"),
                    revision: revision(task),
                    task: shown,
                    dependencies: Vec::new(),
                    file_path: None,
                    can_undo: snapshot.can_undo,
                }
            })
    };
    let pre_revision = change.before().map(revision);
    let updated = || {
        let detail = detail();
        UpdateOutcome {
            written: detail.task.clone(),
            detail,
            pre_revision: pre_revision.clone().expect("an edit has a base task"),
            warnings: snapshot.warnings.clone(),
            snapshot: snapshot.clone(),
            can_undo_known: false,
        }
    };
    match reply {
        CommandReply::CreateTask { generation, .. } => {
            let key = snapshot
                .tasks
                .iter()
                .find(|row| row.summary.uid == uid)
                .map_or_else(|| task.key.clone(), |row| row.summary.key.clone());
            WorkerEvent::TaskCreated {
                project_id: project_id.clone(),
                generation,
                result: Ok(CreateOutcome {
                    warnings: snapshot.warnings.clone(),
                    snapshot,
                    created: TaskRef {
                        project_id,
                        uid,
                        key,
                    },
                }),
            }
        }
        CommandReply::MoveTask { generation, .. } => {
            let detail = detail();
            WorkerEvent::TaskMoved {
                project_id,
                uid,
                generation,
                result: Ok(MoveOutcome {
                    warnings: snapshot.warnings.clone(),
                    snapshot,
                    detail: Some(detail),
                    pre_revision: pre_revision.expect("a move has a base task"),
                    unblocked: Vec::new(),
                }),
            }
        }
        CommandReply::DeleteTask { generation, .. } => WorkerEvent::TaskDeleted {
            project_id,
            uid,
            generation,
            result: Ok(snapshot),
        },
        CommandReply::UpdateTask {
            detail_generation,
            project_generation,
            ..
        } => {
            let outcome = updated();
            WorkerEvent::TaskUpdated {
                project_id,
                uid,
                detail_generation,
                project_generation,
                result: Ok(outcome),
            }
        }
        CommandReply::DependencyChanged {
            detail_generation,
            project_generation,
            ..
        } => {
            let outcome = updated();
            WorkerEvent::DependencyChanged {
                project_id,
                uid,
                detail_generation,
                project_generation,
                result: Ok(outcome),
            }
        }
        _ => unreachable!("only task changes go into the outbox"),
    }
}

impl TaskQueue {
    pub fn enabled(&self) -> bool {
        matches!(self, Self::Ready(_))
    }

    pub fn target(&self) -> Option<&OutboxProject> {
        match self {
            Self::Ready(queued) => Some(&queued.target),
            _ => None,
        }
    }

    pub fn task(&self, uid: &TaskUid) -> Option<&Task> {
        match self {
            Self::Ready(queued) => queued.tasks.get(uid),
            _ => None,
        }
    }

    pub fn waiting(&self, uid: &str) -> bool {
        matches!(self, Self::Ready(queued) if queued.waiting.contains(uid))
    }

    pub fn has_waiting(&self) -> bool {
        matches!(self, Self::Ready(queued) if queued.projected)
    }

    #[cfg(test)]
    pub(crate) fn test_ready(target: OutboxProject) -> Self {
        Self::Ready(Arc::new(QueuedTasks {
            target,
            tasks: HashMap::new(),
            waiting: HashSet::new(),
            projected: false,
        }))
    }
}

pub(super) fn observe(
    reg: &Registry,
    mut snapshot: ProjectSnapshot,
    identity: Option<&str>,
    supported: bool,
    auth_fingerprint: TokenFingerprint,
    adapters: &AdapterRegistry,
    today: Date,
) -> ProjectSnapshot {
    if !snapshot
        .remote
        .as_ref()
        .is_some_and(|r| r.capabilities.supports(Capability::Outbox))
    {
        if let Some(remote) = snapshot.remote.as_mut() {
            remote.queue = TaskQueue::Unsupported;
            remote.outbox_target = None;
        }
        return snapshot;
    }
    let Some(target) = (match resolve_observed_target(reg, &snapshot.project, identity, adapters) {
        Ok(target) => target,
        Err(error) => {
            unavailable(&mut snapshot, error);
            return snapshot;
        }
    }) else {
        if let Some(remote) = snapshot.remote.as_mut() {
            remote.queue = TaskQueue::Unsupported;
            remote.outbox_target = None;
        }
        return snapshot;
    };
    let recorded = reg.with_current(|current| {
        if !project_auth_unchanged(reg, current, &snapshot.project, auth_fingerprint) {
            return Ok(false);
        }
        Outbox::open(&current.root)
            .and_then(|queue| queue.record_project_target(&target, supported))
            .map(|()| true)
            .map_err(|err| err.to_string())
    });
    match recorded {
        Ok(true) => decorate(reg, snapshot, adapters, today),
        Ok(false) => {
            if let Some(remote) = snapshot.remote.as_mut() {
                remote.outbox_target = None;
            }
            snapshot
        }
        Err(message) => {
            if let Some(remote) = snapshot.remote.as_mut() {
                remote.queue = TaskQueue::Unavailable(message);
                remote.outbox_target = None;
            }
            snapshot
        }
    }
}

fn project_auth_unchanged(
    seen_reg: &Registry,
    current: &Registry,
    seen: &Project,
    auth_fingerprint: TokenFingerprint,
) -> bool {
    let now = match seen.source.as_deref() {
        Some(source) => {
            if current.find(&seen.id).is_some() {
                return false;
            }
            match current.source_project(source, seen.remote_id()) {
                Ok(project) => project,
                Err(_) => return false,
            }
        }
        None => match current.find(&seen.id) {
            Some(project) => project.clone(),
            None => return false,
        },
    };
    now.backend == BackendKind::Remote
        && now.source == seen.source
        && current.project_location(&now) == seen_reg.project_location(seen)
        && now.token_env == seen.token_env
        && token_fingerprint(current, &now).ok() == Some(auth_fingerprint)
}

fn unavailable(snapshot: &mut ProjectSnapshot, error: OutboxError) {
    if let Some(remote) = snapshot.remote.as_mut() {
        remote.queue = TaskQueue::Unavailable(error.to_string());
        remote.outbox_target = None;
    }
}

pub(super) fn decorate(
    reg: &Registry,
    mut snapshot: ProjectSnapshot,
    adapters: &AdapterRegistry,
    today: Date,
) -> ProjectSnapshot {
    let project = &snapshot.project;
    if project.backend != BackendKind::Remote {
        return snapshot;
    }
    if snapshot
        .remote
        .as_ref()
        .is_some_and(|r| !r.capabilities.supports(Capability::Outbox))
    {
        if let Some(remote) = snapshot.remote.as_mut() {
            remote.queue = TaskQueue::Unsupported;
            remote.outbox_target = None;
        }
        return snapshot;
    }
    let Some(base) = (match resolve_base_target(reg, project, adapters) {
        Ok(target) => target,
        Err(error) => {
            unavailable(&mut snapshot, error);
            return snapshot;
        }
    }) else {
        if let Some(remote) = snapshot.remote.as_mut() {
            remote.queue = TaskQueue::Unsupported;
            remote.outbox_target = None;
        }
        return snapshot;
    };
    let result = Outbox::open(&reg.root).and_then(|queue| {
        Ok(match queue.project_target_state(&base)? {
            Some((target, true)) => {
                let queued = outbox::read_project_for_target(&queue, project, &target)?;
                Some(Ok((target, queued)))
            }
            Some((_, false)) => Some(Err(TaskQueue::Unsupported)),
            None => None,
        })
    });
    match result {
        Err(error) => unavailable(&mut snapshot, error),
        Ok(None) => {
            if let Some(remote) = snapshot.remote.as_mut() {
                remote.outbox_target = None;
            }
        }
        Ok(Some(Err(unsupported))) => {
            if let Some(remote) = snapshot.remote.as_mut() {
                remote.queue = unsupported;
                remote.outbox_target = None;
            }
        }
        Ok(Some(Ok((target, queued)))) => {
            let Some(remote) = snapshot.remote.as_mut() else {
                return snapshot;
            };
            let projected = snapshot.tasks.len() != queued.tasks.len()
                || queued.tasks.iter().any(|row| row.waiting);
            if let Some(mut config) = queued.config {
                remote.names.display_config(&mut config);
                let previous = std::mem::take(&mut snapshot.tasks);
                snapshot.tasks = project_rows(
                    project,
                    &config,
                    &remote.names,
                    &queued.tasks,
                    previous,
                    today,
                );
                snapshot.config = Some(config);
                remote.synced_ms = queued.synced_ms;
            }
            let waiting = queued
                .tasks
                .iter()
                .filter(|row| row.waiting)
                .map(|row| row.task.uid.as_str().to_owned())
                .collect();
            let tasks = queued
                .tasks
                .into_iter()
                .map(|row| (row.task.uid.clone(), row.task))
                .collect();
            remote.outbox_target = Some(target.clone());
            remote.queue = TaskQueue::Ready(Arc::new(QueuedTasks {
                target,
                tasks,
                waiting,
                projected,
            }));
        }
    }
    snapshot
}

fn project_rows(
    project: &Project,
    config: &ProjectConfig,
    names: &ProjectNames,
    tasks: &[ProjectedTask],
    previous: Vec<TaskRow>,
    today: Date,
) -> Vec<TaskRow> {
    let mut previous: HashMap<_, _> = previous
        .into_iter()
        .map(|row| (row.summary.uid.clone(), row))
        .collect();
    let project_name = super::project_display_name(project, Some(config));
    let today = today.to_string();
    tasks
        .iter()
        .map(|row| {
            let task = &row.task;
            let old = previous.remove(task.uid.as_str());
            let summary = summary(task, names.client_key(&task.key).into_owned());
            let old = match old {
                Some(old) if old.summary == summary => return old,
                other => other,
            };
            let mut next = build_task_row(
                project,
                config,
                &project_name,
                summary,
                &BTreeMap::<String, TaskEligibility>::new(),
                &today,
            );
            if let Some(old) = old {
                next.progress = old.progress;
                next.waits = old.waits;
                next.is_eligible = old.is_eligible && !next.is_terminal;
                next.eligibility_unknown = old.eligibility_unknown;
            }
            if task.depends_on.is_empty() {
                next.waits.clear();
                next.is_eligible = !next.is_terminal;
                next.eligibility_unknown = false;
            }
            next
        })
        .collect()
}

pub(crate) fn summary(task: &Task, key: cadet_core::TaskKey) -> TaskSummary {
    TaskSummary {
        uid: task.uid.as_str().into(),
        key,
        title: task.title.clone(),
        state: task.state.clone(),
        updated: Some(task.updated.to_string()),
        due: task.due.clone(),
        priority: task.priority.clone(),
        tags: task.tags.clone(),
        depends_on: task.depends_on.clone(),
        parent: task.parent.clone(),
        fields: task.fields.clone(),
    }
}

pub(super) fn cached_target(
    reg: &Registry,
    project: &Project,
    adapters: &AdapterRegistry,
) -> Option<OutboxProject> {
    recorded_target(reg, project, adapters).ok().flatten()
}

fn recorded_target(
    reg: &Registry,
    project: &Project,
    adapters: &AdapterRegistry,
) -> Result<Option<OutboxProject>, OutboxError> {
    if project.backend != BackendKind::Remote {
        return Ok(None);
    }
    let Some(base) = resolve_base_target(reg, project, adapters)? else {
        return Ok(None);
    };
    let state = Outbox::open(&reg.root)?.project_target_state(&base)?;
    Ok(state.and_then(|(target, supported)| supported.then_some(target)))
}

pub(super) fn check_direct_save(
    service: &CadetService,
    project_id: &str,
    expected: &OutboxProject,
) -> Result<(), ServiceError> {
    let (reg, project) = service.find_project(project_id)?;
    let recorded = recorded_target(&reg, &project, service.adapters()).map_err(queue_error)?;
    if recorded.as_ref() != Some(expected) {
        return Err(ServiceError::TaskTargetChanged);
    }
    let pending = Outbox::open(&reg.root)
        .and_then(|queue| queue.pending_for_project(expected))
        .map_err(queue_error)?;
    if pending.waiting {
        return Err(ServiceError::Message(
            "Earlier changes to this project are still waiting to be sent. Try again.".into(),
        ));
    }
    Ok(())
}

pub(super) fn detail(
    reg: &Registry,
    project: &Project,
    app: &App,
    uid: &TaskUid,
    adapters: &AdapterRegistry,
) -> Option<Result<TaskDetailData, ServiceError>> {
    if project.backend != BackendKind::Remote {
        return None;
    }
    let caps = project_capabilities_with_adapters(reg, project, adapters).ok()?;
    if !caps.supports(Capability::Outbox) {
        return None;
    }
    let result = (|| -> Result<_, OutboxError> {
        let Some(base) = resolve_base_target(reg, project, adapters)? else {
            return Ok(None);
        };
        let queue = Outbox::open(&reg.root)?;
        let Some((target, true)) = queue.project_target_state(&base)? else {
            return Ok(None);
        };
        let (task, config) = outbox::read_task_for_target(&queue, project, &target, uid)?;
        Ok(Some((task, config, target)))
    })();
    match result {
        Ok(None) => None,
        Err(error) => Some(Err(ServiceError::Message(error.to_string()))),
        Ok(Some((task, config, target))) => Some((|| {
            let task = task.ok_or(ServiceError::TaskGone)?.task;
            let config = config.ok_or(ServiceError::TaskGone)?;
            let names = ProjectNames::new(reg, &project.id);
            let dependencies = app.cached_task_dependencies(&task).unwrap_or_default();
            Ok(detail_data(
                app,
                &names,
                project,
                Some(reg.project_location(project)),
                token_fingerprint(reg, project).ok(),
                Some(target),
                config,
                task,
                dependencies,
                false,
            ))
        })()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::RemoteState;
    use cadet_registry::CadetSource;
    use cadet_sources::credentials;

    fn remote_snapshot(reg: &Registry, project: &Project) -> ProjectSnapshot {
        ProjectSnapshot {
            project: project.clone(),
            config: None,
            tasks: Vec::new(),
            warnings: Vec::new(),
            error: None,
            lock_busy: false,
            pending_adoption: 0,
            earliest_pending_since_ms: None,
            can_undo: false,
            reconciled_clean: true,
            known_paths: Default::default(),
            db_stamp: None,
            md_stamp: None,
            remote: Some(RemoteState {
                queue: TaskQueue::Unknown,
                outbox_target: None,
                names: ProjectNames::new(reg, &project.id),
                synced_ms: Some(100),
                listed: true,
                storage: None,
                access: cadet_sources::ProjectAccess::Listed,
                capabilities: cadet_core::SourceCapabilities::full(),
                binding: None,
                token_fingerprint: None,
                problem: None,
            }),
        }
    }

    #[test]
    fn observe_skips_stale_refresh_when_credentials_or_target_changed_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let url = "http://127.0.0.1:18080";
        let today = jiff::civil::date(2026, 8, 1);

        let mut reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
        reg.update(|reg| {
            reg.put_source("team", &CadetSource::cadet(url), false)?;
            credentials::save_source_token(&reg.root, "team", url, "tok-alice")?;
            reg.upsert_project(Project {
                id: "orders".into(),
                backend: BackendKind::Remote,
                url: Some(url.into()),
                remote_project: Some("work".into()),
                path: None,
                place: None,
                token_env: None,
                source: None,
                dirs: Vec::new(),
            });
            credentials::save_project_token(&reg.root, "orders", url, "tok-alice")
        })
        .unwrap();

        let source_project = reg.source_project("team", "work").unwrap();
        let explicit_project = reg.find("orders").unwrap().clone();
        let source_fp = token_fingerprint(&reg, &source_project).unwrap();
        let explicit_fp = token_fingerprint(&reg, &explicit_project).unwrap();

        let source_base = outbox::target(&source_project).unwrap();
        let source_alice = outbox::target_for_identity(&source_project, Some("alice")).unwrap();
        let source_bob = outbox::target_for_identity(&source_project, Some("bob")).unwrap();
        let explicit_base = outbox::target(&explicit_project).unwrap();
        let explicit_alice = outbox::target_for_identity(&explicit_project, Some("alice")).unwrap();
        let explicit_bob = outbox::target_for_identity(&explicit_project, Some("bob")).unwrap();

        let adapters = AdapterRegistry::default();
        let fresh = observe(
            &reg,
            remote_snapshot(&reg, &source_project),
            Some("alice"),
            true,
            source_fp,
            &adapters,
            today,
        );
        assert_eq!(
            fresh.remote.as_ref().and_then(|r| r.queue.target()),
            Some(&source_alice)
        );
        let queue = Outbox::open(dir.path()).unwrap();
        assert_eq!(
            queue.project_target_state(&source_base).unwrap(),
            Some((source_alice.clone(), true))
        );

        let fresh_explicit = observe(
            &reg,
            remote_snapshot(&reg, &explicit_project),
            Some("alice"),
            true,
            explicit_fp,
            &adapters,
            today,
        );
        assert_eq!(
            fresh_explicit
                .remote
                .as_ref()
                .and_then(|r| r.queue.target()),
            Some(&explicit_alice)
        );

        reg.update(|reg| {
            outbox::clear_source_active_targets(&reg.root, "team").map_err(|e| e.to_string())?;
            outbox::clear_explicit_project_active_target(&reg.root, "orders")
                .map_err(|e| e.to_string())?;
            credentials::save_source_token(&reg.root, "team", url, "tok-bob")?;
            credentials::save_project_token(&reg.root, "orders", url, "tok-bob")
        })
        .unwrap();

        let stale_source = observe(
            &reg,
            remote_snapshot(&reg, &source_project),
            Some("alice"),
            true,
            source_fp,
            &adapters,
            today,
        );
        assert_eq!(stale_source.remote.unwrap().queue, TaskQueue::Unknown);
        assert_eq!(queue.project_target_state(&source_base).unwrap(), None);

        let stale_explicit = observe(
            &reg,
            remote_snapshot(&reg, &explicit_project),
            Some("alice"),
            true,
            explicit_fp,
            &adapters,
            today,
        );
        assert_eq!(stale_explicit.remote.unwrap().queue, TaskQueue::Unknown);
        assert_eq!(queue.project_target_state(&explicit_base).unwrap(), None);

        queue.record_project_target(&source_bob, true).unwrap();
        queue.record_project_target(&explicit_bob, true).unwrap();
        let very_stale_source = observe(
            &reg,
            remote_snapshot(&reg, &source_project),
            Some("alice"),
            true,
            source_fp,
            &adapters,
            today,
        );
        assert_eq!(very_stale_source.remote.unwrap().queue, TaskQueue::Unknown);
        assert_eq!(
            queue.project_target_state(&source_base).unwrap(),
            Some((source_bob, true))
        );

        let very_stale_explicit = observe(
            &reg,
            remote_snapshot(&reg, &explicit_project),
            Some("alice"),
            true,
            explicit_fp,
            &adapters,
            today,
        );
        assert_eq!(
            very_stale_explicit.remote.unwrap().queue,
            TaskQueue::Unknown
        );
        assert_eq!(
            queue.project_target_state(&explicit_base).unwrap(),
            Some((explicit_bob, true))
        );
    }

    struct DirectSave {
        dir: tempfile::TempDir,
        project: Project,
        alice: OutboxProject,
        queue: Outbox,
    }

    impl DirectSave {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let url = "http://127.0.0.1:1";
            let mut reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
            reg.update(|reg| {
                reg.put_source("team", &CadetSource::cadet(url), false)?;
                credentials::save_source_token(&reg.root, "team", url, "tok")
            })
            .unwrap();
            let project = reg.source_project("team", "work").unwrap();
            let alice = outbox::target_for_identity(&project, Some("alice")).unwrap();
            let queue = Outbox::open(dir.path()).unwrap();
            queue.record_project_target(&alice, true).unwrap();
            Self {
                dir,
                project,
                alice,
                queue,
            }
        }

        fn refusal(&self) -> ServiceError {
            let reg = Registry::load_from(self.dir.path().to_path_buf()).unwrap();
            let command = WorkerCommand::SaveTaskChange {
                command: Box::new(WorkerCommand::MoveTask {
                    project_id: self.project.id.clone(),
                    uid: "01MB9GDEMXKQVMRCFZ93RBFNGM".into(),
                    force: false,
                    require_terminal: false,
                    target_state: "done".into(),
                    generation: 1,
                    today: jiff::civil::date(2026, 8, 1),
                }),
                project: Box::new(self.project.clone()),
                expected_binding: Some(reg.project_location(&self.project)),
                expected_token_fingerprint: token_fingerprint(&reg, &self.project).ok(),
                expected_outbox: Some(self.alice.clone()),
            };
            let service = CadetService::new(self.dir.path().to_path_buf());
            super::super::execute_command_with_wait(&service, command, &|_, _| {}, &|_| {})
                .task_write_error()
                .expect("no server answers here")
                .clone()
        }
    }

    #[test]
    fn a_direct_save_for_the_recorded_account_goes_to_the_server() {
        let refusal = DirectSave::new().refusal();
        assert!(
            matches!(refusal, ServiceError::Remote { .. }),
            "{refusal:?}"
        );
    }

    #[test]
    fn a_direct_save_is_refused_once_the_recorded_account_is_cleared() {
        let save = DirectSave::new();
        save.queue.clear_active_targets_for_source("team").unwrap();
        assert_eq!(save.refusal(), ServiceError::TaskTargetChanged);
    }

    #[test]
    fn a_direct_save_is_refused_for_another_account_behind_the_same_token() {
        let save = DirectSave::new();
        let bob = outbox::target_for_identity(&save.project, Some("bob")).unwrap();
        save.queue.record_project_target(&bob, true).unwrap();
        assert_eq!(save.refusal(), ServiceError::TaskTargetChanged);
    }

    #[test]
    fn a_direct_save_does_not_overtake_a_waiting_change() {
        let save = DirectSave::new();
        let task = Task {
            uid: TaskUid::generate(),
            key: cadet_core::TaskKey {
                prefix: "WRK".into(),
                number: 1,
            },
            title: "Draw a map".into(),
            state: "todo".into(),
            created: jiff::Timestamp::UNIX_EPOCH,
            updated: jiff::Timestamp::UNIX_EPOCH,
            due: None,
            priority: cadet_core::Priority::new("normal"),
            tags: Vec::new(),
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
            fields: BTreeMap::new(),
            body: String::new(),
        };
        save.queue
            .enqueue(&save.alice, TaskChange::create(task))
            .unwrap();
        assert!(
            save.refusal()
                .to_string()
                .contains("still waiting to be sent")
        );
    }
}
