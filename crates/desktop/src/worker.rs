use crate::remote::{ProblemKind, RemoteProblem};
#[cfg(test)]
use crate::service::CrashPlan;
use crate::service::{
    CadetService, ExternalMergeError, ProjectSnapshot, ServiceError, UndoAnswer, WorkerCommand,
    WorkerEvent, WorkspaceSnapshot, clear_write_order, error_snapshot, execute_command_with_wait,
    lock_busy_snapshot, now_ms, parse_qualified_target, reset_write_started, set_write_order,
    take_write_started,
};
use crate::state::OwnChange;
use cadet_core::State;
use cadet_registry::{Project, Registry};
use std::any::Any;
use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const REMOVAL_WAIT: Duration = Duration::from_secs(45);
const MAX_LOCAL_WORKERS: usize = 4;
const WORKSPACE_LOCK_WAIT: Duration = Duration::from_millis(500);
const CLOSING_WAITS: ClosingWaits = ClosingWaits {
    source: Duration::from_secs(2),
    local: Duration::from_secs(15),
};

// How long closing holds on for changes that are on their way.
struct ClosingWaits {
    source: Duration,
    local: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerEnqueue {
    Enqueued,
    Coalesced,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Lane {
    Local,
    Settings,
    // Asks a source what it serves, while a request about one project may still hang.
    Listing(String),
    Source(String),
    Project(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LocalScope {
    Unscoped,
    Projects(Vec<String>),
}

impl LocalScope {
    fn touches(&self, project_id: &str) -> bool {
        match self {
            Self::Unscoped => false,
            Self::Projects(projects) => projects.iter().any(|p| p == project_id),
        }
    }
}

impl WorkerCommand {
    pub(crate) fn project_id(&self) -> Option<&str> {
        match self {
            Self::StoreTaskChange(mutation) => mutation.command.project_id(),
            Self::SaveTaskChange { command, .. } => command.project_id(),
            Self::ReadQueuedProject { project_id, .. }
            | Self::RefreshProject { project_id, .. }
            | Self::RetryRefreshProject { project_id, .. }
            | Self::RefreshCachedEligibility { project_id }
            | Self::LoadDetail { project_id, .. }
            | Self::CreateTask { project_id, .. }
            | Self::UpdateTask { project_id, .. }
            | Self::ChangeTask { project_id, .. }
            | Self::MoveTask { project_id, .. }
            | Self::CompleteTask { project_id, .. }
            | Self::DeleteTask { project_id, .. }
            | Self::SetParent { project_id, .. }
            | Self::AddDependency { project_id, .. }
            | Self::RemoveDependency { project_id, .. }
            | Self::UndoProject { project_id, .. }
            | Self::AdoptPending { project_id, .. }
            | Self::PrepareExternalEdit { project_id, .. }
            | Self::MergeExternalEdit { project_id, .. } => Some(project_id),
            Self::RefreshWorkspace { .. }
            | Self::RefreshSource { .. }
            | Self::SaveSource { .. }
            | Self::RemoveSource(_) => None,
        }
    }

    pub(crate) fn is_write(&self) -> bool {
        matches!(
            self,
            Self::StoreTaskChange(_)
                | Self::SaveTaskChange { .. }
                | Self::CreateTask { .. }
                | Self::UpdateTask { .. }
                | Self::ChangeTask { .. }
                | Self::MoveTask { .. }
                | Self::CompleteTask { .. }
                | Self::DeleteTask { .. }
                | Self::SetParent { .. }
                | Self::AddDependency { .. }
                | Self::RemoveDependency { .. }
                | Self::UndoProject { .. }
                | Self::AdoptPending { .. }
                | Self::MergeExternalEdit { .. }
                | Self::SaveSource { .. }
                | Self::RemoveSource(_)
        )
    }

    // The task a command may change. The window tracks detail saves separately.
    pub(crate) fn changed_task(&self) -> Option<(String, String)> {
        match self {
            Self::StoreTaskChange(mutation) => mutation.command.changed_task(),
            Self::SaveTaskChange { command, .. } => command.changed_task(),
            Self::ChangeTask {
                project_id, uid, ..
            }
            | Self::MoveTask {
                project_id, uid, ..
            }
            | Self::CompleteTask {
                project_id, uid, ..
            }
            | Self::DeleteTask {
                project_id, uid, ..
            }
            | Self::SetParent {
                project_id, uid, ..
            }
            | Self::AddDependency {
                project_id, uid, ..
            }
            | Self::RemoveDependency {
                project_id, uid, ..
            } => Some((project_id.clone(), uid.clone())),
            _ => None,
        }
    }

    fn local_scope(&self, is_remote: impl Fn(&str) -> bool) -> LocalScope {
        match self {
            Self::RefreshCachedEligibility { .. } => LocalScope::Unscoped,
            Self::SaveTaskChange { command, .. } => command.local_scope(is_remote),
            Self::SetParent {
                project_id,
                target: Some(target),
                target_project,
                ..
            }
            | Self::AddDependency {
                project_id,
                target,
                target_project,
                ..
            }
            | Self::RemoveDependency {
                project_id,
                target,
                target_project,
                ..
            } => {
                let resolved_other = target_project
                    .as_deref()
                    .or_else(|| parse_qualified_target(target).map(|(p, _)| p));
                if let Some(other) = resolved_other
                    && other != project_id
                    && !other.is_empty()
                    && !is_remote(other)
                {
                    return LocalScope::Projects(vec![project_id.clone(), other.to_string()]);
                }
                LocalScope::Projects(vec![project_id.clone()])
            }
            _ => match self.project_id() {
                Some(id) => LocalScope::Projects(vec![id.to_string()]),
                None => LocalScope::Unscoped,
            },
        }
    }

    // The answer to a command that is not going to be tried.
    fn refused(self, problem: &RemoteProblem) -> Option<WorkerEvent> {
        CommandReply::from_command(&self).into_refused(problem)
    }
}

pub(crate) enum CommandReply {
    Workspace {
        generation: u64,
    },
    RefreshProject {
        project_id: String,
        generation: u64,
    },
    ReadQueuedProject {
        project_id: String,
    },
    Eligibility {
        project_id: String,
    },
    LoadDetail {
        project_id: String,
        uid: String,
        generation: u64,
        cached: bool,
    },
    RefreshSource {
        name: String,
    },
    SaveSource {
        name: String,
    },
    RemoveSource {
        name: String,
    },
    CreateTask {
        project_id: String,
        generation: u64,
    },
    UpdateTask {
        project_id: String,
        uid: String,
        detail_generation: Option<u64>,
        project_generation: u64,
    },
    MoveTask {
        project_id: String,
        uid: String,
        generation: u64,
    },
    DeleteTask {
        project_id: String,
        uid: String,
        generation: u64,
    },
    DependencyChanged {
        project_id: String,
        uid: String,
        detail_generation: u64,
        project_generation: u64,
    },
    UndoProject {
        project_id: String,
        generation: u64,
    },
    AdoptPending {
        project_id: String,
        generation: u64,
    },
    PrepareExternalEdit {
        project_id: String,
        uid: String,
    },
    MergeExternalEdit {
        draft_path: PathBuf,
        project_id: String,
        uid: String,
        generation: u64,
        kept_path: PathBuf,
    },
}

impl CommandReply {
    pub(crate) fn from_command(cmd: &WorkerCommand) -> Self {
        match cmd {
            WorkerCommand::StoreTaskChange(mutation) => Self::from_command(&mutation.command),
            WorkerCommand::SaveTaskChange { command, .. } => Self::from_command(command),
            WorkerCommand::RefreshWorkspace { generation, .. } => Self::Workspace {
                generation: *generation,
            },
            WorkerCommand::ReadQueuedProject { project_id, .. } => Self::ReadQueuedProject {
                project_id: project_id.clone(),
            },
            WorkerCommand::RefreshProject {
                project_id,
                generation,
                ..
            }
            | WorkerCommand::RetryRefreshProject {
                project_id,
                generation,
                ..
            } => Self::RefreshProject {
                project_id: project_id.clone(),
                generation: *generation,
            },
            WorkerCommand::RefreshCachedEligibility { project_id } => Self::Eligibility {
                project_id: project_id.clone(),
            },
            WorkerCommand::LoadDetail {
                project_id,
                uid,
                generation,
                cached,
            } => Self::LoadDetail {
                project_id: project_id.clone(),
                uid: uid.clone(),
                generation: *generation,
                cached: *cached,
            },
            WorkerCommand::RefreshSource { name, .. } => Self::RefreshSource { name: name.clone() },
            WorkerCommand::SaveSource { form, .. } => Self::SaveSource {
                name: form.name.clone(),
            },
            WorkerCommand::RemoveSource(name) => Self::RemoveSource { name: name.clone() },
            WorkerCommand::CreateTask {
                project_id,
                generation,
                ..
            } => Self::CreateTask {
                project_id: project_id.clone(),
                generation: *generation,
            },
            WorkerCommand::UpdateTask {
                project_id,
                uid,
                detail_generation,
                project_generation,
                ..
            } => Self::UpdateTask {
                project_id: project_id.clone(),
                uid: uid.clone(),
                detail_generation: *detail_generation,
                project_generation: *project_generation,
            },
            WorkerCommand::ChangeTask {
                project_id,
                uid,
                project_generation,
                ..
            } => Self::UpdateTask {
                project_id: project_id.clone(),
                uid: uid.clone(),
                detail_generation: None,
                project_generation: *project_generation,
            },
            WorkerCommand::MoveTask {
                project_id,
                uid,
                generation,
                ..
            }
            | WorkerCommand::CompleteTask {
                project_id,
                uid,
                generation,
                ..
            } => Self::MoveTask {
                project_id: project_id.clone(),
                uid: uid.clone(),
                generation: *generation,
            },
            WorkerCommand::DeleteTask {
                project_id,
                uid,
                generation,
                ..
            } => Self::DeleteTask {
                project_id: project_id.clone(),
                uid: uid.clone(),
                generation: *generation,
            },
            WorkerCommand::SetParent {
                project_id,
                uid,
                detail_generation,
                project_generation,
                ..
            }
            | WorkerCommand::AddDependency {
                project_id,
                uid,
                detail_generation,
                project_generation,
                ..
            }
            | WorkerCommand::RemoveDependency {
                project_id,
                uid,
                detail_generation,
                project_generation,
                ..
            } => Self::DependencyChanged {
                project_id: project_id.clone(),
                uid: uid.clone(),
                detail_generation: *detail_generation,
                project_generation: *project_generation,
            },
            WorkerCommand::UndoProject {
                project_id,
                generation,
                ..
            } => Self::UndoProject {
                project_id: project_id.clone(),
                generation: *generation,
            },
            WorkerCommand::AdoptPending {
                project_id,
                generation,
                ..
            } => Self::AdoptPending {
                project_id: project_id.clone(),
                generation: *generation,
            },
            WorkerCommand::PrepareExternalEdit {
                project_id, uid, ..
            } => Self::PrepareExternalEdit {
                project_id: project_id.clone(),
                uid: uid.clone(),
            },
            WorkerCommand::MergeExternalEdit {
                draft_path,
                project_id,
                uid,
                generation,
                draft,
                ..
            } => Self::MergeExternalEdit {
                draft_path: draft_path.clone(),
                project_id: project_id.clone(),
                uid: uid.clone(),
                generation: *generation,
                kept_path: draft.path().to_path_buf(),
            },
        }
    }

    pub(crate) fn into_service_error(self, err: ServiceError) -> Option<WorkerEvent> {
        Some(match self {
            Self::RefreshProject {
                project_id,
                generation,
            } => WorkerEvent::ProjectLoaded {
                project_id,
                generation,
                result: Err(err),
            },
            Self::ReadQueuedProject { project_id } => WorkerEvent::QueuedProjectRead {
                project_id,
                result: Err(err),
            },
            Self::Eligibility { project_id } => WorkerEvent::EligibilityRefreshed {
                project_id,
                result: Err(err),
            },
            Self::LoadDetail {
                project_id,
                uid,
                generation,
                cached,
            } => WorkerEvent::DetailLoaded {
                project_id,
                uid,
                generation,
                cached,
                result: Err(err),
            },
            Self::CreateTask {
                project_id,
                generation,
            } => WorkerEvent::TaskCreated {
                project_id,
                generation,
                result: Err(err),
            },
            Self::UpdateTask {
                project_id,
                uid,
                detail_generation,
                project_generation,
            } => WorkerEvent::TaskUpdated {
                project_id,
                uid,
                detail_generation,
                project_generation,
                result: Err(err),
            },
            Self::MoveTask {
                project_id,
                uid,
                generation,
            } => WorkerEvent::TaskMoved {
                project_id,
                uid,
                generation,
                result: Err(err),
            },
            Self::DeleteTask {
                project_id,
                uid,
                generation,
            } => WorkerEvent::TaskDeleted {
                project_id,
                uid,
                generation,
                result: Err(err),
            },
            Self::DependencyChanged {
                project_id,
                uid,
                detail_generation,
                project_generation,
            } => WorkerEvent::DependencyChanged {
                project_id,
                uid,
                detail_generation,
                project_generation,
                result: Err(err),
            },
            Self::UndoProject {
                project_id,
                generation,
            } => WorkerEvent::ProjectUndone {
                project_id,
                generation,
                result: Err(err),
            },
            Self::AdoptPending {
                project_id,
                generation,
            } => WorkerEvent::PendingAdopted {
                project_id,
                generation,
                result: Err(err),
            },
            Self::PrepareExternalEdit { project_id, uid } => WorkerEvent::ExternalEditPrepared {
                project_id,
                uid,
                result: Err(err),
            },
            Self::Workspace { .. }
            | Self::RefreshSource { .. }
            | Self::SaveSource { .. }
            | Self::RemoveSource { .. }
            | Self::MergeExternalEdit { .. } => return None,
        })
    }

    fn into_refused(self, problem: &RemoteProblem) -> Option<WorkerEvent> {
        let err = ServiceError::Remote {
            problem: problem.clone(),
            may_be_saved: false,
        };
        match self {
            Self::RefreshSource { name } => Some(WorkerEvent::SourceRefreshed {
                name,
                requested: true,
                result: Err(problem.clone()),
            }),
            Self::MergeExternalEdit {
                draft_path,
                project_id,
                uid,
                generation,
                kept_path,
            } => Some(WorkerEvent::ExternalEditMerged {
                draft_path,
                project_id,
                uid,
                generation,
                result: Err(ExternalMergeError::Other {
                    message: format!("{err}; your edit is kept in {}.", kept_path.display()),
                }),
            }),
            Self::Workspace { .. } | Self::SaveSource { .. } | Self::RemoveSource { .. } => None,
            other => other.into_service_error(err),
        }
    }

    fn into_crash(
        self,
        detail: String,
        was_write: bool,
        may_be_saved: bool,
        cadet_home: PathBuf,
    ) -> WorkerEvent {
        match self {
            Self::Workspace { generation } => WorkerEvent::WorkspaceLoaded {
                generation,
                snapshot: WorkspaceSnapshot {
                    cadet_home,
                    registry_error: Some(format!("Internal error: {detail}")),
                    ..Default::default()
                },
            },
            Self::RefreshSource { name } => WorkerEvent::SourceRefreshed {
                name,
                requested: true,
                result: Err(RemoteProblem::new(
                    ProblemKind::Failed,
                    "unexpected internal error",
                )),
            },
            Self::SaveSource { name } => WorkerEvent::SourceSaved {
                name,
                result: Err(
                    RemoteProblem::new(ProblemKind::Failed, "unexpected internal error")
                        .with_may_be_saved(may_be_saved),
                ),
            },
            Self::RemoveSource { name } => WorkerEvent::SourceRemoved {
                name,
                result: Err(
                    RemoteProblem::new(ProblemKind::Failed, "unexpected internal error")
                        .with_may_be_saved(may_be_saved),
                ),
            },
            Self::MergeExternalEdit {
                draft_path,
                project_id,
                uid,
                generation,
                kept_path,
            } => WorkerEvent::ExternalEditMerged {
                draft_path,
                project_id,
                uid,
                generation,
                result: Err(ExternalMergeError::Internal {
                    message: if may_be_saved {
                        format!(
                            "This external edit may not have been saved after an internal error ({detail}); your edit is kept in {}.",
                            kept_path.display()
                        )
                    } else {
                        format!(
                            "This external edit was not saved after an internal error ({detail}); your edit is kept in {}.",
                            kept_path.display()
                        )
                    },
                    path: kept_path,
                    may_be_saved,
                }),
            },
            other => other
                .into_service_error(ServiceError::Internal {
                    detail,
                    was_write,
                    may_be_saved,
                })
                .expect("handled above"),
        }
    }
}

fn panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_string()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "unexpected internal error".to_string()
    }
}

impl WorkerEvent {
    // The tasks that this answer says the window has changed itself.
    pub(crate) fn own_changes(&self) -> Vec<OwnChange> {
        let own = |project_id: &String, uid: &String, kept_state: Option<&State>| OwnChange {
            project_id: project_id.clone(),
            uid: uid.clone(),
            kept_state: kept_state.cloned(),
        };
        match self {
            Self::TaskUpdated {
                project_id,
                uid,
                result: Ok(outcome),
                ..
            }
            | Self::DependencyChanged {
                project_id,
                uid,
                result: Ok(outcome),
                ..
            } => vec![own(project_id, uid, Some(&outcome.detail.task.state))],
            Self::ExternalEditMerged {
                project_id,
                uid,
                result: Ok(outcome),
                ..
            } => {
                let state = outcome.detail.as_ref().map(|d| &d.task.state);
                vec![own(project_id, uid, state)]
            }
            Self::TaskMoved {
                project_id,
                uid,
                result: Ok(_),
                ..
            }
            | Self::TaskDeleted {
                project_id,
                uid,
                result: Ok(_),
                ..
            } => vec![own(project_id, uid, None)],
            Self::ProjectUndone {
                project_id,
                result: Ok(UndoAnswer::Done(outcome)),
                ..
            } => {
                let changed = outcome.changed.iter();
                changed.map(|uid| own(project_id, uid, None)).collect()
            }
            Self::TaskUpdated { .. }
            | Self::DependencyChanged { .. }
            | Self::TaskMoved { .. }
            | Self::TaskDeleted { .. }
            | Self::ProjectUndone { .. }
            | Self::WorkspaceLoaded { .. }
            | Self::ProjectLoaded { .. }
            | Self::QueuedProjectRead { .. }
            | Self::EligibilityRefreshed { .. }
            | Self::DetailLoaded { .. }
            | Self::SourceWarning { .. }
            | Self::SourceRefreshed { .. }
            | Self::SourceSaved { .. }
            | Self::SourceRemoved { .. }
            | Self::SourceSaveCancelled { .. }
            | Self::TaskCreated { .. }
            | Self::PendingAdopted { .. }
            | Self::ExternalEditPrepared { .. }
            | Self::ExternalEditMerged { .. } => Vec::new(),
        }
    }

    // What came of a change: `None` for the answer to anything else.
    pub(crate) fn write_result(&self) -> Option<Result<(), String>> {
        let result = match self {
            Self::SourceSaved { name, result } => {
                return Some(result.as_ref().map(drop).map_err(|problem| {
                    if problem.may_be_saved {
                        format!(
                            "The source {name} may not have been saved: {}",
                            problem.detail
                        )
                    } else {
                        format!("The source {name} was not saved: {}", problem.detail)
                    }
                }));
            }
            Self::SourceRemoved { name, result } => {
                return Some(result.as_ref().map(drop).map_err(|problem| {
                    if problem.may_be_saved {
                        format!(
                            "The source {name} may not have been removed: {}",
                            problem.detail
                        )
                    } else {
                        format!("The source {name} was not removed: {}", problem.detail)
                    }
                }));
            }
            Self::SourceSaveCancelled { .. } => return Some(Ok(())),
            Self::TaskCreated { result, .. } => result.as_ref().map(drop),
            Self::TaskUpdated { result, .. } | Self::DependencyChanged { result, .. } => {
                result.as_ref().map(drop)
            }
            Self::TaskMoved {
                result: Err(ServiceError::ConfirmClose(_) | ServiceError::ChooseTerminal(_)),
                ..
            } => return Some(Ok(())),
            Self::TaskMoved { result, .. } => result.as_ref().map(drop),
            Self::TaskDeleted { result, .. } => result.as_ref().map(drop),
            Self::ProjectUndone { result, .. } => result.as_ref().map(drop),
            Self::PendingAdopted { result, .. } => result.as_ref().map(drop),
            Self::ExternalEditMerged { result, .. } => {
                return Some(result.as_ref().map(drop).map_err(ToString::to_string));
            }
            _ => return None,
        };
        Some(result.map_err(ToString::to_string))
    }

    // The project of a change: `None` for a change to a source.
    pub(crate) fn written_project(&self) -> Option<&str> {
        match self {
            Self::TaskCreated { project_id, .. }
            | Self::TaskUpdated { project_id, .. }
            | Self::DependencyChanged { project_id, .. }
            | Self::TaskMoved { project_id, .. }
            | Self::TaskDeleted { project_id, .. }
            | Self::ProjectUndone { project_id, .. }
            | Self::PendingAdopted { project_id, .. }
            | Self::ExternalEditMerged { project_id, .. } => Some(project_id),
            _ => None,
        }
    }

    pub(crate) fn is_internal_write_error(&self) -> bool {
        self.task_write_error()
            .is_some_and(ServiceError::is_internal)
            || matches!(
                self,
                Self::ExternalEditMerged {
                    result: Err(ExternalMergeError::Internal { .. }),
                    ..
                }
            )
    }

    pub(crate) fn task_write_error(&self) -> Option<&ServiceError> {
        match self {
            Self::TaskCreated { result: Err(e), .. }
            | Self::TaskUpdated { result: Err(e), .. }
            | Self::DependencyChanged { result: Err(e), .. }
            | Self::TaskMoved { result: Err(e), .. }
            | Self::TaskDeleted { result: Err(e), .. }
            | Self::ProjectUndone { result: Err(e), .. }
            | Self::PendingAdopted { result: Err(e), .. } => Some(e),
            _ => None,
        }
    }

    // The answer to a command with the same `changed_task`.
    pub(crate) fn changed_task(&self) -> Option<(String, String)> {
        match self {
            Self::TaskUpdated {
                project_id,
                uid,
                detail_generation: None,
                ..
            }
            | Self::TaskMoved {
                project_id, uid, ..
            }
            | Self::TaskDeleted {
                project_id, uid, ..
            }
            | Self::DependencyChanged {
                project_id, uid, ..
            } => Some((project_id.clone(), uid.clone())),
            _ => None,
        }
    }

    fn problem_mut(&mut self) -> Option<&mut RemoteProblem> {
        let err = match self {
            Self::ProjectLoaded { result, .. } => match result {
                Ok(snapshot) => return snapshot.remote.as_mut()?.problem.as_mut(),
                Err(err) => err,
            },
            Self::DetailLoaded { result, .. } => result.as_mut().err()?,
            Self::TaskCreated { result, .. } => result.as_mut().err()?,
            Self::TaskUpdated { result, .. } | Self::DependencyChanged { result, .. } => {
                result.as_mut().err()?
            }
            Self::TaskMoved { result, .. } => result.as_mut().err()?,
            Self::TaskDeleted { result, .. } => result.as_mut().err()?,
            Self::ProjectUndone { result, .. } => match result {
                Ok(UndoAnswer::Done(outcome)) => {
                    return outcome.snapshot.remote.as_mut()?.problem.as_mut();
                }
                Ok(UndoAnswer::Ask(_)) => return None,
                Err(err) => err,
            },
            _ => return None,
        };
        match err {
            ServiceError::Remote { problem, .. } => Some(problem),
            _ => None,
        }
    }
}

#[derive(Default)]
struct WorkerQueue {
    priority: VecDeque<(u64, WorkerCommand)>,
    refresh_projects: VecDeque<WorkerCommand>,
    refresh_whole: Option<WorkerCommand>,
    running: bool,
    writing: bool,
    closing: bool,
}

fn coalesce_project_refresh(existing: &mut WorkerCommand, incoming: WorkerCommand) {
    match (existing, incoming) {
        (
            WorkerCommand::RefreshProject {
                generation: existing_gen,
                today: existing_today,
                ..
            },
            WorkerCommand::RetryRefreshProject {
                generation: incoming_gen,
                today: incoming_today,
                ..
            },
        ) => {
            *existing_gen = (*existing_gen).max(incoming_gen);
            *existing_today = incoming_today;
        }
        (slot, incoming) => *slot = incoming,
    }
}

impl WorkerQueue {
    #[cfg(test)]
    fn push(&mut self, cmd: WorkerCommand) -> WorkerEnqueue {
        self.push_ordered(0, cmd)
    }

    fn push_ordered(&mut self, order: u64, cmd: WorkerCommand) -> WorkerEnqueue {
        let replaced = match &cmd {
            WorkerCommand::RefreshWorkspace { .. } | WorkerCommand::RefreshSource { .. } => {
                self.refresh_whole.replace(cmd).is_some()
            }
            WorkerCommand::RefreshProject { project_id, .. }
            | WorkerCommand::RetryRefreshProject { project_id, .. } => {
                match self
                    .refresh_projects
                    .iter_mut()
                    .find(|queued| queued.project_id() == Some(project_id.as_str()))
                {
                    Some(queued) => {
                        coalesce_project_refresh(queued, cmd);
                        true
                    }
                    None => {
                        self.refresh_projects.push_back(cmd);
                        false
                    }
                }
            }
            _ => {
                self.priority.push_back((order, cmd));
                false
            }
        };
        if replaced {
            WorkerEnqueue::Coalesced
        } else {
            WorkerEnqueue::Enqueued
        }
    }

    fn pop(&mut self) -> Option<(u64, WorkerCommand)> {
        self.priority
            .pop_front()
            .or_else(|| self.refresh_projects.pop_front().map(|cmd| (0, cmd)))
            .or_else(|| self.refresh_whole.take().map(|cmd| (0, cmd)))
    }

    fn take_all(&mut self) -> Vec<WorkerCommand> {
        std::iter::from_fn(|| self.pop())
            .map(|(_, cmd)| cmd)
            .collect()
    }

    fn take_refused(&mut self, lane: &Lane) -> Vec<WorkerCommand> {
        // A direct project's waiting refresh may ask a new address, and no source shows this error.
        let kept = match lane {
            Lane::Project(_) => std::mem::take(&mut self.refresh_projects),
            _ => VecDeque::new(),
        };
        let refused = self.take_all();
        self.refresh_projects = kept;
        refused
    }

    fn take_all_ordered(&mut self) -> Vec<(u64, WorkerCommand)> {
        std::iter::from_fn(|| self.pop()).collect()
    }

    fn waiting_writes(&self) -> usize {
        self.priority
            .iter()
            .filter(|(_, cmd)| cmd.is_write())
            .count()
    }

    fn has_writes(&self) -> bool {
        self.writing || self.waiting_writes() > 0
    }
}

#[derive(Default)]
struct Queue {
    state: Mutex<WorkerQueue>,
    changed: Condvar,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, WorkerQueue> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn next(&self) -> Option<(u64, WorkerCommand, QueueRunGuard<'_>)> {
        let mut state = self.lock();
        loop {
            if let Some((order, cmd)) = state.pop() {
                state.running = true;
                state.writing = cmd.is_write();
                return Some((order, cmd, QueueRunGuard { queue: self }));
            }
            if state.closing {
                return None;
            }
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    // Writes already asked for are still made. Everything else is dropped.
    fn close(&self) -> Vec<WorkerCommand> {
        let mut state = self.lock();
        state.closing = true;
        let (writes, dropped): (Vec<_>, Vec<_>) = state
            .take_all_ordered()
            .into_iter()
            .partition(|(_, cmd)| cmd.is_write());
        state.priority = writes.into();
        self.changed.notify_all();
        dropped.into_iter().map(|(_, cmd)| cmd).collect()
    }

    fn take_all(&self) -> Vec<WorkerCommand> {
        let waiting = self.lock().take_all();
        self.changed.notify_all();
        waiting
    }

    fn take_refused(&self, lane: &Lane) -> Vec<WorkerCommand> {
        let refused = self.lock().take_refused(lane);
        self.changed.notify_all();
        refused
    }

    fn wait_while(&self, limit: Duration, mut busy: impl FnMut(&WorkerQueue) -> bool) {
        let _ = self
            .changed
            .wait_timeout_while(self.lock(), limit, |state| busy(state))
            .map(drop);
    }
}

struct QueueRunGuard<'a> {
    queue: &'a Queue,
}

impl Drop for QueueRunGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.queue.lock();
        state.running = false;
        state.writing = false;
        self.queue.changed.notify_all();
    }
}

struct QueuedLocal {
    scope: LocalScope,
    order: u64,
    cmd: WorkerCommand,
}

struct WorkspaceBatch {
    generation: u64,
    today: jiff::civil::Date,
    ts_ms: i64,
    phase2_deadline: Option<Instant>,
    reg: Arc<Registry>,
    base_snapshot: WorkspaceSnapshot,
    pending: VecDeque<(usize, Project)>,
    locked_retry: VecDeque<(usize, Project)>,
    in_flight: usize,
    remaining: usize,
}

struct LocalPoolState {
    priority: VecDeque<QueuedLocal>,
    refreshes: VecDeque<(String, WorkerCommand)>,
    refresh_workspace: Option<(u64, jiff::civil::Date)>,
    workspace_starting: bool,
    workspace_batch: Option<WorkspaceBatch>,
    active_projects: HashSet<String>,
    lock_waiting: HashSet<String>,
    active_jobs: usize,
    active_writes: usize,
    closing: bool,
    live_threads: usize,
    spawned_threads: usize,
    max_threads: usize,
    handles: Vec<JoinHandle<()>>,
}

impl LocalPoolState {
    fn new(max_threads: usize) -> Self {
        Self {
            priority: VecDeque::new(),
            refreshes: VecDeque::new(),
            refresh_workspace: None,
            workspace_starting: false,
            workspace_batch: None,
            active_projects: HashSet::new(),
            lock_waiting: HashSet::new(),
            active_jobs: 0,
            active_writes: 0,
            closing: false,
            live_threads: 0,
            spawned_threads: 0,
            max_threads: max_threads.max(1),
            handles: Vec::new(),
        }
    }

    fn waiting_writes(&self) -> usize {
        self.priority.iter().filter(|q| q.cmd.is_write()).count()
    }

    fn has_writes(&self) -> bool {
        self.active_writes > 0 || self.waiting_writes() > 0
    }

    fn has_priority_for(&self, project_id: &str) -> bool {
        self.priority.iter().any(|q| q.scope.touches(project_id))
    }

    fn pop_runnable(&mut self) -> Option<LocalWork> {
        let mut blocked_projects: HashSet<String> = HashSet::new();
        let mut runnable_priority = None;
        for (idx, item) in self.priority.iter().enumerate() {
            match &item.scope {
                LocalScope::Projects(projects) => {
                    if projects
                        .iter()
                        .all(|p| !self.active_projects.contains(p) && !blocked_projects.contains(p))
                    {
                        runnable_priority = Some(idx);
                        break;
                    }
                    for p in projects {
                        blocked_projects.insert(p.clone());
                    }
                }
                LocalScope::Unscoped => {
                    runnable_priority = Some(idx);
                    break;
                }
            }
        }
        if let Some(idx) = runnable_priority {
            let item = self.priority.remove(idx).expect("checked index");
            let is_write = item.cmd.is_write();
            let projects = match item.scope {
                LocalScope::Unscoped => Vec::new(),
                LocalScope::Projects(projects) => {
                    for p in &projects {
                        self.active_projects.insert(p.clone());
                    }
                    projects
                }
            };
            self.active_jobs += 1;
            if is_write {
                self.active_writes += 1;
            }
            return Some(LocalWork::Command {
                projects,
                order: item.order,
                cmd: item.cmd,
                is_write,
            });
        }

        if self.closing {
            return None;
        }

        if let Some(idx) = self
            .refreshes
            .iter()
            .position(|(id, _)| !self.active_projects.contains(id) && !self.has_priority_for(id))
        {
            let (project_id, cmd) = self.refreshes.remove(idx).expect("checked index");
            self.active_projects.insert(project_id.clone());
            self.active_jobs += 1;
            return Some(LocalWork::Command {
                projects: vec![project_id],
                order: 0,
                cmd,
                is_write: false,
            });
        }

        if let Some(batch) = self.workspace_batch.as_mut() {
            let is_busy = |id: &str| {
                self.active_projects.contains(id)
                    || self.priority.iter().any(|q| q.scope.touches(id))
            };
            // Phase 1 runs one unlocked project at a time to avoid SQLite index.db contention.
            if batch.in_flight == 0
                && let Some(idx) = batch
                    .pending
                    .iter()
                    .position(|(_, proj)| !is_busy(&proj.id))
            {
                let (slot, project) = batch.pending.remove(idx).expect("checked index");
                self.active_projects.insert(project.id.clone());
                self.active_jobs += 1;
                batch.in_flight += 1;
                return Some(LocalWork::WorkspaceProject {
                    slot,
                    reg: Arc::clone(&batch.reg),
                    project,
                    today: batch.today,
                    ts_ms: batch.ts_ms,
                    probe_only: true,
                    phase2_deadline: None,
                });
            }
            // Phase 2 probes any projects that were locked during Phase 1 in parallel.
            if batch.pending.is_empty()
                && let Some(idx) = batch
                    .locked_retry
                    .iter()
                    .position(|(_, proj)| !is_busy(&proj.id))
            {
                let (slot, project) = batch.locked_retry.remove(idx).expect("checked index");
                self.active_projects.insert(project.id.clone());
                self.active_jobs += 1;
                batch.in_flight += 1;
                return Some(LocalWork::WorkspaceProject {
                    slot,
                    reg: Arc::clone(&batch.reg),
                    project,
                    today: batch.today,
                    ts_ms: batch.ts_ms,
                    probe_only: false,
                    phase2_deadline: batch.phase2_deadline,
                });
            }
        }

        if !self.workspace_starting
            && self.workspace_batch.is_none()
            && let Some((generation, today)) = self.refresh_workspace.take()
        {
            self.workspace_starting = true;
            self.active_jobs += 1;
            return Some(LocalWork::WorkspaceStart { generation, today });
        }

        None
    }

    // Skips projects blocked on an OS lock so WorkspaceLoaded does not stall behind them.
    fn drain_blocked_workspace_projects(
        &mut self,
        now: Instant,
        workspace_lock_wait: Duration,
    ) -> (Option<(u64, WorkspaceSnapshot)>, bool) {
        let Some(batch) = self.workspace_batch.as_mut() else {
            return (None, false);
        };
        let phase2_expired = batch.phase2_deadline.is_some_and(|d| now >= d);
        let mark_locked_out = |slot: usize, project: Project, batch: &mut WorkspaceBatch| {
            batch.base_snapshot.projects[slot] = lock_busy_snapshot(
                &project,
                format!(
                    "failed to lock project: project `{}` is still locked; retry when the other Cadet command finishes",
                    project.id
                ),
            );
            batch.remaining = batch.remaining.saturating_sub(1);
        };
        let (blocked_pending, kept_pending): (VecDeque<_>, VecDeque<_>) = batch
            .pending
            .drain(..)
            .partition(|(_, project)| self.lock_waiting.contains(&project.id));
        batch.pending = kept_pending;
        for (slot, project) in blocked_pending {
            mark_locked_out(slot, project, batch);
        }
        let (blocked_retry, kept_retry): (VecDeque<_>, VecDeque<_>) = batch
            .locked_retry
            .drain(..)
            .partition(|(_, project)| phase2_expired || self.lock_waiting.contains(&project.id));
        batch.locked_retry = kept_retry;
        for (slot, project) in blocked_retry {
            mark_locked_out(slot, project, batch);
        }
        let started_phase2 = if batch.remaining > 0
            && batch.pending.is_empty()
            && batch.in_flight == 0
            && !batch.locked_retry.is_empty()
            && batch.phase2_deadline.is_none()
        {
            batch.phase2_deadline = Some(now + workspace_lock_wait);
            true
        } else {
            false
        };
        if batch.remaining == 0 {
            let done = self.workspace_batch.take().expect("batch present");
            (Some((done.generation, done.base_snapshot)), false)
        } else {
            (None, started_phase2)
        }
    }

    fn next_batch_deadline(&self, now: Instant) -> Option<Instant> {
        let batch = self.workspace_batch.as_ref()?;
        batch
            .phase2_deadline
            .filter(|&deadline| deadline > now && !batch.locked_retry.is_empty())
    }

    fn desired_extra_threads(&self) -> usize {
        if self.closing || self.live_threads >= self.max_threads {
            return 0;
        }
        let idle = self.live_threads.saturating_sub(self.active_jobs);
        let mut runnable_slots = 0usize;
        let mut seen_projects: HashSet<&str> = HashSet::new();
        for item in &self.priority {
            match &item.scope {
                LocalScope::Unscoped => {
                    runnable_slots += 1;
                }
                LocalScope::Projects(projects) => {
                    let can_start = projects.iter().all(|p| {
                        !self.active_projects.contains(p) && !seen_projects.contains(p.as_str())
                    });
                    if can_start {
                        runnable_slots += 1;
                    }
                    for p in projects {
                        seen_projects.insert(p.as_str());
                    }
                }
            }
        }
        for (id, _) in &self.refreshes {
            if !self.active_projects.contains(id) && seen_projects.insert(id.as_str()) {
                runnable_slots += 1;
            }
        }
        if let Some(batch) = self.workspace_batch.as_ref() {
            if !batch.pending.is_empty() {
                if batch.in_flight == 0 {
                    runnable_slots += 1;
                }
            } else {
                runnable_slots += batch.locked_retry.len();
            }
        } else if !self.workspace_starting && self.refresh_workspace.is_some() {
            runnable_slots += 1;
        }
        let needed = runnable_slots.saturating_sub(idle);
        needed.min(self.max_threads - self.live_threads)
    }
}

enum LocalWork {
    Command {
        projects: Vec<String>,
        order: u64,
        cmd: WorkerCommand,
        is_write: bool,
    },
    WorkspaceStart {
        generation: u64,
        today: jiff::civil::Date,
    },
    WorkspaceProject {
        slot: usize,
        reg: Arc<Registry>,
        project: Project,
        today: jiff::civil::Date,
        ts_ms: i64,
        probe_only: bool,
        phase2_deadline: Option<Instant>,
    },
}

struct LocalPool {
    state: Mutex<LocalPoolState>,
    changed: Condvar,
    workspace_lock_wait: Duration,
}

impl LocalPool {
    fn new(max_threads: usize, workspace_lock_wait: Duration) -> Self {
        Self {
            state: Mutex::new(LocalPoolState::new(max_threads)),
            changed: Condvar::new(),
            workspace_lock_wait,
        }
    }

    fn lock(&self) -> MutexGuard<'_, LocalPoolState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn mark_lock_waiting(&self, project_id: &str) {
        let mut state = self.lock();
        state.lock_waiting.insert(project_id.to_string());
        self.changed.notify_all();
    }

    fn finish_job(&self, projects: &[String], is_write: bool, workspace_start: bool) {
        let mut state = self.lock();
        for p in projects {
            state.active_projects.remove(p);
            state.lock_waiting.remove(p);
        }
        if workspace_start {
            state.workspace_starting = false;
        }
        state.active_jobs = state.active_jobs.saturating_sub(1);
        if is_write {
            state.active_writes = state.active_writes.saturating_sub(1);
        }
        self.changed.notify_all();
    }

    fn close(&self) {
        let mut state = self.lock();
        state.closing = true;
        state.priority.retain(|q| q.cmd.is_write());
        state.refreshes.clear();
        state.refresh_workspace = None;
        state.workspace_batch = None;
        self.changed.notify_all();
    }

    fn abandon(&self) {
        let mut state = self.lock();
        state.closing = true;
        state.priority.clear();
        state.refreshes.clear();
        state.refresh_workspace = None;
        state.workspace_batch = None;
        self.changed.notify_all();
    }

    fn wait_while(&self, limit: Duration, mut busy: impl FnMut(&LocalPoolState) -> bool) {
        let _ = self
            .changed
            .wait_timeout_while(self.lock(), limit, |state| busy(state))
            .map(drop);
    }
}

struct ActiveJobGuard<'a> {
    pool: &'a LocalPool,
    projects: Vec<String>,
    is_write: bool,
    workspace_start: bool,
}

impl Drop for ActiveJobGuard<'_> {
    fn drop(&mut self) {
        self.pool
            .finish_job(&self.projects, self.is_write, self.workspace_start);
    }
}

struct ThreadLifeGuard {
    pool: Arc<LocalPool>,
}

impl Drop for ThreadLifeGuard {
    fn drop(&mut self) {
        let mut state = self.pool.lock();
        state.live_threads = state.live_threads.saturating_sub(1);
        self.pool.changed.notify_all();
    }
}

struct Shared {
    service: CadetService,
    events: async_channel::Sender<WorkerEvent>,
    routes: Mutex<HashMap<String, Lane>>,
    lanes: Mutex<HashMap<Lane, Arc<Queue>>>,
}

impl Shared {
    fn send(&self, event: WorkerEvent) {
        let _ = self.events.send_blocking(event);
    }

    fn route(&self, cmd: &WorkerCommand) -> Lane {
        match cmd {
            WorkerCommand::RefreshWorkspace { .. }
            | WorkerCommand::ReadQueuedProject { .. }
            | WorkerCommand::StoreTaskChange(_)
            | WorkerCommand::RefreshCachedEligibility { .. }
            | WorkerCommand::LoadDetail { cached: true, .. } => Lane::Local,
            WorkerCommand::SaveSource { .. } | WorkerCommand::RemoveSource(_) => Lane::Settings,
            WorkerCommand::RefreshSource { name, .. } => Lane::Listing(name.clone()),
            cmd => cmd
                .project_id()
                .and_then(|id| {
                    let routes = self.routes.lock().unwrap_or_else(|e| e.into_inner());
                    routes.get(id).cloned()
                })
                .unwrap_or(Lane::Local),
        }
    }

    fn is_remote_project(&self, project_id: &str) -> bool {
        let routes = self.routes.lock().unwrap_or_else(|e| e.into_inner());
        routes.contains_key(project_id)
    }

    fn lanes(&self) -> MutexGuard<'_, HashMap<Lane, Arc<Queue>>> {
        self.lanes.lock().unwrap_or_else(|e| e.into_inner())
    }

    // Before the window hears of these projects, so it cannot ask for one that has no route.
    fn close_removed(&self, queue: &Queue) {
        let removed = RemoteProblem::new(ProblemKind::Config, "it was removed");
        self.refuse(queue.close(), &removed);
    }

    fn refuse(&self, cmds: Vec<WorkerCommand>, problem: &RemoteProblem) {
        for event in cmds.into_iter().filter_map(|cmd| cmd.refused(problem)) {
            self.send(event);
        }
    }

    fn set_routes(&self, snapshot: &WorkspaceSnapshot) {
        if snapshot.registry_error.is_some() {
            return;
        }
        let routes: HashMap<String, Lane> = snapshot
            .projects
            .iter()
            .filter(|project| project.remote.is_some())
            .map(|project| lane_of(&project.project))
            .collect();
        let used: HashSet<Lane> = snapshot
            .sources
            .iter()
            .flat_map(|source| lanes_of_source(&source.name))
            .chain(routes.values().cloned())
            .collect();
        {
            let mut current = self.routes.lock().unwrap_or_else(|e| e.into_inner());
            // The snapshot may be older than the last listing of a source.
            current.retain(|_, lane| matches!(lane, Lane::Source(_)) && used.contains(lane));
            current.extend(routes);
        }
        self.lanes().retain(|lane, queue| {
            let keep = matches!(lane, Lane::Settings) || used.contains(lane);
            if !keep {
                self.close_removed(queue);
            }
            keep
        });
    }

    fn add_routes(&self, projects: &[ProjectSnapshot]) {
        self.routes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(projects.iter().map(|project| lane_of(&project.project)));
    }

    fn execute_guarded(
        &self,
        order: u64,
        cmd: WorkerCommand,
        on_lock_wait: &dyn Fn(&str),
    ) -> (WorkerEvent, bool) {
        let is_write = cmd.is_write();
        let reply = CommandReply::from_command(&cmd);
        reset_write_started();
        set_write_order(order);
        let result = catch_unwind(AssertUnwindSafe(|| {
            execute_command_with_wait(
                &self.service,
                cmd,
                &|name, message| {
                    self.send(WorkerEvent::SourceWarning {
                        name: name.to_string(),
                        message: message.to_string(),
                    });
                },
                on_lock_wait,
            )
        }));
        clear_write_order();
        let write_started = take_write_started();
        match result {
            Ok(event) => (event, false),
            Err(payload) => {
                let detail = panic_message(payload);
                let may_be_saved = is_write && write_started;
                let event = reply.into_crash(
                    detail,
                    is_write,
                    may_be_saved,
                    self.service.cadet_home().to_path_buf(),
                );
                (event, true)
            }
        }
    }

    fn run_local_pool(self: &Arc<Self>, pool: &Arc<LocalPool>) {
        let _life = ThreadLifeGuard {
            pool: Arc::clone(pool),
        };
        loop {
            let work = {
                let mut state = pool.lock();
                loop {
                    let now = Instant::now();
                    let (drained, started_phase2) =
                        state.drain_blocked_workspace_projects(now, pool.workspace_lock_wait);
                    if started_phase2 {
                        let extra = state.desired_extra_threads();
                        spawn_local_workers_locked(self, pool, &mut state, extra);
                        pool.changed.notify_all();
                    }
                    if let Some((generation, snapshot)) = drained {
                        drop(state);
                        self.set_routes(&snapshot);
                        self.send(WorkerEvent::WorkspaceLoaded {
                            generation,
                            snapshot,
                        });
                        state = pool.lock();
                        continue;
                    }
                    if let Some(work) = state.pop_runnable() {
                        break Some(work);
                    }
                    if state.closing && state.priority.is_empty() {
                        break None;
                    }
                    if let Some(deadline) = state.next_batch_deadline(now) {
                        let wait = deadline.saturating_duration_since(now);
                        let (next, _) = pool
                            .changed
                            .wait_timeout(state, wait)
                            .unwrap_or_else(|e| e.into_inner());
                        state = next;
                    } else {
                        state = pool.changed.wait(state).unwrap_or_else(|e| e.into_inner());
                    }
                }
            };
            let Some(work) = work else {
                break;
            };
            match work {
                LocalWork::Command {
                    projects,
                    order,
                    cmd,
                    is_write,
                } => {
                    let _guard = ActiveJobGuard {
                        pool,
                        projects,
                        is_write,
                        workspace_start: false,
                    };
                    let (event, _) = self.execute_guarded(order, cmd, &|id| {
                        pool.mark_lock_waiting(id);
                    });
                    self.send(event);
                }
                LocalWork::WorkspaceStart { generation, today } => {
                    let mut guard = ActiveJobGuard {
                        pool,
                        projects: Vec::new(),
                        is_write: false,
                        workspace_start: true,
                    };
                    let meta =
                        catch_unwind(AssertUnwindSafe(|| self.service.load_workspace_meta(today)));
                    match meta {
                        Err(payload) => {
                            let detail = panic_message(payload);
                            self.send(CommandReply::Workspace { generation }.into_crash(
                                detail,
                                false,
                                false,
                                self.service.cadet_home().to_path_buf(),
                            ));
                        }
                        Ok(meta) => {
                            let reg = if meta.base_snapshot.registry_error.is_some()
                                || meta.local_slots.is_empty()
                            {
                                None
                            } else {
                                meta.reg
                            };
                            if let Some(reg) = reg {
                                let reg = Arc::new(reg);
                                let remaining = meta.local_slots.len();
                                let batch = WorkspaceBatch {
                                    generation,
                                    today,
                                    ts_ms: now_ms(),
                                    phase2_deadline: None,
                                    reg,
                                    base_snapshot: meta.base_snapshot,
                                    pending: meta.local_slots.into(),
                                    locked_retry: VecDeque::new(),
                                    in_flight: 0,
                                    remaining,
                                };
                                {
                                    let mut state = pool.lock();
                                    state.workspace_starting = false;
                                    guard.workspace_start = false;
                                    if !state.closing {
                                        state.workspace_batch = Some(batch);
                                        let extra = state.desired_extra_threads();
                                        spawn_local_workers_locked(self, pool, &mut state, extra);
                                        pool.changed.notify_all();
                                    }
                                }
                            } else {
                                self.set_routes(&meta.base_snapshot);
                                self.send(WorkerEvent::WorkspaceLoaded {
                                    generation,
                                    snapshot: meta.base_snapshot,
                                });
                            }
                        }
                    }
                    drop(guard);
                }
                LocalWork::WorkspaceProject {
                    slot,
                    reg,
                    project,
                    today,
                    ts_ms,
                    probe_only,
                    phase2_deadline,
                } => {
                    let _guard = ActiveJobGuard {
                        pool,
                        projects: vec![project.id.clone()],
                        is_write: false,
                        workspace_start: false,
                    };
                    let lock_wait = if probe_only {
                        Duration::ZERO
                    } else {
                        phase2_deadline
                            .map(|d| d.saturating_duration_since(Instant::now()))
                            .unwrap_or(pool.workspace_lock_wait)
                    };
                    let snapshot = catch_unwind(AssertUnwindSafe(|| {
                        self.service.load_local_project_with_limit(
                            &reg,
                            &project,
                            today,
                            ts_ms,
                            Some(lock_wait),
                            |_| {
                                if !probe_only {
                                    pool.mark_lock_waiting(&project.id);
                                }
                            },
                        )
                    }))
                    .unwrap_or_else(|payload| {
                        error_snapshot(
                            &project,
                            None,
                            format!("Internal error: {}", panic_message(payload)),
                        )
                    });
                    let finished = {
                        let mut state = pool.lock();
                        if let Some(batch) = state.workspace_batch.as_mut() {
                            batch.in_flight = batch.in_flight.saturating_sub(1);
                            if probe_only && snapshot.lock_busy {
                                batch.locked_retry.push_back((slot, project));
                            } else {
                                if slot < batch.base_snapshot.projects.len() {
                                    batch.base_snapshot.projects[slot] = snapshot;
                                }
                                batch.remaining = batch.remaining.saturating_sub(1);
                            }
                            if batch.remaining == 0 {
                                let done = state.workspace_batch.take().expect("batch present");
                                pool.changed.notify_all();
                                Some((done.generation, done.base_snapshot))
                            } else {
                                if batch.pending.is_empty()
                                    && !batch.locked_retry.is_empty()
                                    && batch.phase2_deadline.is_none()
                                {
                                    batch.phase2_deadline =
                                        Some(Instant::now() + pool.workspace_lock_wait);
                                }
                                let extra = state.desired_extra_threads();
                                spawn_local_workers_locked(self, pool, &mut state, extra);
                                pool.changed.notify_all();
                                None
                            }
                        } else {
                            None
                        }
                    };
                    if let Some((generation, snapshot)) = finished {
                        self.set_routes(&snapshot);
                        self.send(WorkerEvent::WorkspaceLoaded {
                            generation,
                            snapshot,
                        });
                    }
                }
            }
        }
    }

    fn run_settings(&self, queue: &Queue) {
        while let Some((order, cmd, _guard)) = queue.next() {
            if let WorkerCommand::RemoveSource(name) = &cmd {
                self.finish_lanes(&lanes_of_source(name));
            }
            let (event, _) = self.execute_guarded(order, cmd, &|_| {});
            self.send(event);
        }
    }

    // A request on its way holds the lock of its project, which removing the source needs.
    fn finish_lanes(&self, lanes: &[Lane]) {
        let deadline = Instant::now() + REMOVAL_WAIT;
        let queues: Vec<_> = {
            let mut open = self.lanes();
            lanes.iter().filter_map(|lane| open.remove(lane)).collect()
        };
        for queue in &queues {
            self.close_removed(queue);
        }
        for queue in &queues {
            let left = deadline.saturating_duration_since(Instant::now());
            queue.wait_while(left, |state| state.running || state.has_writes());
        }
    }

    fn run_remote(&self, lane: &Lane, queue: &Queue) {
        while let Some((order, cmd, _guard)) = queue.next() {
            let (mut event, crashed) = self.execute_guarded(order, cmd, &|_| {});
            let failed = if crashed {
                None
            } else {
                match &mut event {
                    WorkerEvent::SourceRefreshed { result, .. } => match result {
                        Ok(load) => {
                            self.add_routes(&load.projects);
                            None
                        }
                        Err(problem) => Some(problem.clone()),
                    },
                    event => match event.problem_mut() {
                        Some(problem) if problem.concerns_source() => self.explain(lane, problem),
                        _ => None,
                    },
                }
            };
            self.send(event);
            if let Some(problem) = failed {
                self.refuse(queue.take_refused(lane), &problem);
                if let Lane::Listing(name) = lane {
                    let source = self.lanes().get(&Lane::Source(name.clone())).cloned();
                    if let Some(source) = source {
                        self.refuse(source.take_all(), &problem);
                    }
                }
            }
        }
    }

    // One project that got no answer does not say whether its source is gone, so ask that.
    fn explain(&self, lane: &Lane, problem: &mut RemoteProblem) -> Option<RemoteProblem> {
        let Lane::Source(name) = lane else {
            return Some(problem.clone());
        };
        let today = crate::service::today_local();
        let Ok(result) = catch_unwind(AssertUnwindSafe(|| {
            self.service.refresh_source(name, today, &|_| {})
        })) else {
            return None;
        };
        let failed = match &result {
            Ok(_) => {
                if problem.kind == ProblemKind::Unreachable {
                    problem.kind = ProblemKind::ProjectUnavailable;
                }
                None
            }
            Err(source_problem) => {
                *problem = source_problem.clone();
                Some(source_problem.clone())
            }
        };
        if failed.is_some() {
            self.send(WorkerEvent::SourceRefreshed {
                name: name.clone(),
                requested: false,
                result,
            });
        }
        failed
    }
}

fn spawn_local_workers_locked(
    shared: &Arc<Shared>,
    pool: &Arc<LocalPool>,
    state: &mut LocalPoolState,
    count: usize,
) -> usize {
    let mut spawned = 0;
    for _ in 0..count {
        let index = state.spawned_threads + 1;
        let name = format!("cadet-local-{index}");
        let shared = Arc::clone(shared);
        let pool_ref = Arc::clone(pool);
        match spawn(&name, move || shared.run_local_pool(&pool_ref)) {
            Ok(handle) => {
                state.spawned_threads += 1;
                state.live_threads += 1;
                state.handles.push(handle);
                spawned += 1;
            }
            Err(_) => break,
        }
    }
    spawned
}

fn lanes_of_source(name: &str) -> [Lane; 2] {
    [Lane::Listing(name.into()), Lane::Source(name.into())]
}

fn lane_of(project: &Project) -> (String, Lane) {
    let lane = match &project.source {
        Some(source) => Lane::Source(source.clone()),
        None => Lane::Project(project.id.clone()),
    };
    (project.id.clone(), lane)
}

pub struct CadetWorker {
    shared: Arc<Shared>,
    local: Arc<LocalPool>,
    next_order: AtomicU64,
    events_rx: async_channel::Receiver<WorkerEvent>,
    abandoned: bool,
    finished: bool,
    waits: ClosingWaits,
}

fn spawn(
    name: &str,
    run: impl FnOnce() + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name(name.into()).spawn(run)
}

impl CadetWorker {
    pub fn new(cadet_home: PathBuf) -> Self {
        Self::build(
            CadetService::new(cadet_home),
            MAX_LOCAL_WORKERS,
            WORKSPACE_LOCK_WAIT,
        )
    }

    pub fn with_adapters(cadet_home: PathBuf, adapters: cadet_sources::AdapterRegistry) -> Self {
        Self::build(
            CadetService::with_adapters(cadet_home, adapters),
            MAX_LOCAL_WORKERS,
            WORKSPACE_LOCK_WAIT,
        )
    }

    pub fn adapters(&self) -> cadet_sources::AdapterRegistry {
        self.shared.service.adapters().clone()
    }

    pub fn with_lock_wait_limit(cadet_home: PathBuf, limit: Duration) -> Self {
        Self::build(
            CadetService::new(cadet_home).with_lock_wait_limit(limit),
            MAX_LOCAL_WORKERS,
            WORKSPACE_LOCK_WAIT.min(limit),
        )
    }

    fn build(service: CadetService, max_threads: usize, workspace_lock_wait: Duration) -> Self {
        let (events, events_rx) = async_channel::unbounded();
        let shared = Arc::new(Shared {
            service,
            events,
            routes: Mutex::default(),
            lanes: Mutex::default(),
        });
        let local = Arc::new(LocalPool::new(max_threads, workspace_lock_wait));
        {
            let mut state = local.lock();
            let spawned = spawn_local_workers_locked(&shared, &local, &mut state, 1);
            assert!(spawned == 1, "failed to spawn initial cadet-local thread");
        }
        Self {
            shared,
            local,
            next_order: AtomicU64::new(1),
            events_rx,
            abandoned: false,
            finished: false,
            waits: CLOSING_WAITS,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_crash_plan(&self, plan: Option<CrashPlan>) {
        self.shared.service.set_crash_plan(plan);
    }

    #[cfg(test)]
    pub(crate) fn spawned_local_threads(&self) -> usize {
        self.local.lock().spawned_threads
    }

    pub fn last_changed_project(&self) -> Option<String> {
        self.shared.service.last_changed_project()
    }

    pub fn events(&self) -> async_channel::Receiver<WorkerEvent> {
        self.events_rx.clone()
    }

    pub fn send(&self, cmd: WorkerCommand) -> bool {
        self.send_command(cmd) != WorkerEnqueue::Shutdown
    }

    pub fn send_command(&self, cmd: WorkerCommand) -> WorkerEnqueue {
        let order = self.next_order.fetch_add(1, Ordering::Relaxed);
        let lane = self.shared.route(&cmd);
        match lane {
            Lane::Local => self.send_local(order, cmd),
            lane => {
                let queue = self.lane(lane);
                let mut state = queue.lock();
                if state.closing {
                    return WorkerEnqueue::Shutdown;
                }
                let status = state.push_ordered(order, cmd);
                queue.changed.notify_all();
                status
            }
        }
    }

    fn send_local(&self, order: u64, cmd: WorkerCommand) -> WorkerEnqueue {
        let scope = cmd.local_scope(|id| self.shared.is_remote_project(id));
        let mut state = self.local.lock();
        if state.closing {
            return WorkerEnqueue::Shutdown;
        }
        if state.live_threads == 0
            && spawn_local_workers_locked(&self.shared, &self.local, &mut state, 1) == 0
        {
            return WorkerEnqueue::Shutdown;
        }
        let status = match cmd {
            WorkerCommand::RefreshWorkspace { generation, today } => {
                let replaced = state
                    .refresh_workspace
                    .replace((generation, today))
                    .is_some();
                if replaced {
                    WorkerEnqueue::Coalesced
                } else {
                    WorkerEnqueue::Enqueued
                }
            }
            WorkerCommand::RefreshProject { ref project_id, .. }
            | WorkerCommand::RetryRefreshProject { ref project_id, .. }
            | WorkerCommand::ReadQueuedProject { ref project_id, .. } => {
                let project_id = project_id.clone();
                let cache_only = matches!(cmd, WorkerCommand::ReadQueuedProject { .. });
                if let Some((_, queued)) = state.refreshes.iter_mut().find(|(id, queued)| {
                    *id == project_id
                        && cache_only == matches!(queued, WorkerCommand::ReadQueuedProject { .. })
                }) {
                    coalesce_project_refresh(queued, cmd);
                    WorkerEnqueue::Coalesced
                } else {
                    state.refreshes.push_back((project_id, cmd));
                    WorkerEnqueue::Enqueued
                }
            }
            cmd => {
                state.priority.push_back(QueuedLocal { scope, order, cmd });
                WorkerEnqueue::Enqueued
            }
        };
        let extra = state.desired_extra_threads();
        if extra > 0 {
            spawn_local_workers_locked(&self.shared, &self.local, &mut state, extra);
        }
        self.local.changed.notify_all();
        status
    }

    fn lane(&self, lane: Lane) -> Arc<Queue> {
        let mut lanes = self.shared.lanes();
        if let Some(queue) = lanes.get(&lane) {
            return Arc::clone(queue);
        }
        let queue = Arc::new(Queue::default());
        spawn("cadet-source", {
            let (shared, queue, lane) =
                (Arc::clone(&self.shared), Arc::clone(&queue), lane.clone());
            move || match lane {
                Lane::Settings => shared.run_settings(&queue),
                lane => shared.run_remote(&lane, &queue),
            }
        })
        .expect("failed to spawn cadet-source thread");
        lanes.insert(lane, Arc::clone(&queue));
        queue
    }

    fn remote_queues(&self) -> Vec<Arc<Queue>> {
        self.shared.lanes().values().cloned().collect()
    }

    // Changes that no thread has started on. Any other unanswered one may already be saved.
    pub fn waiting_writes(&self) -> usize {
        let remote: usize = self
            .remote_queues()
            .iter()
            .map(|q| q.lock().waiting_writes())
            .sum();
        let local = self.local.lock().waiting_writes();
        remote + local
    }

    // Drops the changes that are still waiting, and lets the worker end without the rest.
    pub fn abandon_writes(&mut self) {
        self.abandoned = true;
        self.local.abandon();
        for queue in self.remote_queues() {
            queue.close();
            queue.take_all();
        }
    }

    // Changes on their way get a moment to arrive. Nothing here waits without a limit.
    pub fn finish(&mut self) {
        if std::mem::replace(&mut self.finished, true) {
            return;
        }
        self.local.close();
        for queue in self.remote_queues() {
            queue.close();
        }
        let (remote_wait, local_wait) = if self.abandoned {
            (Duration::ZERO, Duration::ZERO)
        } else {
            (self.waits.source, self.waits.local)
        };
        let deadline = Instant::now() + remote_wait;
        for queue in self.remote_queues() {
            let left = deadline.saturating_duration_since(Instant::now());
            queue.wait_while(left, WorkerQueue::has_writes);
        }
        self.local
            .wait_while(local_wait, LocalPoolState::has_writes);
        self.local
            .wait_while(self.waits.source, |state| state.live_threads > 0);
        let handles = {
            let mut state = self.local.lock();
            if state.live_threads == 0 {
                std::mem::take(&mut state.handles)
            } else {
                Vec::new()
            }
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl Drop for CadetWorker {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::SourceSnapshot;
    use crate::service::{CrashMoment, CreateDraft};
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn today() -> jiff::civil::Date {
        jiff::civil::date(2026, 8, 10)
    }

    fn make_md_project(home: &Path, id: &str, prefix: &str, dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("project.toml"),
            format!(
                "[project]\nid = \"{id}\"\nname = \"Project {id}\"\nprefix = \"{prefix}\"\n\n[tasks]\nmatch = \"frontmatter\"\n\n[workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
            ),
        )
        .unwrap();
        let mut reg = Registry::load_from(home.to_path_buf()).unwrap();
        reg.upsert_project(Project {
            id: id.into(),
            path: Some(dir.to_path_buf()),
            place: None,
            backend: cadet_registry::BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.save().unwrap();
    }

    fn recv_event(
        rx: &async_channel::Receiver<WorkerEvent>,
        limit: Duration,
    ) -> Option<WorkerEvent> {
        let deadline = Instant::now() + limit;
        loop {
            match rx.try_recv() {
                Ok(ev) => return Some(ev),
                Err(async_channel::TryRecvError::Closed) => return None,
                Err(async_channel::TryRecvError::Empty) => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    #[test]
    fn closing_waits_for_local_changes_in_two_projects() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        make_md_project(&home, "aa", "AA", &dir.path().join("aa"));
        make_md_project(&home, "bb", "BB", &dir.path().join("bb"));

        let reg = Registry::load_from(home.clone()).unwrap();
        let lock_aa = reg.lock_tasks(reg.find("aa").unwrap(), |_| {}).unwrap();
        let lock_bb = reg.lock_tasks(reg.find("bb").unwrap(), |_| {}).unwrap();

        let mut worker = CadetWorker::new(home.clone());
        let events = worker.events();
        worker.waits = ClosingWaits {
            source: Duration::ZERO,
            local: Duration::from_secs(10),
        };
        assert!(worker.send(WorkerCommand::CreateTask {
            project_id: "aa".into(),
            draft: CreateDraft {
                title: "Saved in AA on quit".into(),
                ..Default::default()
            },
            today: today(),
            generation: 1,
        }));
        assert!(worker.send(WorkerCommand::CreateTask {
            project_id: "bb".into(),
            draft: CreateDraft {
                title: "Saved in BB on quit".into(),
                ..Default::default()
            },
            today: today(),
            generation: 1,
        }));

        let local = Arc::clone(&worker.local);
        let locks_released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let released_flag = Arc::clone(&locks_released);
        let releaser = std::thread::spawn(move || {
            local.wait_while(Duration::from_secs(10), |state| !state.closing);
            std::thread::sleep(Duration::from_millis(150));
            drop(lock_aa);
            drop(lock_bb);
            released_flag.store(true, Ordering::SeqCst);
        });

        worker.finish();
        assert!(
            locks_released.load(Ordering::SeqCst),
            "finish() must wait until locked writes complete"
        );
        assert!(!worker.local.lock().has_writes());
        releaser.join().unwrap();

        let emitted: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        let svc = CadetService::new(home);
        let aa_tasks = svc.load_project("aa", today()).unwrap().tasks;
        let bb_tasks = svc.load_project("bb", today()).unwrap().tasks;
        assert_eq!(aa_tasks.len(), 1, "events: {emitted:?}");
        assert_eq!(aa_tasks[0].summary.title, "Saved in AA on quit");
        assert_eq!(bb_tasks.len(), 1, "events: {emitted:?}");
        assert_eq!(bb_tasks[0].summary.title, "Saved in BB on quit");
    }

    #[test]
    fn an_older_workspace_keeps_the_route_of_a_project_listed_since() {
        let dir = tempfile::tempdir().unwrap();
        let worker = CadetWorker::new(dir.path().into());
        let source = |name: &str| SourceSnapshot {
            name: name.into(),
            config: Err(String::new()),
            provider_label: None,
            account_id: None,
            completeness: cadet_sources::ListingCompleteness::Complete,
            capabilities: cadet_core::SourceCapabilities::read_only(),
            synced_ms: None,
            server_version: None,
            hidden: vec![],
            warnings: vec![],
        };
        let project = ProjectSnapshot {
            project: Project {
                id: "studio/new".into(),
                path: None,
                place: None,
                backend: cadet_registry::BackendKind::Remote,
                url: None,
                remote_project: Some("new".into()),
                token_env: None,
                source: Some("studio".into()),
                dirs: vec![],
            },
            config: None,
            tasks: vec![],
            warnings: vec![],
            error: None,
            lock_busy: false,
            pending_adoption: 0,
            earliest_pending_since_ms: None,
            can_undo: false,
            reconciled_clean: true,
            known_paths: HashSet::new(),
            db_stamp: None,
            md_stamp: None,
            remote: None,
        };
        let route = || {
            worker.shared.route(&WorkerCommand::RefreshProject {
                project_id: "studio/new".into(),
                generation: 1,
                today: today(),
            })
        };
        let workspace = |sources| WorkspaceSnapshot {
            sources,
            ..Default::default()
        };

        worker.shared.add_routes(&[project]);
        worker.shared.set_routes(&workspace(vec![source("studio")]));
        assert!(matches!(route(), Lane::Source(name) if name == "studio"));

        worker.shared.set_routes(&workspace(vec![source("other")]));
        assert!(matches!(route(), Lane::Local));
    }

    #[test]
    fn queue_puts_changes_first_and_coalesces_refreshes() {
        let mut queue = WorkerQueue::default();
        queue.push(WorkerCommand::RefreshWorkspace {
            generation: 1,
            today: today(),
        });
        queue.push(WorkerCommand::RefreshProject {
            project_id: "md".into(),
            generation: 1,
            today: today(),
        });
        queue.push(WorkerCommand::RefreshProject {
            project_id: "md".into(),
            generation: 2,
            today: today(),
        });
        queue.push(WorkerCommand::RefreshWorkspace {
            generation: 3,
            today: today(),
        });
        queue.push(WorkerCommand::CreateTask {
            project_id: "md".into(),
            draft: CreateDraft {
                title: "First".into(),
                ..Default::default()
            },
            today: today(),
            generation: 4,
        });

        assert!(matches!(
            queue.pop(),
            Some((_, WorkerCommand::CreateTask { generation: 4, .. }))
        ));
        assert!(matches!(
            queue.pop(),
            Some((_, WorkerCommand::RefreshProject { generation: 2, .. }))
        ));
        assert!(matches!(
            queue.pop(),
            Some((_, WorkerCommand::RefreshWorkspace { generation: 3, .. }))
        ));
        assert!(queue.pop().is_none());
    }

    fn queue_behind_a_failed_read() -> WorkerQueue {
        let mut queue = WorkerQueue::default();
        for generation in [1, 2] {
            queue.push(WorkerCommand::RefreshProject {
                project_id: "work".into(),
                generation,
                today: today(),
            });
        }
        queue.push(WorkerCommand::CreateTask {
            project_id: "work".into(),
            draft: CreateDraft::default(),
            today: today(),
            generation: 3,
        });
        queue
    }

    #[test]
    fn a_failed_direct_read_keeps_the_latest_waiting_refresh() {
        let mut queue = queue_behind_a_failed_read();
        queue.take_refused(&Lane::Project("work".into()));
        assert!(matches!(
            queue.take_all()[..],
            [WorkerCommand::RefreshProject { generation: 2, .. }]
        ));
    }

    #[test]
    fn a_failed_direct_read_refuses_a_waiting_write() {
        let refused = queue_behind_a_failed_read().take_refused(&Lane::Project("work".into()));
        assert!(matches!(
            refused[..],
            [WorkerCommand::CreateTask { generation: 3, .. }]
        ));
    }

    #[test]
    fn a_failed_source_read_refuses_every_waiting_command() {
        let refused = queue_behind_a_failed_read().take_refused(&Lane::Source("studio".into()));
        assert!(matches!(
            refused[..],
            [
                WorkerCommand::CreateTask { generation: 3, .. },
                WorkerCommand::RefreshProject { generation: 2, .. }
            ]
        ));
    }

    #[test]
    fn worker_drop_skips_queued_background_refreshes() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        make_md_project(&home, "held", "HLD", &dir.path().join("held"));
        make_md_project(&home, "queued", "QUD", &dir.path().join("queued"));

        let reg = Registry::load_from(home.clone()).unwrap();
        let lock = reg.lock_tasks(reg.find("held").unwrap(), |_| {}).unwrap();

        let worker = CadetWorker::build(CadetService::new(home.clone()), 1, WORKSPACE_LOCK_WAIT);
        let events = worker.events();
        assert!(worker.send(WorkerCommand::RefreshProject {
            project_id: "held".into(),
            generation: 1,
            today: today(),
        }));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !worker.local.lock().lock_waiting.contains("held") {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(worker.send(WorkerCommand::RefreshProject {
            project_id: "queued".into(),
            generation: 1,
            today: today(),
        }));

        let local = Arc::clone(&worker.local);
        let releaser = std::thread::spawn(move || {
            local.wait_while(Duration::from_secs(5), |state| !state.closing);
            drop(lock);
        });
        drop(worker);
        releaser.join().unwrap();

        let refreshed: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                WorkerEvent::ProjectLoaded { project_id, .. } => Some(project_id),
                _ => None,
            })
            .collect();
        assert_eq!(refreshed, ["held"]);
    }

    #[test]
    fn panic_at_three_moments_never_writes_twice_reloads_and_keeps_running() {
        for (moment, expected_disk_count, expected_writes, expected_may_be_saved) in [
            (CrashMoment::Before, 0usize, 0usize, false),
            (CrashMoment::During, 1usize, 1usize, true),
            (CrashMoment::After, 1usize, 1usize, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            make_md_project(&home, "aa", "AA", &dir.path().join("aa"));

            let worker = CadetWorker::new(home.clone());
            let events = worker.events();
            let write_count = Arc::new(AtomicUsize::new(0));
            worker.set_crash_plan(Some(CrashPlan {
                moment,
                project_id: Some("aa".into()),
                message: format!("forced panic at {moment:?}"),
                fired: false,
                write_count: Arc::clone(&write_count),
            }));

            assert_eq!(
                worker.send_command(WorkerCommand::CreateTask {
                    project_id: "aa".into(),
                    draft: CreateDraft {
                        title: "Risky task".into(),
                        ..Default::default()
                    },
                    today: today(),
                    generation: 1,
                }),
                WorkerEnqueue::Enqueued
            );

            let first = recv_event(&events, Duration::from_secs(5)).expect("crash event");
            match first {
                WorkerEvent::TaskCreated {
                    project_id,
                    result:
                        Err(ServiceError::Internal {
                            detail,
                            was_write,
                            may_be_saved,
                        }),
                    ..
                } => {
                    assert_eq!(project_id, "aa");
                    assert!(was_write);
                    assert_eq!(may_be_saved, expected_may_be_saved, "{moment:?}");
                    assert!(detail.contains("forced panic"));
                }
                other => panic!("expected internal error for {moment:?}, got {other:?}"),
            }

            // Lock file is free after the panic unwound (brief wait tolerates a sibling test's fork-exec).
            let reg = Registry::load_from(home.clone()).unwrap();
            let lock = reg
                .lock_tasks_for(reg.find("aa").unwrap(), Duration::from_millis(200), |_| {})
                .expect("project lock must be free after worker panic");
            drop(lock);

            assert_eq!(
                write_count.load(Ordering::SeqCst),
                expected_writes,
                "{moment:?}"
            );
            let disk_before_next = CadetService::new(home.clone())
                .load_project("aa", today())
                .unwrap()
                .tasks;
            assert_eq!(disk_before_next.len(), expected_disk_count, "{moment:?}");

            worker.set_crash_plan(None);
            assert_eq!(
                worker.send_command(WorkerCommand::CreateTask {
                    project_id: "aa".into(),
                    draft: CreateDraft {
                        title: "Follow-up task".into(),
                        ..Default::default()
                    },
                    today: today(),
                    generation: 2,
                }),
                WorkerEnqueue::Enqueued
            );
            let next = recv_event(&events, Duration::from_secs(5)).expect("next create");
            assert!(matches!(
                next,
                WorkerEvent::TaskCreated { result: Ok(_), .. }
            ));
            let disk_after = CadetService::new(home)
                .load_project("aa", today())
                .unwrap()
                .tasks;
            assert_eq!(disk_after.len(), expected_disk_count + 1, "{moment:?}");
            assert!(
                disk_after
                    .iter()
                    .any(|t| t.summary.title == "Follow-up task")
            );
        }
    }

    #[test]
    fn locked_project_does_not_delay_other_local_projects_and_threads_stay_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        for i in 0..8 {
            let id = format!("p{i}");
            let prefix = format!("P{i}");
            make_md_project(&home, &id, &prefix, &dir.path().join(&id));
        }

        let reg = Registry::load_from(home.clone()).unwrap();
        let lock_p0 = reg.lock_tasks(reg.find("p0").unwrap(), |_| {}).unwrap();

        let worker = CadetWorker::with_lock_wait_limit(home.clone(), Duration::from_secs(30));
        let events = worker.events();
        assert!(worker.send(WorkerCommand::RefreshProject {
            project_id: "p0".into(),
            generation: 1,
            today: today(),
        }));
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while !worker.local.lock().lock_waiting.contains("p0") {
            assert!(Instant::now() < wait_deadline);
            std::thread::sleep(Duration::from_millis(5));
        }

        for i in 1..8 {
            assert!(worker.send(WorkerCommand::CreateTask {
                project_id: format!("p{i}"),
                draft: CreateDraft {
                    title: format!("Task in p{i}"),
                    ..Default::default()
                },
                today: today(),
                generation: 1,
            }));
        }

        let mut created = HashSet::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        while created.len() < 7 && Instant::now() < deadline {
            if let Some(WorkerEvent::TaskCreated {
                project_id,
                result: Ok(_),
                ..
            }) = recv_event(&events, Duration::from_millis(200))
            {
                created.insert(project_id);
            }
        }
        assert_eq!(
            created.len(),
            7,
            "all other projects finished while p0 locked"
        );
        assert!(
            worker.local.lock().lock_waiting.contains("p0"),
            "p0 was still waiting for its lock"
        );
        let spawned = worker.spawned_local_threads();
        assert!(
            spawned > 1 && spawned <= MAX_LOCAL_WORKERS,
            "expected 2..={MAX_LOCAL_WORKERS} threads, got {spawned}"
        );
        drop(lock_p0);
    }

    #[test]
    fn two_project_dependency_commands_preserve_order_without_deadlock() {
        let mut state = LocalPoolState::new(4);
        let cmd1 = WorkerCommand::AddDependency {
            project_id: "aa".into(),
            uid: "u1".into(),
            target: "bb/BB-1".into(),
            target_project: Some("bb".into()),
            detail_generation: 1,
            project_generation: 1,
            today: today(),
        };
        let cmd2 = WorkerCommand::AddDependency {
            project_id: "bb".into(),
            uid: "u2".into(),
            target: "aa/AA-1".into(),
            target_project: Some("aa".into()),
            detail_generation: 2,
            project_generation: 1,
            today: today(),
        };
        let cmd3 = WorkerCommand::CreateTask {
            project_id: "cc".into(),
            draft: CreateDraft {
                title: "Independent".into(),
                ..Default::default()
            },
            today: today(),
            generation: 1,
        };
        state.priority.push_back(QueuedLocal {
            scope: cmd1.local_scope(|_| false),
            order: 1,
            cmd: cmd1,
        });
        state.priority.push_back(QueuedLocal {
            scope: cmd2.local_scope(|_| false),
            order: 2,
            cmd: cmd2,
        });
        state.priority.push_back(QueuedLocal {
            scope: cmd3.local_scope(|_| false),
            order: 3,
            cmd: cmd3,
        });

        let first = state.pop_runnable().expect("first cross-project runs");
        assert!(matches!(
            first,
            LocalWork::Command {
                cmd: WorkerCommand::AddDependency { ref project_id, .. },
                ..
            } if project_id == "aa"
        ));
        let second = state.pop_runnable().expect("cc runs while aa+bb active");
        assert!(matches!(
            second,
            LocalWork::Command {
                cmd: WorkerCommand::CreateTask { ref project_id, .. },
                ..
            } if project_id == "cc"
        ));
        assert!(state.pop_runnable().is_none());

        state.active_projects.remove("aa");
        state.active_projects.remove("bb");
        state.active_jobs -= 1;
        state.active_writes -= 1;
        let third = state
            .pop_runnable()
            .expect("second cross-project runs next");
        assert!(matches!(
            third,
            LocalWork::Command {
                cmd: WorkerCommand::AddDependency { ref project_id, .. },
                ..
            } if project_id == "bb"
        ));

        let mut fifo = LocalPoolState::new(4);
        fifo.active_projects.insert("aa".into());
        fifo.active_jobs = 1;
        let blocked_two = WorkerCommand::AddDependency {
            project_id: "aa".into(),
            uid: "u1".into(),
            target: "bb/BB-1".into(),
            target_project: Some("bb".into()),
            detail_generation: 1,
            project_generation: 1,
            today: today(),
        };
        let later_bb = WorkerCommand::CreateTask {
            project_id: "bb".into(),
            draft: CreateDraft {
                title: "Must not overtake aa+bb".into(),
                ..Default::default()
            },
            today: today(),
            generation: 1,
        };
        fifo.priority.push_back(QueuedLocal {
            scope: blocked_two.local_scope(|_| false),
            order: 1,
            cmd: blocked_two,
        });
        fifo.priority.push_back(QueuedLocal {
            scope: later_bb.local_scope(|_| false),
            order: 2,
            cmd: later_bb,
        });
        assert!(fifo.pop_runnable().is_none());
    }

    #[test]
    fn undo_and_unresolved_dependency_reserve_only_their_own_project() {
        let mut state = LocalPoolState::new(4);
        let undo_aa = WorkerCommand::UndoProject {
            project_id: "aa".into(),
            agreed: None,
            generation: 1,
            today: today(),
        };
        let dep_cc = WorkerCommand::AddDependency {
            project_id: "cc".into(),
            uid: "u1".into(),
            target: "AA-1".into(),
            target_project: None,
            detail_generation: 1,
            project_generation: 1,
            today: today(),
        };
        let create_bb = WorkerCommand::CreateTask {
            project_id: "bb".into(),
            draft: CreateDraft {
                title: "Runs alongside undo and unresolved dep".into(),
                ..Default::default()
            },
            today: today(),
            generation: 1,
        };
        assert_eq!(
            undo_aa.local_scope(|_| false),
            LocalScope::Projects(vec!["aa".into()])
        );
        assert_eq!(
            dep_cc.local_scope(|_| false),
            LocalScope::Projects(vec!["cc".into()])
        );
        state.priority.push_back(QueuedLocal {
            scope: undo_aa.local_scope(|_| false),
            order: 1,
            cmd: undo_aa,
        });
        state.priority.push_back(QueuedLocal {
            scope: dep_cc.local_scope(|_| false),
            order: 2,
            cmd: dep_cc,
        });
        state.priority.push_back(QueuedLocal {
            scope: create_bb.local_scope(|_| false),
            order: 3,
            cmd: create_bb,
        });

        assert!(matches!(
            state.pop_runnable(),
            Some(LocalWork::Command {
                cmd: WorkerCommand::UndoProject { ref project_id, .. },
                ..
            }) if project_id == "aa"
        ));
        assert!(matches!(
            state.pop_runnable(),
            Some(LocalWork::Command {
                cmd: WorkerCommand::AddDependency { ref project_id, .. },
                ..
            }) if project_id == "cc"
        ));
        assert!(matches!(
            state.pop_runnable(),
            Some(LocalWork::Command {
                cmd: WorkerCommand::CreateTask { ref project_id, .. },
                ..
            }) if project_id == "bb"
        ));
    }

    #[test]
    fn panic_releases_two_project_reservation_and_survives_poisoned_mutex() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        make_md_project(&home, "aa", "AA", &dir.path().join("aa"));
        make_md_project(&home, "bb", "BB", &dir.path().join("bb"));

        let svc = CadetService::new(home.clone());
        let a1 = svc
            .create_task(
                "aa",
                CreateDraft {
                    title: "A1".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let b1 = svc
            .create_task(
                "bb",
                CreateDraft {
                    title: "B1".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();

        let worker = CadetWorker::new(home.clone());
        let events = worker.events();

        let shared_for_poison = Arc::clone(&worker.shared);
        let _ = std::thread::spawn(move || {
            let _guard = shared_for_poison.routes.lock().unwrap();
            panic!("intentional poison");
        })
        .join();
        assert!(worker.shared.routes.is_poisoned());

        worker.set_crash_plan(Some(CrashPlan {
            moment: CrashMoment::Before,
            project_id: Some("aa".into()),
            message: "two-project panic".into(),
            fired: false,
            write_count: Arc::new(AtomicUsize::new(0)),
        }));
        assert!(worker.send(WorkerCommand::AddDependency {
            project_id: "aa".into(),
            uid: a1.created.uid.clone(),
            target: format!("bb/{}", b1.created.key),
            target_project: Some("bb".into()),
            detail_generation: 1,
            project_generation: 1,
            today: today(),
        }));

        let ev = recv_event(&events, Duration::from_secs(5)).expect("dependency crash event");
        assert!(matches!(
            ev,
            WorkerEvent::DependencyChanged {
                result: Err(ServiceError::Internal {
                    was_write: true,
                    may_be_saved: false,
                    ..
                }),
                ..
            }
        ));
        let detail_a1 = svc.load_task_detail("aa", &a1.created.uid).unwrap();
        assert!(detail_a1.dependencies.is_empty());

        worker.set_crash_plan(None);
        assert!(worker.send(WorkerCommand::CreateTask {
            project_id: "aa".into(),
            draft: CreateDraft {
                title: "A2".into(),
                ..Default::default()
            },
            today: today(),
            generation: 2,
        }));
        assert!(worker.send(WorkerCommand::CreateTask {
            project_id: "bb".into(),
            draft: CreateDraft {
                title: "B2".into(),
                ..Default::default()
            },
            today: today(),
            generation: 2,
        }));
        let mut ok_projects = HashSet::new();
        for _ in 0..2 {
            match recv_event(&events, Duration::from_secs(5)) {
                Some(WorkerEvent::TaskCreated {
                    project_id,
                    result: Ok(_),
                    ..
                }) => {
                    ok_projects.insert(project_id);
                }
                other => panic!("expected TaskCreated Ok, got {other:?}"),
            }
        }
        assert_eq!(
            ok_projects,
            HashSet::from(["aa".to_string(), "bb".to_string()])
        );
    }

    #[test]
    fn four_projects_opening_new_home_without_index_db_repeatedly() {
        for round in 0..30 {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            for i in 0..4 {
                make_md_project(
                    &home,
                    &format!("p{i}"),
                    &format!("P{i}"),
                    &dir.path().join(format!("p{i}")),
                );
            }
            assert!(!home.join("index.db").exists());
            let worker = CadetWorker::new(home.clone());
            let events = worker.events();
            for i in 0..4 {
                assert!(worker.send(WorkerCommand::RefreshProject {
                    project_id: format!("p{i}"),
                    generation: 1,
                    today: today(),
                }));
            }
            let mut loaded = HashSet::new();
            for _ in 0..4 {
                match recv_event(&events, Duration::from_secs(10)) {
                    Some(WorkerEvent::ProjectLoaded {
                        project_id,
                        result: Ok(proj),
                        ..
                    }) => {
                        assert!(
                            proj.error.is_none(),
                            "round {round} project {project_id} failed: {:?}",
                            proj.error
                        );
                        loaded.insert(project_id);
                    }
                    other => panic!("round {round}: unexpected {other:?}"),
                }
            }
            assert_eq!(loaded.len(), 4, "round {round}");
            assert!(home.join("index.db").exists());
        }
    }

    #[test]
    fn local_scope_and_coalescing_preserve_generations_and_avoid_busy_spin() {
        let same = WorkerCommand::AddDependency {
            project_id: "aa".into(),
            uid: "u1".into(),
            target: "u2".into(),
            target_project: Some("aa".into()),
            detail_generation: 1,
            project_generation: 1,
            today: today(),
        };
        assert_eq!(
            same.local_scope(|_| false),
            LocalScope::Projects(vec!["aa".into()])
        );

        let cross = WorkerCommand::AddDependency {
            project_id: "aa".into(),
            uid: "u1".into(),
            target: "bb/BB-1".into(),
            target_project: None,
            detail_generation: 1,
            project_generation: 1,
            today: today(),
        };
        assert_eq!(
            cross.local_scope(|_| false),
            LocalScope::Projects(vec!["aa".into(), "bb".into()])
        );
        assert_eq!(
            cross.local_scope(|id| id == "bb"),
            LocalScope::Projects(vec!["aa".into()])
        );

        let unknown = WorkerCommand::AddDependency {
            project_id: "aa".into(),
            uid: "u1".into(),
            target: "BB-1".into(),
            target_project: None,
            detail_generation: 1,
            project_generation: 1,
            today: today(),
        };
        assert_eq!(
            unknown.local_scope(|_| false),
            LocalScope::Projects(vec!["aa".into()])
        );

        let mut queued = WorkerCommand::RefreshProject {
            project_id: "aa".into(),
            generation: 1,
            today: today(),
        };
        coalesce_project_refresh(
            &mut queued,
            WorkerCommand::RetryRefreshProject {
                project_id: "aa".into(),
                generation: 4,
                today: today(),
            },
        );
        assert!(matches!(
            queued,
            WorkerCommand::RefreshProject { generation: 4, .. }
        ));

        let mut state = LocalPoolState::new(4);
        let now = Instant::now();
        let past = now.checked_sub(Duration::from_millis(10)).unwrap_or(now);
        let dir = tempfile::tempdir().unwrap();
        let reg = Arc::new(Registry::load_from(dir.path().to_path_buf()).unwrap());
        let proj = Project {
            id: "aa".into(),
            path: Some(dir.path().join("aa")),
            place: None,
            backend: cadet_registry::BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        };
        state.workspace_batch = Some(WorkspaceBatch {
            generation: 1,
            today: today(),
            ts_ms: 0,
            phase2_deadline: Some(past),
            reg,
            base_snapshot: WorkspaceSnapshot {
                projects: vec![error_snapshot(&proj, None, String::new())],
                ..Default::default()
            },
            pending: VecDeque::new(),
            locked_retry: VecDeque::from([(0, proj)]),
            in_flight: 0,
            remaining: 1,
        });
        assert_eq!(state.next_batch_deadline(now), None);
        let (drained, _) = state.drain_blocked_workspace_projects(now, WORKSPACE_LOCK_WAIT);
        assert!(drained.is_some());
    }

    #[test]
    fn four_projects_parallel_writes_with_existing_index_db() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        for i in 0..4 {
            make_md_project(
                &home,
                &format!("p{i}"),
                &format!("P{i}"),
                &dir.path().join(format!("p{i}")),
            );
        }
        let worker = CadetWorker::new(home.clone());
        let events = worker.events();
        assert!(worker.send(WorkerCommand::RefreshWorkspace {
            generation: 1,
            today: today(),
        }));
        assert!(matches!(
            recv_event(&events, Duration::from_secs(10)),
            Some(WorkerEvent::WorkspaceLoaded { .. })
        ));
        assert!(home.join("index.db").exists());

        for round in 1..=10 {
            for i in 0..4 {
                assert!(worker.send(WorkerCommand::CreateTask {
                    project_id: format!("p{i}"),
                    draft: CreateDraft {
                        title: format!("Task r{round} p{i}"),
                        ..Default::default()
                    },
                    today: today(),
                    generation: round,
                }));
            }
            for _ in 0..4 {
                let ev = recv_event(&events, Duration::from_secs(10)).expect("parallel create");
                assert!(
                    matches!(ev, WorkerEvent::TaskCreated { result: Ok(_), .. }),
                    "round {round}: {ev:?}"
                );
            }
        }

        let svc = CadetService::new(home);
        for i in 0..4 {
            let tasks = svc.load_project(&format!("p{i}"), today()).unwrap().tasks;
            assert_eq!(tasks.len(), 10, "p{i} should have 10 tasks");
        }
    }

    #[test]
    fn crash_in_refresh_source_or_explain_does_not_refuse_waiting_commands() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            "[sources.srv]\nurl = \"http://127.0.0.1:1\"\n",
        )
        .unwrap();

        let worker = CadetWorker::new(home.clone());
        let events = worker.events();
        // Register a remote route so commands queue on Lane::Source("srv").
        worker.shared.add_routes(&[ProjectSnapshot {
            project: Project {
                id: "srv/alpha".into(),
                path: None,
                place: None,
                backend: cadet_registry::BackendKind::Remote,
                url: Some("http://127.0.0.1:1".into()),
                remote_project: Some("alpha".into()),
                token_env: None,
                source: Some("srv".into()),
                dirs: vec![],
            },
            config: None,
            tasks: vec![],
            warnings: vec![],
            error: None,
            lock_busy: false,
            pending_adoption: 0,
            earliest_pending_since_ms: None,
            can_undo: false,
            reconciled_clean: false,
            known_paths: HashSet::new(),
            db_stamp: None,
            md_stamp: None,
            remote: Some(crate::remote::RemoteState {
                queue: Default::default(),
                outbox_target: None,
                names: Default::default(),
                synced_ms: None,
                listed: true,
                storage: None,
                access: cadet_sources::ProjectAccess::Listed,
                capabilities: cadet_core::SourceCapabilities::full(),
                binding: None,
                token_fingerprint: None,
                problem: None,
            }),
        }]);

        // 1. Direct crash in RefreshSource on Lane::Listing("srv") must not refuse a queued command on Lane::Source("srv").
        let source_queue = Arc::new(Queue::default());
        source_queue.lock().push(WorkerCommand::RefreshProject {
            project_id: "srv/alpha".into(),
            generation: 2,
            today: today(),
        });
        worker
            .shared
            .lanes()
            .insert(Lane::Source("srv".into()), Arc::clone(&source_queue));
        let listing_queue = worker.lane(Lane::Listing("srv".into()));

        worker.set_crash_plan(Some(CrashPlan {
            moment: CrashMoment::Before,
            project_id: Some("srv".into()),
            message: "refresh_source panic".into(),
            fired: false,
            write_count: Arc::new(AtomicUsize::new(0)),
        }));
        assert!(worker.send(WorkerCommand::RefreshSource {
            name: "srv".into(),
            today: today(),
        }));
        let ev = recv_event(&events, Duration::from_secs(5)).expect("source refresh crash");
        assert!(matches!(
            ev,
            WorkerEvent::SourceRefreshed {
                name,
                result: Err(ref p),
                ..
            } if name == "srv" && p.kind == ProblemKind::Failed
        ));
        listing_queue.wait_while(Duration::from_secs(3), |s| s.running);
        assert_eq!(
            source_queue.lock().refresh_projects.len(),
            1,
            "crashed RefreshSource must not refuse waiting commands on the source lane"
        );
        // Clean up the synthetic unspawned queue before worker Drop calls finish().
        worker.shared.lanes().remove(&Lane::Source("srv".into()));

        // 2. Direct crash inside explain() must return None and not overwrite problem or refuse queued commands.
        worker.set_crash_plan(Some(CrashPlan {
            moment: CrashMoment::Before,
            project_id: Some("srv".into()),
            message: "explain panic".into(),
            fired: false,
            write_count: Arc::new(AtomicUsize::new(0)),
        }));
        let mut problem = RemoteProblem::new(ProblemKind::Unreachable, "original error");
        let explained = worker
            .shared
            .explain(&Lane::Source("srv".into()), &mut problem);
        assert_eq!(explained, None);
        assert_eq!(problem.kind, ProblemKind::Unreachable);
        assert_eq!(problem.detail, "original error");
    }

    #[test]
    fn workspace_refresh_does_not_wait_for_locked_write_or_load_detail() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        make_md_project(&home, "aa", "AA", &dir.path().join("aa"));
        make_md_project(&home, "bb", "BB", &dir.path().join("bb"));

        let svc = CadetService::new(home.clone());
        let a1 = svc
            .create_task(
                "aa",
                CreateDraft {
                    title: "Existing AA".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        svc.create_task(
            "bb",
            CreateDraft {
                title: "Existing BB".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();

        let reg = Registry::load_from(home.clone()).unwrap();
        let worker = CadetWorker::with_lock_wait_limit(home.clone(), Duration::from_secs(5));
        let events = worker.events();

        for (label, cmd) in [
            (
                "CreateTask",
                WorkerCommand::CreateTask {
                    project_id: "aa".into(),
                    draft: CreateDraft {
                        title: "Blocked write".into(),
                        ..Default::default()
                    },
                    today: today(),
                    generation: 1,
                },
            ),
            (
                "LoadDetail",
                WorkerCommand::LoadDetail {
                    project_id: "aa".into(),
                    uid: a1.created.uid.clone(),
                    generation: 1,
                    cached: false,
                },
            ),
        ] {
            let lock_aa = reg.lock_tasks(reg.find("aa").unwrap(), |_| {}).unwrap();
            assert!(worker.send(cmd));
            let wait_deadline = Instant::now() + Duration::from_secs(3);
            while !worker.local.lock().lock_waiting.contains("aa") {
                assert!(
                    Instant::now() < wait_deadline,
                    "{label} did not report lock wait via open_in"
                );
                std::thread::sleep(Duration::from_millis(5));
            }

            let t0 = Instant::now();
            assert!(worker.send(WorkerCommand::RefreshWorkspace {
                generation: 10,
                today: today(),
            }));
            let ws_ev = recv_event(&events, Duration::from_secs(2))
                .unwrap_or_else(|| panic!("WorkspaceLoaded stalled behind locked {label}"));
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "WorkspaceLoaded waited too long behind locked {label}: {:?}",
                t0.elapsed()
            );
            match ws_ev {
                WorkerEvent::WorkspaceLoaded { snapshot, .. } => {
                    let aa = snapshot
                        .projects
                        .iter()
                        .find(|p| p.project.id == "aa")
                        .unwrap();
                    let bb = snapshot
                        .projects
                        .iter()
                        .find(|p| p.project.id == "bb")
                        .unwrap();
                    assert!(aa.lock_busy, "{label}: aa should be lock_busy");
                    assert!(
                        !bb.lock_busy && bb.tasks.len() == 1,
                        "{label}: bb should load"
                    );
                }
                other => panic!("expected WorkspaceLoaded for {label}, got {other:?}"),
            }
            drop(lock_aa);
            let _ = recv_event(&events, Duration::from_secs(5))
                .unwrap_or_else(|| panic!("expected {label} completion after unlock"));
        }
    }

    #[test]
    fn source_write_result_uses_typed_may_be_saved_flag_not_detail_text() {
        let saved_uncertain = WorkerEvent::SourceSaved {
            name: "srv".into(),
            result: Err(RemoteProblem::new(ProblemKind::Failed, "boom").with_may_be_saved(true)),
        };
        let saved_misleading_text = WorkerEvent::SourceSaved {
            name: "srv".into(),
            result: Err(RemoteProblem::new(
                ProblemKind::Failed,
                "this source change may already have been saved",
            )),
        };
        assert!(
            saved_uncertain
                .write_result()
                .unwrap()
                .unwrap_err()
                .contains("may not have been saved")
        );
        assert!(
            saved_misleading_text
                .write_result()
                .unwrap()
                .unwrap_err()
                .contains("was not saved")
        );

        let removed_uncertain = WorkerEvent::SourceRemoved {
            name: "srv".into(),
            result: Err(RemoteProblem::new(ProblemKind::Failed, "boom").with_may_be_saved(true)),
        };
        let removed_misleading_text = WorkerEvent::SourceRemoved {
            name: "srv".into(),
            result: Err(RemoteProblem::new(
                ProblemKind::Failed,
                "this source may already have been removed",
            )),
        };
        assert!(
            removed_uncertain
                .write_result()
                .unwrap()
                .unwrap_err()
                .contains("may not have been removed")
        );
        assert!(
            removed_misleading_text
                .write_result()
                .unwrap()
                .unwrap_err()
                .contains("was not removed")
        );

        let home = PathBuf::from("/tmp/cadet");
        for may_be_saved in [false, true] {
            let save_ev = CommandReply::SaveSource { name: "srv".into() }.into_crash(
                "boom".into(),
                true,
                may_be_saved,
                home.clone(),
            );
            let WorkerEvent::SourceSaved {
                result: Err(ref prob),
                ..
            } = save_ev
            else {
                panic!("expected SourceSaved Err");
            };
            assert_eq!(prob.may_be_saved, may_be_saved);
            let msg = save_ev.write_result().unwrap().unwrap_err();
            if may_be_saved {
                assert!(msg.contains("may not have been saved"));
            } else {
                assert!(msg.contains("was not saved"));
            }

            let remove_ev = CommandReply::RemoveSource { name: "srv".into() }.into_crash(
                "boom".into(),
                true,
                may_be_saved,
                home.clone(),
            );
            let WorkerEvent::SourceRemoved {
                result: Err(ref prob),
                ..
            } = remove_ev
            else {
                panic!("expected SourceRemoved Err");
            };
            assert_eq!(prob.may_be_saved, may_be_saved);
            let msg = remove_ev.write_result().unwrap().unwrap_err();
            if may_be_saved {
                assert!(msg.contains("may not have been removed"));
            } else {
                assert!(msg.contains("was not removed"));
            }
        }
    }
}
