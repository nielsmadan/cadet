pub mod configured;
pub mod sqlite;
mod sqlite_schema;

use cadet_app::{
    RemoteUndoOutcome, RemoteUndoPreview, RemoteUndoRefusal, RemoteUndoStatus, WriteActor,
};
use cadet_core::{Priorities, Revision, Task, TaskKey, TaskUid, WriteOperation};
use cadet_remote_protocol::{StorageKind, TransferLookupResponse};
use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRecord {
    pub id: String,
    pub config_toml: String,
    pub config_version: i64,
    pub change_seq: i64,
    pub not_shared_reason: Option<String>,
    pub storage: Option<StorageKind>,
    pub supports_remote_undo: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TaskWithPriorities {
    pub task: Task,
    pub priorities: Priorities,
    pub priority_undeclared: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ScanResult {
    Snapshot {
        complete: bool,
        tasks: Vec<Task>,
        priorities: Priorities,
        cursor: String,
        hidden_sub_task_uids: BTreeSet<TaskUid>,
        sub_tasks_incomplete: bool,
        sub_task_projects: Vec<String>,
    },
    Delta {
        upserts: Vec<Task>,
        deletes: Vec<TaskUid>,
        priorities: Priorities,
        cursor: String,
        sub_tasks_incomplete: bool,
        sub_task_projects: Vec<String>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteIntent {
    pub command: Option<TaskUid>,
    pub actor: Option<WriteActor>,
    pub operation: Option<WriteOperation>,
    pub normalize_due_spelling: bool,
    pub set: BTreeSet<String>,
    pub transfer_from: Option<String>,
    pub priority_from_client_name: bool,
    pub parent_aware: bool,
    pub allow_open_sub_tasks: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeleteIntent {
    pub expected: Option<Revision>,
    pub expected_key: Option<TaskKey>,
    pub strict_revision: bool,
    pub parent_aware: bool,
    pub command: Option<TaskUid>,
    pub actor: Option<WriteActor>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Written {
    pub seq: i64,
    // The change is saved, but missing from the project's undo history.
    pub unrecorded: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("project not found: {0}")]
    ProjectNotFound(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("key space exhausted: {0}")]
    KeySpaceExhausted(String),
    #[error("revision mismatch")]
    RevisionMismatch,
    #[error("unsafe ownership: {0}")]
    UnsafeOwnership(String),
    #[error("unavailable: {0}")]
    Unavailable(String),
    #[error("internal storage error: {0}")]
    Internal(String),
}

pub trait Storage: Send + Sync + 'static {
    fn checks_operations(&self) -> bool {
        false
    }
    fn supports_transfer(&self) -> bool {
        false
    }
    fn supports_custom_priorities(&self) -> bool {
        true
    }
    fn supports_parent(&self) -> bool {
        true
    }
    fn check_transfer_readiness(
        &self,
        _project_id: &str,
    ) -> BoxFuture<'_, Result<(), StorageError>> {
        Box::pin(async { Ok(()) })
    }
    fn lookup_transfer(
        &self,
        _project_id: &str,
        _key: TaskKey,
    ) -> BoxFuture<'_, Result<Option<TransferLookupResponse>, StorageError>> {
        Box::pin(async { Ok(None) })
    }
    fn health_check(&self) -> BoxFuture<'_, Result<(), StorageError>>;
    fn list_projects(&self) -> BoxFuture<'_, Result<Vec<ProjectRecord>, StorageError>>;
    fn create_project(
        &self,
        id: String,
        config_toml: String,
    ) -> BoxFuture<'_, Result<ProjectRecord, StorageError>>;
    fn create_project_with_options(
        &self,
        id: String,
        config_toml: String,
        _force: bool,
    ) -> BoxFuture<'_, Result<ProjectRecord, StorageError>> {
        self.create_project(id, config_toml)
    }
    fn get_project(
        &self,
        project_id: &str,
    ) -> BoxFuture<'_, Result<Option<ProjectRecord>, StorageError>>;
    fn save_project_config(
        &self,
        project_id: &str,
        config_toml: String,
        expected_version: Option<i64>,
    ) -> BoxFuture<'_, Result<ProjectRecord, StorageError>>;
    fn allocate_key_number(
        &self,
        project_id: &str,
        prefix: &str,
    ) -> BoxFuture<'_, Result<u32, StorageError>>;
    fn get_task_with_priorities(
        &self,
        project_id: &str,
        uid: TaskUid,
    ) -> BoxFuture<'_, Result<Option<TaskWithPriorities>, StorageError>> {
        let project_id = project_id.to_string();
        Box::pin(async move {
            let task = self.get_task(&project_id, uid).await?;
            let Some(task) = task else {
                return Ok(None);
            };
            let record = self
                .get_project(&project_id)
                .await?
                .ok_or_else(|| StorageError::ProjectNotFound(project_id.clone()))?;
            let cfg = cadet_core::ProjectConfig::parse(&record.config_toml).map_err(|e| {
                StorageError::Internal(format!(
                    "invalid stored config for project `{project_id}`: {e}"
                ))
            })?;
            Ok(Some(TaskWithPriorities {
                task,
                priorities: cfg.priorities,
                priority_undeclared: false,
            }))
        })
    }
    fn get_task(
        &self,
        project_id: &str,
        uid: TaskUid,
    ) -> BoxFuture<'_, Result<Option<Task>, StorageError>>;
    fn put_task(
        &self,
        project_id: &str,
        task: Task,
        expected: Option<Revision>,
        intent: WriteIntent,
    ) -> BoxFuture<'_, Result<(Revision, Written), StorageError>>;
    fn delete_task(
        &self,
        project_id: &str,
        uid: TaskUid,
        expected: Option<Revision>,
        command: Option<TaskUid>,
    ) -> BoxFuture<'_, Result<Written, StorageError>>;
    #[allow(clippy::too_many_arguments)]
    fn delete_task_with_key(
        &self,
        project_id: &str,
        uid: TaskUid,
        expected: Option<Revision>,
        _expected_key: Option<TaskKey>,
        _strict_revision: bool,
        _parent_aware: bool,
        command: Option<TaskUid>,
    ) -> BoxFuture<'_, Result<Written, StorageError>> {
        self.delete_task(project_id, uid, expected, command)
    }
    fn delete_task_with_intent(
        &self,
        project_id: &str,
        uid: TaskUid,
        intent: DeleteIntent,
    ) -> BoxFuture<'_, Result<Written, StorageError>> {
        self.delete_task_with_key(
            project_id,
            uid,
            intent.expected,
            intent.expected_key,
            intent.strict_revision,
            intent.parent_aware,
            intent.command,
        )
    }
    fn preview_remote_undo(
        &self,
        project_id: &str,
        _actor_id: &str,
    ) -> BoxFuture<'_, Result<RemoteUndoPreview, StorageError>> {
        let project_id = project_id.to_string();
        Box::pin(async move {
            let exists = self.get_project(&project_id).await?;
            if exists.is_none() {
                return Err(StorageError::ProjectNotFound(project_id));
            }
            Err(StorageError::Conflict(
                RemoteUndoRefusal::UnsupportedStorage.to_string(),
            ))
        })
    }
    fn execute_remote_undo(
        &self,
        project_id: &str,
        _actor_id: &str,
        _command_id: TaskUid,
        _op_id: String,
        _preview_token: String,
    ) -> BoxFuture<'_, Result<RemoteUndoOutcome, StorageError>> {
        let project_id = project_id.to_string();
        Box::pin(async move {
            let exists = self.get_project(&project_id).await?;
            if exists.is_none() {
                return Err(StorageError::ProjectNotFound(project_id));
            }
            Err(StorageError::Conflict(
                RemoteUndoRefusal::UnsupportedStorage.to_string(),
            ))
        })
    }
    fn remote_undo_status(
        &self,
        project_id: &str,
        _actor_id: &str,
        _command_id: TaskUid,
        _op_id: String,
        _preview_token: String,
    ) -> BoxFuture<'_, Result<RemoteUndoStatus, StorageError>> {
        let project_id = project_id.to_string();
        Box::pin(async move {
            let exists = self.get_project(&project_id).await?;
            if exists.is_none() {
                return Err(StorageError::ProjectNotFound(project_id));
            }
            Err(StorageError::Conflict(
                RemoteUndoRefusal::UnsupportedStorage.to_string(),
            ))
        })
    }
    fn scan(
        &self,
        project_id: &str,
        since: Option<&str>,
    ) -> BoxFuture<'_, Result<ScanResult, StorageError>>;
    fn unowned_task_uids(
        &self,
        project_id: &str,
    ) -> BoxFuture<'_, Result<Vec<TaskUid>, StorageError>>;
}
