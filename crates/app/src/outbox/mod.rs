mod store;
mod sync;

use cadet_core::merge::{
    TaskField, apply_task_edit, merge_task, remaining_task_edit, select_task_fields,
};
use cadet_core::{
    Capability, FieldValue, Priorities, Task, TaskKey, TaskUid, WriteOperation, canonical_due_date,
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
        let caps = self.backend.capabilities();
        self.backend.rechecks_claims() && caps.supports(Capability::Outbox) && caps.any_write()
    }

    pub fn refresh_outbox_cache(&self, now_ms: i64) -> Result<(), AppError> {
        let empty = std::collections::BTreeSet::new();
        let report = self.reconcile_with_options(now_ms, false, false, false, &empty)?;
        if report.incomplete_scan {
            let detail = report
                .partial_reason
                .unwrap_or_else(|| "source returned a partial task listing".into());
            return Err(cadet_core::BackendError::Unavailable(detail).into());
        }
        if report.held_from_list > 0 {
            return Err(AppError::Incomplete(
                "tasks with conflicting keys or identities are held back".into(),
            ));
        }
        if matches!(
            report.scan_rejected,
            Some(crate::RejectReason::SuspectedIncompleteScan)
        ) {
            return Err(AppError::Incomplete(
                crate::reconcile::format_mass_missing_message(
                    &report.missing_tasks,
                    &report.damaged_tasks,
                    report.known_tasks,
                    true,
                ),
            ));
        }
        *self
            .incomplete_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = (
            report.unreadable_paths.clone(),
            report.unmaterialised_paths.clone(),
        );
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
    fn canonical_url(address: &str) -> Result<String, OutboxError> {
        let address = normalize_base_url(address).map_err(OutboxError::Change)?;
        let (scheme, address) = address.split_once("://").expect("normalized scheme");
        let (host, path) = address.split_at(address.find('/').unwrap_or(address.len()));
        let port = if scheme == "https" { ":443" } else { ":80" };
        Ok(format!(
            "{scheme}://{}{path}",
            host.strip_suffix(port).unwrap_or(host)
        ))
    }

    pub fn new(source: &str, address: &str, project: &str) -> Result<Self, OutboxError> {
        validate_project_id(project).map_err(OutboxError::Change)?;
        let address = Self::canonical_url(address)?;
        Ok(Self {
            source: source.into(),
            endpoint: blake3::hash(address.as_bytes()).to_hex().to_string(),
            project: project.into(),
        })
    }

    pub fn for_binding(
        source: &str,
        provider: &str,
        endpoint: &str,
        account_id: Option<&str>,
        project: &str,
    ) -> Result<Self, OutboxError> {
        let provider = provider.trim();
        if provider.is_empty() {
            return Err(OutboxError::Change("missing source provider type".into()));
        }
        let account = match account_id {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(OutboxError::Change(
                        "source account identity must not be blank".into(),
                    ));
                }
                Some(trimmed)
            }
            None => None,
        };
        if provider == "cadet" {
            if account.is_none() {
                return Self::new(source, endpoint, project);
            }
            validate_project_id(project).map_err(OutboxError::Change)?;
            let canonical = Self::canonical_url(endpoint)?;
            let url_hash = blake3::hash(canonical.as_bytes()).to_hex();
            let mut hasher = blake3::Hasher::new();
            hasher.update(b"cadet-outbox-binding-v1\0");
            for part in [provider, canonical.as_str(), account.unwrap_or("")] {
                hasher.update(&(part.len() as u64).to_le_bytes());
                hasher.update(part.as_bytes());
            }
            let binding_hash = hasher.finalize().to_hex();
            return Ok(Self {
                source: source.into(),
                endpoint: format!("v1:{url_hash}:{binding_hash}"),
                project: project.into(),
            });
        }
        validate_project_id(project).map_err(OutboxError::Change)?;
        let trimmed = endpoint.trim();
        if trimmed.is_empty() {
            return Err(OutboxError::Change("missing source endpoint".into()));
        }
        let is_http = trimmed.split_once("://").is_some_and(|(scheme, _)| {
            scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
        });
        let canonical = if is_http {
            Self::canonical_url(endpoint)?
        } else {
            trimmed.to_string()
        };
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"cadet-outbox-binding-v1\0");
        for part in [provider, canonical.as_str(), account.unwrap_or("")] {
            hasher.update(&(part.len() as u64).to_le_bytes());
            hasher.update(part.as_bytes());
        }
        Ok(Self {
            source: source.into(),
            endpoint: format!("v1:{}", hasher.finalize().to_hex()),
            project: project.into(),
        })
    }

    pub fn is_legacy_endpoint(&self) -> bool {
        !self.endpoint.starts_with("v1:")
    }

    pub fn for_identity(
        source: &str,
        address: &str,
        identity: Option<&str>,
        project: &str,
    ) -> Result<Self, OutboxError> {
        Self::for_binding(source, "cadet", address, identity, project)
    }

    pub fn matches_address(&self, address: &str) -> Result<bool, OutboxError> {
        let canonical = Self::canonical_url(address)?;
        let want = blake3::hash(canonical.as_bytes()).to_hex();
        let want = want.as_str();
        Ok(self.endpoint == want
            || self
                .endpoint
                .strip_prefix("v1:")
                .and_then(|rest| rest.strip_prefix(want))
                .and_then(|rest| rest.strip_prefix(':'))
                .is_some_and(|suffix| !suffix.is_empty() && !suffix.contains(':')))
    }

    pub(super) fn address_endpoint(&self) -> &str {
        self.endpoint
            .strip_prefix("v1:")
            .and_then(|rest| rest.split_once(':'))
            .filter(|(_, suffix)| !suffix.is_empty() && !suffix.contains(':'))
            .map_or(self.endpoint.as_str(), |(base, _)| base)
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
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

    pub fn required_capabilities(&self) -> Vec<Capability> {
        let mut caps = vec![Capability::Outbox];
        match (self.before(), self.after()) {
            (None, Some(after)) => {
                caps.push(Capability::Create);
                if after.parent.is_some() {
                    caps.push(Capability::ChangeParent);
                }
                if !after.depends_on.is_empty() {
                    caps.push(Capability::ChangeDependencies);
                }
            }
            (Some(_), None) => caps.push(Capability::Delete),
            (Some(_), Some(_)) => {
                let ownership = self.options.operation != EditOperation::Edit;
                let fields = self.fields();
                let ownership_with_state = ownership && fields.contains(&TaskField::State);
                if ownership {
                    caps.push(Capability::Claim);
                }
                let mut needs_edit = false;
                for field in fields {
                    match field {
                        TaskField::State => caps.push(Capability::ChangeState),
                        TaskField::Parent => caps.push(Capability::ChangeParent),
                        TaskField::Prerequisites => caps.push(Capability::ChangeDependencies),
                        TaskField::Custom(name) if ownership_with_state && name == "owner" => {}
                        _ => needs_edit = true,
                    }
                }
                if ownership && !caps.contains(&Capability::ChangeState) {
                    caps.push(Capability::ChangeState);
                }
                if needs_edit || caps.len() == 1 {
                    caps.push(Capability::Edit);
                }
            }
            (None, None) => caps.push(Capability::Edit),
        }
        caps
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PendingProjectChanges {
    pub waiting: bool,
    pub problems: bool,
}

impl PendingProjectChanges {
    pub fn is_empty(self) -> bool {
        !self.waiting && !self.problems
    }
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
    pub fn cached(task: Task) -> Self {
        Self {
            task,
            waiting: false,
            temporary: false,
        }
    }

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

#[cfg(test)]
mod binding_tests {
    use super::*;

    #[test]
    fn outbox_project_separates_identities_on_the_same_server_and_preserves_legacy_hash() {
        let legacy = OutboxProject::new("studio", "https://example.test:443/", "work").unwrap();
        let legacy_via_binding =
            OutboxProject::for_identity("studio", "HTTPS://EXAMPLE.TEST", None, "work").unwrap();
        assert_eq!(legacy, legacy_via_binding);

        let alice =
            OutboxProject::for_identity("studio", "https://example.test", Some("alice"), "work")
                .unwrap();
        let alice_equiv = OutboxProject::for_identity(
            "studio",
            "HTTPS://EXAMPLE.TEST:443/",
            Some("alice"),
            "work",
        )
        .unwrap();
        let bob =
            OutboxProject::for_identity("studio", "https://example.test", Some("bob"), "work")
                .unwrap();
        assert_eq!(alice, alice_equiv);
        assert_ne!(alice, legacy);
        assert_ne!(alice, bob);
        assert_ne!(bob, legacy);
        assert!(legacy.is_legacy_endpoint());
        assert!(!alice.is_legacy_endpoint());
        assert_eq!(alice.address_endpoint(), legacy.address_endpoint());
        assert_eq!(bob.address_endpoint(), legacy.address_endpoint());

        let external = OutboxProject::for_binding(
            "studio",
            "fixture",
            "https://example.test",
            Some("alice"),
            "work",
        )
        .unwrap();
        assert!(!external.is_legacy_endpoint());
        assert_ne!(external, alice);
        assert_eq!(external.address_endpoint(), external.endpoint());
        assert!(!external.matches_address("https://example.test").unwrap());

        assert!(legacy.matches_address("https://example.test").unwrap());
        assert!(alice.matches_address("HTTPS://EXAMPLE.TEST:443/").unwrap());
        assert!(!alice.matches_address("https://other.test").unwrap());
        assert!(!legacy.matches_address("https://other.test").unwrap());
        for (case, bad_endpoint) in [
            ("unprefixed_suffix", format!("{}:deadbeef", legacy.endpoint)),
            ("v1_empty_suffix", format!("v1:{}:", legacy.endpoint)),
            ("v1_missing_suffix", format!("v1:{}", legacy.endpoint)),
            ("v1_extra_colon", format!("v1:{}:a:b", legacy.endpoint)),
        ] {
            let malformed = OutboxProject {
                source: "studio".into(),
                endpoint: bad_endpoint,
                project: "work".into(),
            };
            assert!(
                !malformed.matches_address("https://example.test").unwrap(),
                "{case} should not match address"
            );
            assert_eq!(
                malformed.address_endpoint(),
                malformed.endpoint(),
                "{case} should not collapse onto address endpoint"
            );
        }

        assert!(
            OutboxProject::for_identity("studio", "https://example.test", Some("   "), "work")
                .is_err()
        );
        assert!(
            OutboxProject::for_identity("studio", "ftp://example.test", Some("alice"), "work")
                .is_err()
        );
        assert!(
            OutboxProject::for_identity("studio", " https://example.test ", Some("alice"), "work")
                .is_err()
        );
    }
}
