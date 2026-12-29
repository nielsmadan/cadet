use crate::canonical::Revision;
use crate::config::ProjectConfig;
use crate::identity::Snapshot;
use crate::model::{
    RemoteTransferLookup, Task, TaskKey, TaskUid, TransferExtra, TransferRecord, TransferRecords,
};
use std::collections::BTreeSet;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor(pub Vec<u8>);

impl Cursor {
    pub const SNAPSHOT_DIGEST_PREFIX: &'static [u8] = b"snapshot-digest/";

    pub fn is_snapshot_digest(&self) -> bool {
        self.0.starts_with(Self::SNAPSHOT_DIGEST_PREFIX)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ChangeSet {
    /// `snapshot` drives identity resolution; `tasks` (keyed by path) is the
    /// parsed content, which the caller caches so reads never touch the
    /// backend again (spec §3). A filesystem scan parses every file anyway,
    /// so carrying the tasks here is free.
    Snapshot {
        snapshot: Snapshot,
        tasks: std::collections::BTreeMap<String, Task>,
        /// `Some` when this backend can resume incrementally from this exact
        /// point; `None` when it cannot (`backend-markdown`, which never
        /// serves deltas at all). Without this a reconcile that took the
        /// snapshot path has nothing to store, and the next scan is a full
        /// scan again — forever, even for a backend that could have resumed
        /// cheaply. A snapshot is a point in time; one that cannot say which
        /// point is the bug, not a feature of "just a snapshot".
        cursor: Option<Cursor>,
    },
    Delta {
        upserts: Vec<Task>,
        deletes: Vec<TaskUid>,
        cursor: Cursor,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("io: {0}")]
    Io(String),
    #[error("backend unavailable: {0}")]
    Unavailable(String),
    #[error("backend unavailable before sending the write: {0}")]
    WriteUnsent(String),
    #[error("backend unavailable: {0}")]
    WriteUncertain(String),
    #[error("{0}")]
    ProjectUnavailable(String),
    #[error("the project is busy — try again")]
    ProjectBusy,
    #[error("the project is no longer shared by the server")]
    ProjectNotShared,
    #[error("authentication failed — check your remote token")]
    TokenRejected,
    #[error("revision mismatch — the file changed underneath us")]
    RevisionMismatch,
    #[error("key space exhausted")]
    KeySpaceExhausted,
    #[error("not found")]
    NotFound,
    #[error("cannot safely check task ownership: {0}")]
    UnsafeOwnership(String),
    #[error("malformed task file at {path}: {reason}")]
    Malformed { path: String, reason: String },
    #[error("malformed project config at {path}: {reason}")]
    MalformedProjectConfig { path: String, reason: String },
    #[error("malformed high-water file at {path}: {reason}")]
    MalformedHighWater { path: String, reason: String },
    #[error("this backend does not support {capability}")]
    Unsupported { capability: String },
    #[error("{0}")]
    Refused(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskText {
    pub uid: TaskUid,
    pub path: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextMerge {
    Saved { path: String },
    Conflict(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct StoredTask {
    // As in `Observed`.
    pub path: String,
    pub task: Task,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WriteOperation {
    #[default]
    Edit,
    Claim,
    Release,
    MoveUnchecked,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanSubTaskMeta {
    pub sub_task_projects: Vec<String>,
    pub hidden_sub_task_uids: BTreeSet<TaskUid>,
    pub sub_tasks_incomplete: bool,
}

/// Per-write policy: how a backend should reconcile the given `Task` against
/// what its storage already holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PutOptions {
    /// Whether the caller's spelling of `task.due` is authoritative. `false`,
    /// the default, means the caller is not setting `due`: a backend storing
    /// author-written text keeps that text whenever it denotes the same day.
    pub normalize_due_spelling: bool,
    // The keys the caller names, written even if the value on file already reads the same.
    pub set: BTreeSet<String>,
    pub operation: WriteOperation,
    pub create_new: bool,
    pub transfer_from: Option<String>,
    pub allow_open_sub_tasks: bool,
}

impl BackendError {
    pub fn malformed_project_config(path: &Path, reason: impl std::fmt::Display) -> Self {
        match std::path::absolute(path) {
            Ok(abs) => Self::MalformedProjectConfig {
                path: abs.display().to_string(),
                reason: reason.to_string(),
            },
            Err(e) => Self::Io(format!(
                "could not resolve the project config path `{}`: {e}",
                path.display()
            )),
        }
    }
}

/// All parameters are by value: UniFFI cannot express references in foreign
/// trait methods, so a reference-taking trait can never be implemented in Swift.
pub trait Backend {
    fn load_project(&self) -> Result<ProjectConfig, BackendError>;
    fn save_project(&self, cfg: ProjectConfig) -> Result<(), BackendError>;

    fn get(&self, uid: TaskUid) -> Result<Option<Task>, BackendError>;
    fn get_at(&self, _path: String, _uid: TaskUid) -> Result<Option<Task>, BackendError> {
        Ok(None)
    }
    fn raw_priority(&self, uid: TaskUid) -> Result<Option<Option<String>>, BackendError> {
        Ok(self
            .get(uid)?
            .map(|task| Some(task.priority.as_str().to_string())))
    }
    // Every place that holds one of these tasks. A file that was copied is there twice.
    fn find_all(&self, uids: Vec<TaskUid>) -> Result<Vec<StoredTask>, BackendError> {
        let found = uids.into_iter().map(|uid| {
            let path = uid.as_str().to_string();
            Ok(self.get(uid)?.map(|task| StoredTask { path, task }))
        });
        found.filter_map(Result::transpose).collect()
    }
    fn check_ownership(&self, _uid: TaskUid) -> Result<(), BackendError> {
        Ok(())
    }
    fn unowned_task_uids(&self) -> Result<Vec<TaskUid>, BackendError> {
        Err(BackendError::Unsupported {
            capability: "listing unowned tasks".into(),
        })
    }
    fn put(
        &self,
        task: Task,
        expected: Option<Revision>,
        options: PutOptions,
    ) -> Result<Revision, BackendError>;
    fn delete(&self, uid: TaskUid, expected: Option<Revision>) -> Result<(), BackendError>;

    /// Stamps `uid`, `key`, timestamps, and (for a copy) `possible_duplicate_of`
    /// into a task-shaped file in a single write. Lives on the trait so all file
    /// I/O stays inside the backend — `app` must never touch the work tree directly.
    fn adopt(
        &self,
        path: String,
        uid: TaskUid,
        key: TaskKey,
        now: jiff::Timestamp,
        possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Task, BackendError>;

    fn adopt_reserving_key(
        &self,
        _path: String,
        _uid: TaskUid,
        _prefix: String,
        _floor: u32,
        _now: jiff::Timestamp,
        _possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Option<Task>, BackendError> {
        Ok(None)
    }

    fn scan(&self, since: Option<Cursor>) -> Result<ChangeSet, BackendError>;

    // None means the previous reconcile's cursor still describes this project.
    fn scan_for_reconcile(&self, since: Option<Cursor>) -> Result<Option<ChangeSet>, BackendError> {
        self.scan(since).map(Some)
    }

    /// Where this backend stores `uid`, if it stores tasks as files.
    ///
    /// Exists solely so the local git safety net can stage exactly the files
    /// cadet wrote. Without it the net runs `add --all` over the whole work
    /// tree, sweeping in every unrelated note the user happens to have edited
    /// — and `undo` then reverts those too. Path-shaped, like `adopt`, and
    /// like `adopt` it is meaningless to a backend with no filesystem: the
    /// default returns `None`, and such a backend gets no safety net at all.
    fn location_of(&self, _uid: TaskUid) -> Result<Option<String>, BackendError> {
        Ok(None)
    }

    fn relative_location_of(&self, _uid: TaskUid) -> Result<Option<String>, BackendError> {
        Ok(None)
    }

    fn read_text(&self, _uid: TaskUid) -> Result<Option<TaskText>, BackendError> {
        Ok(None)
    }

    fn merge_text(&self, _original: TaskText, _edited: String) -> Result<TextMerge, BackendError> {
        Err(BackendError::Unsupported {
            capability: "edit".into(),
        })
    }

    fn allocate_key_number(&self, _prefix: String) -> Result<Option<u32>, BackendError> {
        Ok(None)
    }

    fn persisted_high_water(&self) -> Result<Option<u32>, BackendError> {
        Ok(None)
    }

    fn persist_high_water(&self, _min_value: u32) -> Result<(), BackendError> {
        Ok(())
    }

    fn reserve_next_key_number(&self, _floor: u32) -> Result<Option<u32>, BackendError> {
        Ok(None)
    }

    fn has_authoritative_snapshots(&self) -> bool {
        false
    }

    fn snapshots_are_complete_truth(&self) -> bool {
        self.has_authoritative_snapshots()
    }

    fn rechecks_claims(&self) -> bool {
        true
    }

    fn supports_custom_priorities(&self) -> Result<bool, BackendError> {
        Ok(true)
    }

    fn supports_parent(&self) -> Result<bool, BackendError> {
        Ok(true)
    }

    fn has_unrecognized_parent(&self, _uid: TaskUid) -> Result<bool, BackendError> {
        Ok(false)
    }

    fn is_remote(&self) -> bool {
        false
    }

    fn load_project_fresh_for_transfer(&self) -> Result<(ProjectConfig, bool), BackendError> {
        Ok((self.load_project()?, !self.is_remote()))
    }

    fn lookup_remote_transfer(
        &self,
        _key: &TaskKey,
    ) -> Result<Option<RemoteTransferLookup>, BackendError> {
        Ok(None)
    }

    fn store_id(&self) -> Result<Option<String>, BackendError> {
        Ok(None)
    }

    // What a store on another machine said about writes that succeeded.
    fn drain_warnings(&self) -> Vec<String> {
        Vec::new()
    }

    fn record_transfer(&self, _record: TransferRecord) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            capability: "recording transferred keys".into(),
        })
    }

    fn remove_transfer(&self, _from_key: TaskKey, _uid: TaskUid) -> Result<(), BackendError> {
        Ok(())
    }

    fn list_transfers(&self) -> Result<TransferRecords, BackendError> {
        Ok(TransferRecords::default())
    }

    fn hint_path(&self, _uid: TaskUid, _rel_path: String) {}

    fn supports_raw_markdown(&self) -> bool {
        false
    }

    fn transfer_extras(&self, _uid: TaskUid) -> Result<Vec<TransferExtra>, BackendError> {
        Ok(Vec::new())
    }

    fn preview_transferred_markdown(
        &self,
        _task: &Task,
        _source_text: &str,
        _dropped_fields: &[String],
        _state_mapped: bool,
        _priority_mapped: bool,
    ) -> Result<Option<Task>, BackendError> {
        Ok(None)
    }

    fn inspect_task_uid_at_path(
        &self,
        _path: &Path,
    ) -> Result<Option<Option<TaskUid>>, BackendError> {
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn write_transferred_markdown(
        &self,
        _task: Task,
        _source_text: String,
        _dropped_fields: Vec<String>,
        _state_mapped: bool,
        _priority_mapped: bool,
        _expected: Option<Revision>,
        _create_new: bool,
    ) -> Result<Revision, BackendError> {
        Err(BackendError::Unsupported {
            capability: "writing raw markdown transfer".into(),
        })
    }

    fn delete_with_expected_key(
        &self,
        uid: TaskUid,
        expected: Option<Revision>,
        _expected_key: Option<TaskKey>,
    ) -> Result<(), BackendError> {
        self.delete(uid, expected)
    }

    fn last_scan_sub_task_meta(&self) -> ScanSubTaskMeta {
        ScanSubTaskMeta::default()
    }
}

#[cfg(test)]
mod tests {
    use super::BackendError;
    use std::path::Path;

    #[test]
    fn display_distinguishes_task_file_from_project_config() {
        let task_file = BackendError::Malformed {
            path: "task.md".to_string(),
            reason: "missing or invalid uid".to_string(),
        };
        let project_config = BackendError::MalformedProjectConfig {
            path: "/tmp/project.toml".to_string(),
            reason: "config parse error".to_string(),
        };

        assert_eq!(
            task_file.to_string(),
            "malformed task file at task.md: missing or invalid uid"
        );
        assert_eq!(
            project_config.to_string(),
            "malformed project config at /tmp/project.toml: config parse error"
        );
    }

    #[test]
    fn malformed_project_config_makes_relative_path_absolute() {
        let err = BackendError::malformed_project_config("project.toml".as_ref(), "invalid toml");

        let BackendError::MalformedProjectConfig { path, reason } = err else {
            panic!("expected malformed project config error");
        };

        let path = Path::new(&path);
        assert!(path.is_absolute());
        assert!(path.ends_with("project.toml"));
        assert_eq!(reason, "invalid toml");
    }

    #[test]
    fn malformed_project_config_reports_absolute_resolution_failure_as_io() {
        let err = BackendError::malformed_project_config(Path::new(""), "invalid toml");

        let BackendError::Io(message) = err else {
            panic!("expected io error for an unresolvable config path");
        };

        assert!(message.starts_with("could not resolve the project config path ``: "));
    }
}
