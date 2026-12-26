pub mod configured;
pub mod sqlite;
mod sqlite_schema;

use cadet_core::{Revision, Task, TaskKey, TaskUid, WriteOperation};
use cadet_remote_protocol::TransferLookupResponse;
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
}

#[derive(Debug, Clone, PartialEq)]
pub enum ScanResult {
    Snapshot {
        complete: bool,
        tasks: Vec<Task>,
        cursor: String,
    },
    Delta {
        upserts: Vec<Task>,
        deletes: Vec<TaskUid>,
        cursor: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteIntent {
    pub command: Option<TaskUid>,
    pub operation: Option<WriteOperation>,
    pub normalize_due_spelling: bool,
    pub set: BTreeSet<String>,
    pub transfer_from: Option<String>,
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
    fn delete_task_with_key(
        &self,
        project_id: &str,
        uid: TaskUid,
        expected: Option<Revision>,
        _expected_key: Option<TaskKey>,
        command: Option<TaskUid>,
    ) -> BoxFuture<'_, Result<Written, StorageError>> {
        self.delete_task(project_id, uid, expected, command)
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
