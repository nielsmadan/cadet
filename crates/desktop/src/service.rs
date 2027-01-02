use cadet_app::{
    App, AppError, CachedList, CompletionTarget, Draft, GitError, LastWrite, ReconcileReport,
    TaskChanges, TaskDraft, TaskEligibility, UndoEffect, UndoneChange, UndoneTask, check_title,
    parse_message, resolve_completion_target,
};
use cadet_core::{
    BackendError, Capability, Dependency, FieldValue, Priority, ProjectConfig, Revision,
    SourceCapabilities, Task, TaskKey, TaskPathFilter, TaskText, TaskUid, canonical_due_date,
    resolve_due, resolve_due_for_new_task, revision,
};
use cadet_registry::{BackendKind, Project, Registry, SourceConfig, load_project_config};
use cadet_sources::{
    ActorKindDto, AdapterRegistry, ProjectAccess, ProjectNames, RemoteMetadata, RemoteUndoEffect,
    RemoteUndoPreview, RemoteUndoTask, SourceError, StorageKind, TokenFingerprint, credentials,
    known_sources_with_adapters, open_cached_with_adapters, open_project_with_adapters,
    open_remote_with_adapters, project_capabilities_with_adapters,
    require_project_capability_with_adapters, require_remote_undo_capabilities_with_adapters,
};
use cadet_store_sqlite::{SqliteIndex, TaskSummary};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

mod task_queue;
pub(crate) use task_queue::summary as task_summary;
pub use task_queue::{QueuedMutation, TaskQueue};

thread_local! {
    static WRITE_STARTED: Cell<bool> = const { Cell::new(false) };
    static WRITE_ORDER: Cell<u64> = const { Cell::new(0) };
}

pub(crate) fn reset_write_started() {
    WRITE_STARTED.with(|flag| flag.set(false));
}

pub(crate) fn take_write_started() -> bool {
    WRITE_STARTED.with(|flag| flag.replace(false))
}

fn mark_write_started() {
    WRITE_STARTED.with(|flag| flag.set(true));
}

pub(crate) fn set_write_order(order: u64) {
    WRITE_ORDER.with(|slot| slot.set(order));
}

pub(crate) fn clear_write_order() {
    WRITE_ORDER.with(|slot| slot.set(0));
}

fn current_write_order() -> u64 {
    WRITE_ORDER.with(Cell::get)
}

pub use crate::worker::{CadetWorker, WorkerEnqueue};

use crate::db_stamp::DbStamp;
use crate::markdown_stamp::{EntryFacts, MarkdownStamp};
use crate::remote::{
    ProblemKind, RemoteProblem, RemoteState, SaveClaim, SourceForm, SourceSnapshot,
};

// How often a tag change is tried again when somebody writes the task in between.
const CHANGE_TRIES: usize = 3;
const EXTERNAL_LOCK_WAIT: Duration = Duration::from_millis(250);
pub(crate) const LOCK_RETRY_WAIT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
pub enum PreparedExternalEdit {
    Unsupported,
    Reuse {
        draft: Draft,
        gone_drafts: Vec<PathBuf>,
    },
    Ready {
        key: TaskKey,
        original: TaskText,
        draft: Draft,
        others: Vec<PathBuf>,
        gone_drafts: Vec<PathBuf>,
    },
}

#[derive(Debug, Clone)]
pub struct ExternalMergeOutcome {
    pub snapshot: Option<ProjectSnapshot>,
    pub detail: Option<TaskDetailData>,
    pub can_undo: bool,
    pub pre_revision: Option<Revision>,
    pub new_base: String,
    pub base_update_failed: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalMergeError {
    LockBusy {
        path: PathBuf,
    },
    Conflict {
        message: String,
    },
    Internal {
        message: String,
        path: PathBuf,
        may_be_saved: bool,
    },
    Other {
        message: String,
    },
}

impl fmt::Display for ExternalMergeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LockBusy { path } => write!(
                f,
                "Project is locked; your edit is kept in {}.",
                path.display()
            ),
            Self::Conflict { message }
            | Self::Internal { message, .. }
            | Self::Other { message } => f.write_str(message),
        }
    }
}

impl std::error::Error for ExternalMergeError {}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TaskRef {
    pub project_id: String,
    pub uid: String,
    pub key: TaskKey,
}

impl TaskRef {
    pub fn is_same_task(&self, other: &TaskRef) -> bool {
        self.project_id == other.project_id && self.uid == other.uid
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TaskRow {
    pub progress: Option<Progress>,
    pub project_id: String,
    pub project_name: String,
    pub project_prefix: String,
    pub backend: BackendKind,
    pub summary: TaskSummary,
    pub waits: Vec<Dependency>,
    pub is_eligible: bool,
    pub eligibility_unknown: bool,
    pub is_terminal: bool,
    pub is_overdue: bool,
    pub is_due_today: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub counts: cadet_core::SubTaskCounts,
    pub explanation: String,
}

impl Progress {
    pub fn label(&self) -> String {
        if self.counts.total == 0 {
            return "Incomplete".into();
        }
        let marker = if self.counts.incomplete {
            " · incomplete"
        } else {
            ""
        };
        format!("{} of {}{marker}", self.counts.done, self.counts.total)
    }
}

fn progress(app: &App, tasks: &[TaskSummary]) -> Result<BTreeMap<String, Progress>, AppError> {
    let list = app.cached_list_hierarchy(tasks)?;
    let explanation = list.warnings.join("\n");
    Ok(list
        .counts
        .into_iter()
        .chain(list.incomplete_only.into_iter().map(|uid| {
            (
                uid,
                cadet_core::SubTaskCounts {
                    incomplete: true,
                    ..Default::default()
                },
            )
        }))
        .map(|(uid, counts)| {
            (
                uid,
                Progress {
                    counts,
                    explanation: explanation.clone(),
                },
            )
        })
        .collect())
}

#[derive(Debug, Clone)]
pub struct ProjectSnapshot {
    pub project: Project,
    pub config: Option<ProjectConfig>,
    pub tasks: Vec<TaskRow>,
    pub warnings: Vec<String>,
    pub error: Option<String>,
    pub lock_busy: bool,
    pub pending_adoption: usize,
    pub earliest_pending_since_ms: Option<i64>,
    pub can_undo: bool,
    pub reconciled_clean: bool,
    pub known_paths: HashSet<PathBuf>,
    pub db_stamp: Option<DbStamp>,
    pub md_stamp: Option<Arc<MarkdownStamp>>,
    pub remote: Option<RemoteState>,
}

impl ProjectSnapshot {
    pub fn short_name(&self) -> String {
        self.remote
            .as_ref()
            .and_then(|state| state.names.name())
            .map(str::to_string)
            .unwrap_or_else(|| project_short_name(&self.project, self.config.as_ref()))
    }

    pub fn display_name(&self) -> String {
        with_source(&self.project, self.short_name())
    }

    pub fn prefix(&self) -> Option<&str> {
        self.remote
            .as_ref()
            .and_then(|state| state.names.prefix())
            .or_else(|| self.config.as_ref().map(|cfg| cfg.prefix.as_str()))
    }

    pub fn outbox_target(&self) -> Option<cadet_app::outbox::OutboxProject> {
        let state = self.remote.as_ref()?;
        if !state.capabilities.supports(Capability::Outbox) {
            return None;
        }
        state.queue.target().cloned()
    }

    pub fn binding(&self) -> Option<&str> {
        self.remote
            .as_ref()
            .and_then(|remote| remote.binding.as_deref())
    }

    pub fn token_fingerprint(&self) -> Option<TokenFingerprint> {
        self.remote
            .as_ref()
            .and_then(|remote| remote.token_fingerprint)
    }
}

#[derive(Debug, Clone, Default)]
pub struct WorkspaceSnapshot {
    pub cadet_home: PathBuf,
    pub default_project: Option<String>,
    pub global_due_default: Option<String>,
    pub projects: Vec<ProjectSnapshot>,
    pub sources: Vec<SourceSnapshot>,
    pub sources_error: Option<String>,
    pub registry_error: Option<String>,
    pub pending_external_edits: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct SourceLoad {
    pub source: SourceSnapshot,
    pub projects: Vec<ProjectSnapshot>,
}

#[derive(Debug, Clone)]
pub struct TaskDetailData {
    pub hierarchy: cadet_app::TaskHierarchy,
    pub parent_support: Option<bool>,
    pub project: Project,
    pub binding: Option<String>,
    pub token_fingerprint: Option<TokenFingerprint>,
    pub outbox_target: Option<cadet_app::outbox::OutboxProject>,
    pub config: ProjectConfig,
    pub task: Task,
    pub dependencies: Vec<Dependency>,
    pub file_path: Option<String>,
    pub revision: Revision,
    pub can_undo: bool,
}

fn targets_compatible(
    seen_outbox: Option<&cadet_app::outbox::OutboxProject>,
    current_outbox: Option<&cadet_app::outbox::OutboxProject>,
    seen_token: Option<TokenFingerprint>,
    current_token: Option<TokenFingerprint>,
) -> bool {
    match (seen_outbox, current_outbox) {
        (Some(a), Some(b)) => {
            if a != b {
                return false;
            }
            if !a.is_legacy_endpoint() {
                return true;
            }
            seen_token == current_token
        }
        (Some(_), None) => false,
        (None, _) => seen_token == current_token,
    }
}

impl TaskDetailData {
    pub fn same_target(&self, other: &Self) -> bool {
        self.project.backend == other.project.backend
            && self.project.location() == other.project.location()
            && self.binding == other.binding
            && targets_compatible(
                self.outbox_target.as_ref(),
                other.outbox_target.as_ref(),
                self.token_fingerprint,
                other.token_fingerprint,
            )
    }

    pub fn matches_snapshot(&self, snapshot: &ProjectSnapshot) -> bool {
        let current_outbox = snapshot.outbox_target();
        self.project.backend == snapshot.project.backend
            && self.project.location() == snapshot.project.location()
            && self.binding.as_deref() == snapshot.binding()
            && targets_compatible(
                self.outbox_target.as_ref(),
                current_outbox.as_ref(),
                self.token_fingerprint,
                snapshot.token_fingerprint(),
            )
    }

    // The target this page knows, where the project was shown before its queue was read.
    pub(crate) fn unread_target(
        &self,
        snapshot: &ProjectSnapshot,
    ) -> Option<&cadet_app::outbox::OutboxProject> {
        let unread = snapshot
            .remote
            .as_ref()
            .is_some_and(|remote| remote.queue == TaskQueue::Unknown);
        self.outbox_target.as_ref().filter(|_| {
            unread
                && self.project.backend == snapshot.project.backend
                && self.project.location() == snapshot.project.location()
                && self.binding.as_deref() == snapshot.binding()
                && self.token_fingerprint == snapshot.token_fingerprint()
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceError {
    ConfirmClose(Box<CloseQuestion>),
    ChooseTerminal(Box<ChooseTerminalQuestion>),
    RevisionConflict {
        project_id: String,
        uid: String,
    },
    // `may_be_saved` when a change was sent and no answer came back.
    Remote {
        problem: RemoteProblem,
        may_be_saved: bool,
    },
    Internal {
        detail: String,
        was_write: bool,
        may_be_saved: bool,
    },
    TaskGone,
    TaskTargetChanged,
    Message(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseQuestion {
    pub task: TaskRef,
    pub state: String,
    pub reason: String,
    pub require_terminal: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChooseTerminalQuestion {
    pub task: TaskRef,
    pub current_state: String,
    pub states: Vec<String>,
}

impl CloseQuestion {
    fn from_refusal(
        project_id: &str,
        uid: &str,
        key: &TaskKey,
        state: &str,
        require_terminal: bool,
        err: &AppError,
    ) -> Option<Self> {
        let message = match err {
            AppError::Refused(message) | AppError::Backend(BackendError::Refused(message)) => {
                message
            }
            _ => return None,
        };
        let reason = message
            .strip_prefix(&format!("cannot close {key}: "))?
            .rsplit_once(" — run `cadet ")?
            .0;
        let reason = match reason.split_once("open sub-task(s): ") {
            Some((prefix, items))
                if prefix.is_empty() || prefix.trim().parse::<usize>().is_ok() =>
            {
                format!("Open sub-tasks: {items}")
            }
            _ => reason.to_string(),
        };
        if !message.ends_with(" --force` to close anyway") {
            return None;
        }
        Some(Self {
            task: TaskRef {
                project_id: project_id.into(),
                uid: uid.into(),
                key: key.clone(),
            },
            state: state.into(),
            reason,
            require_terminal,
        })
    }
}

impl ServiceError {
    pub fn problem(&self) -> Option<&RemoteProblem> {
        match self {
            Self::Remote { problem, .. } => Some(problem),
            _ => None,
        }
    }

    pub fn is_internal(&self) -> bool {
        matches!(self, Self::Internal { .. })
    }

    pub fn internal_write_may_be_saved(&self) -> Option<bool> {
        match self {
            Self::Internal {
                was_write: true,
                may_be_saved,
                ..
            } => Some(*may_be_saved),
            _ => None,
        }
    }

    fn remote(problem: RemoteProblem) -> Self {
        let may_be_saved = problem.may_be_saved;
        Self::Remote {
            problem,
            may_be_saved,
        }
    }
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ServiceError::TaskTargetChanged => f.write_str(
                "This project changed its target. Reopen the task to edit it.",
            ),
            ServiceError::RevisionConflict { .. } => {
                write!(
                    f,
                    "task was modified externally; reload or keep your changes"
                )
            }
            ServiceError::Remote {
                may_be_saved: true, ..
            } => f.write_str(
                "The server did not answer in time, so this change may or may not have been saved. Check after the next refresh before trying again.",
            ),
            ServiceError::Remote { problem, .. } => {
                write!(f, "Not saved, {}: {}", problem.label(), problem.detail)
            }
            ServiceError::Internal {
                detail,
                was_write: true,
                may_be_saved: true,
            } => write!(
                f,
                "This change may not have been saved after an internal error ({detail}). Check after reload before trying again."
            ),
            ServiceError::Internal {
                detail,
                was_write: true,
                may_be_saved: false,
            } => write!(
                f,
                "This change was not saved because of an internal error ({detail})."
            ),
            ServiceError::Internal {
                detail,
                was_write: false,
                ..
            } => write!(f, "Internal error: {detail}"),
            ServiceError::ConfirmClose(question) => f.write_str(&question.reason),
            ServiceError::ChooseTerminal(question) => {
                let target = if question.task.key.number == 0 {
                    "this task".to_string()
                } else {
                    question.task.key.to_string()
                };
                write!(
                    f,
                    "choose a terminal state for {target}: {}",
                    question.states.join(", ")
                )
            }
            ServiceError::TaskGone => f.write_str("this task no longer exists"),
            ServiceError::Message(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ServiceError {}

impl From<AppError> for ServiceError {
    fn from(err: AppError) -> Self {
        Self::Message(err.to_string())
    }
}

impl From<cadet_core::CoreError> for ServiceError {
    fn from(err: cadet_core::CoreError) -> Self {
        Self::Message(err.to_string())
    }
}

impl From<std::io::Error> for ServiceError {
    fn from(err: std::io::Error) -> Self {
        Self::Message(err.to_string())
    }
}

#[derive(Debug, Clone, Default)]
pub struct CreateDraft {
    pub uid: Option<TaskUid>,
    pub title: String,
    pub parent: Option<TaskUid>,
    pub body: String,
    pub literal: bool,
    pub state: Option<String>,
    pub due: Option<String>,
    pub no_due: bool,
    pub priority: Option<Priority>,
    pub tags: Vec<String>,
    pub fields: BTreeMap<String, FieldValue>,
}

#[derive(Debug, Clone)]
pub struct CreateOutcome {
    pub snapshot: ProjectSnapshot,
    pub created: TaskRef,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct UpdateOutcome {
    pub snapshot: ProjectSnapshot,
    pub written: Task,
    pub detail: TaskDetailData,
    pub pre_revision: Revision,
    pub warnings: Vec<String>,
    pub(crate) can_undo_known: bool,
}

#[derive(Debug, Clone)]
pub struct UndoOutcome {
    pub change: UndoneChange,
    // Why `snapshot` holds no tasks: the undo is done, but what it left could not be read.
    pub not_refreshed: Option<String>,
    pub snapshot: ProjectSnapshot,
    // The tasks from before the undo that it changed or removed, by UID.
    pub changed: Vec<String>,
    pub confirmed_after_lost_reply: bool,
    pub field_labels: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteUndoBinding {
    pub local_project_id: String,
    pub server_url: String,
    pub remote_project_id: String,
    pub actor_id: String,
    pub binding: Option<String>,
    pub outbox_target: Option<cadet_app::outbox::OutboxProject>,
    pub token_fingerprint: Option<TokenFingerprint>,
    pub command_id: TaskUid,
    pub op_id: String,
    pub preview_token: String,
}

impl RemoteUndoBinding {
    pub fn matches_snapshot(&self, snap: &ProjectSnapshot) -> bool {
        if snap.project.backend != BackendKind::Remote
            || !snap.can_undo
            || snap.project.url.as_deref() != Some(self.server_url.as_str())
            || snap.project.remote_id() != self.remote_project_id
        {
            return false;
        }
        if self.binding.is_some()
            && snap.binding().is_some()
            && self.binding.as_deref() != snap.binding()
        {
            return false;
        }
        let current_outbox = snap.outbox_target();
        if let (Some(expected), Some(current)) =
            (self.outbox_target.as_ref(), current_outbox.as_ref())
        {
            return expected == current;
        }
        self.token_fingerprint == snap.token_fingerprint()
    }
}

// Nothing was changed. `change` is what undo would take back, past `refusal` if there is one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoQuestion {
    pub project_name: String,
    pub change: UndoneChange,
    pub made_here: bool,
    pub refusal: Option<String>,
    pub remote: Option<RemoteUndoBinding>,
    pub field_labels: BTreeMap<String, String>,
}

fn field_label_map(cfg: &ProjectConfig) -> BTreeMap<String, String> {
    cfg.fields
        .iter()
        .map(|def| (def.name.clone(), def.display_name().to_string()))
        .collect()
}

#[derive(Debug, Clone)]
pub enum UndoAnswer {
    Done(Box<UndoOutcome>),
    Ask(Box<UndoQuestion>),
}

#[derive(Debug)]
struct OwnWrite {
    project_id: String,
    // `None` for a change that is not in the history.
    id: Option<String>,
    order: u64,
}

// The changes made through one service and its clones, oldest first by user issue order.
#[derive(Debug, Clone, Default)]
struct OwnWrites(Arc<Mutex<Vec<OwnWrite>>>);

impl OwnWrites {
    fn lock(&self) -> MutexGuard<'_, Vec<OwnWrite>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn add(&self, project_id: &str, write: LastWrite, order: u64) {
        let id = match write {
            LastWrite::Recorded(id) => Some(id),
            LastWrite::Unrecorded | LastWrite::NoHistory => None,
        };
        let mut writes = self.lock();
        let pos = writes.partition_point(|own| own.order <= order);
        writes.insert(
            pos,
            OwnWrite {
                project_id: project_id.to_string(),
                id,
                order,
            },
        );
    }

    fn contains(&self, project_id: &str, id: &str) -> bool {
        let is_it = |own: &OwnWrite| own.project_id == project_id && own.id.as_deref() == Some(id);
        self.lock().iter().any(is_it)
    }

    fn last_id(&self, project_id: &str) -> Option<String> {
        let writes = self.lock();
        let last = writes.iter().rfind(|own| own.project_id == project_id)?;
        last.id.clone()
    }

    // Undo has passed every change that was not recorded, and the one with this id.
    fn remove_undone(&self, project_id: &str, id: &str) {
        let mut writes = self.lock();
        while let Some(at) = writes.iter().rposition(|own| own.project_id == project_id)
            && writes[at].id.as_deref().is_none_or(|own| own == id)
        {
            let was_undone = writes.remove(at).id.is_some();
            if was_undone {
                break;
            }
        }
    }

    fn remove_last_for_project(&self, project_id: &str) {
        let mut writes = self.lock();
        if let Some(at) = writes.iter().rposition(|own| own.project_id == project_id) {
            writes.remove(at);
        }
    }
}

#[derive(Debug, Clone)]
pub struct MoveOutcome {
    pub snapshot: ProjectSnapshot,
    pub detail: Option<TaskDetailData>,
    pub pre_revision: Revision,
    pub unblocked: Vec<TaskKey>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct AdoptOutcome {
    pub snapshot: ProjectSnapshot,
    pub adopted: usize,
    pub held: usize,
    pub message: String,
    pub warnings: Vec<String>,
}

// What a person did to the tags of a task, whatever others did to them since.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagChange {
    pub add: Vec<String>,
    pub remove: Vec<String>,
}

impl TagChange {
    pub fn between(before: &[String], after: &BTreeSet<String>) -> Self {
        let missing = |tag: &&String| !before.contains(tag);
        Self {
            add: after.iter().filter(missing).cloned().collect(),
            remove: before
                .iter()
                .filter(|tag| !after.contains(*tag))
                .cloned()
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.add.is_empty() && self.remove.is_empty()
    }

    pub(crate) fn apply(&self, tags: &[String]) -> Vec<String> {
        let kept = tags.iter().filter(|tag| !self.remove.contains(tag));
        let added = self.add.iter().filter(|tag| !tags.contains(tag));
        kept.chain(added).cloned().collect()
    }
}

pub(crate) fn needed_edit(changes: &TaskChanges, tags: &TagChange) -> Option<Capability> {
    if !tags.is_empty() {
        let is_alone = changes.edit_capability().is_none() && changes.state.is_none();
        return Some(if is_alone {
            Capability::EditTags
        } else {
            Capability::Edit
        });
    }
    changes
        .edit_capability()
        .or_else(|| changes.state.is_none().then_some(Capability::Edit))
}

pub fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

pub fn today_from_ms(ms: i64) -> jiff::civil::Date {
    jiff::Timestamp::from_millisecond(ms)
        .unwrap_or_else(|_| jiff::Timestamp::now())
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .date()
}

pub fn today_local() -> jiff::civil::Date {
    today_from_ms(now_ms())
}

pub fn project_display_name(project: &Project, config: Option<&ProjectConfig>) -> String {
    with_source(project, project_short_name(project, config))
}

fn with_source(project: &Project, name: String) -> String {
    match &project.source {
        Some(source) => format!("{name} · {source}"),
        None => name,
    }
}

// Without the source, for a place that already names it.
pub fn project_short_name(project: &Project, config: Option<&ProjectConfig>) -> String {
    config
        .map(|cfg| cfg.name.as_str())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(match project.source {
            Some(_) => project.remote_id(),
            None => project.id.as_str(),
        })
        .to_string()
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CrashMoment {
    Before,
    During,
    After,
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct CrashPlan {
    pub moment: CrashMoment,
    pub project_id: Option<String>,
    pub message: String,
    pub fired: bool,
    pub write_count: Arc<AtomicUsize>,
}

#[cfg(test)]
type AfterReconcileCallback = Box<dyn FnMut(&str) + Send>;

#[cfg(test)]
#[derive(Clone, Default)]
struct AfterReconcileHook(Arc<Mutex<Option<AfterReconcileCallback>>>);

#[cfg(test)]
impl fmt::Debug for AfterReconcileHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AfterReconcileHook(..)")
    }
}

pub fn default_adapters() -> AdapterRegistry {
    #[cfg(feature = "fixture-adapter")]
    {
        AdapterRegistry::with_fixture()
    }
    #[cfg(not(feature = "fixture-adapter"))]
    {
        AdapterRegistry::default()
    }
}

#[derive(Debug, Clone)]
struct TaskTarget {
    project: Project,
    binding: Option<String>,
    token_fingerprint: Option<TokenFingerprint>,
}

#[derive(Debug, Clone)]
pub struct CadetService {
    cadet_home: PathBuf,
    adapters: AdapterRegistry,
    own_writes: OwnWrites,
    lock_wait_limit: Option<Duration>,
    index_init: Arc<Mutex<bool>>,
    task_target: Option<TaskTarget>,
    #[cfg(test)]
    crash_plan: Arc<Mutex<Option<CrashPlan>>>,
    #[cfg(test)]
    after_reconcile_hook: AfterReconcileHook,
}

pub(crate) struct WorkspaceMeta {
    pub reg: Option<Registry>,
    pub local_slots: Vec<(usize, Project)>,
    pub base_snapshot: WorkspaceSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Project,
    Read,
    Write,
}

struct Opened {
    app: Option<App>,
    remote: Option<RemoteMetadata>,
    capabilities: SourceCapabilities,
    token_fingerprint: Option<TokenFingerprint>,
    names: ProjectNames,
    project: Project,
    binding: Option<String>,
    reg: Registry,
    adapters: AdapterRegistry,
    local_config: Option<ProjectConfig>,
    md_filter: TaskPathFilter,
    stamp_before_cfg: Option<DbStamp>,
    md_stamp_before: Option<Arc<MarkdownStamp>>,
    warnings: Vec<String>,
    own_writes: OwnWrites,
    write_order: u64,
    _lock: File,
}

// Here and not in each command, so that one that fails after its write is noted too.
impl Drop for Opened {
    fn drop(&mut self) {
        if let Some(app) = self.app.as_ref()
            && let Some(write) = app.last_write()
        {
            self.own_writes
                .add(&self.project.id, write, self.write_order);
        }
    }
}

impl Opened {
    fn app(&self) -> &App {
        self.app.as_ref().expect("app closed before use")
    }

    fn close_app(&mut self) {
        if let Some(app) = self.app.take() {
            if let Some(write) = app.last_write() {
                self.own_writes
                    .add(&self.project.id, write, self.write_order);
            }
            drop(app);
        }
    }

    fn db_stamp(&self) -> Option<DbStamp> {
        let after = db_stamp_for_project(&self.project)?;
        Some(match &self.stamp_before_cfg {
            Some(before) => after.with_config_from(before),
            None => after,
        })
    }

    fn refresh_md_stamp_before_reconcile(&mut self) {
        let Some(fresh) = md_stamp_for_project(&self.project, self.md_filter.clone()) else {
            return;
        };
        self.md_stamp_before = Some(match self.md_stamp_before.as_deref() {
            Some(earlier) => Arc::new(Arc::unwrap_or_clone(fresh).with_config_from(earlier)),
            None => fresh,
        });
    }

    fn is_remote(&self) -> bool {
        self.project.backend == BackendKind::Remote
    }

    fn remote_identity(&self) -> Result<Option<String>, ServiceError> {
        let Some(remote) = &self.remote else {
            return Ok(None);
        };
        remote
            .server_identity()
            .map_err(|err| self.error(Step::Project, err.into()))
    }

    fn display_error(&self, err: AppError) -> AppError {
        match err {
            AppError::Refused(ref message)
            | AppError::Backend(BackendError::Refused(ref message))
                if message.starts_with("parent task ") && message.ends_with(" does not exist") =>
            {
                AppError::Refused(
                    "The selected parent is no longer available. Choose another task.".into(),
                )
            }
            AppError::Backend(BackendError::Refused(message))
                if message.starts_with("cannot delete ")
                    || message.starts_with("cannot close ")
                    || message.contains("parent")
                    || message.contains("sub-task") =>
            {
                AppError::Refused(self.names.display_hierarchy_refusal(&message))
            }
            other => self.names.display_error(other),
        }
    }

    fn error(&self, step: Step, err: AppError) -> ServiceError {
        service_error(&self.project, step, self.display_error(err))
    }

    fn config(&self) -> Result<ProjectConfig, ServiceError> {
        if let Some(config) = &self.local_config {
            return Ok(config.clone());
        }
        self.app()
            .load_cached_project()
            .or_else(|_| self.app().load_project())
            .map_err(|err| self.error(Step::Project, err))
    }

    fn keep_warnings(&mut self) {
        self.warnings.extend(self.app().drain_warnings());
    }

    fn reconcile(&mut self) -> Result<ReconcileReport, ServiceError> {
        let report = self
            .app()
            .reconcile(now_ms())
            .map_err(|err| self.error(Step::Project, err))?;
        self.keep_warnings();
        Ok(report)
    }

    fn revision_of(&self, key: &TaskKey) -> Result<Revision, ServiceError> {
        self.app()
            .get_by_key(key)
            .map(|task| revision(&task))
            .map_err(|err| self.error(Step::Read, err))
    }

    // A write that saved but could not refresh the cache would show the old task until the next
    // refresh. When an authoritative post-write refresh succeeded, keep the provider's result.
    fn remember_written(&mut self, task: &Task) {
        if !self.is_remote() || self.app().cache_refreshed() {
            return;
        }
        let cached = self.app().cached_detail(&task.uid);
        if !cached.is_ok_and(|cached| revision(&cached.task) == revision(task))
            && let Err(err) = self.app().cache_written(task)
        {
            self.warnings
                .push(format!("change saved, but it could not be cached: {err}"));
        }
    }

    fn detail(&self, config: ProjectConfig, uid: &TaskUid) -> Result<TaskDetailData, ServiceError> {
        if !self.is_remote() {
            return build_detail(&self.project, &self.names, config, self.app(), uid);
        }
        let task = self
            .app()
            .get_by_uid(uid)
            .map_err(|err| self.error(Step::Read, err))?
            .ok_or(ServiceError::TaskGone)?;
        Ok(self.detail_of(config, task))
    }

    fn can_undo_known(&self) -> Option<bool> {
        if self.is_remote() {
            self.remote
                .as_ref()
                .map_or(Some(false), RemoteMetadata::cached_supports_remote_undo)
        } else {
            Some(self.app().can_undo())
        }
    }

    fn can_undo(&self) -> bool {
        self.can_undo_known().unwrap_or(false)
    }

    fn detail_of(&self, config: ProjectConfig, task: Task) -> TaskDetailData {
        let dependencies = if self.is_remote() {
            self.app().cached_task_dependencies(&task)
        } else {
            self.app().task_dependencies(&task)
        }
        .unwrap_or_default();
        let outbox_target = self
            .is_remote()
            .then(|| task_queue::cached_target(&self.reg, &self.project, &self.adapters))
            .flatten();
        detail_data(
            self.app(),
            &self.names,
            &self.project,
            self.is_remote().then(|| self.binding.clone()).flatten(),
            self.token_fingerprint,
            outbox_target,
            config,
            task,
            dependencies,
            self.can_undo(),
        )
    }

    // For the task just written, whose content is already at hand for a remote project.
    fn written_detail(
        &self,
        config: ProjectConfig,
        uid: &TaskUid,
        written: Option<Task>,
    ) -> Result<TaskDetailData, ServiceError> {
        match written {
            Some(task) if self.is_remote() => Ok(self.detail_of(config, task)),
            _ => self.detail(config, uid),
        }
    }

    fn snapshot(
        mut self,
        config: ProjectConfig,
        report: &ReconcileReport,
        today: jiff::civil::Date,
    ) -> ProjectSnapshot {
        if !self.is_remote() {
            let extra_warnings = std::mem::take(&mut self.warnings);
            let mut snapshot = snapshot_from_app(
                &self.project,
                &self.names,
                config,
                self.app(),
                report,
                today,
                extra_warnings,
            );
            // Close the SQLite connection while holding `_lock` so the stamp sees the checkpointed files.
            self.close_app();
            snapshot.db_stamp = self.db_stamp();
            snapshot.md_stamp = self.md_stamp_before.clone();
            return snapshot;
        }
        let can_undo = self.can_undo();
        self.keep_warnings();
        self.warnings.extend(reconcile_warnings(report));
        let mut snapshot = match self.app().cached_list() {
            Ok(list) => cached_rows(
                self.app(),
                &self.project,
                &self.names,
                list,
                ProjectAccess::Listed,
                self.capabilities,
                self.binding.clone(),
                self.token_fingerprint,
                today,
            ),
            Err(err) => error_snapshot(&self.project, Some(config), err.to_string()),
        };
        let storage = self
            .remote
            .as_ref()
            .and_then(RemoteMetadata::server_storage)
            .or_else(|| {
                self.project
                    .source
                    .is_some()
                    .then(|| cached_project_storage(&self.reg, &self.project))
                    .flatten()
            });
        if self.project.source.is_none()
            && let Ok(index) = SqliteIndex::open(&self.reg.index_path())
        {
            let _ = index.record_remote_storage(&self.project.id, storage.map(StorageKind::as_str));
        }
        if let Some(remote) = snapshot.remote.as_mut() {
            remote.storage = storage;
        }
        snapshot.can_undo = can_undo;
        self.warnings.extend(snapshot.warnings);
        snapshot.warnings = dedup_warnings(std::mem::take(&mut self.warnings));
        snapshot.reconciled_clean = is_clean(report);
        snapshot
    }

    fn written_snapshot(
        self,
        config: ProjectConfig,
        report: &ReconcileReport,
        today: jiff::civil::Date,
    ) -> ProjectSnapshot {
        if !self.is_remote() {
            return self.snapshot(config, report, today);
        }
        let (reg, adapters) = (self.reg.clone(), self.adapters.clone());
        task_queue::decorate(&reg, self.snapshot(config, report, today), &adapters, today)
    }
}

fn remote_undone_change(
    names: &ProjectNames,
    id: String,
    at: jiff::Timestamp,
    changes: Vec<String>,
    keys: Vec<TaskKey>,
    tasks: Vec<RemoteUndoTask>,
) -> UndoneChange {
    UndoneChange {
        id,
        at,
        changes,
        keys: keys
            .into_iter()
            .map(|k| names.client_key(&k).into_owned())
            .collect(),
        tasks: tasks
            .into_iter()
            .map(|t| UndoneTask {
                key: names.client_key(&t.key).into_owned(),
                title: t.title,
                effect: match t.effect {
                    RemoteUndoEffect::Removed => UndoEffect::Removed,
                    RemoteUndoEffect::Restored => UndoEffect::Restored,
                    RemoteUndoEffect::Changed { values, body } => {
                        UndoEffect::Changed { values, body }
                    }
                },
            })
            .collect(),
        overwrites: Vec::new(),
        newer_version: 0,
    }
}

pub(crate) fn db_stamp_for_project(project: &Project) -> Option<DbStamp> {
    if project.backend != BackendKind::LocalDb {
        return None;
    }
    let place = project.place()?;
    Some(DbStamp::read(&place.store, &place.config))
}

fn md_config_facts_for_project(project: &Project) -> Option<EntryFacts> {
    if project.backend != BackendKind::Markdown {
        return None;
    }
    let root = project.path.as_deref()?;
    MarkdownStamp::read_config_facts(root)
}

pub(crate) fn md_stamp_for_project(
    project: &Project,
    filter: TaskPathFilter,
) -> Option<Arc<MarkdownStamp>> {
    if project.backend != BackendKind::Markdown {
        return None;
    }
    let root = project.path.as_deref()?;
    Some(Arc::new(MarkdownStamp::read_with_filter(root, filter)))
}

fn md_stamp_with_config(
    project: &Project,
    filter: TaskPathFilter,
    config_before: Option<EntryFacts>,
) -> Option<Arc<MarkdownStamp>> {
    if project.backend != BackendKind::Markdown {
        return None;
    }
    let root = project.path.as_deref()?;
    Some(Arc::new(
        MarkdownStamp::read_with_filter(root, filter).with_config_facts(config_before),
    ))
}

pub(crate) fn lock_busy_snapshot(project: &Project, detail: impl Into<String>) -> ProjectSnapshot {
    ProjectSnapshot {
        lock_busy: true,
        ..error_snapshot(project, None, detail.into())
    }
}

fn is_clean(report: &ReconcileReport) -> bool {
    report.scan_rejected.is_none()
        && report.held_from_list == 0
        && !report.incomplete_scan
        && report.partial_reason.is_none()
}

fn service_error(project: &Project, step: Step, err: AppError) -> ServiceError {
    if project.backend == BackendKind::Remote
        && let AppError::Backend(cause) = &err
    {
        if let Some(problem) = RemoteProblem::from_backend(project, cause, step == Step::Project) {
            let may_be_saved = problem.may_be_saved
                || (step == Step::Write && problem.kind == ProblemKind::Unreachable);
            return ServiceError::Remote {
                may_be_saved,
                problem,
            };
        }
        if matches!(cause, BackendError::NotFound) {
            return ServiceError::TaskGone;
        }
    }
    err.into()
}

impl CadetService {
    pub fn new(cadet_home: PathBuf) -> Self {
        Self::with_adapters(cadet_home, default_adapters())
    }

    pub fn with_adapters(cadet_home: PathBuf, adapters: AdapterRegistry) -> Self {
        Self {
            cadet_home,
            adapters,
            own_writes: OwnWrites::default(),
            lock_wait_limit: None,
            index_init: Arc::default(),
            task_target: None,
            #[cfg(test)]
            crash_plan: Arc::default(),
            #[cfg(test)]
            after_reconcile_hook: AfterReconcileHook::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_after_reconcile_hook(&self, hook: impl FnMut(&str) + Send + 'static) {
        *self
            .after_reconcile_hook
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(hook));
    }

    pub fn adapters(&self) -> &AdapterRegistry {
        &self.adapters
    }

    fn require_capability(
        &self,
        reg: &Registry,
        project: &Project,
        capability: Capability,
    ) -> Result<(), ServiceError> {
        require_project_capability_with_adapters(reg, project, capability, &self.adapters)
            .map_err(|err| ServiceError::remote(RemoteProblem::from(err)))
    }

    // Concurrent opens of a brand-new index.db can race on initial WAL mode setup.
    fn ensure_index_ready(&self, reg: &Registry) -> Result<(), ServiceError> {
        let path = reg.index_path();
        let mut ready = self.index_init.lock().unwrap_or_else(|e| e.into_inner());
        if *ready && path.exists() {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| {
                ServiceError::Message(format!(
                    "failed to prepare index directory {}: {err}",
                    parent.display()
                ))
            })?;
        }
        cadet_store_sqlite::SqliteIndex::open(&path).map_err(|err| {
            ServiceError::Message(format!("failed to open index {}: {err}", path.display()))
        })?;
        *ready = true;
        Ok(())
    }

    pub fn with_lock_wait_limit(mut self, limit: Duration) -> Self {
        self.lock_wait_limit = Some(limit);
        self
    }

    #[cfg(test)]
    pub(crate) fn set_crash_plan(&self, plan: Option<CrashPlan>) {
        *self.crash_plan.lock().unwrap_or_else(|e| e.into_inner()) = plan;
    }

    #[cfg(test)]
    fn maybe_crash(&self, moment: CrashMoment, project_id: &str) {
        let panic_msg = {
            let mut guard = self.crash_plan.lock().unwrap_or_else(|e| e.into_inner());
            let Some(plan) = guard.as_mut() else {
                return;
            };
            if plan
                .project_id
                .as_deref()
                .is_some_and(|id| id != project_id)
            {
                return;
            }
            if moment == CrashMoment::During {
                plan.write_count.fetch_add(1, Ordering::SeqCst);
            }
            if !plan.fired && plan.moment == moment {
                plan.fired = true;
                Some(plan.message.clone())
            } else {
                None
            }
        };
        if let Some(msg) = panic_msg {
            panic!("{msg}");
        }
    }

    pub fn cadet_home(&self) -> &Path {
        &self.cadet_home
    }

    pub(crate) fn load_workspace_meta(&self, today: jiff::civil::Date) -> WorkspaceMeta {
        let reg = match Registry::load_from(self.cadet_home.clone()) {
            Ok(reg) => reg,
            Err(err) => {
                return WorkspaceMeta {
                    reg: None,
                    local_slots: Vec::new(),
                    base_snapshot: WorkspaceSnapshot {
                        cadet_home: self.cadet_home.clone(),
                        registry_error: Some(format!("failed to load registry: {err}")),
                        ..Default::default()
                    },
                };
            }
        };
        let mut local_slots = Vec::new();
        let mut projects: Vec<ProjectSnapshot> = Vec::with_capacity(reg.projects.len());
        for (idx, project) in reg.projects.iter().enumerate() {
            match project.backend {
                BackendKind::Remote => {
                    let capabilities =
                        project_capabilities_with_adapters(&reg, project, &self.adapters)
                            .unwrap_or_else(|_| SourceCapabilities::read_only());
                    projects.push(cached_snapshot(
                        &reg,
                        project,
                        true,
                        None,
                        ProjectAccess::Listed,
                        capabilities,
                        Some(reg.project_location(project)),
                        &self.adapters,
                        today,
                    ));
                }
                _ => {
                    local_slots.push((idx, project.clone()));
                    projects.push(ProjectSnapshot {
                        error: None,
                        ..error_snapshot(project, None, String::new())
                    });
                }
            }
        }
        let (known, known_error) = match known_sources_with_adapters(&reg, &self.adapters) {
            Ok(known) => (known, None),
            Err(err) => (Vec::new(), Some(err.to_string())),
        };
        let mut sources = Vec::new();
        for known in known {
            let load = source_load(&reg, known, &self.adapters, today);
            sources.push(load.source);
            projects.extend(load.projects);
        }
        let pending_external_edits = Draft::pending_edits(&self.cadet_home)
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        let base_snapshot = WorkspaceSnapshot {
            cadet_home: self.cadet_home.clone(),
            default_project: reg.default.clone(),
            global_due_default: reg.defaults.due.clone(),
            projects,
            sources,
            sources_error: reg.sources_error.clone().or(known_error),
            registry_error: None,
            pending_external_edits,
        };
        WorkspaceMeta {
            reg: Some(reg),
            local_slots,
            base_snapshot,
        }
    }

    // Asks no source: their projects come from the last known state.
    pub fn load_workspace(&self, today: jiff::civil::Date) -> WorkspaceSnapshot {
        let mut meta = self.load_workspace_meta(today);
        let Some(reg) = meta.reg.as_ref() else {
            return meta.base_snapshot;
        };
        let ts = now_ms();
        for (slot, project) in meta.local_slots {
            meta.base_snapshot.projects[slot] =
                self.load_project_with_reg(reg, &project, today, ts);
        }
        meta.base_snapshot
    }

    pub fn load_cached_eligibility(
        &self,
        project_id: &str,
    ) -> Result<BTreeMap<String, CachedTaskEligibility>, ServiceError> {
        let (reg, project) = self.find_project(project_id)?;
        let Some(app) = open_cached_with_adapters(&reg, &project, &self.adapters)
            .map_err(|err| ServiceError::Message(err.to_string()))?
        else {
            return Ok(BTreeMap::new());
        };
        let list = app
            .cached_list()
            .map_err(|err| ServiceError::Message(err.to_string()))?;
        let mut progress = progress(&app, &list.tasks)
            .map_err(|err| ServiceError::Message(format!("Could not read sub-tasks: {err}")))?;
        let depends_by_uid: BTreeMap<String, Vec<String>> = list
            .tasks
            .into_iter()
            .map(|t| (t.uid, t.depends_on))
            .collect();
        let names = ProjectNames::new(&reg, &project.id);
        Ok(list
            .eligibility
            .into_iter()
            .map(|(uid, mut eligibility)| {
                names.display_dependencies(&mut eligibility.waits);
                let depends_on = depends_by_uid.get(&uid).cloned().unwrap_or_default();
                let count = progress.remove(&uid);
                (
                    uid,
                    CachedTaskEligibility {
                        progress: count,
                        depends_on,
                        eligibility,
                    },
                )
            })
            .collect())
    }

    pub fn load_project(
        &self,
        project_id: &str,
        today: jiff::civil::Date,
    ) -> Result<ProjectSnapshot, ServiceError> {
        self.load_project_with_limit(project_id, today, None, |_| {})
    }

    pub(crate) fn load_project_with_limit(
        &self,
        project_id: &str,
        today: jiff::civil::Date,
        lock_limit: Option<Duration>,
        on_wait: impl FnOnce(Duration),
    ) -> Result<ProjectSnapshot, ServiceError> {
        let (reg, project) = self.find_project(project_id)?;
        Ok(match project.backend {
            BackendKind::Remote => self.refresh_remote(&reg, &project, today),
            _ => self.load_local_project_with_limit(
                &reg,
                &project,
                today,
                now_ms(),
                lock_limit,
                on_wait,
            ),
        })
    }

    fn refresh_remote(
        &self,
        reg: &Registry,
        project: &Project,
        today: jiff::civil::Date,
    ) -> ProjectSnapshot {
        let refreshed = self.open_in(reg, project, &|_| {}).and_then(|mut opened| {
            let report = opened.reconcile()?;
            let config = opened.config()?;
            let observed = if report.scan_rejected.is_some() {
                None
            } else if !opened.capabilities.supports(Capability::Outbox) {
                Some((None, false))
            } else {
                let supported = if opened.app().supports_queued_writes() {
                    Some(true)
                } else {
                    match opened.app().load_project() {
                        Ok(_) => Some(opened.app().supports_queued_writes()),
                        Err(_) => None,
                    }
                };
                match supported {
                    Some(supported) => Some((opened.remote_identity()?, supported)),
                    None => None,
                }
            };
            let auth_fingerprint = opened.token_fingerprint;
            let snapshot = opened.snapshot(config, &report, today);
            Ok(match (observed, auth_fingerprint) {
                (Some((identity, supported)), Some(fingerprint)) => task_queue::observe(
                    reg,
                    snapshot,
                    identity.as_deref(),
                    supported,
                    fingerprint,
                    &self.adapters,
                    today,
                ),
                _ => task_queue::decorate(reg, snapshot, &self.adapters, today),
            })
        });
        refreshed.unwrap_or_else(|err| {
            let (listed, access, capabilities) = self.cached_remote_meta(reg, project);
            let mut snapshot = cached_snapshot(
                reg,
                project,
                listed,
                cached_project_storage(reg, project),
                access,
                capabilities,
                Some(reg.project_location(project)),
                &self.adapters,
                today,
            );
            match (err, snapshot.remote.as_mut()) {
                (ServiceError::Remote { problem, .. }, Some(remote)) => {
                    remote.problem = Some(problem);
                }
                (err, _) => snapshot.error = Some(err.to_string()),
            }
            snapshot
        })
    }

    pub(super) fn cached_remote_meta(
        &self,
        reg: &Registry,
        project: &Project,
    ) -> (bool, ProjectAccess, SourceCapabilities) {
        if let Some(source_name) = project.source.as_deref()
            && let Ok(known) = known_sources_with_adapters(reg, &self.adapters)
            && let Some(known_proj) = known
                .into_iter()
                .find(|s| s.name == source_name)
                .and_then(|s| s.projects.into_iter().find(|p| p.project.id == project.id))
        {
            return (
                known_proj.listed,
                known_proj.access,
                known_proj.capabilities,
            );
        }
        let capabilities = project_capabilities_with_adapters(reg, project, &self.adapters)
            .unwrap_or_else(|_| SourceCapabilities::read_only());
        (true, ProjectAccess::Listed, capabilities)
    }

    pub fn refresh_source(
        &self,
        name: &str,
        today: jiff::civil::Date,
        warn: &dyn Fn(&str),
    ) -> Result<SourceLoad, RemoteProblem> {
        #[cfg(test)]
        self.maybe_crash(CrashMoment::Before, name);
        let reg = self.registry()?;
        cadet_sources::refresh_source_with_adapters(&reg, name, now_ms(), &self.adapters, warn)?;
        let known = known_sources_with_adapters(&reg, &self.adapters)?
            .into_iter()
            .find(|known| known.name == name)
            .ok_or_else(|| SourceError::Config(format!("unknown source `{name}`")))?;
        Ok(source_load(&reg, known, &self.adapters, today))
    }

    pub fn save_source(&self, form: SourceForm, warn: &dyn Fn(&str)) -> Result<(), RemoteProblem> {
        self.save_source_if(form, || true, warn).map(drop)
    }

    // Asks the source first. `may_save` has the last word, and `false` means nothing was kept.
    pub fn save_source_if(
        &self,
        form: SourceForm,
        may_save: impl FnOnce() -> bool,
        warn: &dyn Fn(&str),
    ) -> Result<bool, RemoteProblem> {
        let mut reg = self.registry()?;
        let kind = if form.kind.trim().is_empty() {
            "cadet".to_string()
        } else {
            form.kind
        };
        let config = SourceConfig {
            kind,
            url: Some(form.url),
            account: form.account,
            projects: form.projects,
            exclude: form.exclude,
            token_env: form.token_env,
            renames: Default::default(),
        };
        let checked = cadet_sources::check_source_with_adapters(
            &reg,
            &form.name,
            config,
            form.token.map(|token| token.reveal()),
            form.replace,
            &self.adapters,
            warn,
        )?;
        if !may_save() {
            return Ok(false);
        }
        mark_write_started();
        cadet_sources::save_source(&mut reg, &checked, now_ms())?;
        Ok(true)
    }

    pub fn remove_source(&self, name: &str) -> Result<(), RemoteProblem> {
        let mut reg = self.registry()?;
        mark_write_started();
        cadet_sources::remove_source(&mut reg, name, |_, _| {})?;
        Ok(())
    }

    fn registry(&self) -> Result<Registry, RemoteProblem> {
        Registry::load_from(self.cadet_home.clone())
            .map_err(|err| RemoteProblem::new(ProblemKind::Config, err.to_string()))
    }

    pub fn load_task_detail(
        &self,
        project_id: &str,
        uid: &str,
    ) -> Result<TaskDetailData, ServiceError> {
        self.load_task_detail_with_wait(project_id, uid, &|_| {})
    }

    pub(crate) fn load_task_detail_with_wait(
        &self,
        project_id: &str,
        uid: &str,
        on_lock_wait: &dyn Fn(&str),
    ) -> Result<TaskDetailData, ServiceError> {
        let task_uid = parse_uid(uid)?;
        let opened = self.open_for_read(project_id, on_lock_wait)?;
        opened.detail(opened.config()?, &task_uid)
    }

    pub fn load_cached_detail(
        &self,
        project_id: &str,
        uid: &str,
    ) -> Result<TaskDetailData, ServiceError> {
        let task_uid = parse_uid(uid)?;
        let (reg, project) = self.find_project(project_id)?;
        let app = open_cached_with_adapters(&reg, &project, &self.adapters)
            .map_err(|err| ServiceError::Message(err.to_string()))?
            .ok_or(ServiceError::TaskGone)?;
        if let Some(result) = task_queue::detail(&reg, &project, &app, &task_uid, &self.adapters) {
            return result;
        }
        let cached = app
            .cached_detail(&task_uid)
            .map_err(|err| service_error(&project, Step::Read, err))?;
        let is_remote = project.backend == BackendKind::Remote;
        Ok(detail_data(
            &app,
            &ProjectNames::new(&reg, &project.id),
            &project,
            is_remote.then(|| reg.project_location(&project)),
            is_remote
                .then(|| cadet_sources::token_fingerprint(&reg, &project).ok())
                .flatten(),
            is_remote
                .then(|| task_queue::cached_target(&reg, &project, &self.adapters))
                .flatten(),
            cached.config,
            cached.task,
            cached.dependencies,
            false,
        ))
    }

    pub fn create_task(
        &self,
        project_id: &str,
        draft: CreateDraft,
        today: jiff::civil::Date,
    ) -> Result<CreateOutcome, ServiceError> {
        self.create_task_with_wait(project_id, draft, today, &|_| {})
    }

    pub(crate) fn create_task_with_wait(
        &self,
        project_id: &str,
        draft: CreateDraft,
        today: jiff::civil::Date,
        on_lock_wait: &dyn Fn(&str),
    ) -> Result<CreateOutcome, ServiceError> {
        let (reg, project) = self.find_project(project_id)?;
        self.require_capability(&reg, &project, Capability::Create)?;
        if draft.parent.is_some() {
            self.require_capability(&reg, &project, Capability::ChangeParent)?;
        }
        let mut opened = self.open_in(&reg, &project, on_lock_wait)?;
        let report = opened.reconcile()?;
        let cfg = opened.config()?;
        let uid = draft.uid.clone();
        let task_draft =
            prepare_task_draft(draft, &cfg, opened.reg.defaults.due.as_deref(), today)?;
        #[cfg(test)]
        self.maybe_crash(CrashMoment::Before, project_id);
        mark_write_started();
        let task = match uid {
            Some(uid) => opened
                .app()
                .add_with_uid(task_draft, uid)
                .map(|outcome| outcome.task),
            None => opened.app().add_with(task_draft),
        }
        .map_err(|err| opened.error(Step::Write, err))?;
        #[cfg(test)]
        self.maybe_crash(CrashMoment::During, project_id);
        opened.keep_warnings();
        opened.remember_written(&task);
        let created = TaskRef {
            project_id: opened.project.id.clone(),
            uid: task.uid.as_str().to_string(),
            key: opened.names.client_key(&task.key).into_owned(),
        };
        let snapshot = opened.written_snapshot(cfg, &report, today);
        #[cfg(test)]
        self.maybe_crash(CrashMoment::After, project_id);
        Ok(CreateOutcome {
            warnings: snapshot.warnings.clone(),
            snapshot,
            created,
        })
    }

    pub fn update_task(
        &self,
        project_id: &str,
        uid: &str,
        expected_revision: &Revision,
        changes: TaskChanges,
        today: jiff::civil::Date,
    ) -> Result<UpdateOutcome, ServiceError> {
        self.update_task_with_wait(
            project_id,
            uid,
            expected_revision,
            None,
            None,
            changes,
            today,
            &|_| {},
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn update_task_with_wait(
        &self,
        project_id: &str,
        uid: &str,
        expected_revision: &Revision,
        expected_title: Option<&str>,
        expected_body: Option<&str>,
        changes: TaskChanges,
        today: jiff::civil::Date,
        on_lock_wait: &dyn Fn(&str),
    ) -> Result<UpdateOutcome, ServiceError> {
        let task_uid = parse_uid(uid)?;
        let changes = checked_changes(changes, today)?;
        let (reg, project) = self.find_project(project_id)?;
        if changes.state.is_some() {
            self.require_capability(&reg, &project, Capability::ChangeState)?;
        }
        if let Some(needed) = needed_edit(&changes, &TagChange::default()) {
            self.require_capability(&reg, &project, needed)?;
        }
        let opened = self.open_in(&reg, &project, on_lock_wait)?;
        let cfg = opened.config()?;
        #[cfg(test)]
        self.maybe_crash(CrashMoment::Before, project_id);
        mark_write_started();
        let updated_task = opened.update(
            &task_uid,
            expected_revision,
            expected_title,
            expected_body,
            None,
            changes,
        )?;
        #[cfg(test)]
        self.maybe_crash(CrashMoment::During, project_id);
        let outcome = opened.updated(cfg, updated_task, expected_revision.clone(), today);
        #[cfg(test)]
        self.maybe_crash(CrashMoment::After, project_id);
        Ok(outcome)
    }

    // For changes that do not depend on what the user saw: `changes` without its tags, and `tags`.
    pub fn change_task(
        &self,
        project_id: &str,
        uid: &str,
        changes: TaskChanges,
        tags: &TagChange,
        today: jiff::civil::Date,
    ) -> Result<UpdateOutcome, ServiceError> {
        self.change_task_with_wait(project_id, uid, changes, tags, &[], today, &|_| {})
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn change_task_with_wait(
        &self,
        project_id: &str,
        uid: &str,
        changes: TaskChanges,
        tags: &TagChange,
        seen_priorities: &[Priority],
        today: jiff::civil::Date,
        on_lock_wait: &dyn Fn(&str),
    ) -> Result<UpdateOutcome, ServiceError> {
        let task_uid = parse_uid(uid)?;
        let changes = checked_changes(changes, today)?;
        let (reg, project) = self.find_project(project_id)?;
        if changes.state.is_some() {
            self.require_capability(&reg, &project, Capability::ChangeState)?;
        }
        if let Some(needed) = needed_edit(&changes, tags) {
            self.require_capability(&reg, &project, needed)?;
        }
        let opened = self.open_in(&reg, &project, on_lock_wait)?;
        let cfg = opened.config()?;
        let single_field_edits = !opened.app().capabilities().supports(Capability::Edit);
        let mut tries = CHANGE_TRIES;
        loop {
            let before = opened
                .app()
                .get_by_uid(&task_uid)
                .map_err(|err| opened.error(Step::Read, err))?
                .ok_or(ServiceError::TaskGone)?;
            if single_field_edits
                && !seen_priorities.is_empty()
                && !seen_priorities.contains(&before.priority)
                && changes.priority.as_ref() != Some(&before.priority)
            {
                return Err(ServiceError::RevisionConflict {
                    project_id: project_id.to_string(),
                    uid: uid.to_string(),
                });
            }
            let before_revision = revision(&before);
            let now = tags.apply(&before.tags);
            // An unanswered edit is settled by the source, also once its tags already show.
            let asks_source = single_field_edits && !tags.is_empty();
            let changes = TaskChanges {
                tags: (asks_source || now != before.tags).then_some(now),
                ..changes.clone()
            };
            tries -= 1;
            #[cfg(test)]
            self.maybe_crash(CrashMoment::Before, project_id);
            mark_write_started();
            match opened.update(
                &task_uid,
                &before_revision,
                None,
                None,
                Some(&before.tags),
                changes,
            ) {
                Err(ServiceError::RevisionConflict { .. }) if tries > 0 => {
                    reset_write_started();
                }
                Err(err) => return Err(err),
                Ok(written) => {
                    #[cfg(test)]
                    self.maybe_crash(CrashMoment::During, project_id);
                    let outcome = opened.updated(cfg, written, before_revision, today);
                    #[cfg(test)]
                    self.maybe_crash(CrashMoment::After, project_id);
                    return Ok(outcome);
                }
            }
        }
    }

    pub fn move_task(
        &self,
        project_id: &str,
        uid: &str,
        target_state: &str,
        today: jiff::civil::Date,
    ) -> Result<MoveOutcome, ServiceError> {
        self.move_task_with_wait(project_id, uid, target_state, false, false, today, &|_| {})
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn move_task_with_wait(
        &self,
        project_id: &str,
        uid: &str,
        target_state: &str,
        force: bool,
        require_terminal: bool,
        today: jiff::civil::Date,
        on_lock_wait: &dyn Fn(&str),
    ) -> Result<MoveOutcome, ServiceError> {
        self.change_state(
            project_id,
            uid,
            force,
            require_terminal,
            today,
            on_lock_wait,
            |_, _, _| Ok(target_state.to_string()),
        )
    }

    pub fn complete_task(
        &self,
        project_id: &str,
        uid: &str,
        today: jiff::civil::Date,
    ) -> Result<MoveOutcome, ServiceError> {
        self.complete_task_with_wait(project_id, uid, today, &|_| {})
    }

    pub(crate) fn complete_task_with_wait(
        &self,
        project_id: &str,
        uid: &str,
        today: jiff::civil::Date,
        on_lock_wait: &dyn Fn(&str),
    ) -> Result<MoveOutcome, ServiceError> {
        self.change_state(
            project_id,
            uid,
            false,
            true,
            today,
            on_lock_wait,
            |cfg, opened, key| match resolve_completion_target(cfg) {
                CompletionTarget::Resolved(state) => Ok(state.to_string()),
                CompletionTarget::NoneConfigured => Err(ServiceError::Message(format!(
                    "project `{project_id}` has no terminal state configured, so completion is unavailable"
                ))),
                CompletionTarget::Choose(states) => {
                    let current = opened.app().get_by_key(key).map_err(|err| {
                        service_error(&opened.project, Step::Read, opened.display_error(err))
                    })?;
                    let shown = opened.names.client_key(key).into_owned();
                    Err(ServiceError::ChooseTerminal(Box::new(
                        ChooseTerminalQuestion {
                            task: TaskRef {
                                project_id: project_id.to_string(),
                                uid: uid.to_string(),
                                key: shown,
                            },
                            current_state: current.state,
                            states: states.into_iter().map(str::to_string).collect(),
                        },
                    )))
                }
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn change_state(
        &self,
        project_id: &str,
        uid: &str,
        force: bool,
        require_terminal: bool,
        today: jiff::civil::Date,
        on_lock_wait: &dyn Fn(&str),
        target_state: impl FnOnce(&ProjectConfig, &Opened, &TaskKey) -> Result<String, ServiceError>,
    ) -> Result<MoveOutcome, ServiceError> {
        let task_uid = parse_uid(uid)?;
        let (reg, project) = self.find_project(project_id)?;
        self.require_capability(&reg, &project, Capability::ChangeState)?;
        let mut opened = self.open_in(&reg, &project, on_lock_wait)?;
        let report = opened.reconcile()?;
        let cfg = if require_terminal {
            opened
                .app()
                .load_project()
                .map_err(|err| opened.error(Step::Project, err))?
        } else {
            opened.config()?
        };
        let key = opened.canonical_key(&task_uid)?;
        let target_state = target_state(&cfg, &opened, &key)?;
        if require_terminal {
            if !cfg.workflow.states.iter().any(|s| s == &target_state) {
                return Err(cadet_core::CoreError::UnknownState(target_state).into());
            }
            if !cfg.workflow.terminal.iter().any(|s| s == &target_state) {
                return Err(ServiceError::Message(format!(
                    "state `{target_state}` is not a terminal state in project `{project_id}`"
                )));
            }
        }
        let pre_revision = opened.revision_of(&key)?;
        #[cfg(test)]
        self.maybe_crash(CrashMoment::Before, project_id);
        mark_write_started();
        let write_result = if require_terminal {
            opened
                .app()
                .complete_task_to_with_force(&key, &target_state, is_clean(&report), force)
        } else {
            opened
                .app()
                .move_task_with_force(&key, &target_state, is_clean(&report), force)
        };
        let changed = write_result.map_err(|err| {
            let err = opened.display_error(err);
            let shown = opened.names.client_key(&key);
            if !force
                && let Some(question) = CloseQuestion::from_refusal(
                    project_id,
                    uid,
                    &shown,
                    &target_state,
                    require_terminal,
                    &err,
                )
            {
                return ServiceError::ConfirmClose(Box::new(question));
            }
            service_error(&opened.project, Step::Write, err)
        })?;
        #[cfg(test)]
        self.maybe_crash(CrashMoment::During, project_id);
        opened.keep_warnings();
        let written = changed.tasks.into_iter().next();
        if let Some(task) = &written {
            opened.remember_written(task);
        }
        let unblocked = changed
            .unblocked
            .unwrap_or_default()
            .into_iter()
            .map(|task| opened.names.client_key(&task.key).into_owned())
            .collect();
        let detail = opened.written_detail(cfg.clone(), &task_uid, written).ok();
        let snapshot = opened.written_snapshot(cfg, &report, today);
        #[cfg(test)]
        self.maybe_crash(CrashMoment::After, project_id);
        Ok(MoveOutcome {
            warnings: snapshot.warnings.clone(),
            snapshot,
            detail,
            pre_revision,
            unblocked,
        })
    }

    pub fn delete_task(
        &self,
        project_id: &str,
        uid: &str,
        today: jiff::civil::Date,
    ) -> Result<ProjectSnapshot, ServiceError> {
        self.delete_task_with_wait(project_id, uid, today, &|_| {})
    }

    pub(crate) fn delete_task_with_wait(
        &self,
        project_id: &str,
        uid: &str,
        today: jiff::civil::Date,
        on_lock_wait: &dyn Fn(&str),
    ) -> Result<ProjectSnapshot, ServiceError> {
        let task_uid = parse_uid(uid)?;
        let (reg, project) = self.find_project(project_id)?;
        self.require_capability(&reg, &project, Capability::Delete)?;
        let mut opened = self.open_in(&reg, &project, on_lock_wait)?;
        let report = opened.reconcile()?;
        if report.scan_rejected.is_some() {
            return Err(ServiceError::Message(
                "cannot delete task while reconciliation scan is rejected".into(),
            ));
        }
        let cfg = opened.config()?;
        let key = opened.canonical_key(&task_uid)?;
        #[cfg(test)]
        self.maybe_crash(CrashMoment::Before, project_id);
        mark_write_started();
        opened
            .app()
            .delete(&key)
            .map_err(|err| opened.error(Step::Write, err))?;
        #[cfg(test)]
        self.maybe_crash(CrashMoment::During, project_id);
        let snapshot = opened.written_snapshot(cfg, &report, today);
        #[cfg(test)]
        self.maybe_crash(CrashMoment::After, project_id);
        Ok(snapshot)
    }

    pub fn add_dependency(
        &self,
        project_id: &str,
        uid: &str,
        target: &str,
        today: jiff::civil::Date,
    ) -> Result<UpdateOutcome, ServiceError> {
        self.change_dependency(project_id, uid, target, true, false, today, &|_| {})
    }

    pub(crate) fn add_dependency_with_wait(
        &self,
        project_id: &str,
        uid: &str,
        target: &str,
        today: jiff::civil::Date,
        on_lock_wait: &dyn Fn(&str),
    ) -> Result<UpdateOutcome, ServiceError> {
        self.change_dependency(project_id, uid, target, true, false, today, on_lock_wait)
    }

    pub fn remove_dependency(
        &self,
        project_id: &str,
        uid: &str,
        target: &str,
        today: jiff::civil::Date,
    ) -> Result<UpdateOutcome, ServiceError> {
        self.change_dependency(project_id, uid, target, false, false, today, &|_| {})
    }

    pub(crate) fn remove_dependency_with_wait(
        &self,
        project_id: &str,
        uid: &str,
        target: &str,
        exact_stored: bool,
        today: jiff::civil::Date,
        on_lock_wait: &dyn Fn(&str),
    ) -> Result<UpdateOutcome, ServiceError> {
        self.change_dependency(
            project_id,
            uid,
            target,
            false,
            exact_stored,
            today,
            on_lock_wait,
        )
    }

    fn change_parent(
        &self,
        project_id: &str,
        uid: &str,
        expected_parent: Option<&TaskUid>,
        target: Option<&str>,
        today: jiff::civil::Date,
        on_lock_wait: &dyn Fn(&str),
    ) -> Result<UpdateOutcome, ServiceError> {
        let task_uid = parse_uid(uid)?;
        let (reg, project) = self.find_project(project_id)?;
        self.require_capability(&reg, &project, Capability::ChangeParent)?;
        let mut opened = self.open_in(&reg, &project, on_lock_wait)?;
        let report = opened.reconcile()?;
        if !is_clean(&report) {
            return Err(ServiceError::Message(
                "cannot change parent while reconciliation is incomplete".into(),
            ));
        }
        let cfg = opened.config()?;
        let key = opened.canonical_key(&task_uid)?;
        let parent = target
            .map(|raw| {
                if let Some(uid) = TaskUid::parse(raw) {
                    Ok(uid)
                } else if let Some((project, key)) = parse_qualified_target(raw) {
                    opened.names.dependency_target(
                        opened.app(),
                        Some(project),
                        &key,
                        true,
                        &mut None,
                    )
                } else if let Some(key) = TaskKey::parse(raw.trim()) {
                    opened
                        .names
                        .dependency_target(opened.app(), None, &key, true, &mut None)
                } else {
                    Err(AppError::Refused(format!("`{raw}` is not a task key")))
                }
            })
            .transpose()
            .map_err(|err| opened.error(Step::Read, err))?;
        mark_write_started();
        let (mut written, pre_revision) = opened
            .app()
            .change_parent_if(&key, &task_uid, expected_parent, parent.as_ref())
            .map_err(|err| opened.error(Step::Write, err))?;
        opened.keep_warnings();
        opened.remember_written(&written);
        let detail = opened
            .written_detail(cfg.clone(), &task_uid, Some(written.clone()))
            .unwrap_or_else(|err| {
                opened
                    .warnings
                    .push(format!("saved changes, but could not reload detail: {err}"));
                opened.detail_of(cfg.clone(), written.clone())
            });
        opened.names.display_task(&mut written);
        let can_undo_known = opened.can_undo_known().is_some();
        let snapshot = opened.written_snapshot(cfg, &report, today);
        Ok(UpdateOutcome {
            warnings: snapshot.warnings.clone(),
            snapshot,
            written,
            detail,
            pre_revision,
            can_undo_known,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn change_dependency(
        &self,
        project_id: &str,
        uid: &str,
        target: &str,
        add: bool,
        exact_stored: bool,
        today: jiff::civil::Date,
        on_lock_wait: &dyn Fn(&str),
    ) -> Result<UpdateOutcome, ServiceError> {
        let task_uid = parse_uid(uid)?;
        let (reg, project) = self.find_project(project_id)?;
        self.require_capability(&reg, &project, Capability::ChangeDependencies)?;
        let mut opened = self.open_in(&reg, &project, on_lock_wait)?;
        let report = opened.reconcile()?;
        if !is_clean(&report) {
            return Err(ServiceError::Message(
                "cannot change prerequisites while reconciliation is incomplete".into(),
            ));
        }
        let cfg = opened.config()?;
        let key = opened.canonical_key(&task_uid)?;
        let before = opened
            .app()
            .get_by_key(&key)
            .map_err(|err| opened.error(Step::Read, err))?;
        let trimmed = target.trim();
        let is_remove_bare_uid = !add && !exact_stored && TaskUid::parse(trimmed).is_some();
        let resolved_target = if !add && exact_stored {
            if cadet_core::DependencyLink::parse(trimmed).is_some() {
                trimmed.to_string()
            } else {
                target.to_string()
            }
        } else if is_remove_bare_uid {
            trimmed.to_string()
        } else if cadet_core::DependencyLink::parse(trimmed).is_some()
            || (!add && before.depends_on.iter().any(|link| link == target))
        {
            if cadet_core::DependencyLink::parse(trimmed).is_some() {
                trimmed.to_string()
            } else {
                target.to_string()
            }
        } else if let Some((proj_id, target_key)) = parse_qualified_target(target) {
            opened
                .names
                .dependency_link_target(opened.app(), Some(proj_id), &target_key, add, &mut None)
                .map_err(|err| opened.error(Step::Read, err))?
                .canonical()
        } else if target.contains('/') {
            return Err(opened.error(
                Step::Read,
                AppError::Dependency(format!("`{trimmed}` is not a task key")),
            ));
        } else if let Some(target_key) = TaskKey::parse(trimmed) {
            opened
                .names
                .dependency_link_target(opened.app(), None, &target_key, add, &mut None)
                .map_err(|err| opened.error(Step::Read, err))?
                .canonical()
        } else {
            target.to_string()
        };
        #[cfg(test)]
        self.maybe_crash(CrashMoment::Before, project_id);
        mark_write_started();
        let mut written = if is_remove_bare_uid {
            opened
                .app()
                .remove_dependency_by_uid(&key, &resolved_target)
        } else {
            opened.app().change_dependency(&key, &resolved_target, add)
        }
        .map_err(|err| opened.error(Step::Write, err))?;
        #[cfg(test)]
        self.maybe_crash(CrashMoment::During, project_id);
        opened.keep_warnings();
        opened.remember_written(&written);
        let detail = opened.written_detail(cfg.clone(), &task_uid, Some(written.clone()))?;
        opened.names.display_task(&mut written);
        let can_undo_known = opened.can_undo_known().is_some();
        let snapshot = opened.written_snapshot(cfg, &report, today);
        #[cfg(test)]
        self.maybe_crash(CrashMoment::After, project_id);
        Ok(UpdateOutcome {
            warnings: snapshot.warnings.clone(),
            snapshot,
            written,
            detail,
            pre_revision: revision(&before),
            can_undo_known,
        })
    }

    // The project that this service changed last, if it changed any.
    pub fn last_changed_project(&self) -> Option<String> {
        let writes = self.own_writes.lock();
        writes.last().map(|own| own.project_id.clone())
    }

    pub(super) fn note_queued_write(&self, project_id: &str) {
        self.own_writes
            .add(project_id, LastWrite::NoHistory, current_write_order());
    }

    // Without `agreed`, takes back only what this service wrote itself. Asks about anything else.
    pub fn undo_project(
        &self,
        project_id: &str,
        agreed: Option<UndoQuestion>,
        today: jiff::civil::Date,
    ) -> Result<UndoAnswer, ServiceError> {
        self.undo_project_with_wait(project_id, agreed, today, &|_| {})
    }

    pub(crate) fn undo_project_with_wait(
        &self,
        project_id: &str,
        agreed: Option<UndoQuestion>,
        today: jiff::civil::Date,
        on_lock_wait: &dyn Fn(&str),
    ) -> Result<UndoAnswer, ServiceError> {
        let (reg, project) = self.find_project(project_id)?;
        if project.backend == BackendKind::Remote {
            return self.undo_remote_project(&reg, &project, agreed, today, on_lock_wait);
        }
        let mut opened = self.open_in(&reg, &project, on_lock_wait)?;
        let cfg = opened.config()?;
        let before = opened.app().list(true)?;
        let force = agreed.as_ref().is_some_and(|shown| shown.refusal.is_some());
        if force {
            // `force` would also pass what happened since the question was shown.
            let now = self.undo_question(&opened, &cfg)?;
            if agreed.as_ref() != Some(&now) {
                return Ok(UndoAnswer::Ask(Box::new(now)));
            }
        }
        let shown = agreed.map(|shown| shown.change.id);
        let Some(id) = shown.or_else(|| self.own_writes.last_id(project_id)) else {
            let question = self.undo_question(&opened, &cfg)?;
            return Ok(UndoAnswer::Ask(Box::new(question)));
        };
        mark_write_started();
        let change = match opened.app().undo_change(Some(&id), force) {
            Ok(change) => change,
            Err(err)
                if err.yields_to_force()
                    || matches!(err, AppError::Git(GitError::NotLast { .. })) =>
            {
                reset_write_started();
                let question = self.undo_question(&opened, &cfg)?;
                return Ok(UndoAnswer::Ask(Box::new(question)));
            }
            Err(err) => return Err(err.into()),
        };
        self.own_writes.remove_undone(project_id, &change.id);
        opened.refresh_md_stamp_before_reconcile();
        let reconciled = opened.app().reconcile_after_undo(now_ms());
        opened.keep_warnings();
        let cfg = opened.config().unwrap_or(cfg);
        let field_labels = field_label_map(&cfg);
        let (snapshot, not_refreshed) = match reconciled {
            Ok(report) => (opened.snapshot(cfg, &report, today), None),
            Err(err) => {
                let can_undo = opened.app().can_undo();
                let warnings = dedup_warnings(std::mem::take(&mut opened.warnings));
                opened.close_app();
                let snapshot = ProjectSnapshot {
                    warnings,
                    can_undo,
                    db_stamp: opened.db_stamp(),
                    md_stamp: opened.md_stamp_before.clone(),
                    ..error_snapshot(&project, Some(cfg), err.to_string())
                };
                (snapshot, Some(err.to_string()))
            }
        };
        let after: HashMap<_, _> = snapshot
            .tasks
            .iter()
            .map(|row| (&row.summary.uid, &row.summary))
            .collect();
        let changed = before
            .into_iter()
            .filter(|task| match not_refreshed {
                Some(_) => change.keys.contains(&task.key),
                None => after.get(&task.uid) != Some(&task),
            })
            .map(|task| task.uid)
            .collect();
        Ok(UndoAnswer::Done(Box::new(UndoOutcome {
            change,
            not_refreshed,
            snapshot,
            changed,
            confirmed_after_lost_reply: false,
            field_labels,
        })))
    }

    fn undo_remote_project(
        &self,
        reg: &Registry,
        project: &Project,
        agreed: Option<UndoQuestion>,
        today: jiff::civil::Date,
        on_lock_wait: &dyn Fn(&str),
    ) -> Result<UndoAnswer, ServiceError> {
        let names = ProjectNames::new(reg, &project.id);
        let server_url = project.url.clone().unwrap_or_default();
        let remote_project_id = project.remote_id().to_string();
        let current_binding = reg.project_location(project);
        let current_token_fp = cadet_sources::token_fingerprint(reg, project).ok();
        if let Some(question) = agreed.as_ref() {
            let Some(binding) = question.remote.as_ref() else {
                return Err(ServiceError::Message(
                    "The remote undo preview is missing its binding — preview again.".into(),
                ));
            };
            if binding.local_project_id != project.id
                || binding.server_url != server_url
                || binding.remote_project_id != remote_project_id
                || binding
                    .binding
                    .as_deref()
                    .is_some_and(|expected| expected != current_binding)
            {
                return Err(ServiceError::Message(
                    "The remote project changed after the preview was shown — preview again."
                        .into(),
                ));
            }
        }
        let cached_cfg = open_cached_with_adapters(reg, project, &self.adapters)
            .ok()
            .flatten()
            .and_then(|app| app.cached_list().ok())
            .map(|mut list| {
                names.display_config(&mut list.config);
                list.config
            });
        let project_name = project_display_name(project, cached_cfg.as_ref());
        let field_labels = cached_cfg.as_ref().map(field_label_map).unwrap_or_default();
        require_remote_undo_capabilities_with_adapters(reg, project, &self.adapters)
            .map_err(|err| ServiceError::remote(RemoteProblem::from(err)))?;
        let opened_remote = open_remote_with_adapters(reg, project, &self.adapters)
            .map_err(|err| ServiceError::remote(RemoteProblem::from(err)))?;
        let remote = opened_remote.backend;
        let map_remote_err = |err: BackendError| -> ServiceError {
            service_error(project, Step::Read, AppError::Backend(err))
        };
        if remote.cached_supports_remote_undo() == Some(false) {
            return Err(map_remote_err(BackendError::Unsupported {
                capability: "remote undo".into(),
            }));
        }

        let Some(question) = agreed else {
            let preview = remote.preview_remote_undo().map_err(map_remote_err)?;
            cadet_sources::outbox::check_remote_undo_outbox(&reg.root, project, &preview.actor_id)
                .map_err(ServiceError::Message)?;
            let outbox_target =
                cadet_sources::outbox::target_for_identity(project, Some(&preview.actor_id)).ok();
            let binding = RemoteUndoBinding {
                local_project_id: project.id.clone(),
                server_url,
                remote_project_id,
                actor_id: preview.actor_id,
                binding: Some(current_binding),
                outbox_target,
                token_fingerprint: current_token_fp,
                command_id: preview.command_id,
                op_id: preview.op_id.clone(),
                preview_token: preview.preview_token,
            };
            let change = remote_undone_change(
                &names,
                preview.op_id,
                preview.at,
                preview.changes,
                preview.keys,
                preview.tasks,
            );
            return Ok(UndoAnswer::Ask(Box::new(UndoQuestion {
                project_name,
                change,
                made_here: false,
                refusal: None,
                remote: Some(binding),
                field_labels: field_labels.clone(),
            })));
        };

        let Some(binding) = question.remote else {
            return Err(ServiceError::Message(
                "The remote undo preview is missing its binding — preview again.".into(),
            ));
        };

        match remote.remote_identity() {
            Ok(Some(identity))
                if identity.kind == ActorKindDto::Individual
                    && identity.id.as_deref() == Some(binding.actor_id.as_str()) => {}
            Ok(_) => {
                return Err(ServiceError::Message(
                    "The remote credentials changed after the preview was shown — preview again."
                        .into(),
                ));
            }
            Err(err) => return Err(map_remote_err(err)),
        }

        let mut before = open_cached_with_adapters(reg, project, &self.adapters)
            .ok()
            .flatten()
            .and_then(|app| app.cached_list().ok())
            .map(|list| list.tasks)
            .unwrap_or_default();
        if names.prefix().is_some() {
            for task in &mut before {
                task.key = names.client_key(&task.key).into_owned();
            }
        }

        let exec_preview = RemoteUndoPreview {
            actor_id: binding.actor_id,
            command_id: binding.command_id,
            op_id: binding.op_id,
            preview_token: binding.preview_token,
            at: question.change.at,
            changes: question.change.changes,
            keys: question.change.keys,
            tasks: question
                .change
                .tasks
                .into_iter()
                .map(|t| RemoteUndoTask {
                    key: t.key,
                    title: t.title,
                    effect: match t.effect {
                        UndoEffect::Removed => RemoteUndoEffect::Removed,
                        UndoEffect::Restored => RemoteUndoEffect::Restored,
                        UndoEffect::Changed { values, body } => {
                            RemoteUndoEffect::Changed { values, body }
                        }
                    },
                })
                .collect(),
        };

        cadet_sources::outbox::check_remote_undo_outbox(&reg.root, project, &exec_preview.actor_id)
            .map_err(ServiceError::Message)?;
        mark_write_started();
        let outcome = remote
            .execute_remote_undo(&exec_preview)
            .map_err(map_remote_err)?;
        self.own_writes.remove_last_for_project(&project.id);
        let change = remote_undone_change(
            &names,
            outcome.op_id,
            outcome.at,
            outcome.changes,
            outcome.keys,
            outcome.tasks,
        );
        let refreshed = self
            .open_in(reg, project, on_lock_wait)
            .and_then(|mut opened| {
                let report = opened.reconcile()?;
                let config = opened.config()?;
                Ok(opened.written_snapshot(config, &report, today))
            });
        let (snapshot, not_refreshed) = match refreshed {
            Ok(snapshot) => (snapshot, None),
            Err(err) => {
                let message = err.to_string();
                let (listed, access, capabilities) = self.cached_remote_meta(reg, project);
                let mut snap = cached_snapshot(
                    reg,
                    project,
                    listed,
                    cached_project_storage(reg, project),
                    access,
                    capabilities,
                    Some(reg.project_location(project)),
                    &self.adapters,
                    today,
                );
                match err {
                    ServiceError::Remote { problem, .. } => {
                        if let Some(remote) = snap.remote.as_mut() {
                            remote.problem = Some(problem);
                        }
                    }
                    _ => {
                        snap.can_undo = true;
                    }
                }
                (snap, Some(message))
            }
        };
        let after: HashMap<_, _> = snapshot
            .tasks
            .iter()
            .map(|row| (&row.summary.uid, &row.summary))
            .collect();
        let changed = before
            .into_iter()
            .filter(|task| {
                let touched = change.keys.contains(&task.key)
                    || after
                        .get(&task.uid)
                        .is_some_and(|after_task| change.keys.contains(&after_task.key));
                if !touched {
                    return false;
                }
                match not_refreshed {
                    Some(_) => true,
                    None => after.get(&task.uid) != Some(&task),
                }
            })
            .map(|task| task.uid)
            .collect();
        Ok(UndoAnswer::Done(Box::new(UndoOutcome {
            change,
            not_refreshed,
            snapshot,
            changed,
            confirmed_after_lost_reply: outcome.confirmed_after_lost_reply,
            field_labels,
        })))
    }

    fn undo_question(
        &self,
        opened: &Opened,
        cfg: &ProjectConfig,
    ) -> Result<UndoQuestion, ServiceError> {
        let (change, refusal) = match opened.app().next_undo(false) {
            Ok(change) => (change, None),
            Err(refusal) if refusal.yields_to_force() => match opened.app().next_undo(true) {
                Ok(change) => (change, Some(refusal.to_string())),
                Err(err) => {
                    return Err(ServiceError::Message(format!(
                        "{refusal}. No earlier change can be taken back either: {err}"
                    )));
                }
            },
            Err(err) => return Err(err.into()),
        };
        Ok(UndoQuestion {
            project_name: project_display_name(&opened.project, Some(cfg)),
            made_here: self.own_writes.contains(&opened.project.id, &change.id),
            change,
            refusal,
            remote: None,
            field_labels: field_label_map(cfg),
        })
    }

    pub fn adopt_pending(
        &self,
        project_id: &str,
        today: jiff::civil::Date,
    ) -> Result<AdoptOutcome, ServiceError> {
        self.adopt_pending_with_wait(project_id, today, &|_| {})
    }

    pub(crate) fn adopt_pending_with_wait(
        &self,
        project_id: &str,
        today: jiff::civil::Date,
        on_lock_wait: &dyn Fn(&str),
    ) -> Result<AdoptOutcome, ServiceError> {
        let (reg, project) = self.find_project(project_id)?;
        if project.backend != BackendKind::Markdown {
            return Err(ServiceError::Message(
                "this backend does not support adopt — only Markdown projects have loose notes to adopt"
                    .into(),
            ));
        }
        let mut opened = self.open_in(&reg, &project, on_lock_wait)?;
        mark_write_started();
        let report = opened.app().adopt_pending(now_ms())?;
        opened.keep_warnings();
        let adopted = report.adopted + report.copies;
        if adopted == 0 && report.held_adoptions > 0 {
            let detail = dedup_warnings(std::mem::take(&mut opened.warnings)).join("; ");
            let msg = if detail.is_empty() {
                format!(
                    "no note could be adopted — {} note(s) are held back due to key-space exhaustion",
                    report.held_adoptions
                )
            } else {
                format!(
                    "no note could be adopted — {} note(s) are held back ({detail})",
                    report.held_adoptions
                )
            };
            return Err(ServiceError::Message(msg));
        }
        let cfg = opened.config()?;
        let snapshot = opened.snapshot(cfg, &report, today);
        Ok(AdoptOutcome {
            warnings: snapshot.warnings.clone(),
            snapshot,
            adopted,
            held: report.held_adoptions,
            message: format!("adopted {adopted} note(s)"),
        })
    }

    // Never asks a source, not even about a project it has not listed.
    fn find_project(&self, project_id: &str) -> Result<(Registry, Project), ServiceError> {
        let reg = Registry::load_from(self.cadet_home.clone())?;
        let project = reg
            .find(project_id)
            .cloned()
            .or_else(|| {
                let (source, id) = reg.split_source_id(project_id)?;
                reg.source_project(source, id).ok()
            })
            .ok_or_else(|| ServiceError::Message(format!("unknown project `{project_id}`")))?;
        if let Some(target) = &self.task_target
            && target.project.id == project_id
            && (!target.project.is_at(&project)
                || target
                    .binding
                    .as_deref()
                    .is_some_and(|expected| reg.project_location(&project) != expected)
                || target.token_fingerprint.is_some_and(|expected| {
                    cadet_sources::token_fingerprint(&reg, &project).ok() != Some(expected)
                }))
        {
            return Err(ServiceError::TaskTargetChanged);
        }
        Ok((reg, project))
    }

    fn open_for_read(
        &self,
        project_id: &str,
        on_lock_wait: &dyn Fn(&str),
    ) -> Result<Opened, ServiceError> {
        let (reg, project) = self.find_project(project_id)?;
        self.open_in_with_stamp(&reg, &project, on_lock_wait, false)
    }

    fn open_in(
        &self,
        reg: &Registry,
        project: &Project,
        on_lock_wait: &dyn Fn(&str),
    ) -> Result<Opened, ServiceError> {
        self.open_in_with_stamp(reg, project, on_lock_wait, true)
    }

    fn open_in_with_stamp(
        &self,
        reg: &Registry,
        project: &Project,
        on_lock_wait: &dyn Fn(&str),
        capture_md_stamp: bool,
    ) -> Result<Opened, ServiceError> {
        let lock = match self.lock_wait_limit {
            Some(limit) => reg.lock_tasks_for(project, limit, |_| on_lock_wait(&project.id))?,
            None => reg.lock_tasks(project, |_| on_lock_wait(&project.id))?,
        };
        self.open_with_lock(reg, project, lock, capture_md_stamp)
    }

    fn open_with_lock(
        &self,
        reg: &Registry,
        project: &Project,
        lock: File,
        capture_md_stamp: bool,
    ) -> Result<Opened, ServiceError> {
        let stamp_before_cfg = db_stamp_for_project(project);
        let md_config_before = capture_md_stamp
            .then(|| md_config_facts_for_project(project))
            .flatten();
        let local_config = match project.backend {
            BackendKind::Remote => None,
            _ => Some(load_project_config(project)?.0),
        };
        let md_filter = local_config
            .as_ref()
            .and_then(|cfg| cfg.task_path_filter().ok())
            .unwrap_or_default();
        let md_stamp_before = capture_md_stamp
            .then(|| md_stamp_with_config(project, md_filter.clone(), md_config_before))
            .flatten();
        self.ensure_index_ready(reg)?;
        let opened = open_project_with_adapters(reg, project, &lock, None, &self.adapters)
            .map_err(|err| match RemoteProblem::from_open(project, &err) {
                Some(problem) if project.backend == BackendKind::Remote => {
                    ServiceError::remote(problem)
                }
                _ => ServiceError::Message(err.to_string()),
            })?;
        Ok(Opened {
            app: Some(opened.app),
            remote: opened.remote,
            capabilities: opened.capabilities,
            token_fingerprint: opened.token_fingerprint,
            names: ProjectNames::new(reg, &project.id),
            project: project.clone(),
            binding: Some(reg.project_location(project)),
            reg: reg.clone(),
            adapters: self.adapters.clone(),
            local_config,
            md_filter,
            stamp_before_cfg,
            md_stamp_before,
            // The warnings of a source belong to it, not to each of its projects.
            warnings: match project.source {
                Some(_) => Vec::new(),
                None => opened.warnings,
            },
            own_writes: self.own_writes.clone(),
            write_order: current_write_order(),
            _lock: lock,
        })
    }

    pub fn pending_external_edits(&self) -> Vec<(TaskUid, PathBuf)> {
        Draft::pending_edits(&self.cadet_home)
    }

    pub fn prepare_external_edit(
        &self,
        project_id: &str,
        uid: &str,
        watched_for_task: &[(Draft, TaskText)],
        watched_dirs: &[PathBuf],
    ) -> Result<PreparedExternalEdit, ServiceError> {
        self.prepare_external_edit_with_wait(
            project_id,
            uid,
            watched_for_task,
            watched_dirs,
            &|_| {},
        )
    }

    pub(crate) fn prepare_external_edit_with_wait(
        &self,
        project_id: &str,
        uid: &str,
        watched_for_task: &[(Draft, TaskText)],
        watched_dirs: &[PathBuf],
        on_lock_wait: &dyn Fn(&str),
    ) -> Result<PreparedExternalEdit, ServiceError> {
        let (reg, project) = self.find_project(project_id)?;
        if project.backend != BackendKind::Markdown {
            return Ok(PreparedExternalEdit::Unsupported);
        }
        let task_uid = TaskUid::parse(uid).ok_or(ServiceError::TaskGone)?;
        let mut opened = self.open_in_with_stamp(&reg, &project, on_lock_wait, false)?;
        opened.reconcile()?;
        let task = opened
            .app()
            .get_by_uid(&task_uid)
            .map_err(|err| opened.error(Step::Read, err))?
            .ok_or(ServiceError::TaskGone)?;
        let original = opened
            .app()
            .edit_text(&task.key)
            .map_err(|err| opened.error(Step::Read, err))?;
        Draft::sweep_excluding(&reg.root, std::time::SystemTime::now(), watched_dirs);

        let mut gone_drafts = Vec::new();
        let mut reusable = None;
        for (draft, base) in watched_for_task {
            if !draft.path().exists() {
                gone_drafts.push(draft.path().to_path_buf());
                continue;
            }
            if reusable.is_none()
                && base.text == original.text
                && draft.read().ok().as_deref() == Some(base.text.as_str())
            {
                reusable = Some(draft.clone());
            }
        }
        if let Some(draft) = reusable {
            return Ok(PreparedExternalEdit::Reuse { draft, gone_drafts });
        }

        let others = Draft::others(&reg.root, &original.uid);
        let draft = Draft::create(&reg.root, &original)
            .map_err(|err| ServiceError::Message(format!("Could not create edit copy: {err}")))?;
        Ok(PreparedExternalEdit::Ready {
            key: task.key,
            original,
            draft,
            others,
            gone_drafts,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn merge_external_edit(
        &self,
        project_id: &str,
        uid: &str,
        original: TaskText,
        use_memory_base: bool,
        draft: &Draft,
        edited: String,
        today: jiff::civil::Date,
    ) -> Result<ExternalMergeOutcome, ExternalMergeError> {
        self.merge_external_edit_with_wait(
            project_id,
            uid,
            original,
            use_memory_base,
            draft,
            edited,
            today,
            &|_| {},
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn merge_external_edit_with_wait(
        &self,
        project_id: &str,
        uid: &str,
        mut original: TaskText,
        use_memory_base: bool,
        draft: &Draft,
        edited: String,
        today: jiff::civil::Date,
        on_lock_wait: &dyn Fn(&str),
    ) -> Result<ExternalMergeOutcome, ExternalMergeError> {
        let kept = |msg: String| ExternalMergeError::Other {
            message: format!("{msg} Your edit is kept in {}.", draft.path().display()),
        };
        let (reg, project) = self
            .find_project(project_id)
            .map_err(|err| kept(err.to_string()))?;
        if project.backend != BackendKind::Markdown {
            return Err(kept(
                "External editor is only available for Markdown tasks.".to_string(),
            ));
        }
        let task_uid = TaskUid::parse(uid).ok_or_else(|| kept("Task no longer exists.".into()))?;
        let lock =
            match reg.lock_tasks_for(&project, EXTERNAL_LOCK_WAIT, |_| on_lock_wait(&project.id)) {
                Ok(lock) => lock,
                Err(err) if err.kind() == std::io::ErrorKind::TimedOut => {
                    return Err(ExternalMergeError::LockBusy {
                        path: draft.path().to_path_buf(),
                    });
                }
                Err(err) => return Err(kept(format!("Could not lock project: {err}."))),
            };
        let mut opened = self
            .open_with_lock(&reg, &project, lock, true)
            .map_err(|err| kept(err.to_string()))?;
        opened.reconcile().map_err(|err| kept(err.to_string()))?;
        let current = opened
            .app()
            .get_by_uid(&task_uid)
            .map_err(|err| kept(opened.error(Step::Read, err).to_string()))?
            .ok_or_else(|| kept("Task no longer exists.".into()))?;
        let pre_revision = revision(&current);
        let key = current.key.clone();
        if !use_memory_base && let Ok(disk_base) = draft.read_original() {
            original.text = disk_base;
        }
        mark_write_started();
        match opened.app().save_edit(&key, original, edited.clone()) {
            Ok(()) => {}
            Err(AppError::EditConflict { key, both }) => {
                return Err(ExternalMergeError::Conflict {
                    message: format!(
                        "Conflict merging {key} ({}); your edit is kept in {}.",
                        both.join(", "),
                        draft.path().display()
                    ),
                });
            }
            Err(AppError::Backend(BackendError::NotFound)) => {
                return Err(kept(format!("{key} no longer exists.")));
            }
            Err(err) => return Err(kept(format!("Could not save {key}: {err}."))),
        }
        // Task is saved first; .original follows so a crash between the two never loses the edit.
        let mut warnings = Vec::new();
        let base_update_failed = if let Err(err) = draft.update_original(&edited) {
            warnings.push(format!(
                "Saved {key}, but could not update base copy {}: {err}",
                draft.path().display()
            ));
            true
        } else {
            false
        };
        let can_undo = opened.app().can_undo();
        opened.refresh_md_stamp_before_reconcile();
        let (snapshot, detail) = match opened.reconcile().and_then(|report| {
            let cfg = opened.config()?;
            let detail = opened.written_detail(cfg.clone(), &task_uid, None)?;
            let snapshot = opened.written_snapshot(cfg, &report, today);
            Ok((snapshot, detail))
        }) {
            Ok((snapshot, detail)) => (Some(snapshot), Some(detail)),
            Err(err) => {
                warnings.push(format!(
                    "Saved {key}, but could not refresh the task list: {err}"
                ));
                (None, None)
            }
        };
        Ok(ExternalMergeOutcome {
            snapshot,
            detail,
            can_undo,
            pre_revision: Some(pre_revision),
            new_base: edited,
            base_update_failed,
            warnings,
        })
    }

    fn load_project_with_reg(
        &self,
        reg: &Registry,
        project: &Project,
        today: jiff::civil::Date,
        ts_ms: i64,
    ) -> ProjectSnapshot {
        self.load_local_project_with_limit(reg, project, today, ts_ms, None, |_| {})
    }

    pub(crate) fn load_local_project_with_limit(
        &self,
        reg: &Registry,
        project: &Project,
        today: jiff::civil::Date,
        ts_ms: i64,
        lock_limit: Option<Duration>,
        on_wait: impl FnOnce(Duration),
    ) -> ProjectSnapshot {
        let effective_limit = match (lock_limit, self.lock_wait_limit) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let lock_res = match effective_limit {
            Some(limit) => reg.lock_tasks_for(project, limit, on_wait),
            None => reg.lock_tasks(project, on_wait),
        };
        let lock = match lock_res {
            Ok(lock) => lock,
            Err(err) if err.kind() == std::io::ErrorKind::TimedOut => {
                return lock_busy_snapshot(project, format!("failed to lock project: {err}"));
            }
            Err(err) => {
                return error_snapshot(project, None, format!("failed to lock project: {err}"));
            }
        };
        // Capture config metadata before reading `.toml` so a concurrent edit during load
        // leaves the snapshot paired with the earlier config stamp and triggers one more refresh.
        let stamp_before_cfg = db_stamp_for_project(project);
        let md_config_before = md_config_facts_for_project(project);
        let md_stamp_before;
        let mut snapshot = match load_project_config(project) {
            Err(err) => {
                md_stamp_before =
                    md_stamp_with_config(project, TaskPathFilter::default(), md_config_before);
                error_snapshot(project, None, err.to_string())
            }
            Ok((cfg, _)) => {
                let md_filter = cfg.task_path_filter().unwrap_or_default();
                // Captured before reading task files so the baseline stamp is never newer than the snapshot.
                md_stamp_before = md_stamp_with_config(project, md_filter, md_config_before);
                match self.ensure_index_ready(reg) {
                    Err(err) => error_snapshot(project, Some(cfg), err.to_string()),
                    Ok(()) => {
                        match open_project_with_adapters(reg, project, &lock, None, &self.adapters)
                        {
                            Err(err) => error_snapshot(project, Some(cfg), err.to_string()),
                            Ok(opened) => {
                                let names = ProjectNames::new(reg, &project.id);
                                let app = opened.app;
                                let snap = match app.reconcile(ts_ms) {
                                    Ok(report) => snapshot_from_app(
                                        project,
                                        &names,
                                        cfg,
                                        &app,
                                        &report,
                                        today,
                                        opened.warnings,
                                    ),
                                    Err(err) => ProjectSnapshot {
                                        warnings: dedup_warnings(app.drain_warnings()),
                                        can_undo: app.can_undo(),
                                        ..error_snapshot(project, Some(cfg), err.to_string())
                                    },
                                };
                                drop(app);
                                #[cfg(test)]
                                if let Some(hook) = self
                                    .after_reconcile_hook
                                    .0
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .as_mut()
                                {
                                    hook(&project.id);
                                }
                                snap
                            }
                        }
                    }
                }
            }
        };
        if snapshot.error.is_some()
            && let Ok(Some(index)) = reg.open_index_if_present()
            && let Err(err) = index.mark_hierarchy_incomplete(&project.id)
        {
            snapshot
                .warnings
                .push(format!("Could not mark sub-task counts incomplete: {err}"));
        }
        snapshot.db_stamp = match (stamp_before_cfg, db_stamp_for_project(project)) {
            (Some(before), Some(after)) => Some(after.with_config_from(&before)),
            (_, after) => after,
        };
        snapshot.md_stamp = md_stamp_before;
        drop(lock);
        snapshot
    }
}

impl Opened {
    fn update(
        &self,
        uid: &TaskUid,
        expected: &Revision,
        expected_title: Option<&str>,
        expected_body: Option<&str>,
        expected_tags: Option<&[String]>,
        changes: TaskChanges,
    ) -> Result<Task, ServiceError> {
        self.app()
            .update_with_expected_revision_and_values(
                uid,
                expected,
                expected_title,
                expected_body,
                expected_tags,
                changes,
            )
            .map_err(|err| match err {
                AppError::Backend(BackendError::RevisionMismatch) => {
                    ServiceError::RevisionConflict {
                        project_id: self.project.id.clone(),
                        uid: uid.as_str().to_string(),
                    }
                }
                err => self.error(Step::Write, err),
            })
    }

    // The project and the task as they are after `written` was saved.
    fn updated(
        mut self,
        cfg: ProjectConfig,
        mut written: Task,
        pre_revision: Revision,
        today: jiff::civil::Date,
    ) -> UpdateOutcome {
        let uid = written.uid.clone();
        self.keep_warnings();
        self.remember_written(&written);
        let names = self.names.clone();
        // A remote project was read again in full after the write.
        let reconciled = if self.is_remote() {
            Ok(ReconcileReport::default())
        } else {
            self.refresh_md_stamp_before_reconcile();
            self.app().reconcile(now_ms())
        };
        self.keep_warnings();
        let can_undo_known = self.can_undo_known().is_some();
        let (detail, snapshot) = match reconciled {
            Ok(report) => {
                let detail = match self.written_detail(cfg.clone(), &uid, Some(written.clone())) {
                    Ok(detail) => detail,
                    Err(err) => {
                        self.warnings
                            .push(format!("saved changes, but could not reload detail: {err}"));
                        self.detail_of(cfg.clone(), written.clone())
                    }
                };
                (detail, self.written_snapshot(cfg, &report, today))
            }
            Err(err) => {
                let detail = self
                    .detail(cfg.clone(), &uid)
                    .unwrap_or_else(|_| self.detail_of(cfg.clone(), written.clone()));
                let can_undo = self.app().can_undo();
                let warnings = dedup_warnings(std::mem::take(&mut self.warnings));
                self.close_app();
                let snapshot = ProjectSnapshot {
                    warnings,
                    can_undo,
                    db_stamp: self.db_stamp(),
                    md_stamp: self.md_stamp_before.clone(),
                    ..error_snapshot(&self.project, Some(cfg), err.to_string())
                };
                (detail, snapshot)
            }
        };
        names.display_task(&mut written);
        UpdateOutcome {
            warnings: snapshot.warnings.clone(),
            snapshot,
            written,
            detail,
            pre_revision,
            can_undo_known,
        }
    }

    fn canonical_key(&self, uid: &TaskUid) -> Result<TaskKey, ServiceError> {
        if !self.is_remote() {
            return resolve_canonical_key(self.app(), uid);
        }
        self.app()
            .cached_detail(uid)
            .map(|cached| cached.task.key)
            .map_err(|err| self.error(Step::Read, err))
    }
}

fn source_load(
    reg: &Registry,
    known: cadet_sources::KnownSource,
    adapters: &AdapterRegistry,
    today: jiff::civil::Date,
) -> SourceLoad {
    let projects = known
        .projects
        .iter()
        .map(|known| {
            cached_snapshot(
                reg,
                &known.project,
                known.listed,
                known.storage,
                known.access,
                known.capabilities,
                Some(reg.project_location(&known.project)),
                adapters,
                today,
            )
        })
        .collect();
    let warnings = known
        .config
        .iter()
        .filter_map(|config| credentials::insecure_url_warning(config.endpoint()))
        .collect();
    SourceLoad {
        source: SourceSnapshot {
            name: known.name,
            config: known.config,
            provider_label: known.provider_label,
            account_id: known.account_id,
            completeness: known.completeness,
            capabilities: known.capabilities,
            synced_ms: known.synced_ms,
            server_version: known.server_version,
            hidden: known.hidden,
            warnings,
        },
        projects,
    }
}

fn cached_project_storage(reg: &Registry, project: &Project) -> Option<StorageKind> {
    let path = reg.index_path();
    if !path.exists() {
        return None;
    }
    let index = SqliteIndex::open(&path).ok()?;
    if let Some(source_name) = project.source.as_deref() {
        let config = reg
            .sources
            .iter()
            .find(|source| source.name == source_name)?
            .config
            .as_ref()
            .ok()?;
        return index
            .source_project_storage_for_binding(
                source_name,
                &config.kind,
                config.endpoint(),
                config.account.as_deref(),
                project.remote_id(),
            )
            .ok()?
            .map(|raw| StorageKind::parse(&raw));
    }
    if !index
        .is_bound_to(&project.id, &reg.project_location(project))
        .ok()?
    {
        return None;
    }
    index
        .remote_storage(&project.id)
        .ok()?
        .map(|raw| StorageKind::parse(&raw))
}

#[allow(clippy::too_many_arguments)]
fn cached_snapshot(
    reg: &Registry,
    project: &Project,
    listed: bool,
    storage: Option<StorageKind>,
    access: ProjectAccess,
    capabilities: SourceCapabilities,
    binding: Option<String>,
    adapters: &AdapterRegistry,
    today: jiff::civil::Date,
) -> ProjectSnapshot {
    let storage = storage.or_else(|| {
        (project.source.is_none())
            .then(|| cached_project_storage(reg, project))
            .flatten()
    });
    let token_fp = (project.backend == BackendKind::Remote)
        .then(|| cadet_sources::token_fingerprint(reg, project).ok())
        .flatten();
    let names = ProjectNames::new(reg, &project.id);
    let cached = open_cached_with_adapters(reg, project, adapters)
        .map_err(|err| err.to_string())
        .and_then(|app| {
            let Some(app) = app else {
                return Ok(None);
            };
            match app.cached_list() {
                Err(AppError::NoCachedProject(_)) => Ok(None),
                Ok(list) => Ok(Some(cached_rows(
                    &app,
                    project,
                    &names,
                    list,
                    access,
                    capabilities,
                    binding.clone(),
                    token_fp,
                    today,
                ))),
                Err(err) => Err(err.to_string()),
            }
        });
    let mut snapshot = match cached {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => ProjectSnapshot {
            error: None,
            ..error_snapshot(project, None, String::new())
        },
        Err(err) => error_snapshot(project, None, err),
    };
    if let Some(remote) = snapshot.remote.as_mut() {
        remote.listed = listed;
        remote.storage = storage;
        remote.access = access;
        remote.capabilities = capabilities;
        remote.binding = binding;
        remote.token_fingerprint = token_fp;
        remote.names = names;
    }
    if project.source.is_none() {
        snapshot.warnings.extend(
            project
                .url
                .as_deref()
                .and_then(credentials::insecure_url_warning),
        );
    }
    task_queue::decorate(reg, snapshot, adapters, today)
}

#[allow(clippy::too_many_arguments)]
fn cached_rows(
    app: &App,
    project: &Project,
    names: &ProjectNames,
    list: CachedList,
    access: ProjectAccess,
    capabilities: SourceCapabilities,
    binding: Option<String>,
    token_fingerprint: Option<TokenFingerprint>,
    today: jiff::civil::Date,
) -> ProjectSnapshot {
    let CachedList {
        mut config,
        mut tasks,
        mut eligibility,
        synced_ms,
    } = list;
    names.display_config(&mut config);
    if names.prefix().is_some() {
        for task in &mut tasks {
            task.key = names.client_key(&task.key).into_owned();
        }
    }
    for entry in eligibility.values_mut() {
        names.display_dependencies(&mut entry.waits);
    }
    let mut warnings = Vec::new();
    let tasks = task_rows(
        app,
        project,
        &config,
        tasks,
        &eligibility,
        today,
        &mut warnings,
    );
    ProjectSnapshot {
        warnings,
        tasks,
        error: None,
        reconciled_clean: true,
        remote: Some(RemoteState {
            queue: TaskQueue::default(),
            outbox_target: None,
            names: names.clone(),
            synced_ms,
            listed: access == ProjectAccess::Listed,
            storage: None,
            access,
            capabilities,
            binding,
            token_fingerprint,
            problem: None,
        }),
        ..error_snapshot(project, Some(config), String::new())
    }
}

fn task_rows(
    app: &App,
    project: &Project,
    cfg: &ProjectConfig,
    summaries: Vec<TaskSummary>,
    eligibility: &BTreeMap<String, TaskEligibility>,
    today: jiff::civil::Date,
    warnings: &mut Vec<String>,
) -> Vec<TaskRow> {
    let project_name = project_display_name(project, Some(cfg));
    let today_str = today.to_string();
    let mut progress = progress(app, &summaries).unwrap_or_else(|err| {
        warnings.push(format!("Could not read sub-tasks: {err}"));
        BTreeMap::new()
    });
    summaries
        .into_iter()
        .map(|summary| {
            let count = progress.remove(&summary.uid);
            let mut row = build_task_row(
                project,
                cfg,
                &project_name,
                summary,
                eligibility,
                &today_str,
            );
            row.progress = count;
            row
        })
        .collect()
}

pub(crate) fn prepare_task_draft(
    draft: CreateDraft,
    config: &ProjectConfig,
    global_due: Option<&str>,
    today: jiff::civil::Date,
) -> Result<TaskDraft, ServiceError> {
    let (title, description, title_tags, desc_tags) =
        parse_message(&draft.title, draft.literal).map_err(ServiceError::Message)?;
    check_title(&title).map_err(ServiceError::Message)?;
    let body = match (description.is_empty(), draft.body.is_empty()) {
        (true, _) => draft.body,
        (false, true) => description,
        (false, false) => format!("{description}\n\n{}", draft.body),
    };
    let mut tags = Vec::new();
    for tag in draft.tags.into_iter().chain(title_tags).chain(desc_tags) {
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    let explicit_due = draft
        .due
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let due = resolve_due_for_new_task(
        explicit_due,
        draft.no_due,
        config.defaults.due.as_deref(),
        global_due,
        today,
    )?;
    Ok(TaskDraft {
        title,
        state: draft.state,
        due,
        priority: draft.priority,
        tags,
        parent: draft.parent,
        fields: draft.fields,
        body,
    })
}

pub(crate) fn checked_changes(
    mut changes: TaskChanges,
    today: jiff::civil::Date,
) -> Result<TaskChanges, ServiceError> {
    if let Some(title) = &changes.title {
        check_title(title).map_err(ServiceError::Message)?;
    }
    if let Some(Some(spec)) = &changes.due {
        changes.due = Some(Some(resolve_due(spec, today)?));
    }
    Ok(changes)
}

fn parse_uid(uid: &str) -> Result<TaskUid, ServiceError> {
    TaskUid::parse(uid).ok_or_else(|| ServiceError::Message(format!("invalid task UID `{uid}`")))
}

fn resolve_canonical_key(app: &App, uid: &TaskUid) -> Result<TaskKey, ServiceError> {
    if let Some(summary) = app.list(true)?.into_iter().find(|s| s.uid == uid.as_str()) {
        return Ok(summary.key);
    }
    match app.get_by_uid(uid) {
        Ok(Some(task)) => Err(ServiceError::Message(format!(
            "task {} ({}) is held back from the project index; resolve duplicate keys or scan errors first",
            task.key,
            uid.as_str()
        ))),
        Ok(None) => Err(AppError::Backend(BackendError::NotFound).into()),
        Err(err) => Err(err.into()),
    }
}

#[allow(clippy::too_many_arguments)]
fn detail_data(
    app: &App,
    names: &ProjectNames,
    project: &Project,
    binding: Option<String>,
    token_fingerprint: Option<TokenFingerprint>,
    outbox_target: Option<cadet_app::outbox::OutboxProject>,
    mut config: ProjectConfig,
    mut task: Task,
    mut dependencies: Vec<Dependency>,
    can_undo: bool,
) -> TaskDetailData {
    let revision = revision(&task);
    names.display_config(&mut config);
    names.display_task(&mut task);
    names.display_dependencies(&mut dependencies);
    let (parent_support, mut hierarchy) = match app.cached_parent_support().and_then(|support| {
        app.cached_task_hierarchy(&task)
            .map(|hierarchy| (support, hierarchy))
    }) {
        Ok(data) => data,
        Err(err) => (
            None,
            cadet_app::TaskHierarchy {
                warnings: vec![format!("Could not read sub-tasks: {err}")],
                ..Default::default()
            },
        ),
    };
    if let Some(parent) = &mut hierarchy.parent
        && let Some(key) = &mut parent.key
    {
        *key = names
            .client_key_text(parent.project.as_deref(), key)
            .into_owned();
    }
    for child in &mut hierarchy.sub_tasks {
        child.key = names
            .client_key_text(child.project.as_deref(), &child.key)
            .into_owned();
    }
    TaskDetailData {
        hierarchy,
        parent_support,
        project: project.clone(),
        binding,
        token_fingerprint,
        outbox_target,
        config,
        revision,
        task,
        dependencies,
        file_path: None,
        can_undo,
    }
}

fn build_detail(
    project: &Project,
    names: &ProjectNames,
    config: ProjectConfig,
    app: &App,
    task_uid: &TaskUid,
) -> Result<TaskDetailData, ServiceError> {
    let (task, dependencies, file_path) = app.load_detail_by_uid(task_uid).map_err(|err| {
        if matches!(err, AppError::Backend(BackendError::NotFound)) {
            ServiceError::TaskGone
        } else {
            ServiceError::from(err)
        }
    })?;
    Ok(TaskDetailData {
        file_path,
        ..detail_data(
            app,
            names,
            project,
            None,
            None,
            None,
            config,
            task,
            dependencies,
            app.can_undo(),
        )
    })
}

pub(crate) fn parse_qualified_target(target: &str) -> Option<(&str, TaskKey)> {
    let (proj_id, key_str) = target.trim().rsplit_once('/')?;
    let proj_id = proj_id.trim();
    if proj_id.is_empty() {
        return None;
    }
    let key = TaskKey::parse(key_str.trim())?;
    Some((proj_id, key))
}

pub(crate) fn error_snapshot(
    project: &Project,
    config: Option<ProjectConfig>,
    error: String,
) -> ProjectSnapshot {
    ProjectSnapshot {
        project: project.clone(),
        config,
        tasks: Vec::new(),
        warnings: Vec::new(),
        error: Some(error),
        lock_busy: false,
        pending_adoption: 0,
        earliest_pending_since_ms: None,
        can_undo: false,
        reconciled_clean: false,
        known_paths: HashSet::new(),
        db_stamp: None,
        md_stamp: None,
        remote: (project.backend == BackendKind::Remote).then_some(RemoteState {
            queue: TaskQueue::default(),
            outbox_target: None,
            names: ProjectNames::default(),
            synced_ms: None,
            listed: true,
            storage: None,
            access: ProjectAccess::Listed,
            capabilities: SourceCapabilities::read_only(),
            binding: None,
            token_fingerprint: None,
            problem: None,
        }),
    }
}

fn snapshot_from_app(
    project: &Project,
    names: &ProjectNames,
    cfg: ProjectConfig,
    app: &App,
    report: &ReconcileReport,
    today: jiff::civil::Date,
    extra_warnings: Vec<String>,
) -> ProjectSnapshot {
    let mut raw_warnings = extra_warnings;
    raw_warnings.extend(reconcile_warnings(report));
    raw_warnings.extend(app.drain_warnings());

    let reconciled_clean = report.scan_rejected.is_none() && report.held_from_list == 0;
    let can_undo = app.can_undo();
    let earliest_pending_since_ms = match app.earliest_pending_since_ms() {
        Ok(value) => value,
        Err(err) => {
            raw_warnings.push(format!("could not check pending grace timers: {err}"));
            None
        }
    };
    let known_paths = if project.backend == BackendKind::Markdown {
        if let Some(root) = project.path.as_deref() {
            match app.indexed_paths() {
                Ok(paths) => paths.into_iter().map(|rel| root.join(rel)).collect(),
                Err(err) => {
                    raw_warnings.push(format!("could not read indexed task paths: {err}"));
                    HashSet::new()
                }
            }
        } else {
            HashSet::new()
        }
    } else {
        HashSet::new()
    };

    let summaries = match app.list(true) {
        Ok(summaries) => summaries,
        Err(err) => {
            return ProjectSnapshot {
                project: project.clone(),
                config: Some(cfg),
                tasks: Vec::new(),
                warnings: dedup_warnings(raw_warnings),
                error: Some(err.to_string()),
                lock_busy: false,
                pending_adoption: report.pending_adoption,
                earliest_pending_since_ms,
                can_undo,
                reconciled_clean: false,
                known_paths,
                db_stamp: None,
                md_stamp: None,
                remote: None,
            };
        }
    };

    let mut eligibility = if report.scan_rejected.is_some() {
        BTreeMap::new()
    } else {
        match app.list_eligibility(&summaries) {
            Ok(map) => map,
            Err(err) => {
                return ProjectSnapshot {
                    project: project.clone(),
                    config: Some(cfg),
                    tasks: Vec::new(),
                    warnings: dedup_warnings(raw_warnings),
                    error: Some(err.to_string()),
                    lock_busy: false,
                    pending_adoption: report.pending_adoption,
                    earliest_pending_since_ms,
                    can_undo,
                    reconciled_clean: false,
                    known_paths,
                    db_stamp: None,
                    md_stamp: None,
                    remote: None,
                };
            }
        }
    };
    for entry in eligibility.values_mut() {
        names.display_dependencies(&mut entry.waits);
    }

    let tasks = task_rows(
        app,
        project,
        &cfg,
        summaries,
        &eligibility,
        today,
        &mut raw_warnings,
    );

    ProjectSnapshot {
        project: project.clone(),
        config: Some(cfg),
        tasks,
        warnings: dedup_warnings(raw_warnings),
        error: None,
        lock_busy: false,
        pending_adoption: report.pending_adoption,
        earliest_pending_since_ms,
        can_undo,
        reconciled_clean,
        known_paths,
        db_stamp: None,
        md_stamp: None,
        remote: None,
    }
}

pub(crate) fn build_task_row(
    project: &Project,
    cfg: &ProjectConfig,
    project_name: &str,
    summary: TaskSummary,
    eligibility: &BTreeMap<String, TaskEligibility>,
    today_str: &str,
) -> TaskRow {
    let (waits, is_eligible, eligibility_unknown) = match eligibility.get(&summary.uid) {
        Some(status) => (
            status.waits.clone(),
            status.is_eligible,
            status.eligibility_unknown,
        ),
        None => (Vec::new(), false, true),
    };
    let is_terminal = cfg.workflow.terminal.contains(&summary.state);
    let (is_overdue, is_due_today) = summary
        .due
        .as_deref()
        .and_then(|raw| canonical_due_date(raw).ok())
        .map(|due| (due.as_str() < today_str, due == today_str))
        .unwrap_or((false, false));

    TaskRow {
        progress: None,
        project_id: project.id.clone(),
        project_name: project_name.to_string(),
        project_prefix: cfg.prefix.clone(),
        backend: project.backend,
        summary,
        waits,
        is_eligible,
        eligibility_unknown,
        is_terminal,
        is_overdue,
        is_due_today,
    }
}

fn reconcile_warnings(report: &ReconcileReport) -> Vec<String> {
    let mut warnings = cadet_app::format_incomplete_warnings(report);
    if let Some(reason) = &report.partial_reason {
        warnings.push(format!(
            "Partial refresh ({reason}); cached tasks and checkpoint preserved"
        ));
    }
    if report.pending_adoption > 0 {
        warnings.push(format!(
            "{} note(s) ready to adopt",
            report.pending_adoption
        ));
    }
    if report.held_from_list > 0 {
        warnings.push(format!(
            "{} task(s) held back from the list due to unresolved duplicate keys",
            report.held_from_list
        ));
    }
    warnings
}

fn dedup_warnings(warnings: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for msg in warnings {
        if !out.contains(&msg) {
            out.push(msg);
        }
    }
    out
}

pub enum WorkerCommand {
    StoreTaskChange(Box<QueuedMutation>),
    SaveTaskChange {
        command: Box<WorkerCommand>,
        project: Box<Project>,
        expected_binding: Option<String>,
        expected_token_fingerprint: Option<TokenFingerprint>,
        expected_outbox: Option<cadet_app::outbox::OutboxProject>,
    },
    ReadQueuedProject {
        project_id: String,
        today: jiff::civil::Date,
    },
    RefreshWorkspace {
        generation: u64,
        today: jiff::civil::Date,
    },
    RefreshProject {
        project_id: String,
        generation: u64,
        today: jiff::civil::Date,
    },
    RetryRefreshProject {
        project_id: String,
        generation: u64,
        today: jiff::civil::Date,
    },
    RefreshCachedEligibility {
        project_id: String,
    },
    // `cached` reads the last known state and never waits for a source.
    LoadDetail {
        project_id: String,
        uid: String,
        generation: u64,
        cached: bool,
    },
    RefreshSource {
        name: String,
        today: jiff::civil::Date,
    },
    SaveSource {
        form: SourceForm,
        claim: SaveClaim,
    },
    RemoveSource(String),
    CreateTask {
        project_id: String,
        draft: CreateDraft,
        today: jiff::civil::Date,
        generation: u64,
    },
    UpdateTask {
        project_id: String,
        uid: String,
        expected_revision: Revision,
        expected_title: Option<String>,
        expected_body: Option<String>,
        changes: TaskChanges,
        today: jiff::civil::Date,
        detail_generation: Option<u64>,
        project_generation: u64,
    },
    // Applied to the task as it is when its turn comes; only single-field sources check `seen_priorities`.
    ChangeTask {
        project_id: String,
        uid: String,
        changes: TaskChanges,
        tags: TagChange,
        seen_priorities: Vec<Priority>,
        today: jiff::civil::Date,
        project_generation: u64,
    },
    MoveTask {
        project_id: String,
        uid: String,
        force: bool,
        require_terminal: bool,
        target_state: String,
        generation: u64,
        today: jiff::civil::Date,
    },
    CompleteTask {
        project_id: String,
        uid: String,
        generation: u64,
        today: jiff::civil::Date,
    },
    DeleteTask {
        project_id: String,
        uid: String,
        generation: u64,
        today: jiff::civil::Date,
    },
    SetParent {
        project_id: String,
        uid: String,
        expected_parent: Option<TaskUid>,
        target: Option<String>,
        target_project: Option<String>,
        detail_generation: u64,
        project_generation: u64,
        today: jiff::civil::Date,
    },
    AddDependency {
        project_id: String,
        uid: String,
        target: String,
        target_project: Option<String>,
        detail_generation: u64,
        project_generation: u64,
        today: jiff::civil::Date,
    },
    RemoveDependency {
        project_id: String,
        uid: String,
        target: String,
        exact_stored: bool,
        target_project: Option<String>,
        detail_generation: u64,
        project_generation: u64,
        today: jiff::civil::Date,
    },
    UndoProject {
        project_id: String,
        agreed: Option<Box<UndoQuestion>>,
        generation: u64,
        today: jiff::civil::Date,
    },
    AdoptPending {
        project_id: String,
        generation: u64,
        today: jiff::civil::Date,
    },
    PrepareExternalEdit {
        project_id: String,
        uid: String,
        watched_for_task: Vec<(Draft, TaskText)>,
        watched_dirs: Vec<PathBuf>,
    },
    MergeExternalEdit {
        draft_path: PathBuf,
        project_id: String,
        uid: String,
        original: TaskText,
        use_memory_base: bool,
        draft: Draft,
        edited: String,
        generation: u64,
        today: jiff::civil::Date,
    },
}

#[derive(Debug, Clone)]
pub struct CachedTaskEligibility {
    pub progress: Option<Progress>,
    pub depends_on: Vec<String>,
    pub eligibility: cadet_app::TaskEligibility,
}

#[derive(Debug, Clone)]
pub enum WorkerEvent {
    WorkspaceLoaded {
        generation: u64,
        snapshot: WorkspaceSnapshot,
    },
    ProjectLoaded {
        project_id: String,
        generation: u64,
        result: Result<ProjectSnapshot, ServiceError>,
    },
    QueuedProjectRead {
        project_id: String,
        result: Result<ProjectSnapshot, ServiceError>,
    },
    EligibilityRefreshed {
        project_id: String,
        result: Result<BTreeMap<String, CachedTaskEligibility>, ServiceError>,
    },
    DetailLoaded {
        project_id: String,
        uid: String,
        generation: u64,
        cached: bool,
        result: Result<TaskDetailData, ServiceError>,
    },
    // Sent before the token is.
    SourceWarning {
        name: String,
        message: String,
    },
    // `requested` is false when the worker asked by itself, to find out what a failure means.
    SourceRefreshed {
        name: String,
        requested: bool,
        result: Result<SourceLoad, RemoteProblem>,
    },
    SourceSaved {
        name: String,
        result: Result<(), RemoteProblem>,
    },
    SourceSaveCancelled {
        name: String,
    },
    SourceRemoved {
        name: String,
        result: Result<(), RemoteProblem>,
    },
    TaskCreated {
        project_id: String,
        generation: u64,
        result: Result<CreateOutcome, ServiceError>,
    },
    TaskUpdated {
        project_id: String,
        uid: String,
        detail_generation: Option<u64>,
        project_generation: u64,
        result: Result<UpdateOutcome, ServiceError>,
    },
    TaskMoved {
        project_id: String,
        uid: String,
        generation: u64,
        result: Result<MoveOutcome, ServiceError>,
    },
    TaskDeleted {
        project_id: String,
        uid: String,
        generation: u64,
        result: Result<ProjectSnapshot, ServiceError>,
    },
    DependencyChanged {
        project_id: String,
        uid: String,
        detail_generation: u64,
        project_generation: u64,
        result: Result<UpdateOutcome, ServiceError>,
    },
    ProjectUndone {
        project_id: String,
        generation: u64,
        result: Result<UndoAnswer, ServiceError>,
    },
    PendingAdopted {
        project_id: String,
        generation: u64,
        result: Result<AdoptOutcome, ServiceError>,
    },
    ExternalEditPrepared {
        project_id: String,
        uid: String,
        result: Result<PreparedExternalEdit, ServiceError>,
    },
    ExternalEditMerged {
        draft_path: PathBuf,
        project_id: String,
        uid: String,
        generation: u64,
        result: Result<ExternalMergeOutcome, ExternalMergeError>,
    },
}

pub(crate) fn execute_command_with_wait(
    service: &CadetService,
    cmd: WorkerCommand,
    warn: &dyn Fn(&str, &str),
    on_lock_wait: &dyn Fn(&str),
) -> WorkerEvent {
    match cmd {
        WorkerCommand::StoreTaskChange(mutation) => task_queue::store(service, *mutation),
        WorkerCommand::SaveTaskChange {
            command,
            project,
            expected_binding,
            expected_token_fingerprint,
            expected_outbox,
        } => {
            if let Some(expected) = expected_outbox
                && let Err(error) = task_queue::check_direct_save(service, &project.id, &expected)
            {
                return crate::worker::CommandReply::from_command(&command)
                    .into_service_error(error)
                    .expect("a task change has a reply");
            }
            let mut service = service.clone();
            service.task_target = Some(TaskTarget {
                project: *project,
                binding: expected_binding,
                token_fingerprint: expected_token_fingerprint,
            });
            execute_command_with_wait(&service, *command, warn, on_lock_wait)
        }
        WorkerCommand::ReadQueuedProject { project_id, today } => WorkerEvent::QueuedProjectRead {
            result: service.find_project(&project_id).map(|(reg, project)| {
                let (listed, access, capabilities) = service.cached_remote_meta(&reg, &project);
                cached_snapshot(
                    &reg,
                    &project,
                    listed,
                    cached_project_storage(&reg, &project),
                    access,
                    capabilities,
                    Some(reg.project_location(&project)),
                    service.adapters(),
                    today,
                )
            }),
            project_id,
        },
        WorkerCommand::RefreshSource { name, today } => WorkerEvent::SourceRefreshed {
            result: service.refresh_source(&name, today, &|message| warn(&name, message)),
            requested: true,
            name,
        },
        WorkerCommand::SaveSource { form, claim } => {
            let name = form.name.clone();
            if claim.is_cancelled() {
                return WorkerEvent::SourceSaveCancelled { name };
            }
            let result = service.save_source_if(form, || claim.begin_saving(), &|message| {
                warn(&name, message)
            });
            if claim.is_cancelled() {
                return WorkerEvent::SourceSaveCancelled { name };
            }
            WorkerEvent::SourceSaved {
                result: result.map(drop),
                name,
            }
        }
        WorkerCommand::RemoveSource(name) => WorkerEvent::SourceRemoved {
            result: service.remove_source(&name),
            name,
        },
        WorkerCommand::RefreshWorkspace { generation, today } => WorkerEvent::WorkspaceLoaded {
            generation,
            snapshot: service.load_workspace(today),
        },
        WorkerCommand::RefreshProject {
            project_id,
            generation,
            today,
        } => WorkerEvent::ProjectLoaded {
            result: service.load_project_with_limit(&project_id, today, None, |_| {
                on_lock_wait(&project_id);
            }),
            project_id,
            generation,
        },
        WorkerCommand::RetryRefreshProject {
            project_id,
            generation,
            today,
        } => WorkerEvent::ProjectLoaded {
            result: service.load_project_with_limit(
                &project_id,
                today,
                Some(LOCK_RETRY_WAIT),
                |_| {
                    on_lock_wait(&project_id);
                },
            ),
            project_id,
            generation,
        },
        WorkerCommand::RefreshCachedEligibility { project_id } => {
            WorkerEvent::EligibilityRefreshed {
                result: service.load_cached_eligibility(&project_id),
                project_id,
            }
        }
        WorkerCommand::LoadDetail {
            project_id,
            uid,
            generation,
            cached,
        } => WorkerEvent::DetailLoaded {
            result: if cached {
                service.load_cached_detail(&project_id, &uid)
            } else {
                service.load_task_detail_with_wait(&project_id, &uid, on_lock_wait)
            },
            project_id,
            uid,
            generation,
            cached,
        },
        WorkerCommand::CreateTask {
            project_id,
            draft,
            today,
            generation,
        } => WorkerEvent::TaskCreated {
            result: service.create_task_with_wait(&project_id, draft, today, on_lock_wait),
            project_id,
            generation,
        },
        WorkerCommand::UpdateTask {
            project_id,
            uid,
            expected_revision,
            expected_title,
            expected_body,
            changes,
            today,
            detail_generation,
            project_generation,
        } => WorkerEvent::TaskUpdated {
            result: service.update_task_with_wait(
                &project_id,
                &uid,
                &expected_revision,
                expected_title.as_deref(),
                expected_body.as_deref(),
                changes,
                today,
                on_lock_wait,
            ),
            project_id,
            uid,
            detail_generation,
            project_generation,
        },
        WorkerCommand::ChangeTask {
            project_id,
            uid,
            changes,
            tags,
            seen_priorities,
            today,
            project_generation,
        } => WorkerEvent::TaskUpdated {
            result: service.change_task_with_wait(
                &project_id,
                &uid,
                changes,
                &tags,
                &seen_priorities,
                today,
                on_lock_wait,
            ),
            project_id,
            uid,
            detail_generation: None,
            project_generation,
        },
        WorkerCommand::MoveTask {
            project_id,
            uid,
            force,
            require_terminal,
            target_state,
            generation,
            today,
        } => WorkerEvent::TaskMoved {
            result: service.move_task_with_wait(
                &project_id,
                &uid,
                &target_state,
                force,
                require_terminal,
                today,
                on_lock_wait,
            ),
            project_id,
            uid,
            generation,
        },
        WorkerCommand::CompleteTask {
            project_id,
            uid,
            generation,
            today,
        } => WorkerEvent::TaskMoved {
            result: service.complete_task_with_wait(&project_id, &uid, today, on_lock_wait),
            project_id,
            uid,
            generation,
        },
        WorkerCommand::DeleteTask {
            project_id,
            uid,
            generation,
            today,
        } => WorkerEvent::TaskDeleted {
            result: service.delete_task_with_wait(&project_id, &uid, today, on_lock_wait),
            project_id,
            uid,
            generation,
        },
        WorkerCommand::SetParent {
            project_id,
            uid,
            expected_parent,
            target,
            detail_generation,
            project_generation,
            today,
            ..
        } => WorkerEvent::DependencyChanged {
            result: service.change_parent(
                &project_id,
                &uid,
                expected_parent.as_ref(),
                target.as_deref(),
                today,
                on_lock_wait,
            ),
            project_id,
            uid,
            detail_generation,
            project_generation,
        },
        WorkerCommand::AddDependency {
            project_id,
            uid,
            target,
            detail_generation,
            project_generation,
            today,
            ..
        } => WorkerEvent::DependencyChanged {
            result: service.add_dependency_with_wait(
                &project_id,
                &uid,
                &target,
                today,
                on_lock_wait,
            ),
            project_id,
            uid,
            detail_generation,
            project_generation,
        },
        WorkerCommand::RemoveDependency {
            project_id,
            uid,
            target,
            exact_stored,
            detail_generation,
            project_generation,
            today,
            ..
        } => WorkerEvent::DependencyChanged {
            result: service.remove_dependency_with_wait(
                &project_id,
                &uid,
                &target,
                exact_stored,
                today,
                on_lock_wait,
            ),
            project_id,
            uid,
            detail_generation,
            project_generation,
        },
        WorkerCommand::UndoProject {
            project_id,
            agreed,
            generation,
            today,
        } => WorkerEvent::ProjectUndone {
            result: service.undo_project_with_wait(
                &project_id,
                agreed.map(|shown| *shown),
                today,
                on_lock_wait,
            ),
            project_id,
            generation,
        },
        WorkerCommand::AdoptPending {
            project_id,
            generation,
            today,
        } => WorkerEvent::PendingAdopted {
            result: service.adopt_pending_with_wait(&project_id, today, on_lock_wait),
            project_id,
            generation,
        },
        WorkerCommand::PrepareExternalEdit {
            project_id,
            uid,
            watched_for_task,
            watched_dirs,
        } => WorkerEvent::ExternalEditPrepared {
            result: service.prepare_external_edit_with_wait(
                &project_id,
                &uid,
                &watched_for_task,
                &watched_dirs,
                on_lock_wait,
            ),
            project_id,
            uid,
        },
        WorkerCommand::MergeExternalEdit {
            draft_path,
            project_id,
            uid,
            original,
            use_memory_base,
            draft,
            edited,
            generation,
            today,
        } => WorkerEvent::ExternalEditMerged {
            result: service.merge_external_edit_with_wait(
                &project_id,
                &uid,
                original,
                use_memory_base,
                &draft,
                edited,
                today,
                on_lock_wait,
            ),
            draft_path,
            project_id,
            uid,
            generation,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn undone(answer: Result<UndoAnswer, ServiceError>) -> UndoOutcome {
        match answer.unwrap() {
            UndoAnswer::Done(outcome) => *outcome,
            UndoAnswer::Ask(question) => panic!("asked: {question:?}"),
        }
    }

    fn today() -> jiff::civil::Date {
        jiff::civil::date(2026, 8, 10)
    }

    fn write_project_toml(
        path: &Path,
        id: &str,
        prefix: &str,
        workflow_extra: &str,
        defaults: &str,
    ) {
        let src = format!(
            "[project]\nid = \"{id}\"\nname = \"Project {id}\"\nprefix = \"{prefix}\"\n\n\
             [tasks]\nmatch = \"frontmatter\"\n\n\
             [workflow]\n{workflow_extra}\n\n\
             {defaults}\n"
        );
        std::fs::write(path, src).unwrap();
    }

    fn seed_workspace(
        md_workflow: &str,
        md_defaults: &str,
        global_due: Option<&str>,
    ) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let cadet_home = root.join("cadet");
        let md_dir = root.join("md");
        let db_path = root.join("local.db");
        std::fs::create_dir_all(&md_dir).unwrap();
        write_project_toml(
            &md_dir.join("project.toml"),
            "md",
            "MD",
            md_workflow,
            md_defaults,
        );
        write_project_toml(
            &db_path.with_extension("toml"),
            "db",
            "DB",
            "states = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]",
            "",
        );
        cadet_backend_local_db::LocalDbBackend::initialize(&cadet_backend_local_db::Place::new(
            db_path.clone(),
            db_path.with_extension("toml"),
        ))
        .unwrap();

        let mut reg = Registry::load_from(cadet_home.clone()).unwrap();
        reg.upsert_project(Project {
            id: "md".into(),
            path: Some(md_dir.clone()),
            place: None,
            backend: BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.upsert_project(Project {
            id: "db".into(),
            path: Some(db_path.clone()),
            place: None,
            backend: BackendKind::LocalDb,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.set_default("md").unwrap();
        reg.defaults.due = global_due.map(str::to_string);
        reg.save().unwrap();
        (dir, cadet_home, md_dir, db_path)
    }

    fn std_workflow() -> &'static str {
        "states = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]"
    }

    #[test]
    fn a_tag_change_needs_its_own_right_alone_and_full_editing_beside_another_field() {
        let tags = TagChange {
            add: vec!["errand".into()],
            ..Default::default()
        };
        let title = TaskChanges {
            title: Some("New".into()),
            ..Default::default()
        };
        let state = TaskChanges {
            state: Some("done".into()),
            ..Default::default()
        };
        for (changes, needed) in [
            (TaskChanges::default(), Capability::EditTags),
            (title, Capability::Edit),
            (state, Capability::Edit),
        ] {
            assert_eq!(needed_edit(&changes, &tags), Some(needed), "{changes:?}");
        }
    }

    #[test]
    fn a_change_is_checked_and_its_due_date_resolved_like_an_edit() {
        let (_dir, home, ..) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home);
        let draft = CreateDraft {
            title: "task".into(),
            ..Default::default()
        };
        let uid = svc.create_task("db", draft, today()).unwrap().created.uid;
        let change = |changes| svc.change_task("db", &uid, changes, &TagChange::default(), today());

        let due = TaskChanges {
            due: Some(Some("+2d".into())),
            ..Default::default()
        };
        let task = change(due).unwrap().detail.task;
        assert_eq!(task.due.as_deref(), Some("2026-08-12"));

        let title = TaskChanges {
            title: Some("  ".into()),
            ..Default::default()
        };
        assert!(change(title).is_err());
    }

    #[test]
    fn service_covers_workspace_create_move_update_deps_delete_and_undo() {
        let (_dir, home, md_dir, _db_path) =
            seed_workspace(std_workflow(), "[defaults]\ndue = \"+2d\"", Some("+7d"));
        let svc = CadetService::new(home);

        let ws = svc.load_workspace(today());
        assert_eq!(ws.registry_error, None);
        assert_eq!(ws.projects.len(), 2);
        assert_eq!(ws.global_due_default.as_deref(), Some("+7d"));

        let created_a = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "[urgent] First task | Details here".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        assert_eq!(created_a.created.key, TaskKey::new("MD", 1));
        let task_a_row = created_a
            .snapshot
            .tasks
            .iter()
            .find(|t| t.summary.uid == created_a.created.uid)
            .unwrap();
        assert_eq!(task_a_row.summary.title, "First task");
        assert_eq!(task_a_row.summary.tags, vec!["urgent"]);
        assert_eq!(task_a_row.summary.due.as_deref(), Some("2026-08-12"));
        assert!(task_a_row.is_eligible);

        let detail_a = svc.load_task_detail("md", &created_a.created.uid).unwrap();
        assert_eq!(detail_a.task.body, "Details here");
        let task_file = PathBuf::from(detail_a.file_path.as_ref().unwrap());
        let raw_before = std::fs::read_to_string(&task_file).unwrap();
        let unpadded = raw_before.replace("due: 2026-08-12", "due: 2026-8-12");
        assert_ne!(unpadded, raw_before);
        std::fs::write(&task_file, &unpadded).unwrap();

        let reloaded_a = svc.load_task_detail("md", &created_a.created.uid).unwrap();
        let updated_a = svc
            .update_task(
                "md",
                &created_a.created.uid,
                &reloaded_a.revision,
                TaskChanges {
                    title: Some("First task renamed".into()),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        assert_eq!(updated_a.detail.task.title, "First task renamed");
        let raw_after = std::fs::read_to_string(&task_file).unwrap();
        assert!(raw_after.contains("due: 2026-8-12"), "raw:\n{raw_after}");

        let stale_err = svc
            .update_task(
                "md",
                &created_a.created.uid,
                &reloaded_a.revision,
                TaskChanges {
                    title: Some("Stale edit".into()),
                    ..Default::default()
                },
                today(),
            )
            .unwrap_err();
        assert!(matches!(stale_err, ServiceError::RevisionConflict { .. }));

        let created_b = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Second task".into(),
                    due: None,
                    no_due: true,
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let task_b_row = created_b
            .snapshot
            .tasks
            .iter()
            .find(|t| t.summary.uid == created_b.created.uid)
            .unwrap();
        assert_eq!(task_b_row.summary.due, None);

        let dep_added = svc
            .add_dependency(
                "md",
                &created_b.created.uid,
                &created_a.created.uid,
                today(),
            )
            .unwrap();
        let row_b = dep_added
            .snapshot
            .tasks
            .iter()
            .find(|t| t.summary.uid == created_b.created.uid)
            .unwrap();
        assert!(!row_b.is_eligible);
        assert_eq!(row_b.waits.len(), 1);
        assert_eq!(row_b.waits[0].reason, Some("unfinished"));

        let del_err = svc
            .delete_task("md", &created_a.created.uid, today())
            .unwrap_err();
        assert!(
            del_err.to_string().contains("depends on it"),
            "unexpected delete error: {del_err}"
        );

        let completed = svc
            .complete_task("md", &created_a.created.uid, today())
            .unwrap();
        assert_eq!(completed.unblocked, vec![TaskKey::new("MD", 2)]);
        let row_b_after = completed
            .snapshot
            .tasks
            .iter()
            .find(|t| t.summary.uid == created_b.created.uid)
            .unwrap();
        assert!(row_b_after.is_eligible);
        assert!(row_b_after.waits.is_empty());

        let dep_removed = svc
            .remove_dependency(
                "md",
                &created_b.created.uid,
                &created_a.created.uid,
                today(),
            )
            .unwrap();
        assert!(dep_removed.detail.dependencies.is_empty());

        let after_del = svc
            .delete_task("md", &created_b.created.uid, today())
            .unwrap();
        assert_eq!(after_del.tasks.len(), 1);

        let undone = undone(svc.undo_project("md", None, today())).snapshot;
        assert_eq!(undone.tasks.len(), 2);
        assert!(
            undone
                .tasks
                .iter()
                .any(|t| t.summary.uid == created_b.created.uid)
        );

        let db_created = svc
            .create_task(
                "db",
                CreateDraft {
                    title: "DB task".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        assert_eq!(db_created.created.key, TaskKey::new("DB", 1));
        assert_eq!(
            db_created
                .snapshot
                .tasks
                .iter()
                .find(|t| t.summary.uid == db_created.created.uid)
                .unwrap()
                .summary
                .due
                .as_deref(),
            Some("2026-08-17")
        );
        let db_undo_err = svc.undo_project("db", None, today()).unwrap_err();
        assert!(db_undo_err.to_string().contains("undo"));
        assert!(md_dir.exists());
    }

    #[test]
    fn undo_immediately_removes_undone_markdown_add_without_grace_ghost() {
        let (_dir, home, _md_dir, _db_path) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home);

        let first = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Keep me".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let second = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Undo me".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        assert_eq!(second.snapshot.tasks.len(), 2);
        assert!(second.snapshot.can_undo);

        let after_undo = undone(svc.undo_project("md", None, today())).snapshot;
        assert_eq!(after_undo.tasks.len(), 1);
        assert_eq!(after_undo.tasks[0].summary.uid, first.created.uid);
        assert_eq!(after_undo.earliest_pending_since_ms, None);
    }

    #[test]
    fn complete_task_respects_custom_empty_and_restricted_workflows() {
        let (_dir, home_custom, _, _) = seed_workspace(
            "states = [\"open\", \"closed\"]\ninitial = \"open\"\nterminal = [\"closed\"]",
            "",
            None,
        );
        let svc_custom = CadetService::new(home_custom);
        let t = svc_custom
            .create_task(
                "md",
                CreateDraft {
                    title: "Custom finish".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let done = svc_custom
            .complete_task("md", &t.created.uid, today())
            .unwrap();
        assert_eq!(done.snapshot.tasks[0].summary.state, "closed");
        assert!(done.snapshot.tasks[0].is_terminal);

        let (_dir2, home_empty, _, _) = seed_workspace(
            "states = [\"open\", \"active\"]\ninitial = \"open\"\nterminal = []",
            "",
            None,
        );
        let svc_empty = CadetService::new(home_empty);
        let t2 = svc_empty
            .create_task(
                "md",
                CreateDraft {
                    title: "No terminal".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let err = svc_empty
            .complete_task("md", &t2.created.uid, today())
            .unwrap_err();
        assert!(err.to_string().contains("no terminal state"));

        let (_dir3, home_restricted, _, _) = seed_workspace(
            "states = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n\
             [workflow.transitions]\ntodo = [\"doing\"]\ndoing = [\"done\"]\ndone = []",
            "",
            None,
        );
        let svc_restricted = CadetService::new(home_restricted);
        let t3 = svc_restricted
            .create_task(
                "md",
                CreateDraft {
                    title: "Step first".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let err = svc_restricted
            .complete_task("md", &t3.created.uid, today())
            .unwrap_err();
        assert!(
            err.to_string().contains("todo") && err.to_string().contains("done"),
            "err: {err}"
        );
        let moved = svc_restricted
            .move_task("md", &t3.created.uid, "doing", today())
            .unwrap();
        assert_eq!(moved.snapshot.tasks[0].summary.state, "doing");
        let finished = svc_restricted
            .complete_task("md", &t3.created.uid, today())
            .unwrap();
        assert_eq!(finished.snapshot.tasks[0].summary.state, "done");

        let (_dir4, home_pref, _, _) = seed_workspace(
            "states = [\"open\", \"shipped\", \"done\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"done\"]",
            "",
            None,
        );
        let svc_pref = CadetService::new(home_pref);
        let t4 = svc_pref
            .create_task(
                "md",
                CreateDraft {
                    title: "Prefer done".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let pref_done = svc_pref
            .complete_task("md", &t4.created.uid, today())
            .unwrap();
        assert_eq!(pref_done.snapshot.tasks[0].summary.state, "done");

        let (_dir5, home_multi, _, _) = seed_workspace(
            "states = [\"open\", \"done\", \"shipped\", \"wontfix\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"wontfix\"]",
            "",
            None,
        );
        let svc_multi = CadetService::new(home_multi);
        let t5 = svc_multi
            .create_task(
                "md",
                CreateDraft {
                    title: "Multiple terminals".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let err = svc_multi
            .complete_task("md", &t5.created.uid, today())
            .unwrap_err();
        match err {
            ServiceError::ChooseTerminal(question) => {
                assert_eq!(question.task.uid, t5.created.uid);
                assert_eq!(question.current_state, "open");
                assert_eq!(question.states, vec!["shipped", "wontfix"]);
            }
            other => panic!("expected ChooseTerminal, got {other:?}"),
        }
        let reloaded = svc_multi.load_task_detail("md", &t5.created.uid).unwrap();
        assert_eq!(reloaded.task.state, "open");
    }

    #[test]
    fn completion_rechecks_terminal_membership_after_workflow_change() {
        let (_dir, home, md_dir, _) = seed_workspace(
            "states = [\"open\", \"shipped\", \"wontfix\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"wontfix\"]",
            "",
            None,
        );
        let svc = CadetService::new(home);
        let parent = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Parent".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap()
            .created;
        svc.create_task(
            "md",
            CreateDraft {
                title: "Open child".into(),
                parent: Some(TaskUid::parse(&parent.uid).unwrap()),
                ..Default::default()
            },
            today(),
        )
        .unwrap();

        let confirm = svc
            .move_task_with_wait("md", &parent.uid, "shipped", false, true, today(), &|_| {})
            .unwrap_err();
        let question = match confirm {
            ServiceError::ConfirmClose(q) => q,
            other => panic!("expected ConfirmClose, got {other:?}"),
        };
        assert!(question.require_terminal);

        let project_toml = md_dir.join("project.toml");
        let updated = std::fs::read_to_string(&project_toml).unwrap().replace(
            "terminal = [\"shipped\", \"wontfix\"]",
            "terminal = [\"wontfix\"]",
        );
        std::fs::write(&project_toml, updated).unwrap();

        let err = svc
            .move_task_with_wait(
                "md",
                &parent.uid,
                &question.state,
                true,
                question.require_terminal,
                today(),
                &|_| {},
            )
            .unwrap_err();
        assert!(err.to_string().contains("not a terminal state"), "{err}");
        assert_eq!(
            svc.load_task_detail("md", &parent.uid).unwrap().task.state,
            "open"
        );

        let moved = svc
            .move_task("md", &parent.uid, "shipped", today())
            .unwrap();
        assert_eq!(
            moved
                .snapshot
                .tasks
                .iter()
                .find(|r| r.summary.uid == parent.uid)
                .unwrap()
                .summary
                .state,
            "shipped"
        );
    }

    #[test]
    fn worker_answers_and_stops_when_dropped() {
        let (_dir, home, _, _) = seed_workspace(std_workflow(), "", None);
        let worker = CadetWorker::new(home);
        let rx = worker.events();
        assert!(worker.send(WorkerCommand::RefreshWorkspace {
            generation: 1,
            today: today(),
        }));
        let ev = rx.recv_blocking().unwrap();
        assert!(matches!(
            ev,
            WorkerEvent::WorkspaceLoaded { generation: 1, .. }
        ));
        drop(worker);
        assert!(rx.is_closed());
    }

    #[test]
    fn adopt_pending_handles_markdown_localdb_and_key_space_exhaustion() {
        let (_dir, home, md_dir, _) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home.clone());

        let db_err = svc.adopt_pending("db", today()).unwrap_err();
        assert!(db_err.to_string().contains("does not support adopt"));

        std::fs::write(
            md_dir.join("loose.md"),
            "---\nstate: todo\ntitle: Loose note\n---\nBody\n",
        )
        .unwrap();
        let adopted = svc.adopt_pending("md", today()).unwrap();
        assert_eq!(adopted.adopted, 1);
        assert_eq!(adopted.held, 0);
        assert_eq!(adopted.snapshot.tasks.len(), 1);
        assert_eq!(adopted.snapshot.tasks[0].summary.title, "Loose note");

        let max_uid = TaskUid::generate();
        std::fs::write(
            md_dir.join("max-key.md"),
            format!(
                "---\nuid: {}\nkey: MD-{}\nstate: todo\ntitle: Max Key\ncreated: 2026-08-10T00:00:00Z\nupdated: 2026-08-10T00:00:00Z\n---\n",
                max_uid.as_str(),
                u32::MAX
            ),
        )
        .unwrap();
        let loaded = svc.load_project("md", today()).unwrap();
        assert_eq!(loaded.tasks.len(), 2);

        std::fs::write(
            md_dir.join("blocked-adopt.md"),
            "---\nstate: todo\ntitle: Blocked note\n---\n",
        )
        .unwrap();
        let held_err = svc.adopt_pending("md", today()).unwrap_err().to_string();
        assert!(
            held_err.contains("held back") && held_err.contains("no task key number is left"),
            "unexpected held_adoptions error: {held_err}"
        );
    }

    #[test]
    fn eligibility_marks_missing_and_cycle_prerequisites_as_ineligible() {
        let (_dir, home, md_dir, _) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home);

        let missing_uid = TaskUid::generate();
        let missing_dep = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
        std::fs::write(
            md_dir.join("missing-dep.md"),
            format!(
                "---\nuid: {}\nkey: MD-1\nstate: todo\ntitle: Missing Prereq\ndepends_on:\n  - {missing_dep}\ncreated: 2026-08-10T00:00:00Z\nupdated: 2026-08-10T00:00:00Z\n---\n",
                missing_uid.as_str()
            ),
        )
        .unwrap();

        let cyc_a = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Cycle A".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let cyc_b = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Cycle B".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let path_a = PathBuf::from(
            svc.load_task_detail("md", &cyc_a.created.uid)
                .unwrap()
                .file_path
                .unwrap(),
        );
        let path_b = PathBuf::from(
            svc.load_task_detail("md", &cyc_b.created.uid)
                .unwrap()
                .file_path
                .unwrap(),
        );
        let raw_a = std::fs::read_to_string(&path_a).unwrap().replace(
            "created:",
            &format!("depends_on:\n  - {}\ncreated:", cyc_b.created.uid),
        );
        let raw_b = std::fs::read_to_string(&path_b).unwrap().replace(
            "created:",
            &format!("depends_on:\n  - {}\ncreated:", cyc_a.created.uid),
        );
        std::fs::write(&path_a, raw_a).unwrap();
        std::fs::write(&path_b, raw_b).unwrap();

        let snap = svc.load_project("md", today()).unwrap();
        let missing_row = snap
            .tasks
            .iter()
            .find(|r| r.summary.uid == missing_uid.as_str())
            .unwrap();
        assert!(!missing_row.is_eligible);
        assert_eq!(missing_row.waits.len(), 1);
        assert_eq!(missing_row.waits[0].reason, Some("missing"));

        let row_a = snap
            .tasks
            .iter()
            .find(|r| r.summary.uid == cyc_a.created.uid)
            .unwrap();
        assert!(!row_a.is_eligible);
        assert_eq!(row_a.waits.len(), 1);
        assert_eq!(row_a.waits[0].reason, Some("cycle"));
    }

    #[test]
    fn delete_task_refuses_when_scan_rejected() {
        let (_dir, home, md_dir, _) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home);

        let mut uids = Vec::new();
        for i in 0..20 {
            let created = svc
                .create_task(
                    "md",
                    CreateDraft {
                        title: format!("Task {i}"),
                        ..Default::default()
                    },
                    today(),
                )
                .unwrap();
            uids.push(created.created.uid);
        }
        let keep_path = PathBuf::from(
            svc.load_task_detail("md", &uids[0])
                .unwrap()
                .file_path
                .unwrap(),
        );
        for entry in std::fs::read_dir(&md_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "md") && path != keep_path {
                std::fs::remove_file(path).unwrap();
            }
        }

        let err = svc.delete_task("md", &uids[0], today()).unwrap_err();
        assert!(err.to_string().contains("scan is rejected"), "err: {err}");
        let snap = svc.load_project("md", today()).unwrap();
        assert!(!snap.reconciled_clean);
        assert_eq!(snap.tasks.len(), 20);
        assert!(
            snap.tasks
                .iter()
                .all(|task| !task.is_eligible && task.eligibility_unknown)
        );
    }

    #[test]
    fn held_duplicate_key_cannot_mutate_or_delete_indexed_task() {
        let (_dir, home, md_dir, _) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home);

        let uid_one = TaskUid::generate();
        let uid_two = TaskUid::generate();
        std::fs::write(
            md_dir.join("aaa-first.md"),
            format!(
                "---\nuid: {}\nkey: MD-{}\nstate: todo\ntitle: Indexed Holder\ncreated: 2026-08-10T00:00:00Z\nupdated: 2026-08-10T00:00:00Z\n---\n",
                uid_one.as_str(),
                u32::MAX
            ),
        )
        .unwrap();
        std::fs::write(
            md_dir.join("zzz-second.md"),
            format!(
                "---\nuid: {}\nkey: MD-{}\nstate: todo\ntitle: Held Duplicate\ncreated: 2026-08-10T00:00:00Z\nupdated: 2026-08-10T00:00:00Z\n---\n",
                uid_two.as_str(),
                u32::MAX
            ),
        )
        .unwrap();

        let snap = svc.load_project("md", today()).unwrap();
        assert_eq!(snap.tasks.len(), 1);
        let indexed_uid = snap.tasks[0].summary.uid.clone();
        let held_uid = if indexed_uid == uid_one.as_str() {
            uid_two.as_str().to_string()
        } else {
            uid_one.as_str().to_string()
        };

        assert!(svc.move_task("md", &held_uid, "doing", today()).is_err());
        assert!(svc.complete_task("md", &held_uid, today()).is_err());
        assert!(svc.delete_task("md", &held_uid, today()).is_err());

        let after = svc.load_project("md", today()).unwrap();
        assert_eq!(after.tasks.len(), 1);
        assert_eq!(after.tasks[0].summary.uid, indexed_uid);
        assert_eq!(after.tasks[0].summary.state, "todo");
    }

    #[test]
    fn remove_dependency_resolves_task_key_and_update_reconciles_key_renumber() {
        let (_dir, home, md_dir, _) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home.clone());

        let blocker = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Blocker".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let dependent = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Dependent".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();

        let added = svc
            .add_dependency(
                "md",
                &dependent.created.uid,
                &blocker.created.key.to_string(),
                today(),
            )
            .unwrap();
        assert_eq!(added.detail.dependencies.len(), 1);

        let removed = svc
            .remove_dependency(
                "md",
                &dependent.created.uid,
                &blocker.created.key.to_string(),
                today(),
            )
            .unwrap();
        assert!(removed.detail.dependencies.is_empty());
        let dep_row = removed
            .snapshot
            .tasks
            .iter()
            .find(|r| r.summary.uid == dependent.created.uid)
            .unwrap();
        assert!(dep_row.is_eligible);

        let detail = svc.load_task_detail("md", &dependent.created.uid).unwrap();
        let dep_path = PathBuf::from(detail.file_path.as_ref().unwrap());
        let dep_raw = std::fs::read_to_string(&dep_path)
            .unwrap()
            .replace("key: MD-2", "key: MD-1");
        std::fs::write(&dep_path, dep_raw).unwrap();
        let reloaded = svc.load_task_detail("md", &dependent.created.uid).unwrap();

        let reg = Registry::load_from(home).unwrap();
        let index = cadet_store_sqlite::SqliteIndex::open(&reg.index_path()).unwrap();
        let md_root = std::fs::canonicalize(&md_dir).unwrap_or(md_dir);
        let pending_rel = dep_path
            .strip_prefix(&md_root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        index
            .mark_pending_renumber("md", &pending_rel, &reloaded.revision, 1)
            .unwrap();

        let updated = svc
            .update_task(
                "md",
                &dependent.created.uid,
                &reloaded.revision,
                TaskChanges::default(),
                today(),
            )
            .unwrap();
        let row = updated
            .snapshot
            .tasks
            .iter()
            .find(|r| r.summary.uid == dependent.created.uid)
            .unwrap();
        assert_eq!(updated.detail.task.key, row.summary.key);
        assert_ne!(updated.detail.task.key, TaskKey::new("MD", 1));
    }

    #[test]
    fn external_edit_crash_recovery_does_not_duplicate_inserted_lines() {
        let (_dir, home, _md_dir, _) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home);
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Crash test".into(),
                    body: "line one\nline three".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let PreparedExternalEdit::Ready {
            original, draft, ..
        } = svc
            .prepare_external_edit("md", &created.created.uid, &[], &[])
            .unwrap()
        else {
            panic!("expected Ready");
        };

        let edited = original.text.replace("line one\n", "line one\ninserted\n");
        std::fs::write(&original.path, &edited).unwrap();
        std::fs::write(draft.path(), &edited).unwrap();

        let outcome = svc
            .merge_external_edit(
                "md",
                &created.created.uid,
                original.clone(),
                false,
                &draft,
                edited.clone(),
                today(),
            )
            .unwrap();
        let detail = outcome.detail.unwrap();
        assert_eq!(
            detail.task.body.matches("inserted").count(),
            1,
            "body was: {:?}",
            detail.task.body
        );

        let with_other = edited
            .replace("state: todo", "state: doing")
            .replace("line three", "LINE THREE");
        std::fs::write(&original.path, &with_other).unwrap();
        let outcome2 = svc
            .merge_external_edit(
                "md",
                &created.created.uid,
                original,
                false,
                &draft,
                edited,
                today(),
            )
            .unwrap();
        let detail2 = outcome2.detail.unwrap();
        assert_eq!(detail2.task.state, "doing");
        assert_eq!(
            detail2.task.body.matches("inserted").count(),
            1,
            "body was: {:?}",
            detail2.task.body
        );
        assert!(detail2.task.body.contains("LINE THREE"));
    }

    #[test]
    fn external_edit_follows_moved_task_by_uid_and_never_recreates_old_path() {
        let (_dir, home, md_dir, _) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home);
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Move me".into(),
                    body: "initial".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let PreparedExternalEdit::Ready {
            original, draft, ..
        } = svc
            .prepare_external_edit("md", &created.created.uid, &[], &[])
            .unwrap()
        else {
            panic!("expected Ready");
        };

        let old_path = PathBuf::from(&original.path);
        let new_path = md_dir.join("moved-task.md");
        std::fs::rename(&old_path, &new_path).unwrap();

        let edited = original.text.replace("initial", "updated after move");
        std::fs::write(draft.path(), &edited).unwrap();
        let outcome = svc
            .merge_external_edit(
                "md",
                &created.created.uid,
                original,
                false,
                &draft,
                edited,
                today(),
            )
            .unwrap();
        assert!(!old_path.exists());
        assert!(new_path.exists());
        assert!(
            outcome
                .detail
                .unwrap()
                .task
                .body
                .contains("updated after move")
        );
    }

    #[test]
    fn external_edit_reads_original_from_disk_even_if_memory_base_was_dropped() {
        let (_dir, home, _md_dir, _) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home);
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Disk base test".into(),
                    body: "line 1\nline 2\nline 3".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let PreparedExternalEdit::Ready {
            original, draft, ..
        } = svc
            .prepare_external_edit("md", &created.created.uid, &[], &[])
            .unwrap()
        else {
            panic!("expected Ready");
        };

        let edited1 = original.text.replace("line 1", "line 1\ninserted_1");
        std::fs::write(draft.path(), &edited1).unwrap();
        let _ = svc
            .merge_external_edit(
                "md",
                &created.created.uid,
                original.clone(),
                false,
                &draft,
                edited1.clone(),
                today(),
            )
            .unwrap();

        let edited2 = edited1.replace("line 3", "line 3_updated");
        std::fs::write(draft.path(), &edited2).unwrap();
        let outcome2 = svc
            .merge_external_edit(
                "md",
                &created.created.uid,
                original,
                false,
                &draft,
                edited2,
                today(),
            )
            .unwrap();
        let body = outcome2.detail.unwrap().task.body;
        assert_eq!(body.matches("inserted_1").count(), 1, "body: {body:?}");
        assert_eq!(body.matches("line 3_updated").count(), 1, "body: {body:?}");
    }

    #[test]
    fn external_edit_busy_lock_returns_lock_busy_and_keeps_copy() {
        let (_dir, home, _md_dir, _) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home.clone());
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Lock test".into(),
                    body: "initial".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let PreparedExternalEdit::Ready {
            original, draft, ..
        } = svc
            .prepare_external_edit("md", &created.created.uid, &[], &[])
            .unwrap()
        else {
            panic!("expected Ready");
        };

        let edited = original.text.replace("initial", "saved while locked");
        std::fs::write(draft.path(), &edited).unwrap();

        let reg = Registry::load_from(home).unwrap();
        let project = reg.find("md").unwrap().clone();
        let _lock = reg.lock_tasks(&project, |_| {}).unwrap();

        let err = svc
            .merge_external_edit(
                "md",
                &created.created.uid,
                original,
                false,
                &draft,
                edited.clone(),
                today(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            ExternalMergeError::LockBusy {
                path: draft.path().to_path_buf()
            }
        );
        assert_eq!(draft.read().unwrap(), edited);
    }

    #[cfg(unix)]
    #[test]
    fn external_edit_base_error_still_returns_ok_with_warning_and_new_base() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, home, _md_dir, _) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home);
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Base error test".into(),
                    body: "initial".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let PreparedExternalEdit::Ready {
            original, draft, ..
        } = svc
            .prepare_external_edit("md", &created.created.uid, &[], &[])
            .unwrap()
        else {
            panic!("expected Ready");
        };

        let edited = original.text.replace("initial", "saved despite ro dir");
        std::fs::write(draft.path(), &edited).unwrap();
        std::fs::set_permissions(draft.dir(), std::fs::Permissions::from_mode(0o500)).unwrap();

        let outcome = svc.merge_external_edit(
            "md",
            &created.created.uid,
            original,
            false,
            &draft,
            edited.clone(),
            today(),
        );
        std::fs::set_permissions(draft.dir(), std::fs::Permissions::from_mode(0o700)).unwrap();

        let outcome = outcome.expect("save_edit succeeded so outcome must be Ok");
        assert_eq!(outcome.new_base, edited);
        assert!(!outcome.warnings.is_empty());
        assert!(
            outcome
                .detail
                .unwrap()
                .task
                .body
                .contains("saved despite ro dir")
        );
    }

    #[test]
    fn local_db_service_restore_and_missing_blank_stand_in() {
        let (dir, home, _md_dir, db_path) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home);

        for i in 1..=20 {
            svc.create_task(
                "db",
                CreateDraft {
                    title: format!("Task {i}"),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        }
        let backup = dir.path().join("backup.db");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute("VACUUM INTO ?1", [backup.to_str().unwrap()])
                .unwrap();
        }

        for i in 21..=30 {
            svc.create_task(
                "db",
                CreateDraft {
                    title: format!("Extra {i}"),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        }
        let snap = svc.load_workspace(today());
        let db_snap = snap.projects.iter().find(|p| p.project.id == "db").unwrap();
        assert_eq!(db_snap.tasks.len(), 30);

        for suffix in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", db_path.display(), suffix));
        }
        std::fs::copy(&backup, &db_path).unwrap();

        let snap = svc.load_workspace(today());
        let db_snap = snap.projects.iter().find(|p| p.project.id == "db").unwrap();
        assert_eq!(db_snap.error, None);
        assert_eq!(db_snap.tasks.len(), 20);

        let after = svc
            .create_task(
                "db",
                CreateDraft {
                    title: "After 31".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        assert_eq!(after.created.key.to_string(), "DB-31");

        // Missing file reports error naming path and creates nothing.
        std::fs::remove_file(&db_path).unwrap();
        let wal = PathBuf::from(format!("{}-wal", db_path.display()));
        let shm = PathBuf::from(format!("{}-shm", db_path.display()));
        let _ = std::fs::remove_file(&wal);
        let _ = std::fs::remove_file(&shm);

        let snap = svc.load_workspace(today());
        let db_snap = snap.projects.iter().find(|p| p.project.id == "db").unwrap();
        let err = db_snap.error.as_deref().unwrap();
        assert!(err.contains(&db_path.display().to_string()), "{err}");
        assert!(err.contains("is missing"), "{err}");
        assert!(!db_path.exists());
        assert!(!wal.exists());
        assert!(!shm.exists());

        // Blank file reports error naming path.
        std::fs::write(&db_path, "").unwrap();
        let snap = svc.load_workspace(today());
        let db_snap = snap.projects.iter().find(|p| p.project.id == "db").unwrap();
        let err = db_snap.error.as_deref().unwrap();
        assert!(err.contains(&db_path.display().to_string()), "{err}");
        assert!(err.contains("is empty"), "{err}");

        // Stand-in file reports error naming path.
        std::fs::remove_file(&db_path).unwrap();
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE tasks (uid TEXT PRIMARY KEY, key_prefix TEXT NOT NULL, key_num INTEGER NOT NULL, title TEXT NOT NULL, state TEXT NOT NULL, created TEXT NOT NULL, updated TEXT NOT NULL, due TEXT, priority INTEGER NOT NULL, body TEXT NOT NULL, renumbered_from TEXT, possible_duplicate_of TEXT, seq INTEGER NOT NULL);
                 CREATE TABLE task_tags (uid TEXT NOT NULL, ord INTEGER NOT NULL, tag TEXT NOT NULL, PRIMARY KEY (uid, ord));
                 CREATE TABLE task_dependencies (uid TEXT NOT NULL, ord INTEGER NOT NULL, prerequisite TEXT NOT NULL, PRIMARY KEY (uid, ord));
                 CREATE TABLE task_fields (uid TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY (uid, name));
                 CREATE TABLE deleted (uid TEXT PRIMARY KEY, seq INTEGER NOT NULL);
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
                 INSERT INTO meta (k, v) VALUES ('change_seq', '0'), ('prune_floor', '-1'), ('stand_in', '1');",
            )
            .unwrap();
        }
        let snap = svc.load_workspace(today());
        let db_snap = snap.projects.iter().find(|p| p.project.id == "db").unwrap();
        let err = db_snap.error.as_deref().unwrap();
        assert!(err.contains(&db_path.display().to_string()), "{err}");
        assert!(err.contains("is empty"), "{err}");

        // Putting the backup back restores everything.
        std::fs::copy(&backup, &db_path).unwrap();
        let snap = svc.load_workspace(today());
        let db_snap = snap.projects.iter().find(|p| p.project.id == "db").unwrap();
        assert_eq!(db_snap.error, None);
        assert_eq!(db_snap.tasks.len(), 20);
    }

    #[test]
    fn cached_snapshot_treats_never_synced_remote_with_cached_config_as_not_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            "[projects.rem]\nbackend = \"remote\"\nurl = \"http://127.0.0.1:1\"\n",
        )
        .unwrap();
        let reg = Registry::load_from(home.clone()).unwrap();
        let index = cadet_store_sqlite::SqliteIndex::open(&reg.index_path()).unwrap();
        index
            .bind_source("rem", "http://127.0.0.1:1", None)
            .unwrap();
        index
            .cache_project_config(
                "rem",
                "[project]\nid = \"rem\"\nprefix = \"REM\"\n\n[workflow]\nstates = [\"todo\"]\ninitial = \"todo\"\nterminal = []\n",
            )
            .unwrap();

        let project = reg.find("rem").unwrap();
        let snap = cached_snapshot(
            &reg,
            project,
            false,
            None,
            ProjectAccess::Unlisted,
            SourceCapabilities::full(),
            None,
            &AdapterRegistry::default(),
            today(),
        );
        assert_eq!(snap.error, None);
        assert!(snap.tasks.is_empty());
        assert!(snap.config.is_none());
    }

    #[test]
    fn add_dependency_accepts_foreign_key_and_qualified_project_key() {
        let (_dir, home, _md_dir, _db_path) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home);

        let md1 = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Alpha".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let db1 = svc
            .create_task(
                "db",
                CreateDraft {
                    title: "Beta 1".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let db2 = svc
            .create_task(
                "db",
                CreateDraft {
                    title: "Beta 2".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();

        let out1 = svc
            .add_dependency("md", &md1.created.uid, "DB-1", today())
            .unwrap();
        let row1 = out1
            .snapshot
            .tasks
            .iter()
            .find(|t| t.summary.uid == md1.created.uid)
            .unwrap();
        assert_eq!(row1.waits[0].project.as_deref(), Some("db"));
        assert_eq!(row1.waits[0].key.as_deref(), Some("DB-1"));

        let out2 = svc
            .add_dependency("md", &md1.created.uid, "db/DB-2", today())
            .unwrap();
        let row2 = out2
            .snapshot
            .tasks
            .iter()
            .find(|t| t.summary.uid == md1.created.uid)
            .unwrap();
        assert!(
            row2.waits
                .iter()
                .any(|w| w.uid == db2.created.uid && w.project.as_deref() == Some("db"))
        );
        let _ = db1;
    }

    #[test]
    fn open_transfer_blocks_desktop_writes_and_refresh_shows_moved_task() {
        let (_dir, home, _md_dir, _db_path) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home.clone());

        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Desktop transfer task".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let uid = created.created.uid.clone();
        let detail = svc.load_task_detail("md", &uid).unwrap();

        let intent = cadet_app::OpenTransfer {
            version: 1,
            uid: uid.as_str().to_string(),
            source_project: "md".into(),
            source_key: "MD-1".into(),
            source_revision: detail.revision.as_str().to_string(),
            target_project: "db".into(),
            target_is_remote: false,
            reserved_key: None,
            target_key: None,
            target_written_revision: None,
            target_written_text_hash: None,
            target_committed: false,
            with_sub_tasks: false,
            source_path: None,
            source_text_hash: None,
            source_text: None,
            dropped_frontmatter_keys: Vec::new(),
            stage: cadet_app::TransferStage::Started,
            state_override: None,
            priority_override: None,
            drop_fields: false,
            dropped_fields: Vec::new(),
            state_mapped_from: None,
            priority_mapped_from: None,
            batch_uids: vec![uid.as_str().to_string()],
            target_task: None,
            created_at: jiff::Timestamp::now().to_string(),
        };
        cadet_app::save_open_transfer(&home.join("transfers"), &intent).unwrap();

        let change_err = svc
            .change_task(
                "md",
                &uid,
                TaskChanges {
                    title: Some("Blocked desktop edit".into()),
                    ..Default::default()
                },
                &TagChange::default(),
                today(),
            )
            .unwrap_err()
            .to_string();
        assert!(
            change_err.contains("cadet --project md transfer MD-1 --to db"),
            "{change_err}"
        );

        let delete_err = svc
            .delete_task("md", &uid, today())
            .unwrap_err()
            .to_string();
        assert!(
            delete_err.contains("cadet --project md transfer MD-1 --to db"),
            "{delete_err}"
        );

        let ws_open = svc.load_workspace(today());
        let md_snap_open = ws_open
            .projects
            .iter()
            .find(|p| p.project.id == "md")
            .unwrap();
        assert!(!md_snap_open.can_undo);

        // Now complete the transfer from md -> db and verify desktop refresh sees it in db with same UID.
        struct ServiceRunner<'a> {
            reg: &'a Registry,
            src: &'a Project,
            dst: &'a Project,
            transfers_dir: PathBuf,
        }
        impl cadet_app::TransferRunner for ServiceRunner<'_> {
            fn transfers_dir(&self) -> &Path {
                &self.transfers_dir
            }
            fn with_source<T>(
                &self,
                f: impl FnOnce(&cadet_app::App) -> Result<T, cadet_app::AppError>,
            ) -> Result<T, cadet_app::AppError> {
                let lock = self
                    .reg
                    .lock_tasks(self.src, |_| {})
                    .map_err(|e| cadet_core::BackendError::Io(e.to_string()))?;
                let app = self
                    .reg
                    .open_local_app(self.src, &lock)
                    .map_err(|e| cadet_core::BackendError::Io(e.to_string()))?;
                f(&app)
            }
            fn with_target<T>(
                &self,
                f: impl FnOnce(&cadet_app::App) -> Result<T, cadet_app::AppError>,
            ) -> Result<T, cadet_app::AppError> {
                let lock = self
                    .reg
                    .lock_tasks(self.dst, |_| {})
                    .map_err(|e| cadet_core::BackendError::Io(e.to_string()))?;
                let app = self
                    .reg
                    .open_local_app(self.dst, &lock)
                    .map_err(|e| cadet_core::BackendError::Io(e.to_string()))?;
                f(&app)
            }
            fn lock_transfer(&self) -> Result<Box<dyn std::any::Any>, cadet_app::AppError> {
                let file = cadet_registry::lock_transfer(&self.reg.root, |_| {})
                    .map_err(|e| cadet_core::BackendError::Io(e.to_string()))?;
                Ok(Box::new(file))
            }
        }

        let reg = Registry::load_from(home.clone()).unwrap();
        let src_proj = reg.find("md").unwrap().clone();
        let dst_proj = reg.find("db").unwrap().clone();
        let (src_cfg, task) = {
            let lock = reg.lock_tasks(&src_proj, |_| {}).unwrap();
            let app = reg.open_local_app(&src_proj, &lock).unwrap();
            app.reconcile(jiff::Timestamp::now().as_millisecond())
                .unwrap();
            let cfg = app.load_project().unwrap();
            let (_, tasks) = app
                .read_tasks_for_transfer(&[TaskKey::new("MD", 1)])
                .unwrap();
            (cfg, tasks.into_iter().next().unwrap())
        };
        let dst_cfg = {
            let lock = reg.lock_tasks(&dst_proj, |_| {}).unwrap();
            let app = reg.open_local_app(&dst_proj, &lock).unwrap();
            app.reconcile(jiff::Timestamp::now().as_millisecond())
                .unwrap();
            app.load_project().unwrap()
        };
        let mut task_plan =
            cadet_app::check_task_compatibility(&task, &src_cfg, &dst_cfg, None, false);
        task_plan.resuming = Some(intent);
        let plan = cadet_app::TransferPlan {
            from_project: "md".into(),
            to_project: "db".into(),
            target_is_remote: false,
            items: vec![task_plan],
        };
        let runner = ServiceRunner {
            reg: &reg,
            src: &src_proj,
            dst: &dst_proj,
            transfers_dir: home.join("transfers"),
        };
        let report = cadet_app::execute_transfer_plan(
            &runner,
            &plan,
            &cadet_app::TransferOptions {
                state_override: None,
                priority_override: None,
                drop_fields: false,
                with_sub_tasks: false,
                stop_after: None,
            },
            |_| {},
        );
        assert_eq!(report.failed, None);
        assert_eq!(report.moved.len(), 1);

        let ws_after = svc.load_workspace(today());
        let md_after = ws_after
            .projects
            .iter()
            .find(|p| p.project.id == "md")
            .unwrap();
        let db_after = ws_after
            .projects
            .iter()
            .find(|p| p.project.id == "db")
            .unwrap();
        assert!(md_after.tasks.is_empty());
        assert!(!md_after.can_undo);
        assert!(!db_after.can_undo);
        assert_eq!(db_after.tasks.len(), 1);
        assert_eq!(db_after.tasks[0].summary.uid, uid);
        assert_eq!(db_after.tasks[0].summary.key, TaskKey::new("DB", 1));
        assert_eq!(db_after.tasks[0].summary.title, "Desktop transfer task");
    }

    #[test]
    fn load_local_project_sets_db_stamp_on_error_paths_after_lock_and_none_when_locked() {
        let (_dir, home, _md_dir, db_path) = seed_workspace(std_workflow(), "", None);
        let cfg_path = db_path.with_extension("toml");
        let svc = CadetService::new(home.clone()).with_lock_wait_limit(Duration::from_millis(80));
        let reg = Registry::load_from(home.clone()).unwrap();
        let proj = reg.find("db").unwrap().clone();

        // 1. OS-locked project: lock is NOT acquired, so db_stamp stays None and lock_busy is true.
        let lock = reg.lock_tasks(&proj, |_| {}).unwrap();
        let locked = svc.load_project("db", today()).unwrap();
        assert!(locked.lock_busy);
        assert!(locked.error.is_some());
        assert_eq!(locked.db_stamp, None);
        drop(lock);

        // 2. Config syntax error after lock: db_stamp is captured.
        let original_cfg = std::fs::read_to_string(&cfg_path).unwrap();
        std::fs::write(&cfg_path, "[project\nbroken = true\n").unwrap();
        let bad_cfg = svc.load_project("db", today()).unwrap();
        assert!(bad_cfg.error.is_some());
        assert!(!bad_cfg.lock_busy);
        assert_eq!(bad_cfg.db_stamp, Some(DbStamp::read(&db_path, &cfg_path)));
        std::fs::write(&cfg_path, &original_cfg).unwrap();

        // 3. Corrupted DB refused on open after lock: db_stamp matches post-close on-disk state.
        std::fs::write(&db_path, b"not a valid sqlite database").unwrap();
        let bad_db = svc.load_project("db", today()).unwrap();
        assert!(bad_db.error.is_some());
        assert!(!bad_db.lock_busy);
        assert_eq!(bad_db.db_stamp, Some(DbStamp::read(&db_path, &cfg_path)));
    }

    #[test]
    fn load_local_project_sets_md_stamp_before_read_on_errors_and_none_when_locked() {
        let (_dir, home, md_dir, _db_path) = seed_workspace(std_workflow(), "", None);
        let cfg_path = md_dir.join("project.toml");
        let svc = CadetService::new(home.clone()).with_lock_wait_limit(Duration::from_millis(80));
        let reg = Registry::load_from(home.clone()).unwrap();
        let proj = reg.find("md").unwrap().clone();

        let lock = reg.lock_tasks(&proj, |_| {}).unwrap();
        let locked = svc.load_project("md", today()).unwrap();
        assert!(locked.lock_busy);
        assert!(locked.error.is_some());
        assert_eq!(locked.md_stamp, None);
        drop(lock);

        let original_cfg = std::fs::read_to_string(&cfg_path).unwrap();
        std::fs::write(&cfg_path, "[project\nbroken = true\n").unwrap();
        let bad_cfg = svc.load_project("md", today()).unwrap();
        assert!(bad_cfg.error.is_some());
        assert!(!bad_cfg.lock_busy);
        assert_eq!(
            bad_cfg.md_stamp.as_deref(),
            Some(&MarkdownStamp::read(&md_dir))
        );
        std::fs::write(&cfg_path, &original_cfg).unwrap();

        let good = svc.load_project("md", today()).unwrap();
        assert!(good.error.is_none());
        assert_eq!(
            good.md_stamp.as_deref(),
            Some(&MarkdownStamp::read(&md_dir))
        );
    }

    #[test]
    fn silent_edit_during_load_after_reconcile_is_not_masked_by_md_stamp() {
        let (_dir, home, md_dir, _db_path) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home.clone());
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Before mid-load edit".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let task_file = std::fs::read_dir(&md_dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
            .unwrap();
        let edit_path = task_file.clone();
        let fired = Arc::new(AtomicUsize::new(0));
        let fired_hook = Arc::clone(&fired);
        svc.set_after_reconcile_hook(move |project_id| {
            if project_id == "md" && fired_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                let text = std::fs::read_to_string(&edit_path).unwrap();
                let edited = text.replace("Before mid-load edit", "Edited mid-load silently");
                std::fs::write(&edit_path, edited).unwrap();
            }
        });

        let snap = svc.load_project("md", today()).unwrap();
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        assert_eq!(snap.tasks.len(), 1);
        assert_eq!(snap.tasks[0].summary.uid, created.created.uid);
        assert_eq!(snap.tasks[0].summary.title, "Before mid-load edit");

        let changed = MarkdownStamp::scan_if_changed(&md_dir, snap.md_stamp.as_deref())
            .expect("mid-load edit must leave snapshot md_stamp older than disk");
        let known_rel: HashSet<PathBuf> = snap
            .known_paths
            .iter()
            .filter_map(|p| p.strip_prefix(&md_dir).ok().map(Path::to_path_buf))
            .collect();
        assert!(changed.has_relevant_change(&md_dir, snap.md_stamp.as_deref(), &known_rel, false));
    }

    #[test]
    fn desktop_edits_preserve_task_parent_on_markdown_and_local_db() {
        let (_dir, home, _md_dir, _db_path) = seed_workspace(std_workflow(), "", None);
        let reg = cadet_registry::Registry::load_existing(home.clone()).unwrap();
        for proj_id in ["md", "db"] {
            let proj = reg.find(proj_id).unwrap();
            let lock = reg.lock_tasks(proj, |_| {}).unwrap();
            let app = reg.open_local_app(proj, &lock).unwrap();
            let parent = app.add("Parent task").unwrap();
            let child = app
                .add_with(TaskDraft {
                    title: "Child task".into(),
                    parent: Some(parent.uid.clone()),
                    ..Default::default()
                })
                .unwrap();
            drop(lock);

            let svc = CadetService::new(home.clone());
            let detail = svc.load_task_detail(proj_id, child.uid.as_str()).unwrap();
            let changes = TaskChanges {
                title: Some("Child edited in desktop".into()),
                ..Default::default()
            };
            svc.update_task(
                proj_id,
                child.uid.as_str(),
                &detail.revision,
                changes,
                today(),
            )
            .unwrap();

            let lock2 = reg.lock_tasks(proj, |_| {}).unwrap();
            let app2 = reg.open_local_app(proj, &lock2).unwrap();
            let reloaded = app2.get_by_uid(&child.uid).unwrap().unwrap();
            assert_eq!(reloaded.title, "Child edited in desktop");
            assert_eq!(
                reloaded.parent,
                Some(parent.uid),
                "desktop edit on `{proj_id}` must preserve parent"
            );
        }
    }

    #[test]
    fn remote_refresh_uncertain_write_marks_may_be_saved_without_saying_not_saved() {
        let project = Project {
            id: "work".into(),
            path: None,
            place: None,
            backend: BackendKind::Remote,
            url: Some("http://127.0.0.1:8080".into()),
            remote_project: None,
            token_env: None,
            source: None,
            dirs: Vec::new(),
        };
        let err = service_error(
            &project,
            Step::Project,
            AppError::Backend(BackendError::WriteUncertain(
                "HTTP 524; the change may have been saved — check with `cadet show WRK-2`".into(),
            )),
        );
        assert!(
            matches!(
                err,
                ServiceError::Remote {
                    may_be_saved: true,
                    ..
                }
            ),
            "{err:?}"
        );
        let text = err.to_string();
        assert!(text.contains("may or may not have been saved"), "{text}");
        assert!(!text.starts_with("Not saved,"), "{text}");
    }

    #[test]
    fn queued_create_with_uid_refuses_during_interrupted_rename_and_succeeds_after_recovery() {
        let (_dir, home, md_dir, _db_path) = seed_workspace(std_workflow(), "", None);
        let cfg_path = md_dir.join("project.toml");
        let reg = cadet_registry::Registry::load_existing(home.clone()).unwrap();
        let proj = reg.find("md").unwrap();
        let existing_uid = {
            let lock = reg.lock_tasks(proj, |_| {}).unwrap();
            let app = reg.open_local_app(proj, &lock).unwrap();
            let t1 = app.add("Before rename").unwrap();
            let err = app
                .rename_prefix_with_stop(
                    "NEW",
                    Some(&cfg_path),
                    || {
                        std::fs::read_to_string(&cfg_path)
                            .map_err(|e| BackendError::Io(e.to_string()).into())
                    },
                    |body| {
                        std::fs::write(&cfg_path, body)
                            .map_err(|e| BackendError::Io(e.to_string()).into())
                    },
                    1000,
                    Some(cadet_app::PrefixRenameStopPoint::AfterTasksPartial(1)),
                )
                .unwrap_err();
            assert!(err.to_string().contains("interrupted"), "{err}");
            t1.uid
        };

        let queued_uid = TaskUid::generate();
        let draft = CreateDraft {
            uid: Some(queued_uid.clone()),
            title: "Queued desktop task".into(),
            ..Default::default()
        };
        let svc = CadetService::new(home.clone());
        let create_err = svc
            .create_task("md", draft.clone(), today())
            .unwrap_err()
            .to_string();
        assert!(
            create_err.contains("interrupted prefix rename"),
            "{create_err}"
        );
        {
            let lock = reg.lock_tasks(proj, |_| {}).unwrap();
            let app = reg.open_local_app(proj, &lock).unwrap();
            assert!(app.get_by_uid(&queued_uid).unwrap().is_none());
            let rep = app
                .rename_prefix(
                    "NEW",
                    Some(&cfg_path),
                    || {
                        std::fs::read_to_string(&cfg_path)
                            .map_err(|e| BackendError::Io(e.to_string()).into())
                    },
                    |body| {
                        std::fs::write(&cfg_path, body)
                            .map_err(|e| BackendError::Io(e.to_string()).into())
                    },
                    2000,
                )
                .unwrap();
            assert!(rep.resumed);
        }

        let created = svc.create_task("md", draft, today()).unwrap();
        assert_eq!(created.created.uid, queued_uid.as_str());
        assert_eq!(created.created.key, TaskKey::new("NEW", 2));
        assert!(created.snapshot.tasks.iter().any(|row| {
            row.summary.uid == existing_uid.as_str() && row.summary.key == TaskKey::new("NEW", 1)
        }));
        assert!(created.snapshot.tasks.iter().any(|row| {
            row.summary.uid == queued_uid.as_str() && row.summary.key == TaskKey::new("NEW", 2)
        }));
    }
}
