use crate::cadet_adapter::CadetAdapter;
use crate::todoist::TodoistAdapter;
use crate::{SourceError, credentials};
use cadet_app::outbox::{OutboxError, OutboxProject};
use cadet_backend_remote::{RemoteIdentity, RemoteUndoOutcome, RemoteUndoPreview, StorageKind};
use cadet_core::{
    Backend, BackendError, ChangeSet, Cursor, ProjectConfig, PutOptions, RemoteTransferLookup,
    Revision, ScanSubTaskMeta, SourceCapabilities, StoredTask, Task, TaskKey, TaskText, TaskUid,
    TextMerge, TransferExtra, TransferRecord, TransferRecords,
};
use cadet_registry::{CADET_SOURCE, Registry, SourceConfig};
use cadet_store_sqlite::{SavedListingCompleteness, SavedProjectStatus};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AccountBinding {
    LegacyEndpoint,
    Explicit(String),
}

impl AccountBinding {
    pub fn parse_explicit(raw: &str) -> Result<Self, SourceError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > 256 || trimmed.chars().any(char::is_control) {
            return Err(SourceError::AccountMismatch(
                "source reported an empty or invalid account identity".into(),
            ));
        }
        Ok(Self::Explicit(trimmed.to_string()))
    }

    pub fn as_id(&self) -> Option<&str> {
        match self {
            Self::LegacyEndpoint => None,
            Self::Explicit(id) => Some(id.as_str()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SourceBinding {
    pub source: String,
    pub provider: String,
    pub endpoint: String,
    pub account: AccountBinding,
}

fn encode_binding_tuple(parts: &[&str]) -> String {
    let mut out = String::from("v1");
    for part in parts {
        out.push(':');
        out.push_str(&part.len().to_string());
        out.push('=');
        out.push_str(part);
    }
    out
}

impl SourceBinding {
    fn canonical_endpoint(&self) -> String {
        let normalized = cadet_backend_remote::normalize_base_url(&self.endpoint)
            .unwrap_or_else(|_| self.endpoint.trim().trim_end_matches('/').to_string());
        if let Some((scheme, rest)) = normalized.split_once("://")
            && let Some(default_port) = match scheme {
                "https" => Some(":443"),
                "http" => Some(":80"),
                _ => None,
            }
        {
            let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            return format!(
                "{scheme}://{}{path}",
                host.strip_suffix(default_port).unwrap_or(host)
            );
        }
        normalized
    }

    fn account_parts(&self) -> (&'static str, &str) {
        match &self.account {
            AccountBinding::LegacyEndpoint => ("legacy", ""),
            AccountBinding::Explicit(id) => ("explicit", id.as_str()),
        }
    }

    // Shared across local source aliases for the same (provider, endpoint, account) so task UIDs
    // remain stable if a source entry is renamed locally.
    pub fn key(&self) -> String {
        let endpoint = self.canonical_endpoint();
        let (acct_tag, acct_val) = self.account_parts();
        encode_binding_tuple(&["account", &self.provider, &endpoint, acct_tag, acct_val])
    }

    // Scoped to the configured local source name as well as (provider, endpoint, account).
    pub fn scoped_key(&self) -> String {
        let endpoint = self.canonical_endpoint();
        let (acct_tag, acct_val) = self.account_parts();
        encode_binding_tuple(&[
            "source",
            &self.source,
            &self.provider,
            &endpoint,
            acct_tag,
            acct_val,
        ])
    }

    pub fn outbox_project(&self, remote_project: &str) -> Result<OutboxProject, OutboxError> {
        if self.provider != CADET_SOURCE && self.account == AccountBinding::LegacyEndpoint {
            return Err(OutboxError::Change(format!(
                "source `{}` requires an explicit account identity before using the outbox",
                self.source
            )));
        }
        OutboxProject::for_binding(
            &self.source,
            &self.provider,
            &self.endpoint,
            self.account.as_id(),
            remote_project,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListingCompleteness {
    Complete,
    Partial { reason: Option<String> },
}

impl ListingCompleteness {
    pub fn is_partial(&self) -> bool {
        matches!(self, Self::Partial { .. })
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Complete => None,
            Self::Partial { reason } => reason.as_deref(),
        }
    }
}

impl From<SavedListingCompleteness> for ListingCompleteness {
    fn from(value: SavedListingCompleteness) -> Self {
        match value {
            SavedListingCompleteness::Complete => Self::Complete,
            SavedListingCompleteness::Partial { reason } => Self::Partial { reason },
        }
    }
}

impl From<&ListingCompleteness> for SavedListingCompleteness {
    fn from(value: &ListingCompleteness) -> Self {
        match value {
            ListingCompleteness::Complete => Self::Complete,
            ListingCompleteness::Partial { reason } => Self::Partial {
                reason: reason.clone(),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectAccess {
    Listed,
    Unlisted,
    LostAccess,
    Deleted,
}

impl ProjectAccess {
    pub fn is_listed(self) -> bool {
        self == Self::Listed
    }

    pub fn status_label(self) -> Option<&'static str> {
        match self {
            Self::Listed => None,
            Self::Unlisted => Some("not listed now"),
            Self::LostAccess => Some("access lost"),
            Self::Deleted => Some("deleted on source"),
        }
    }
}

impl From<SavedProjectStatus> for ProjectAccess {
    fn from(value: SavedProjectStatus) -> Self {
        match value {
            SavedProjectStatus::Listed => Self::Listed,
            SavedProjectStatus::Unlisted => Self::Unlisted,
            SavedProjectStatus::LostAccess => Self::LostAccess,
            SavedProjectStatus::Deleted => Self::Deleted,
        }
    }
}

impl From<ProjectAccess> for SavedProjectStatus {
    fn from(value: ProjectAccess) -> Self {
        match value {
            ProjectAccess::Listed => Self::Listed,
            ProjectAccess::Unlisted => Self::Unlisted,
            ProjectAccess::LostAccess => Self::LostAccess,
            ProjectAccess::Deleted => Self::Deleted,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredProject {
    pub id: String,
    pub provider_id: String,
    pub display_name: Option<String>,
    pub storage: Option<StorageKind>,
    pub access: ProjectAccess,
    pub capabilities: SourceCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceDiscovery {
    pub account: Option<String>,
    pub server_version: Option<String>,
    pub projects: Vec<DiscoveredProject>,
    pub completeness: ListingCompleteness,
    pub checkpoint: Option<Vec<u8>>,
    pub capabilities: SourceCapabilities,
    // The adapter stored this listing itself, with the tasks it belongs to.
    pub is_stored: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterDescriptor {
    pub kind: String,
    pub label: String,
    pub requires_url: bool,
    // The address to save for a source that is added without one.
    pub default_url: Option<String>,
    pub requires_explicit_account: bool,
    pub capabilities: SourceCapabilities,
}

pub struct ConnectContext<'a> {
    pub registry: &'a Registry,
    pub source_name: &'a str,
    pub config: &'a SourceConfig,
    pub token: credentials::Token,
}

pub type DisplayKeyFn = Arc<dyn Fn(&TaskKey) -> String + Send + Sync>;

#[derive(Default)]
pub struct OpenProjectOptions {
    pub display_key: Option<DisplayKeyFn>,
    pub queued_errors: bool,
    pub command: Option<TaskUid>,
    pub index_path: Option<PathBuf>,
    pub source_binding_key: Option<String>,
}

pub trait SourceBackend: Backend + Send + Sync {
    fn source_capabilities(&self) -> SourceCapabilities;

    fn server_storage(&self) -> Option<StorageKind> {
        None
    }

    fn server_version(&self) -> Option<String> {
        None
    }

    fn server_identity(&self) -> Result<Option<String>, BackendError> {
        Ok(None)
    }

    fn remote_identity(&self) -> Result<Option<RemoteIdentity>, BackendError> {
        Ok(None)
    }

    fn cached_supports_remote_undo(&self) -> Option<bool> {
        Some(false)
    }

    fn preview_remote_undo(&self) -> Result<RemoteUndoPreview, BackendError> {
        Err(BackendError::Unsupported {
            capability: "remote undo".into(),
        })
    }

    fn execute_remote_undo(
        &self,
        _preview: &RemoteUndoPreview,
    ) -> Result<RemoteUndoOutcome, BackendError> {
        Err(BackendError::Unsupported {
            capability: "remote undo".into(),
        })
    }

    fn load_project_toml(&self) -> Result<(String, i64), BackendError> {
        let cfg = self.load_project()?;
        Ok((cfg.render_toml(), 0))
    }

    fn save_project_toml(
        &self,
        _toml: &str,
        _expected_version: Option<i64>,
    ) -> Result<i64, BackendError> {
        Err(BackendError::Unsupported {
            capability: "updating remote project configuration".into(),
        })
    }

    fn with_command(self: Box<Self>, command: TaskUid) -> Box<dyn SourceBackend>;

    fn with_queued_errors(self: Box<Self>) -> Box<dyn SourceBackend>;

    fn with_cached_read_timeout(self: Box<Self>) -> Box<dyn SourceBackend>;

    fn clone_backend(&self) -> Option<Box<dyn SourceBackend>> {
        None
    }

    fn connection(&self) -> Option<Arc<dyn SourceConnection>> {
        None
    }

    fn into_backend(self: Box<Self>) -> Box<dyn Backend>;
}

impl Backend for Box<dyn SourceBackend> {
    fn load_project(&self) -> Result<ProjectConfig, BackendError> {
        (**self).load_project()
    }

    fn save_project(&self, cfg: ProjectConfig) -> Result<(), BackendError> {
        (**self).save_project(cfg)
    }

    fn get(&self, uid: TaskUid) -> Result<Option<Task>, BackendError> {
        (**self).get(uid)
    }

    fn get_at(&self, path: String, uid: TaskUid) -> Result<Option<Task>, BackendError> {
        (**self).get_at(path, uid)
    }

    fn raw_priority(&self, uid: TaskUid) -> Result<Option<Option<String>>, BackendError> {
        (**self).raw_priority(uid)
    }

    fn find_all(&self, uids: Vec<TaskUid>) -> Result<Vec<StoredTask>, BackendError> {
        (**self).find_all(uids)
    }

    fn check_ownership(&self, uid: TaskUid) -> Result<(), BackendError> {
        (**self).check_ownership(uid)
    }

    fn unowned_task_uids(&self) -> Result<Vec<TaskUid>, BackendError> {
        (**self).unowned_task_uids()
    }

    fn put(
        &self,
        task: Task,
        expected: Option<Revision>,
        options: PutOptions,
    ) -> Result<Revision, BackendError> {
        (**self).put(task, expected, options)
    }

    fn delete(&self, uid: TaskUid, expected: Option<Revision>) -> Result<(), BackendError> {
        (**self).delete(uid, expected)
    }

    fn adopt(
        &self,
        path: String,
        uid: TaskUid,
        key: TaskKey,
        now: jiff::Timestamp,
        possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Task, BackendError> {
        (**self).adopt(path, uid, key, now, possible_duplicate_of)
    }

    fn adopt_reserving_key(
        &self,
        path: String,
        uid: TaskUid,
        prefix: String,
        floor: u32,
        now: jiff::Timestamp,
        possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Option<Task>, BackendError> {
        (**self).adopt_reserving_key(path, uid, prefix, floor, now, possible_duplicate_of)
    }

    fn scan(&self, since: Option<Cursor>) -> Result<ChangeSet, BackendError> {
        (**self).scan(since)
    }

    fn scan_for_reconcile(&self, since: Option<Cursor>) -> Result<Option<ChangeSet>, BackendError> {
        (**self).scan_for_reconcile(since)
    }

    fn location_of(&self, uid: TaskUid) -> Result<Option<String>, BackendError> {
        (**self).location_of(uid)
    }

    fn relative_location_of(&self, uid: TaskUid) -> Result<Option<String>, BackendError> {
        (**self).relative_location_of(uid)
    }

    fn read_text(&self, uid: TaskUid) -> Result<Option<TaskText>, BackendError> {
        (**self).read_text(uid)
    }

    fn merge_text(&self, original: TaskText, edited: String) -> Result<TextMerge, BackendError> {
        (**self).merge_text(original, edited)
    }

    fn allocate_key_number(&self, prefix: String) -> Result<Option<u32>, BackendError> {
        (**self).allocate_key_number(prefix)
    }

    fn persisted_high_water(&self) -> Result<Option<u32>, BackendError> {
        (**self).persisted_high_water()
    }

    fn persist_high_water(&self, min_value: u32) -> Result<(), BackendError> {
        (**self).persist_high_water(min_value)
    }

    fn reserve_next_key_number(&self, floor: u32) -> Result<Option<u32>, BackendError> {
        (**self).reserve_next_key_number(floor)
    }

    fn has_authoritative_snapshots(&self) -> bool {
        (**self).has_authoritative_snapshots()
    }

    fn snapshots_are_complete_truth(&self) -> bool {
        (**self).snapshots_are_complete_truth()
    }

    fn rechecks_claims(&self) -> bool {
        (**self).rechecks_claims()
    }

    fn supports_custom_priorities(&self) -> Result<bool, BackendError> {
        (**self).supports_custom_priorities()
    }

    fn supports_parent(&self) -> Result<bool, BackendError> {
        (**self).supports_parent()
    }

    fn has_unrecognized_parent(&self, uid: TaskUid) -> Result<bool, BackendError> {
        (**self).has_unrecognized_parent(uid)
    }

    fn is_remote(&self) -> bool {
        (**self).is_remote()
    }

    fn exact_body(&self) -> bool {
        (**self).exact_body()
    }

    fn exact_tags(&self) -> bool {
        (**self).exact_tags()
    }

    fn has_pending_write(&self, uid: TaskUid) -> Result<bool, BackendError> {
        (**self).has_pending_write(uid)
    }

    fn load_project_fresh_for_transfer(&self) -> Result<(ProjectConfig, bool), BackendError> {
        (**self).load_project_fresh_for_transfer()
    }

    fn lookup_remote_transfer(
        &self,
        key: &TaskKey,
    ) -> Result<Option<RemoteTransferLookup>, BackendError> {
        (**self).lookup_remote_transfer(key)
    }

    fn store_id(&self) -> Result<Option<String>, BackendError> {
        (**self).store_id()
    }

    fn drain_warnings(&self) -> Vec<String> {
        (**self).drain_warnings()
    }

    fn record_transfer(&self, record: TransferRecord) -> Result<(), BackendError> {
        (**self).record_transfer(record)
    }

    fn remove_transfer(&self, from_key: TaskKey, uid: TaskUid) -> Result<(), BackendError> {
        (**self).remove_transfer(from_key, uid)
    }

    fn list_transfers(&self) -> Result<TransferRecords, BackendError> {
        (**self).list_transfers()
    }

    fn hint_path(&self, uid: TaskUid, rel_path: String) {
        (**self).hint_path(uid, rel_path)
    }

    fn supports_raw_markdown(&self) -> bool {
        (**self).supports_raw_markdown()
    }

    fn transfer_extras(&self, uid: TaskUid) -> Result<Vec<TransferExtra>, BackendError> {
        (**self).transfer_extras(uid)
    }

    fn preview_transferred_markdown(
        &self,
        task: &Task,
        source_text: &str,
        dropped_fields: &[String],
        state_mapped: bool,
        priority_mapped: bool,
    ) -> Result<Option<Task>, BackendError> {
        (**self).preview_transferred_markdown(
            task,
            source_text,
            dropped_fields,
            state_mapped,
            priority_mapped,
        )
    }

    fn inspect_task_uid_at_path(
        &self,
        path: &Path,
    ) -> Result<Option<Option<TaskUid>>, BackendError> {
        (**self).inspect_task_uid_at_path(path)
    }

    fn write_transferred_markdown(
        &self,
        task: Task,
        source_text: String,
        dropped_fields: Vec<String>,
        state_mapped: bool,
        priority_mapped: bool,
        expected: Option<Revision>,
        create_new: bool,
    ) -> Result<Revision, BackendError> {
        (**self).write_transferred_markdown(
            task,
            source_text,
            dropped_fields,
            state_mapped,
            priority_mapped,
            expected,
            create_new,
        )
    }

    fn delete_with_expected_key(
        &self,
        uid: TaskUid,
        expected: Option<Revision>,
        expected_key: Option<TaskKey>,
    ) -> Result<(), BackendError> {
        (**self).delete_with_expected_key(uid, expected, expected_key)
    }

    fn last_scan_sub_task_meta(&self) -> ScanSubTaskMeta {
        (**self).last_scan_sub_task_meta()
    }

    fn capabilities(&self) -> SourceCapabilities {
        (**self)
            .capabilities()
            .intersect(&(**self).source_capabilities())
    }

    fn supports_prefix_rename(&self) -> bool {
        (**self).supports_prefix_rename()
    }

    fn check_prefix_rename(&self, uids: Vec<TaskUid>) -> Result<(), BackendError> {
        (**self).check_prefix_rename(uids)
    }

    fn rename_key_prefix(
        &self,
        uids: Vec<TaskUid>,
        from_prefix: String,
        to_prefix: String,
    ) -> Result<usize, BackendError> {
        (**self).rename_key_prefix(uids, from_prefix, to_prefix)
    }
}

pub trait SourceConnection: Send + Sync {
    fn kind(&self) -> &str;
    fn endpoint(&self) -> &str;
    fn capabilities(&self) -> SourceCapabilities;
    fn account_id(&self) -> Result<Option<String>, SourceError>;
    fn discover(&self, checkpoint: Option<&[u8]>) -> Result<SourceDiscovery, SourceError>;
    fn open_project(
        &self,
        project_id: &str,
        options: OpenProjectOptions,
    ) -> Result<Box<dyn SourceBackend>, SourceError>;
    fn create_project(
        &self,
        _project_id: &str,
        _config_toml: &str,
        _force: bool,
    ) -> Result<cadet_backend_remote::CreatedProject, SourceError> {
        Err(SourceError::Unsupported(format!(
            "source type `{}` does not support creating projects",
            self.kind()
        )))
    }
}

pub trait SourceAdapter: Send + Sync {
    fn descriptor(&self) -> AdapterDescriptor;
    fn validate_config(&self, name: &str, config: &SourceConfig) -> Result<(), SourceError>;
    fn connect(
        &self,
        ctx: ConnectContext<'_>,
        warn: &dyn Fn(&str),
    ) -> Result<Arc<dyn SourceConnection>, SourceError>;
}

#[derive(Clone)]
pub struct AdapterRegistry {
    adapters: BTreeMap<String, Arc<dyn SourceAdapter>>,
}

impl std::fmt::Debug for AdapterRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdapterRegistry")
            .field("kinds", &self.adapters.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Default for AdapterRegistry {
    fn default() -> Self {
        let mut registry = Self::empty();
        registry.register(Arc::new(CadetAdapter));
        registry.register(Arc::new(TodoistAdapter::default()));
        registry
    }
}

impl AdapterRegistry {
    pub fn empty() -> Self {
        Self {
            adapters: BTreeMap::new(),
        }
    }

    pub fn register(&mut self, adapter: Arc<dyn SourceAdapter>) {
        let kind = adapter.descriptor().kind;
        self.adapters.insert(kind, adapter);
    }

    #[cfg(feature = "fixture-adapter")]
    pub fn with_fixture() -> Self {
        let mut registry = Self::default();
        registry.register(Arc::new(crate::fixture_adapter::ReadOnlyFixtureAdapter));
        registry
    }

    pub fn get(&self, kind: &str) -> Option<&Arc<dyn SourceAdapter>> {
        self.adapters.get(kind)
    }

    pub fn descriptors(&self) -> Vec<AdapterDescriptor> {
        self.adapters
            .values()
            .map(|adapter| adapter.descriptor())
            .collect()
    }

    pub fn capabilities_for(&self, config: &SourceConfig) -> SourceCapabilities {
        // Fail closed: an unrecognized adapter never gains write capabilities.
        self.get(&config.kind)
            .map_or_else(SourceCapabilities::read_only, |adapter| {
                let descriptor = adapter.descriptor();
                if descriptor.requires_explicit_account && config.account.is_none() {
                    SourceCapabilities::read_only()
                } else {
                    descriptor.capabilities
                }
            })
    }

    pub fn resolve_configured(
        &self,
        name: &str,
        config: &SourceConfig,
    ) -> Result<&Arc<dyn SourceAdapter>, SourceError> {
        let adapter = self.resolve(name, config)?;
        if adapter.descriptor().requires_explicit_account && config.account.is_none() {
            return Err(SourceError::Config(format!(
                "source `{name}` requires `account` in config.toml — set `account` or re-run `cadet source add {name} --force`"
            )));
        }
        Ok(adapter)
    }

    pub fn resolve(
        &self,
        name: &str,
        config: &SourceConfig,
    ) -> Result<&Arc<dyn SourceAdapter>, SourceError> {
        let Some(adapter) = self.get(&config.kind) else {
            return Err(SourceError::Config(format!(
                "source `{name}`: unknown type `{}` — this version of Cadet knows only {}",
                config.kind,
                self.known_types_display(),
            )));
        };
        adapter.validate_config(name, config)?;
        Ok(adapter)
    }

    fn known_types_display(&self) -> String {
        let kinds: Vec<String> = self.adapters.keys().map(|k| format!("`{k}`")).collect();
        if kinds.is_empty() {
            "(none)".to_string()
        } else {
            kinds.join(", ")
        }
    }
}

pub fn resolve_account_binding(
    source_name: &str,
    descriptor: &AdapterDescriptor,
    config: &SourceConfig,
    expected_cached: Option<&str>,
    live_account: Option<&str>,
) -> Result<AccountBinding, SourceError> {
    let live = match live_account {
        Some(raw) => Some(AccountBinding::parse_explicit(raw)?),
        None => None,
    };
    if let Some(configured) = config.account.as_deref() {
        let expected = AccountBinding::parse_explicit(configured)?;
        match &live {
            Some(actual) if actual == &expected => {}
            Some(actual) => {
                return Err(SourceError::AccountMismatch(format!(
                    "source `{source_name}` authenticated as account `{}` instead of configured `{}`",
                    actual.as_id().unwrap_or(""),
                    configured
                )));
            }
            None => {
                return Err(SourceError::AccountMismatch(format!(
                    "source `{source_name}` did not report an account identity to verify configured account `{configured}`"
                )));
            }
        }
    }
    if let Some(cached) = expected_cached {
        let expected = AccountBinding::parse_explicit(cached)?;
        match &live {
            Some(actual) if actual == &expected => {}
            Some(actual) => {
                return Err(SourceError::AccountMismatch(format!(
                    "source `{source_name}` switched account from `{cached}` to `{}`",
                    actual.as_id().unwrap_or("")
                )));
            }
            None => {
                return Err(SourceError::AccountMismatch(format!(
                    "source `{source_name}` did not report an account identity to match `{cached}`"
                )));
            }
        }
    }
    match live {
        Some(binding) => Ok(binding),
        None if !descriptor.requires_explicit_account && config.account.is_none() => {
            Ok(AccountBinding::LegacyEndpoint)
        }
        None => Err(SourceError::AccountMismatch(format!(
            "source `{source_name}` requires an explicit account identity, but none was reported"
        ))),
    }
}
