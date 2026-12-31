use super::{
    CadetService, CreateOutcome, MoveOutcome, ProjectSnapshot, ServiceError, TaskDetailData,
    TaskEligibility, TaskRef, TaskRow, UpdateOutcome, WorkerCommand, WorkerEvent, build_task_row,
    cached_snapshot, detail_data,
};
use crate::worker::CommandReply;
use cadet_app::App;
use cadet_app::outbox::{Outbox, OutboxError, OutboxProject, ProjectedTask, TaskChange};
use cadet_core::{Capability, ProjectConfig, Task, TaskUid, revision};
use cadet_registry::{BackendKind, Project, Registry};
use cadet_sources::{AdapterRegistry, ProjectNames, outbox, project_capabilities_with_adapters};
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
    tasks: HashMap<TaskUid, Task>,
    waiting: HashSet<String>,
    projected: bool,
}

pub struct QueuedMutation {
    pub(crate) command: WorkerCommand,
    pub(crate) target: OutboxProject,
    pub(crate) change: TaskChange,
    pub(crate) preview: Arc<ProjectSnapshot>,
    pub(crate) today: Date,
}

pub(super) fn store(service: &CadetService, mutation: QueuedMutation) -> WorkerEvent {
    let reply = CommandReply::from_command(&mutation.command);
    let project_id = mutation.preview.project.id.clone();
    let saved = (|| {
        let (reg, project) = service.find_project(&project_id)?;
        let target =
            outbox::target_for_registry(&reg, &project, service.adapters()).map_err(queue_error)?;
        if target != mutation.target {
            return Err(ServiceError::TaskTargetChanged);
        }
        let queue = Outbox::open(&reg.root).map_err(queue_error)?;
        outbox::enqueue_with_adapters(
            &queue,
            &reg,
            &project,
            mutation.change.clone(),
            service.adapters(),
        )
        .map_err(queue_error)?;
        super::mark_write_started();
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
        change, preview, ..
    } = mutation;
    let snapshot = if snapshot.error.is_some()
        || !snapshot.remote.as_ref().is_some_and(|r| r.queue.enabled())
    {
        Arc::unwrap_or_clone(preview)
    } else {
        snapshot
    };
    let project_id = snapshot.project.id.clone();
    let task = change.task();
    let uid = task.uid.as_str().to_owned();
    let detail = || {
        service
            .load_cached_detail(&project_id, &uid)
            .ok()
            .filter(|detail| detail.project.location() == snapshot.project.location())
            .unwrap_or_else(|| {
                let mut shown = task.clone();
                if let Some(remote) = snapshot.remote.as_ref() {
                    remote.names.display_task(&mut shown);
                }
                TaskDetailData {
                    hierarchy: Default::default(),
                    parent_support: None,
                    project: snapshot.project.clone(),
                    config: snapshot
                        .config
                        .clone()
                        .expect("a preview has a project configuration"),
                    revision: revision(task),
                    task: shown,
                    dependencies: Vec::new(),
                    file_path: None,
                    can_undo: false,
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
}

pub(super) fn observe(
    reg: &Registry,
    mut snapshot: ProjectSnapshot,
    supported: bool,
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
    let result = outbox::target_for_registry(reg, &snapshot.project, adapters).and_then(|target| {
        Outbox::open(&reg.root)?.record_queued_write_support(&target, supported)
    });
    if let Err(error) = result {
        unavailable(&mut snapshot, error);
        return snapshot;
    }
    decorate(reg, snapshot, adapters, today)
}

fn unavailable(snapshot: &mut ProjectSnapshot, error: OutboxError) {
    if let Some(remote) = snapshot.remote.as_mut() {
        remote.queue = TaskQueue::Unavailable(error.to_string());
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
    let target = match outbox::target_for_registry(reg, project, adapters) {
        Ok(target) => target,
        Err(error) => {
            unavailable(&mut snapshot, error);
            return snapshot;
        }
    };
    if let Some(remote) = snapshot.remote.as_mut() {
        remote.outbox_target = Some(target.clone());
    }
    let result = Outbox::open(&reg.root).and_then(|queue| {
        Ok(match queue.queued_writes_supported(&target)? {
            Some(true) => Some(Ok(outbox::read_project_with_adapters(
                &queue, project, adapters,
            )?)),
            Some(false) => Some(Err(TaskQueue::Unsupported)),
            None => None,
        })
    });
    match result {
        Err(error) => unavailable(&mut snapshot, error),
        Ok(None) => {}
        Ok(Some(Err(unsupported))) => {
            if let Some(remote) = snapshot.remote.as_mut() {
                remote.queue = unsupported;
            }
        }
        Ok(Some(Ok(queued))) => {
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
            remote.queue = TaskQueue::Ready(Arc::new(QueuedTasks {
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
        let target = outbox::target_for_registry(reg, project, adapters)?;
        let queue = Outbox::open(&reg.root)?;
        if queue.queued_writes_supported(&target)? != Some(true) {
            return Ok(None);
        }
        Ok(Some(outbox::read_task_with_adapters(
            &queue, project, uid, adapters,
        )?))
    })();
    match result {
        Ok(None) => None,
        Err(error) => Some(Err(ServiceError::Message(error.to_string()))),
        Ok(Some((task, config))) => Some((|| {
            let task = task.ok_or(ServiceError::TaskGone)?.task;
            let config = config.ok_or(ServiceError::TaskGone)?;
            let names = ProjectNames::new(reg, &project.id);
            let dependencies = app.cached_task_dependencies(&task).unwrap_or_default();
            Ok(detail_data(
                app,
                &names,
                project,
                config,
                task,
                dependencies,
                false,
            ))
        })()),
    }
}
