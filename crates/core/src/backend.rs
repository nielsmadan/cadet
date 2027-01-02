use crate::canonical::Revision;
use crate::config::ProjectConfig;
use crate::identity::Snapshot;
use crate::model::{
    Priority, RemoteTransferLookup, Task, TaskKey, TaskUid, TransferExtra, TransferRecord,
    TransferRecords,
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
    Partial {
        upserts: Vec<Task>,
        deletes: Vec<TaskUid>,
        reason: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Capability {
    Create,
    Edit,
    EditTitle,
    EditDescription,
    EditPriority,
    EditTags,
    Delete,
    ChangeState,
    ChangeParent,
    ChangeDependencies,
    Claim,
    EditRawText,
    TransferOut,
    TransferIn,
    Outbox,
}

impl Capability {
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Create => "creating tasks",
            Self::Edit => "editing tasks",
            Self::EditTitle => "editing task titles",
            Self::EditDescription => "editing task descriptions",
            Self::EditPriority => "editing task priorities",
            Self::EditTags => "editing task tags",
            Self::Delete => "deleting tasks",
            Self::ChangeState => "changing task state",
            Self::ChangeParent => "changing task parent",
            Self::ChangeDependencies => "changing task prerequisites",
            Self::Claim => "claiming or releasing tasks",
            Self::EditRawText => "editing raw task text",
            Self::TransferOut => "transferring tasks out",
            Self::TransferIn => "transferring tasks in",
            Self::Outbox => "queued offline writes",
        }
    }

    const fn token(&self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Edit => "edit",
            Self::EditTitle => "edit_title",
            Self::EditDescription => "edit_description",
            Self::EditPriority => "edit_priority",
            Self::EditTags => "edit_tags",
            Self::Delete => "delete",
            Self::ChangeState => "change_state",
            Self::ChangeParent => "change_parent",
            Self::ChangeDependencies => "change_dependencies",
            Self::Claim => "claim",
            Self::EditRawText => "edit_raw_text",
            Self::TransferOut => "transfer_out",
            Self::TransferIn => "transfer_in",
            Self::Outbox => "outbox",
        }
    }

    fn from_token(raw: &str) -> Option<Self> {
        match raw {
            "create" => Some(Self::Create),
            "edit" => Some(Self::Edit),
            "edit_title" => Some(Self::EditTitle),
            "edit_description" => Some(Self::EditDescription),
            "edit_priority" => Some(Self::EditPriority),
            "edit_tags" => Some(Self::EditTags),
            "delete" => Some(Self::Delete),
            "change_state" => Some(Self::ChangeState),
            "change_parent" => Some(Self::ChangeParent),
            "change_dependencies" => Some(Self::ChangeDependencies),
            "claim" => Some(Self::Claim),
            "edit_raw_text" => Some(Self::EditRawText),
            "transfer_out" => Some(Self::TransferOut),
            "transfer_in" => Some(Self::TransferIn),
            "outbox" => Some(Self::Outbox),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct SourceCapabilities {
    pub create: bool,
    pub edit: bool,
    pub edit_title: bool,
    pub edit_description: bool,
    pub edit_priority: bool,
    pub edit_tags: bool,
    pub delete: bool,
    pub change_state: bool,
    pub change_parent: bool,
    pub change_dependencies: bool,
    pub claim: bool,
    pub edit_raw_text: bool,
    pub transfer_out: bool,
    pub transfer_in: bool,
    pub outbox: bool,
}

impl SourceCapabilities {
    pub const fn read_only() -> Self {
        Self {
            create: false,
            edit: false,
            edit_title: false,
            edit_description: false,
            edit_priority: false,
            edit_tags: false,
            delete: false,
            change_state: false,
            change_parent: false,
            change_dependencies: false,
            claim: false,
            edit_raw_text: false,
            transfer_out: false,
            transfer_in: false,
            outbox: false,
        }
    }

    pub const fn full() -> Self {
        Self {
            create: true,
            edit: true,
            edit_title: false,
            edit_description: false,
            edit_priority: false,
            edit_tags: false,
            delete: true,
            change_state: true,
            change_parent: true,
            change_dependencies: true,
            claim: true,
            edit_raw_text: true,
            transfer_out: true,
            transfer_in: true,
            outbox: true,
        }
    }

    pub const fn supports(&self, cap: Capability) -> bool {
        match cap {
            Capability::Create => self.create,
            Capability::Edit => self.edit,
            Capability::EditTitle => self.edit || self.edit_title,
            Capability::EditDescription => self.edit || self.edit_description,
            Capability::EditPriority => self.edit || self.edit_priority,
            Capability::EditTags => self.edit || self.edit_tags,
            Capability::Delete => self.delete,
            Capability::ChangeState => self.change_state,
            Capability::ChangeParent => self.change_parent,
            Capability::ChangeDependencies => self.change_dependencies,
            Capability::Claim => self.claim,
            Capability::EditRawText => self.edit_raw_text,
            Capability::TransferOut => self.transfer_out,
            Capability::TransferIn => self.transfer_in,
            Capability::Outbox => self.outbox,
        }
    }

    pub const fn any_write(&self) -> bool {
        self.create
            || self.edit
            || self.edit_title
            || self.edit_description
            || self.edit_priority
            || self.edit_tags
            || self.delete
            || self.change_state
            || self.change_parent
            || self.change_dependencies
            || self.claim
            || self.edit_raw_text
            || self.transfer_out
            || self.transfer_in
    }

    pub const fn is_read_only(&self) -> bool {
        !self.any_write()
    }

    pub const fn intersect(&self, other: &Self) -> Self {
        let edit = self.edit && other.edit;
        let edit_title =
            !edit && (self.edit || self.edit_title) && (other.edit || other.edit_title);
        let edit_description =
            !edit && (self.edit || self.edit_description) && (other.edit || other.edit_description);
        let edit_priority =
            !edit && (self.edit || self.edit_priority) && (other.edit || other.edit_priority);
        let edit_tags = !edit && (self.edit || self.edit_tags) && (other.edit || other.edit_tags);
        Self {
            create: self.create && other.create,
            edit,
            edit_title,
            edit_description,
            edit_priority,
            edit_tags,
            delete: self.delete && other.delete,
            change_state: self.change_state && other.change_state,
            change_parent: self.change_parent && other.change_parent,
            change_dependencies: self.change_dependencies && other.change_dependencies,
            claim: self.claim && other.claim,
            edit_raw_text: self.edit_raw_text && other.edit_raw_text,
            transfer_out: self.transfer_out && other.transfer_out,
            transfer_in: self.transfer_in && other.transfer_in,
            outbox: self.outbox && other.outbox,
        }
    }

    pub fn encode_token(&self) -> String {
        const ALL: &[Capability] = &[
            Capability::Create,
            Capability::Edit,
            Capability::EditTitle,
            Capability::EditDescription,
            Capability::EditPriority,
            Capability::EditTags,
            Capability::Delete,
            Capability::ChangeState,
            Capability::ChangeParent,
            Capability::ChangeDependencies,
            Capability::Claim,
            Capability::EditRawText,
            Capability::TransferOut,
            Capability::TransferIn,
            Capability::Outbox,
        ];
        let enabled: Vec<&str> = ALL
            .iter()
            .filter(|cap| match **cap {
                Capability::EditTitle => self.edit_title && !self.edit,
                Capability::EditDescription => self.edit_description && !self.edit,
                Capability::EditPriority => self.edit_priority && !self.edit,
                Capability::EditTags => self.edit_tags && !self.edit,
                other => self.supports(other),
            })
            .map(Capability::token)
            .collect();
        if enabled.is_empty() {
            "v1:none".to_string()
        } else {
            format!("v1:{}", enabled.join(","))
        }
    }

    pub fn decode_token(raw: &str) -> Option<Self> {
        let rest = raw.strip_prefix("v1:")?;
        if rest == "none" {
            return Some(Self::read_only());
        }
        if rest.is_empty() {
            return None;
        }
        let mut caps = Self::read_only();
        let mut seen = BTreeSet::new();
        for part in rest.split(',') {
            let cap = Capability::from_token(part)?;
            if !seen.insert(cap) {
                return None;
            }
            match cap {
                Capability::Create => caps.create = true,
                Capability::Edit => caps.edit = true,
                Capability::EditTitle => caps.edit_title = true,
                Capability::EditDescription => caps.edit_description = true,
                Capability::EditPriority => caps.edit_priority = true,
                Capability::EditTags => caps.edit_tags = true,
                Capability::Delete => caps.delete = true,
                Capability::ChangeState => caps.change_state = true,
                Capability::ChangeParent => caps.change_parent = true,
                Capability::ChangeDependencies => caps.change_dependencies = true,
                Capability::Claim => caps.claim = true,
                Capability::EditRawText => caps.edit_raw_text = true,
                Capability::TransferOut => caps.transfer_out = true,
                Capability::TransferIn => caps.transfer_in = true,
                Capability::Outbox => caps.outbox = true,
            }
        }
        if caps.edit {
            caps.edit_title = false;
            caps.edit_description = false;
            caps.edit_priority = false;
            caps.edit_tags = false;
        }
        Some(caps)
    }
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
    #[error("access to this project was lost: {0}")]
    AccessLost(String),
    #[error("this project was deleted on the source: {0}")]
    ProjectDeleted(String),
    #[error("rate limited by source: {reason}")]
    RateLimited {
        reason: String,
        retry_after_ms: Option<u64>,
    },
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
    pub expected_title: Option<String>,
    pub expected_body: Option<String>,
    pub expected_priority: Option<Priority>,
    pub expected_tags: Option<Vec<String>>,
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

    fn exact_body(&self) -> bool {
        false
    }

    fn exact_tags(&self) -> bool {
        false
    }

    fn has_pending_write(&self, _uid: TaskUid) -> Result<bool, BackendError> {
        Ok(false)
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

    // Fail closed: backends must opt in explicitly to write capabilities.
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::read_only()
    }

    fn supports_prefix_rename(&self) -> bool {
        false
    }

    fn check_prefix_rename(&self, _uids: Vec<TaskUid>) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            capability: "renaming a project's prefix".into(),
        })
    }

    fn rename_key_prefix(
        &self,
        _uids: Vec<TaskUid>,
        _from_prefix: String,
        _to_prefix: String,
    ) -> Result<usize, BackendError> {
        Err(BackendError::Unsupported {
            capability: "renaming a project's prefix".into(),
        })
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

    #[test]
    fn capabilities_default_to_read_only_and_fail_closed_on_unknown_tokens() {
        use super::{Capability, SourceCapabilities};

        assert_eq!(
            SourceCapabilities::default(),
            SourceCapabilities::read_only()
        );
        assert!(SourceCapabilities::default().is_read_only());
        assert!(!SourceCapabilities::default().any_write());
        assert!(SourceCapabilities::full().any_write());

        assert_eq!(
            SourceCapabilities::decode_token(&SourceCapabilities::read_only().encode_token()),
            Some(SourceCapabilities::read_only())
        );
        assert_eq!(
            SourceCapabilities::decode_token(&SourceCapabilities::full().encode_token()),
            Some(SourceCapabilities::full())
        );

        let legacy_full = "v1:create,edit,delete,change_state,change_parent,change_dependencies,claim,edit_raw_text,transfer_out,transfer_in,outbox";
        assert_eq!(SourceCapabilities::full().encode_token(), legacy_full);
        assert_eq!(
            SourceCapabilities::decode_token(legacy_full),
            Some(SourceCapabilities::full())
        );
        assert!(SourceCapabilities::full().supports(Capability::EditTitle));
        assert!(SourceCapabilities::full().supports(Capability::EditDescription));

        let edit_only = SourceCapabilities {
            edit: true,
            ..SourceCapabilities::read_only()
        };
        assert_eq!(edit_only.encode_token(), "v1:edit");
        assert_eq!(SourceCapabilities::decode_token("v1:edit"), Some(edit_only));
        assert!(edit_only.supports(Capability::EditTitle));
        assert!(edit_only.supports(Capability::EditDescription));

        let title_only = SourceCapabilities {
            edit_title: true,
            ..SourceCapabilities::read_only()
        };
        assert_eq!(title_only.encode_token(), "v1:edit_title");
        assert_eq!(
            SourceCapabilities::decode_token("v1:edit_title"),
            Some(title_only)
        );
        assert!(title_only.supports(Capability::EditTitle));
        assert!(!title_only.supports(Capability::EditDescription));
        assert!(!title_only.supports(Capability::Edit));
        assert!(title_only.any_write());
        assert!(!title_only.is_read_only());
        assert_eq!(
            SourceCapabilities::full().intersect(&title_only),
            title_only
        );
        assert_eq!(
            title_only.intersect(&SourceCapabilities::full()),
            title_only
        );
        assert_eq!(edit_only.intersect(&title_only), title_only);
        let desc_only = SourceCapabilities {
            edit_description: true,
            ..SourceCapabilities::read_only()
        };
        assert_eq!(desc_only.encode_token(), "v1:edit_description");
        assert_eq!(
            SourceCapabilities::decode_token("v1:edit_description"),
            Some(desc_only)
        );
        assert!(desc_only.supports(Capability::EditDescription));
        assert!(!desc_only.supports(Capability::EditTitle));
        assert!(!desc_only.supports(Capability::Edit));
        assert!(desc_only.any_write());
        assert!(!desc_only.is_read_only());
        assert_eq!(SourceCapabilities::full().intersect(&desc_only), desc_only);
        assert_eq!(desc_only.intersect(&SourceCapabilities::full()), desc_only);
        assert_eq!(edit_only.intersect(&desc_only), desc_only);
        assert_eq!(
            title_only.intersect(&desc_only),
            SourceCapabilities::read_only()
        );
        let title_and_desc = SourceCapabilities {
            edit_title: true,
            edit_description: true,
            ..SourceCapabilities::read_only()
        };
        assert_eq!(
            title_and_desc.encode_token(),
            "v1:edit_title,edit_description"
        );
        assert_eq!(
            SourceCapabilities::decode_token("v1:edit_title,edit_description"),
            Some(title_and_desc)
        );
        assert!(title_and_desc.supports(Capability::EditTitle));
        assert!(title_and_desc.supports(Capability::EditDescription));
        assert!(!title_and_desc.supports(Capability::Edit));
        assert_eq!(title_and_desc.intersect(&title_only), title_only);
        assert_eq!(title_and_desc.intersect(&desc_only), desc_only);
        assert_eq!(
            SourceCapabilities::decode_token("v1:edit,edit_description"),
            Some(edit_only)
        );
        let priority_only = SourceCapabilities {
            edit_priority: true,
            ..SourceCapabilities::read_only()
        };
        assert_eq!(priority_only.encode_token(), "v1:edit_priority");
        assert_eq!(
            SourceCapabilities::decode_token("v1:edit_priority"),
            Some(priority_only)
        );
        assert!(priority_only.supports(Capability::EditPriority));
        assert!(!priority_only.supports(Capability::EditTitle));
        assert!(!priority_only.supports(Capability::EditDescription));
        assert!(!priority_only.supports(Capability::Edit));
        assert!(priority_only.any_write());
        assert!(!title_and_desc.supports(Capability::EditPriority));
        assert!(edit_only.supports(Capability::EditPriority));
        assert_eq!(edit_only.intersect(&priority_only), priority_only);
        assert_eq!(
            title_and_desc.intersect(&priority_only),
            SourceCapabilities::read_only()
        );
        assert_eq!(
            SourceCapabilities::decode_token("v1:edit,edit_priority"),
            Some(edit_only)
        );
        let tags_only = SourceCapabilities {
            edit_tags: true,
            ..SourceCapabilities::read_only()
        };
        assert_eq!(tags_only.encode_token(), "v1:edit_tags");
        assert_eq!(
            SourceCapabilities::decode_token("v1:edit_tags"),
            Some(tags_only)
        );
        assert!(tags_only.supports(Capability::EditTags));
        assert!(!tags_only.supports(Capability::EditPriority));
        assert!(!tags_only.supports(Capability::Edit));
        assert!(tags_only.any_write());
        assert!(edit_only.supports(Capability::EditTags));
        assert_eq!(edit_only.intersect(&tags_only), tags_only);
        assert_eq!(
            priority_only.intersect(&tags_only),
            SourceCapabilities::read_only()
        );
        assert_eq!(
            SourceCapabilities::decode_token("v1:edit,edit_tags"),
            Some(edit_only)
        );
        assert_eq!(
            SourceCapabilities::full().intersect(&SourceCapabilities::full()),
            SourceCapabilities::full()
        );
        assert_eq!(SourceCapabilities::full().intersect(&edit_only), edit_only);

        let partial = SourceCapabilities {
            create: true,
            change_state: true,
            ..SourceCapabilities::read_only()
        };
        assert_eq!(
            SourceCapabilities::decode_token(&partial.encode_token()),
            Some(partial)
        );
        assert_eq!(
            partial.intersect(&SourceCapabilities::read_only()),
            SourceCapabilities::read_only()
        );
        assert!(partial.supports(Capability::Create));
        assert!(!partial.supports(Capability::Delete));

        for bad in [
            "",
            "none",
            "v1:",
            "v1:unknown",
            "v1:create,create",
            "v2:create",
        ] {
            assert_eq!(SourceCapabilities::decode_token(bad), None, "{bad}");
        }
    }
}
