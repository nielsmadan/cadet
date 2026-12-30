mod store;
mod sync;

use cadet_core::merge::{
    TaskField, apply_task_edit, merge_task, remaining_task_edit, select_task_fields,
};
use cadet_core::{
    FieldValue, Priorities, Task, TaskKey, TaskUid, WriteOperation, canonical_due_date,
    validate_priority_name,
};
use cadet_remote_protocol::{TaskDto, normalize_base_url, validate_project_id};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::{App, AppError};
pub use sync::SyncStep;

impl App {
    pub fn supports_queued_writes(&self) -> bool {
        self.backend.rechecks_claims()
    }

    pub fn refresh_outbox_cache(&self, now_ms: i64) -> Result<(), AppError> {
        self.reconcile_completely(now_ms)?;
        self.index.record_sync(&self.project, now_ms)?;
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OutboxError {
    #[error("cannot access the task outbox: {0}")]
    Io(#[from] std::io::Error),
    #[error("cannot read or write the task outbox: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("cannot read or write a saved task change: {0}")]
    Data(#[from] serde_json::Error),
    #[error("cannot read the saved project: {0}")]
    Cache(String),
    #[error("task outbox at {path} has format version {version}; this Cadet supports version 1")]
    Version { path: PathBuf, version: i64 },
    #[error("task outbox at {path}: {source}")]
    Located {
        path: PathBuf,
        #[source]
        source: Box<OutboxError>,
    },
    #[error("{0}")]
    Change(String),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct OutboxProject {
    source: String,
    endpoint: String,
    project: String,
}

impl OutboxProject {
    pub fn new(source: &str, address: &str, project: &str) -> Result<Self, OutboxError> {
        validate_project_id(project).map_err(OutboxError::Change)?;
        let address = normalize_base_url(address).map_err(OutboxError::Change)?;
        let (scheme, address) = address.split_once("://").expect("normalized scheme");
        let (host, path) = address.split_at(address.find('/').unwrap_or(address.len()));
        let port = if scheme == "https" { ":443" } else { ":80" };
        let address = format!(
            "{scheme}://{}{path}",
            host.strip_suffix(port).unwrap_or(host)
        );
        Ok(Self {
            source: source.into(),
            endpoint: blake3::hash(address.as_bytes()).to_hex().to_string(),
            project: project.into(),
        })
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn project(&self) -> &str {
        &self.project
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditOperation {
    #[default]
    Edit,
    Claim,
    Release,
}

impl From<EditOperation> for WriteOperation {
    fn from(value: EditOperation) -> Self {
        match value {
            EditOperation::Edit => Self::Edit,
            EditOperation::Claim => Self::Claim,
            EditOperation::Release => Self::Release,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditOptions {
    pub operation: EditOperation,
    pub allow_open_sub_tasks: bool,
    #[serde(default)]
    pub require_terminal: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "TaskDto", into = "TaskDto")]
struct SavedTask(Task);

impl TryFrom<TaskDto> for SavedTask {
    type Error = String;

    fn try_from(value: TaskDto) -> Result<Self, Self::Error> {
        Task::try_from(value).map(Self)
    }
}

impl From<SavedTask> for TaskDto {
    fn from(value: SavedTask) -> Self {
        TaskDto::from_task(&value.0, &Priorities::default())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskChange {
    before: Option<SavedTask>,
    after: Option<SavedTask>,
    options: EditOptions,
}

impl TaskChange {
    pub fn create(mut task: Task) -> Self {
        task.key.number = 0;
        Self {
            before: None,
            after: Some(SavedTask(task)),
            options: EditOptions::default(),
        }
    }

    pub fn edit(base: Task, edited: Task, options: EditOptions) -> Self {
        Self {
            before: Some(SavedTask(base)),
            after: Some(SavedTask(edited)),
            options,
        }
    }

    pub fn delete(base: Task) -> Self {
        Self {
            before: Some(SavedTask(base)),
            after: None,
            options: EditOptions::default(),
        }
    }

    pub fn before(&self) -> Option<&Task> {
        self.before.as_ref().map(|task| &task.0)
    }

    pub fn after(&self) -> Option<&Task> {
        self.after.as_ref().map(|task| &task.0)
    }

    pub fn task(&self) -> &Task {
        self.after()
            .or(self.before())
            .expect("validated task change")
    }

    fn is_create(&self) -> bool {
        self.before.is_none()
    }

    pub fn fields(&self) -> BTreeSet<TaskField> {
        match (self.before(), self.after()) {
            (Some(before), Some(after)) => merge_task(before, after, before).changed,
            _ => BTreeSet::new(),
        }
    }

    fn restrict(&self, fields: &BTreeSet<TaskField>) -> Self {
        match (self.before(), self.after()) {
            (Some(before), Some(after)) => {
                let mut options = self.options;
                if !fields.contains(&TaskField::State) {
                    options.require_terminal = false;
                }
                Self::edit(
                    before.clone(),
                    select_task_fields(before, after, fields),
                    options,
                )
            }
            _ => self.clone(),
        }
    }

    fn after_superseding_edit(&self, later: &Self) -> Self {
        match (self.before(), self.after(), later.before(), later.after()) {
            (Some(before), Some(after), Some(later_before), Some(later_after)) => {
                let remaining = remaining_task_edit(before, after, later_before, later_after);
                let mut options = self.options;
                if remaining.state == before.state {
                    options.require_terminal = false;
                }
                Self::edit(before.clone(), remaining, options)
            }
            _ => self.clone(),
        }
    }

    fn added_links(&self) -> impl Iterator<Item = &str> {
        let before = self.before();
        let after = self.after();
        after.into_iter().flat_map(move |task| {
            task.depends_on
                .iter()
                .filter(move |uid| before.is_none_or(|old| !old.depends_on.contains(uid)))
                .map(String::as_str)
                .chain(
                    task.parent
                        .as_ref()
                        .filter(|uid| before.and_then(|old| old.parent.as_ref()) != Some(*uid))
                        .map(TaskUid::as_str),
                )
        })
    }

    fn validate(&self) -> Result<(), OutboxError> {
        match (self.before(), self.after()) {
            (None, None) => return Err(OutboxError::Change("task change has no task".into())),
            (Some(before), Some(after)) if before.uid != after.uid => {
                return Err(OutboxError::Change("an edit must keep the task UID".into()));
            }
            _ => {}
        }
        if self
            .added_links()
            .any(|uid| TaskUid::parse(uid).is_none_or(|parsed| parsed.as_str() != uid))
        {
            return Err(OutboxError::Change(
                "new task links must use canonical task UIDs".into(),
            ));
        }
        for task in self.before().into_iter().chain(self.after()) {
            if task.key.prefix.is_empty()
                || task
                    .renumbered_from
                    .as_ref()
                    .is_some_and(|key| key.prefix.is_empty())
            {
                return Err(OutboxError::Change("the task key needs a prefix".into()));
            }
            validate_priority_name(task.priority.as_str())
                .map_err(|error| OutboxError::Change(error.to_string()))?;
            if task
                .fields
                .values()
                .any(|field| matches!(field, FieldValue::Float(value) if !value.is_finite()))
            {
                return Err(OutboxError::Change(
                    "a task field has a non-finite value".into(),
                ));
            }
        }
        Ok(())
    }

    fn normalize_due(&mut self) {
        let before = self.before().and_then(|task| task.due.clone());
        if let Some(after) = &mut self.after
            && before != after.0.due
            && let Some(date) = after
                .0
                .due
                .as_deref()
                .and_then(|due| canonical_due_date(due).ok())
        {
            after.0.due = Some(date);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ChangeId(TaskUid);

impl ChangeId {
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutboxProblem {
    pub id: ChangeId,
    pub project: OutboxProject,
    pub change: TaskChange,
    pub reason: String,
    pub retry_action: Option<ProblemResolution>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WaitingChange {
    pub id: ChangeId,
    pub project: OutboxProject,
    pub change: TaskChange,
    pub can_take_back: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProblemResolution {
    Retry,
    UseMine,
    CloseAnyway,
    Drop,
}

#[derive(Debug, Clone)]
pub struct ProjectedTask {
    pub task: Task,
    pub waiting: bool,
    temporary: bool,
}

impl ProjectedTask {
    pub fn key(&self) -> Option<&TaskKey> {
        (!self.temporary).then_some(&self.task.key)
    }
}

pub struct Outbox {
    directory: PathBuf,
    db: Connection,
}

impl Outbox {
    pub fn home(&self) -> &Path {
        self.directory
            .parent()
            .expect("outbox directory is inside the Cadet home")
    }

    pub fn project_tasks<T>(
        &self,
        project: &OutboxProject,
        read_cached: impl FnOnce() -> Result<(Vec<Task>, T), OutboxError>,
    ) -> Result<(Vec<ProjectedTask>, T), OutboxError> {
        let entries = store::project_entries(&self.db, project)?;
        let (cached, metadata) = read_cached()?;
        Ok((project_changes(cached, &entries), metadata))
    }

    pub fn project_task<T>(
        &self,
        project: &OutboxProject,
        uid: &TaskUid,
        read_cached: impl FnOnce() -> Result<(Option<Task>, T), OutboxError>,
    ) -> Result<(Option<ProjectedTask>, T), OutboxError> {
        let entries = store::task_entries(&self.db, project, uid)?;
        let (cached, metadata) = read_cached()?;
        Ok((
            project_changes(cached.into_iter().collect(), &entries).pop(),
            metadata,
        ))
    }
}

fn project_changes(cached: Vec<Task>, entries: &[store::Entry]) -> Vec<ProjectedTask> {
    let failed_creates: BTreeSet<_> = entries
        .iter()
        .filter(|entry| {
            entry.change.is_create() && entry.phase.is_problem() && !entry.creation_arrived()
        })
        .map(|entry| &entry.change.task().uid)
        .collect();
    let changes: Vec<_> = entries
        .iter()
        .filter(|entry| !failed_creates.contains(&entry.change.task().uid))
        .filter(|entry| !entry.phase.is_problem())
        .collect();
    if changes.is_empty() {
        return cached
            .into_iter()
            .map(|task| ProjectedTask {
                task,
                waiting: false,
                temporary: false,
            })
            .collect();
    }
    let changed_uids: BTreeSet<_> = changes
        .iter()
        .map(|entry| &entry.change.task().uid)
        .collect();
    let mut tasks: Vec<_> = cached
        .into_iter()
        .map(|task| {
            Some(ProjectedTask {
                task,
                waiting: false,
                temporary: false,
            })
        })
        .collect();
    let mut positions: BTreeMap<_, _> = tasks
        .iter()
        .flatten()
        .enumerate()
        .filter(|(_, row)| changed_uids.contains(&row.task.uid))
        .map(|(index, projected)| (projected.task.uid.clone(), index))
        .collect();
    let mut removed = BTreeSet::new();
    for entry in changes {
        let uid = &entry.change.task().uid;
        let index = *positions.entry(uid.clone()).or_insert_with(|| {
            tasks.push(None);
            tasks.len() - 1
        });
        let current = tasks[index].as_ref();
        tasks[index] = match (entry.change.before(), entry.change.after()) {
            (_, None) => {
                removed.insert(uid);
                None
            }
            (Some(_), Some(_)) if removed.contains(uid) => None,
            (Some(before), Some(after)) => {
                let mut task =
                    apply_task_edit(before, after, current.map_or(before, |row| &row.task)).task;
                task.updated = after.updated;
                Some(ProjectedTask {
                    task,
                    waiting: true,
                    temporary: current.is_some_and(|row| row.temporary),
                })
            }
            (None, Some(after)) => Some(ProjectedTask {
                task: current.map_or(after, |row| &row.task).clone(),
                waiting: !entry.creation_arrived(),
                temporary: current.is_none() && !entry.creation_arrived(),
            }),
        };
    }
    tasks.into_iter().flatten().collect()
}
