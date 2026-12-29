use crate::adapter::{
    AdapterDescriptor, ConnectContext, DiscoveredProject, ListingCompleteness, OpenProjectOptions,
    ProjectAccess, SourceAdapter, SourceBackend, SourceConnection, SourceDiscovery,
};
use crate::{SourceError, credentials};
use cadet_backend_remote::{
    RemoteBackend, RemoteIdentity, RemoteServer, RemoteUndoOutcome, RemoteUndoPreview, StorageKind,
};
use cadet_core::{
    Backend, BackendError, ChangeSet, Cursor, ProjectConfig, PutOptions, RemoteTransferLookup,
    Revision, ScanSubTaskMeta, SourceCapabilities, StoredTask, Task, TaskKey, TaskText, TaskUid,
    TextMerge, TransferExtra, TransferRecord, TransferRecords,
};
use cadet_registry::{CADET_SOURCE, SourceConfig};
use std::path::Path;
use std::sync::Arc;

pub struct CadetAdapter;

impl SourceAdapter for CadetAdapter {
    fn descriptor(&self) -> AdapterDescriptor {
        AdapterDescriptor {
            kind: CADET_SOURCE.to_string(),
            label: "Cadet server".to_string(),
            requires_url: true,
            default_url: None,
            requires_explicit_account: false,
            capabilities: SourceCapabilities::full(),
        }
    }

    fn validate_config(&self, name: &str, config: &SourceConfig) -> Result<(), SourceError> {
        let Some(url) = config.url.as_deref() else {
            return Err(SourceError::Config(format!(
                "source `{name}`: missing `url`"
            )));
        };
        cadet_backend_remote::normalize_base_url(url)
            .map_err(|err| SourceError::Config(format!("source `{name}`: invalid `url`: {err}")))?;
        if config.account.is_some() {
            return Err(SourceError::Config(format!(
                "source `{name}`: Cadet server sources do not use `account`"
            )));
        }
        Ok(())
    }

    fn connect(
        &self,
        ctx: ConnectContext<'_>,
        warn: &dyn Fn(&str),
    ) -> Result<Arc<dyn SourceConnection>, SourceError> {
        let url = ctx.config.url.as_deref().ok_or_else(|| {
            SourceError::Config(format!("source `{}`: missing `url`", ctx.source_name))
        })?;
        let insecure = credentials::insecure_url_warning(url);
        for warning in ctx.token.warnings.iter().chain(&insecure) {
            warn(warning);
        }
        let server = RemoteServer::new(url, ctx.token.value)
            .map_err(|err| SourceError::Config(err.to_string()))?;
        Ok(Arc::new(CadetConnection {
            source_name: ctx.source_name.to_string(),
            endpoint: url.to_string(),
            server,
        }))
    }
}

pub(crate) struct CadetConnection {
    source_name: String,
    endpoint: String,
    server: RemoteServer,
}

impl SourceConnection for CadetConnection {
    fn kind(&self) -> &str {
        CADET_SOURCE
    }

    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::full()
    }

    fn account_id(&self) -> Result<Option<String>, SourceError> {
        Ok(None)
    }

    fn discover(&self, _checkpoint: Option<&[u8]>) -> Result<SourceDiscovery, SourceError> {
        let listing = self
            .server
            .list_projects()
            .map_err(|err| SourceError::from_backend(&self.source_name, &err))?;
        let projects = listing
            .projects
            .into_iter()
            .map(|project| DiscoveredProject {
                provider_id: project.id.clone(),
                id: project.id,
                display_name: None,
                storage: project.storage,
                access: ProjectAccess::Listed,
                capabilities: SourceCapabilities::full(),
            })
            .collect();
        Ok(SourceDiscovery {
            account: None,
            server_version: listing.server_version,
            projects,
            completeness: ListingCompleteness::Complete,
            checkpoint: None,
            capabilities: SourceCapabilities::full(),
            is_stored: false,
        })
    }

    fn open_project(
        &self,
        project_id: &str,
        options: OpenProjectOptions,
    ) -> Result<Box<dyn SourceBackend>, SourceError> {
        let mut backend = self
            .server
            .project(project_id)
            .map_err(|err| SourceError::from_backend(&self.source_name, &err))?;
        if let Some(display_key) = options.display_key {
            backend = backend.with_client_messages(move |key| display_key(key));
        }
        if options.queued_errors {
            backend = backend.with_queued_errors();
        }
        if let Some(command) = options.command {
            backend = backend.for_command(command);
        }
        Ok(Box::new(CadetSourceBackend::new(
            backend,
            Some(Arc::new(CadetConnection {
                source_name: self.source_name.clone(),
                endpoint: self.endpoint.clone(),
                server: self.server.clone(),
            })),
        )))
    }

    fn create_project(
        &self,
        project_id: &str,
        config_toml: &str,
        force: bool,
    ) -> Result<cadet_backend_remote::CreatedProject, SourceError> {
        self.server
            .create_project(project_id, config_toml, force)
            .map_err(|err| SourceError::from_backend(&self.source_name, &err))
    }
}

pub struct CadetSourceBackend {
    backend: RemoteBackend,
    connection: Option<Arc<dyn SourceConnection>>,
}

impl CadetSourceBackend {
    pub fn new(backend: RemoteBackend, connection: Option<Arc<dyn SourceConnection>>) -> Self {
        Self {
            backend,
            connection,
        }
    }
}

impl SourceBackend for CadetSourceBackend {
    fn source_capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::full()
    }

    fn server_storage(&self) -> Option<StorageKind> {
        self.backend.server_storage()
    }

    fn server_version(&self) -> Option<String> {
        self.backend.server_version()
    }

    fn server_identity(&self) -> Result<Option<String>, BackendError> {
        Ok(self.backend.server().identity()?.and_then(|resp| resp.id))
    }

    fn remote_identity(&self) -> Result<Option<RemoteIdentity>, BackendError> {
        self.backend.server().identity()
    }

    fn cached_supports_remote_undo(&self) -> Option<bool> {
        self.backend.cached_supports_remote_undo()
    }

    fn preview_remote_undo(&self) -> Result<RemoteUndoPreview, BackendError> {
        self.backend.preview_remote_undo()
    }

    fn execute_remote_undo(
        &self,
        preview: &RemoteUndoPreview,
    ) -> Result<RemoteUndoOutcome, BackendError> {
        self.backend.execute_remote_undo(preview)
    }

    fn load_project_toml(&self) -> Result<(String, i64), BackendError> {
        self.backend.load_project_toml()
    }

    fn save_project_toml(
        &self,
        toml: &str,
        expected_version: Option<i64>,
    ) -> Result<i64, BackendError> {
        self.backend.save_project_toml(toml, expected_version)
    }

    fn with_command(self: Box<Self>, command: TaskUid) -> Box<dyn SourceBackend> {
        Box::new(Self {
            backend: self.backend.for_command(command),
            connection: self.connection,
        })
    }

    fn with_queued_errors(self: Box<Self>) -> Box<dyn SourceBackend> {
        Box::new(Self {
            backend: self.backend.with_queued_errors(),
            connection: self.connection,
        })
    }

    fn with_cached_read_timeout(self: Box<Self>) -> Box<dyn SourceBackend> {
        Box::new(Self {
            backend: self.backend.with_cached_read_timeout(),
            connection: self.connection,
        })
    }

    fn clone_backend(&self) -> Option<Box<dyn SourceBackend>> {
        Some(Box::new(Self {
            backend: self.backend.clone(),
            connection: self.connection.clone(),
        }))
    }

    fn connection(&self) -> Option<Arc<dyn SourceConnection>> {
        self.connection.clone()
    }

    fn into_backend(self: Box<Self>) -> Box<dyn Backend> {
        Box::new(self.backend)
    }
}

impl Backend for CadetSourceBackend {
    fn capabilities(&self) -> SourceCapabilities {
        self.backend.capabilities()
    }

    fn load_project(&self) -> Result<ProjectConfig, BackendError> {
        self.backend.load_project()
    }

    fn save_project(&self, cfg: ProjectConfig) -> Result<(), BackendError> {
        self.backend.save_project(cfg)
    }

    fn get(&self, uid: TaskUid) -> Result<Option<Task>, BackendError> {
        self.backend.get(uid)
    }

    fn get_at(&self, path: String, uid: TaskUid) -> Result<Option<Task>, BackendError> {
        self.backend.get_at(path, uid)
    }

    fn raw_priority(&self, uid: TaskUid) -> Result<Option<Option<String>>, BackendError> {
        self.backend.raw_priority(uid)
    }

    fn find_all(&self, uids: Vec<TaskUid>) -> Result<Vec<StoredTask>, BackendError> {
        self.backend.find_all(uids)
    }

    fn check_ownership(&self, uid: TaskUid) -> Result<(), BackendError> {
        self.backend.check_ownership(uid)
    }

    fn unowned_task_uids(&self) -> Result<Vec<TaskUid>, BackendError> {
        self.backend.unowned_task_uids()
    }

    fn put(
        &self,
        task: Task,
        expected: Option<Revision>,
        options: PutOptions,
    ) -> Result<Revision, BackendError> {
        self.backend.put(task, expected, options)
    }

    fn delete(&self, uid: TaskUid, expected: Option<Revision>) -> Result<(), BackendError> {
        self.backend.delete(uid, expected)
    }

    fn adopt(
        &self,
        path: String,
        uid: TaskUid,
        key: TaskKey,
        now: jiff::Timestamp,
        possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Task, BackendError> {
        self.backend
            .adopt(path, uid, key, now, possible_duplicate_of)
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
        self.backend
            .adopt_reserving_key(path, uid, prefix, floor, now, possible_duplicate_of)
    }

    fn scan(&self, since: Option<Cursor>) -> Result<ChangeSet, BackendError> {
        self.backend.scan(since)
    }

    fn scan_for_reconcile(&self, since: Option<Cursor>) -> Result<Option<ChangeSet>, BackendError> {
        self.backend.scan_for_reconcile(since)
    }

    fn location_of(&self, uid: TaskUid) -> Result<Option<String>, BackendError> {
        self.backend.location_of(uid)
    }

    fn relative_location_of(&self, uid: TaskUid) -> Result<Option<String>, BackendError> {
        self.backend.relative_location_of(uid)
    }

    fn read_text(&self, uid: TaskUid) -> Result<Option<TaskText>, BackendError> {
        self.backend.read_text(uid)
    }

    fn merge_text(&self, original: TaskText, edited: String) -> Result<TextMerge, BackendError> {
        self.backend.merge_text(original, edited)
    }

    fn allocate_key_number(&self, prefix: String) -> Result<Option<u32>, BackendError> {
        self.backend.allocate_key_number(prefix)
    }

    fn persisted_high_water(&self) -> Result<Option<u32>, BackendError> {
        self.backend.persisted_high_water()
    }

    fn persist_high_water(&self, min_value: u32) -> Result<(), BackendError> {
        self.backend.persist_high_water(min_value)
    }

    fn reserve_next_key_number(&self, floor: u32) -> Result<Option<u32>, BackendError> {
        self.backend.reserve_next_key_number(floor)
    }

    fn has_authoritative_snapshots(&self) -> bool {
        self.backend.has_authoritative_snapshots()
    }

    fn snapshots_are_complete_truth(&self) -> bool {
        self.backend.snapshots_are_complete_truth()
    }

    fn rechecks_claims(&self) -> bool {
        self.backend.rechecks_claims()
    }

    fn supports_custom_priorities(&self) -> Result<bool, BackendError> {
        self.backend.supports_custom_priorities()
    }

    fn supports_parent(&self) -> Result<bool, BackendError> {
        self.backend.supports_parent()
    }

    fn has_unrecognized_parent(&self, uid: TaskUid) -> Result<bool, BackendError> {
        self.backend.has_unrecognized_parent(uid)
    }

    fn is_remote(&self) -> bool {
        self.backend.is_remote()
    }

    fn load_project_fresh_for_transfer(&self) -> Result<(ProjectConfig, bool), BackendError> {
        self.backend.load_project_fresh_for_transfer()
    }

    fn lookup_remote_transfer(
        &self,
        key: &TaskKey,
    ) -> Result<Option<RemoteTransferLookup>, BackendError> {
        self.backend.lookup_remote_transfer(key)
    }

    fn store_id(&self) -> Result<Option<String>, BackendError> {
        self.backend.store_id()
    }

    fn drain_warnings(&self) -> Vec<String> {
        self.backend.drain_warnings()
    }

    fn record_transfer(&self, record: TransferRecord) -> Result<(), BackendError> {
        self.backend.record_transfer(record)
    }

    fn remove_transfer(&self, from_key: TaskKey, uid: TaskUid) -> Result<(), BackendError> {
        self.backend.remove_transfer(from_key, uid)
    }

    fn list_transfers(&self) -> Result<TransferRecords, BackendError> {
        self.backend.list_transfers()
    }

    fn hint_path(&self, uid: TaskUid, rel_path: String) {
        self.backend.hint_path(uid, rel_path)
    }

    fn supports_raw_markdown(&self) -> bool {
        self.backend.supports_raw_markdown()
    }

    fn transfer_extras(&self, uid: TaskUid) -> Result<Vec<TransferExtra>, BackendError> {
        self.backend.transfer_extras(uid)
    }

    fn preview_transferred_markdown(
        &self,
        task: &Task,
        source_text: &str,
        dropped_fields: &[String],
        state_mapped: bool,
        priority_mapped: bool,
    ) -> Result<Option<Task>, BackendError> {
        self.backend.preview_transferred_markdown(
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
        self.backend.inspect_task_uid_at_path(path)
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
        self.backend.write_transferred_markdown(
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
        self.backend
            .delete_with_expected_key(uid, expected, expected_key)
    }

    fn last_scan_sub_task_meta(&self) -> ScanSubTaskMeta {
        self.backend.last_scan_sub_task_meta()
    }

    fn supports_prefix_rename(&self) -> bool {
        self.backend.supports_prefix_rename()
    }

    fn check_prefix_rename(&self, uids: Vec<TaskUid>) -> Result<(), BackendError> {
        self.backend.check_prefix_rename(uids)
    }

    fn rename_key_prefix(
        &self,
        uids: Vec<TaskUid>,
        from_prefix: String,
        to_prefix: String,
    ) -> Result<usize, BackendError> {
        self.backend.rename_key_prefix(uids, from_prefix, to_prefix)
    }
}
