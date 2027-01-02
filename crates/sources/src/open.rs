use crate::adapter::{
    AdapterRegistry, OpenProjectOptions, ProjectAccess, SourceBackend, SourceBinding,
    SourceConnection, resolve_account_binding,
};
use crate::cadet_adapter::CadetSourceBackend;
use crate::discover::{
    ask_discovery, connect_with_adapters, recover_empty_capabilities_for_binding, save_discovery,
    saved_listing_state,
};
use crate::{
    OpenError, ProjectNames, RemoteIdentity, RemoteUndoOutcome, RemoteUndoPreview, ServerKeys,
    SourceError, StorageKind, credentials,
};
use cadet_app::{App, AppError, ForeignProjectInfo, ForeignProjectReader, ForeignProjectSnapshot};
use cadet_core::{
    Backend, BackendError, Capability, ChangeSet, DependencyAuthority, ProjectConfig,
    RemoteTransferLookup, SourceCapabilities, Task, TaskKey, TaskUid,
};
use cadet_registry::{BackendKind, Project, ProjectFilter, Registry, parse_project_config};
use cadet_store_sqlite::{SavedProjectStatus, SqliteIndex};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TokenFingerprint([u8; 32]);

impl TokenFingerprint {
    fn of(token: &str) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"cadet-token-fingerprint-v1\0");
        hasher.update(token.as_bytes());
        Self(*hasher.finalize().as_bytes())
    }
}

impl fmt::Debug for TokenFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TokenFingerprint(..)")
    }
}

pub struct OpenedRemote {
    pub backend: Box<dyn SourceBackend>,
    pub capabilities: SourceCapabilities,
    pub binding: Option<SourceBinding>,
    pub token_fingerprint: Option<TokenFingerprint>,
    pub warnings: Vec<String>,
}

pub struct RemoteMetadata {
    backend: Box<dyn SourceBackend>,
}

impl RemoteMetadata {
    pub(crate) fn new(backend: Box<dyn SourceBackend>) -> Self {
        Self { backend }
    }

    pub fn server_storage(&self) -> Option<StorageKind> {
        self.backend.server_storage()
    }

    pub fn server_version(&self) -> Option<String> {
        self.backend.server_version()
    }

    pub fn server_identity(&self) -> Result<Option<String>, BackendError> {
        self.backend.server_identity()
    }

    pub fn cached_supports_remote_undo(&self) -> Option<bool> {
        self.backend.cached_supports_remote_undo()
    }
}

pub struct OpenedProject {
    pub app: App,
    pub remote: Option<RemoteMetadata>,
    pub capabilities: SourceCapabilities,
    pub token_fingerprint: Option<TokenFingerprint>,
    pub warnings: Vec<String>,
}

pub fn token_fingerprint(
    reg: &Registry,
    project: &Project,
) -> Result<TokenFingerprint, SourceError> {
    let Some(source_name) = project.source.as_deref() else {
        let url = project.url.as_deref().ok_or_else(|| {
            SourceError::Config(format!("remote project `{}` is missing `url`", project.id))
        })?;
        let token = credentials::resolve_token(
            &reg.root,
            Some(&project.id),
            url,
            project.token_env.as_deref(),
        )?;
        return Ok(TokenFingerprint::of(&token.value));
    };
    let config = reg.source(source_name).map_err(SourceError::Config)?;
    let expected_cached = reg.open_index_if_present().ok().flatten().and_then(|idx| {
        idx.listing_for_binding(
            source_name,
            &config.kind,
            config.endpoint(),
            config.account.as_deref(),
        )
        .ok()
        .flatten()
        .and_then(|saved| saved.account_id)
    });
    let token = credentials::resolve_source_token_for_binding(
        &reg.root,
        source_name,
        &config.kind,
        config.endpoint(),
        config.account.as_deref().or(expected_cached.as_deref()),
        config.token_env.as_deref(),
    )?;
    Ok(TokenFingerprint::of(&token.value))
}

pub fn project_capabilities(
    reg: &Registry,
    project: &Project,
) -> Result<SourceCapabilities, SourceError> {
    project_capabilities_with_adapters(reg, project, &AdapterRegistry::default())
}

pub fn project_capabilities_with_adapters(
    reg: &Registry,
    project: &Project,
    adapters: &AdapterRegistry,
) -> Result<SourceCapabilities, SourceError> {
    if project.backend != BackendKind::Remote {
        return Ok(SourceCapabilities::full());
    }
    let Some(source_name) = project.source.as_deref() else {
        return Ok(SourceCapabilities::full());
    };
    let config = reg.source(source_name).map_err(SourceError::Config)?;
    let adapter = adapters.resolve_configured(source_name, config)?;
    let descriptor = adapter.descriptor();
    let mut caps = descriptor.capabilities;
    let index = match reg.open_index_if_present() {
        Ok(index) => index,
        Err(_) => return Ok(SourceCapabilities::read_only()),
    };
    let saved = match index {
        Some(index) => match index.listing_for_binding(
            source_name,
            &config.kind,
            config.endpoint(),
            config.account.as_deref(),
        ) {
            Ok(saved) => saved,
            Err(_) => return Ok(SourceCapabilities::read_only()),
        },
        None => None,
    };
    if let Some(saved) = saved {
        caps = caps.intersect(&saved.capabilities);
        if let Some(proj) = saved.projects.iter().find(|p| p.id == project.remote_id()) {
            if matches!(
                proj.status,
                SavedProjectStatus::LostAccess | SavedProjectStatus::Deleted
            ) {
                return Ok(SourceCapabilities::read_only());
            }
            caps = caps.intersect(&proj.capabilities);
        } else if descriptor.requires_explicit_account {
            return Ok(SourceCapabilities::read_only());
        }
    } else if descriptor.requires_explicit_account && config.account.is_none() {
        return Ok(SourceCapabilities::read_only());
    }
    Ok(caps)
}

pub fn require_project_capability(
    reg: &Registry,
    project: &Project,
    capability: Capability,
) -> Result<(), SourceError> {
    require_project_capability_with_adapters(reg, project, capability, &AdapterRegistry::default())
}

fn check_saved_project_access(
    reg: &Registry,
    source_name: &str,
    config: &cadet_registry::SourceConfig,
    project: &Project,
) -> Result<(), SourceError> {
    if let Ok(Some(index)) = reg.open_index_if_present()
        && let Ok(Some(saved)) = index.listing_for_binding(
            source_name,
            &config.kind,
            config.endpoint(),
            config.account.as_deref(),
        )
        && let Some(proj) = saved.projects.iter().find(|p| p.id == project.remote_id())
    {
        match proj.status {
            SavedProjectStatus::LostAccess => {
                return Err(SourceError::AccessLost(format!(
                    "source `{source_name}` lost access to `{}`",
                    project.remote_id()
                )));
            }
            SavedProjectStatus::Deleted => {
                return Err(SourceError::ProjectDeleted(format!(
                    "source `{source_name}` deleted `{}`",
                    project.remote_id()
                )));
            }
            SavedProjectStatus::Listed | SavedProjectStatus::Unlisted => {}
        }
    }
    Ok(())
}

pub fn check_project_access(reg: &Registry, project: &Project) -> Result<(), SourceError> {
    check_project_access_with_adapters(reg, project, &AdapterRegistry::default())
}

pub fn check_project_access_with_adapters(
    reg: &Registry,
    project: &Project,
    adapters: &AdapterRegistry,
) -> Result<(), SourceError> {
    if project.backend != BackendKind::Remote {
        return Ok(());
    }
    let Some(source_name) = project.source.as_deref() else {
        return Ok(());
    };
    let config = reg.source(source_name).map_err(SourceError::Config)?;
    adapters.resolve_configured(source_name, config)?;
    check_saved_project_access(reg, source_name, config, project)
}

pub fn require_project_capability_with_adapters(
    reg: &Registry,
    project: &Project,
    capability: Capability,
    adapters: &AdapterRegistry,
) -> Result<(), SourceError> {
    if project.backend == BackendKind::Remote
        && let Some(source_name) = project.source.as_deref()
    {
        let config = reg.source(source_name).map_err(SourceError::Config)?;
        adapters.resolve_configured(source_name, config)?;
        check_saved_project_access(reg, source_name, config, project)?;
        let mut caps = project_capabilities_with_adapters(reg, project, adapters)?;
        if !caps.supports(capability)
            && recover_empty_capabilities_for_binding(
                reg,
                source_name,
                Some(project.remote_id()),
                Some(capability),
                adapters,
                &|_| {},
            )?
        {
            check_saved_project_access(reg, source_name, config, project)?;
            caps = project_capabilities_with_adapters(reg, project, adapters)?;
        }
        if !caps.supports(capability) {
            return Err(SourceError::Unsupported(format!(
                "project `{}` does not support {}",
                project.id,
                capability.label()
            )));
        }
        return Ok(());
    }
    let caps = project_capabilities_with_adapters(reg, project, adapters)?;
    if !caps.supports(capability) {
        return Err(SourceError::Unsupported(format!(
            "project `{}` does not support {}",
            project.id,
            capability.label()
        )));
    }
    Ok(())
}

pub fn require_remote_undo_capabilities_with_adapters(
    reg: &Registry,
    project: &Project,
    adapters: &AdapterRegistry,
) -> Result<(), SourceError> {
    if project.backend == BackendKind::Remote
        && let Some(source_name) = project.source.as_deref()
    {
        let config = reg.source(source_name).map_err(SourceError::Config)?;
        let descriptor = adapters
            .resolve_configured(source_name, config)?
            .descriptor();
        check_saved_project_access(reg, source_name, config, project)?;
        if !supports_remote_undo_capabilities(descriptor.capabilities) {
            return Err(SourceError::Unsupported(format!(
                "project `{}` does not support remote undo",
                project.id,
            )));
        }
        let mut caps = project_capabilities_with_adapters(reg, project, adapters)?;
        if !supports_remote_undo_capabilities(caps)
            && recover_empty_capabilities_for_binding(
                reg,
                source_name,
                Some(project.remote_id()),
                None,
                adapters,
                &|_| {},
            )?
        {
            check_saved_project_access(reg, source_name, config, project)?;
            caps = project_capabilities_with_adapters(reg, project, adapters)?;
        }
        if !supports_remote_undo_capabilities(caps) {
            return Err(SourceError::Unsupported(format!(
                "project `{}` does not support remote undo",
                project.id,
            )));
        }
        return Ok(());
    }
    let caps = project_capabilities_with_adapters(reg, project, adapters)?;
    if !supports_remote_undo_capabilities(caps) {
        return Err(SourceError::Unsupported(format!(
            "project `{}` does not support remote undo",
            project.id,
        )));
    }
    Ok(())
}

pub fn open_remote(reg: &Registry, project: &Project) -> Result<OpenedRemote, SourceError> {
    open_remote_with_adapters(reg, project, &AdapterRegistry::default())
}

pub fn open_remote_with_adapters(
    reg: &Registry,
    project: &Project,
    adapters: &AdapterRegistry,
) -> Result<OpenedRemote, SourceError> {
    let Some(source_name) = project.source.as_deref() else {
        let url = project.url.as_deref().ok_or_else(|| {
            SourceError::Config(format!("remote project `{}` is missing `url`", project.id))
        })?;
        let token = credentials::resolve_token(
            &reg.root,
            Some(&project.id),
            url,
            project.token_env.as_deref(),
        )?;
        let token_fingerprint = Some(TokenFingerprint::of(&token.value));
        let mut warnings = token.warnings.clone();
        warnings.extend(credentials::insecure_url_warning(url));
        let mut backend = credentials::connect_project(reg, project, url, token)?;
        if reg.client_prefix(&project.id).is_some() {
            let names = ProjectNames::new(reg, &project.id);
            let id = project.id.clone();
            backend = backend
                .with_client_messages(move |key| format!("{id}/{}", names.client_key_in(&id, key)));
        }
        return Ok(OpenedRemote {
            capabilities: backend.capabilities(),
            backend: Box::new(CadetSourceBackend::new(backend, None)),
            binding: None,
            token_fingerprint,
            warnings,
        });
    };

    let config = reg.source(source_name).map_err(SourceError::Config)?;
    let adapter = adapters.resolve_configured(source_name, config)?;
    let descriptor = adapter.descriptor();
    let mut index_unreadable = false;
    let mut cached_listing = match reg.open_index_if_present() {
        Ok(Some(idx)) => match idx.listing_for_binding(
            source_name,
            &config.kind,
            config.endpoint(),
            config.account.as_deref(),
        ) {
            Ok(saved) => saved,
            Err(_) => {
                index_unreadable = true;
                None
            }
        },
        Ok(None) => None,
        Err(_) => {
            index_unreadable = true;
            None
        }
    };
    let expected_cached = cached_listing
        .as_ref()
        .and_then(|saved| saved.account_id.as_deref());
    let token = credentials::resolve_source_token_for_binding(
        &reg.root,
        source_name,
        &config.kind,
        config.endpoint(),
        config.account.as_deref().or(expected_cached),
        config.token_env.as_deref(),
    )?;
    let token_fingerprint = Some(TokenFingerprint::of(&token.value));
    let bound_account = token.bound_account.clone();
    let warnings = Mutex::new(Vec::new());
    let conn = connect_with_adapters(reg, source_name, config, token, adapters, &|note| {
        warnings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(note.to_string());
    })?;
    let live_account = conn.account_id()?;
    let effective_expected = expected_cached.or(bound_account.as_deref());
    let account = resolve_account_binding(
        source_name,
        &descriptor,
        config,
        effective_expected,
        live_account.as_deref(),
    )?;
    let binding = SourceBinding {
        source: source_name.to_string(),
        provider: config.kind.clone(),
        endpoint: conn.endpoint().to_string(),
        account,
    };
    if descriptor.capabilities.any_write()
        && let Some(saved) = &cached_listing
        && saved.account_id.as_deref() == binding.account.as_id()
        && let Ok(Some(idx)) = reg.open_index_if_present()
        && idx
            .has_empty_capabilities_for_binding(
                source_name,
                &config.kind,
                config.endpoint(),
                config.account.as_deref(),
                Some(project.remote_id()),
            )
            .unwrap_or(false)
    {
        let discovery = ask_discovery(
            source_name,
            config,
            adapters,
            conn.as_ref(),
            saved.checkpoint.as_deref(),
            effective_expected,
        )?;
        save_discovery(
            reg,
            source_name,
            &discovery,
            jiff::Timestamp::now().as_millisecond(),
        )?;
        cached_listing = match idx.listing_for_binding(
            source_name,
            &config.kind,
            config.endpoint(),
            config.account.as_deref(),
        ) {
            Ok(saved) => saved,
            Err(_) => {
                index_unreadable = true;
                None
            }
        };
    }
    let display_key = if reg.client_prefix(&project.id).is_some() {
        let names = ProjectNames::new(reg, &project.id);
        let id = project.id.clone();
        Some(
            Arc::new(move |key: &TaskKey| format!("{id}/{}", names.client_key_in(&id, key)))
                as Arc<dyn Fn(&TaskKey) -> String + Send + Sync>,
        )
    } else {
        None
    };
    let backend = conn.open_project(
        project.remote_id(),
        OpenProjectOptions {
            display_key,
            queued_errors: false,
            command: None,
            index_path: Some(reg.index_path()),
            source_binding_key: Some(binding.key()),
        },
    )?;
    let mut capabilities = if index_unreadable {
        SourceCapabilities::read_only()
    } else {
        descriptor
            .capabilities
            .intersect(&conn.capabilities())
            .intersect(&backend.capabilities())
    };
    if !index_unreadable
        && let Some(saved) = &cached_listing
        && saved.account_id.as_deref() == binding.account.as_id()
    {
        capabilities = capabilities.intersect(&saved.capabilities);
        if let Some(proj) = saved.projects.iter().find(|p| p.id == project.remote_id()) {
            capabilities = if !matches!(
                proj.status,
                SavedProjectStatus::LostAccess | SavedProjectStatus::Deleted
            ) {
                capabilities.intersect(&proj.capabilities)
            } else {
                SourceCapabilities::read_only()
            };
        } else if descriptor.requires_explicit_account {
            capabilities = SourceCapabilities::read_only();
        }
    }
    let warnings = warnings.into_inner().unwrap_or_else(|e| e.into_inner());
    let backend: Box<dyn SourceBackend> = Box::new(ScopedCapabilitiesBackend {
        inner: backend,
        capabilities,
    });
    Ok(OpenedRemote {
        backend,
        capabilities,
        binding: Some(binding),
        token_fingerprint,
        warnings,
    })
}

pub fn supports_remote_undo_capabilities(caps: SourceCapabilities) -> bool {
    caps.create
        && caps.edit
        && caps.delete
        && caps.change_state
        && caps.change_parent
        && caps.change_dependencies
        && caps.claim
}

struct ScopedCapabilitiesBackend {
    inner: Box<dyn SourceBackend>,
    capabilities: SourceCapabilities,
}

impl ScopedCapabilitiesBackend {
    fn require(&self, cap: Capability) -> Result<(), BackendError> {
        if !self.capabilities().supports(cap) {
            return Err(BackendError::Unsupported {
                capability: cap.label().to_string(),
            });
        }
        Ok(())
    }
}

impl SourceBackend for ScopedCapabilitiesBackend {
    fn source_capabilities(&self) -> SourceCapabilities {
        self.inner.capabilities().intersect(&self.capabilities)
    }

    fn server_storage(&self) -> Option<StorageKind> {
        self.inner.server_storage()
    }

    fn server_version(&self) -> Option<String> {
        self.inner.server_version()
    }

    fn server_identity(&self) -> Result<Option<String>, BackendError> {
        self.inner.server_identity()
    }

    fn remote_identity(&self) -> Result<Option<RemoteIdentity>, BackendError> {
        self.inner.remote_identity()
    }

    fn cached_supports_remote_undo(&self) -> Option<bool> {
        if !supports_remote_undo_capabilities(self.capabilities()) {
            return Some(false);
        }
        self.inner.cached_supports_remote_undo()
    }

    fn preview_remote_undo(&self) -> Result<RemoteUndoPreview, BackendError> {
        if !supports_remote_undo_capabilities(self.capabilities()) {
            return Err(BackendError::Unsupported {
                capability: "remote undo".into(),
            });
        }
        self.inner.preview_remote_undo()
    }

    fn execute_remote_undo(
        &self,
        preview: &RemoteUndoPreview,
    ) -> Result<RemoteUndoOutcome, BackendError> {
        if !supports_remote_undo_capabilities(self.capabilities()) {
            return Err(BackendError::Unsupported {
                capability: "remote undo".into(),
            });
        }
        self.inner.execute_remote_undo(preview)
    }

    fn load_project_toml(&self) -> Result<(String, i64), BackendError> {
        self.inner.load_project_toml()
    }

    fn save_project_toml(
        &self,
        toml: &str,
        expected_version: Option<i64>,
    ) -> Result<i64, BackendError> {
        self.require(Capability::Edit)?;
        self.inner.save_project_toml(toml, expected_version)
    }

    fn with_command(self: Box<Self>, command: TaskUid) -> Box<dyn SourceBackend> {
        Box::new(Self {
            inner: self.inner.with_command(command),
            capabilities: self.capabilities,
        })
    }

    fn with_queued_errors(self: Box<Self>) -> Box<dyn SourceBackend> {
        Box::new(Self {
            inner: self.inner.with_queued_errors(),
            capabilities: self.capabilities,
        })
    }

    fn with_cached_read_timeout(self: Box<Self>) -> Box<dyn SourceBackend> {
        Box::new(Self {
            inner: self.inner.with_cached_read_timeout(),
            capabilities: self.capabilities,
        })
    }

    fn clone_backend(&self) -> Option<Box<dyn SourceBackend>> {
        self.inner.clone_backend().map(|inner| {
            Box::new(Self {
                inner,
                capabilities: self.capabilities,
            }) as Box<dyn SourceBackend>
        })
    }

    fn connection(&self) -> Option<Arc<dyn SourceConnection>> {
        self.inner.connection()
    }

    fn into_backend(self: Box<Self>) -> Box<dyn Backend> {
        self
    }
}

impl Backend for ScopedCapabilitiesBackend {
    fn capabilities(&self) -> SourceCapabilities {
        self.inner.capabilities().intersect(&self.capabilities)
    }

    fn load_project(&self) -> Result<ProjectConfig, BackendError> {
        self.inner.load_project()
    }

    fn save_project(&self, cfg: ProjectConfig) -> Result<(), BackendError> {
        self.require(Capability::Edit)?;
        self.inner.save_project(cfg)
    }

    fn get(&self, uid: TaskUid) -> Result<Option<Task>, BackendError> {
        self.inner.get(uid)
    }

    fn get_at(&self, path: String, uid: TaskUid) -> Result<Option<Task>, BackendError> {
        self.inner.get_at(path, uid)
    }

    fn raw_priority(&self, uid: TaskUid) -> Result<Option<Option<String>>, BackendError> {
        self.inner.raw_priority(uid)
    }

    fn find_all(&self, uids: Vec<TaskUid>) -> Result<Vec<cadet_core::StoredTask>, BackendError> {
        self.inner.find_all(uids)
    }

    fn check_ownership(&self, uid: TaskUid) -> Result<(), BackendError> {
        self.inner.check_ownership(uid)
    }

    fn unowned_task_uids(&self) -> Result<Vec<TaskUid>, BackendError> {
        self.inner.unowned_task_uids()
    }

    fn put(
        &self,
        task: Task,
        expected: Option<cadet_core::Revision>,
        options: cadet_core::PutOptions,
    ) -> Result<cadet_core::Revision, BackendError> {
        if options.transfer_from.is_some() {
            self.require(Capability::TransferIn)?;
        } else if options.create_new || expected.is_none() {
            self.require(Capability::Create)?;
        } else {
            match options.operation {
                cadet_core::WriteOperation::Claim | cadet_core::WriteOperation::Release => {
                    self.require(Capability::Claim)?;
                }
                cadet_core::WriteOperation::MoveUnchecked => {
                    self.require(Capability::ChangeState)?;
                }
                cadet_core::WriteOperation::Edit => {
                    let caps = self.capabilities();
                    if !(caps.edit
                        || caps.edit_title
                        || caps.edit_description
                        || caps.edit_priority
                        || caps.edit_tags
                        || caps.change_state
                        || caps.change_parent
                        || caps.change_dependencies
                        || caps.claim)
                    {
                        return Err(BackendError::Unsupported {
                            capability: Capability::Edit.label().to_string(),
                        });
                    }
                }
            }
        }
        self.inner.put(task, expected, options)
    }

    fn delete(
        &self,
        uid: TaskUid,
        expected: Option<cadet_core::Revision>,
    ) -> Result<(), BackendError> {
        self.require(Capability::Delete)?;
        self.inner.delete(uid, expected)
    }

    fn adopt(
        &self,
        path: String,
        uid: TaskUid,
        key: TaskKey,
        now: jiff::Timestamp,
        possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Task, BackendError> {
        self.require(Capability::Edit)?;
        self.inner.adopt(path, uid, key, now, possible_duplicate_of)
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
        self.require(Capability::Edit)?;
        self.inner
            .adopt_reserving_key(path, uid, prefix, floor, now, possible_duplicate_of)
    }

    fn scan(&self, since: Option<cadet_core::Cursor>) -> Result<ChangeSet, BackendError> {
        self.inner.scan(since)
    }

    fn scan_for_reconcile(
        &self,
        since: Option<cadet_core::Cursor>,
    ) -> Result<Option<ChangeSet>, BackendError> {
        self.inner.scan_for_reconcile(since)
    }

    fn location_of(&self, uid: TaskUid) -> Result<Option<String>, BackendError> {
        self.inner.location_of(uid)
    }

    fn relative_location_of(&self, uid: TaskUid) -> Result<Option<String>, BackendError> {
        self.inner.relative_location_of(uid)
    }

    fn read_text(&self, uid: TaskUid) -> Result<Option<cadet_core::TaskText>, BackendError> {
        self.inner.read_text(uid)
    }

    fn merge_text(
        &self,
        original: cadet_core::TaskText,
        edited: String,
    ) -> Result<cadet_core::TextMerge, BackendError> {
        self.require(Capability::EditRawText)?;
        self.inner.merge_text(original, edited)
    }

    fn allocate_key_number(&self, prefix: String) -> Result<Option<u32>, BackendError> {
        let caps = self.capabilities();
        if !(caps.create || caps.transfer_in) {
            return Err(BackendError::Unsupported {
                capability: Capability::Create.label().to_string(),
            });
        }
        self.inner.allocate_key_number(prefix)
    }

    fn persisted_high_water(&self) -> Result<Option<u32>, BackendError> {
        self.inner.persisted_high_water()
    }

    fn persist_high_water(&self, min_value: u32) -> Result<(), BackendError> {
        if !self.capabilities().any_write() {
            return Err(BackendError::Unsupported {
                capability: "persisting key high-water mark".to_string(),
            });
        }
        self.inner.persist_high_water(min_value)
    }

    fn reserve_next_key_number(&self, floor: u32) -> Result<Option<u32>, BackendError> {
        let caps = self.capabilities();
        if !(caps.create || caps.transfer_in) {
            return Err(BackendError::Unsupported {
                capability: Capability::Create.label().to_string(),
            });
        }
        self.inner.reserve_next_key_number(floor)
    }

    fn has_authoritative_snapshots(&self) -> bool {
        self.inner.has_authoritative_snapshots()
    }

    fn snapshots_are_complete_truth(&self) -> bool {
        self.inner.snapshots_are_complete_truth()
    }

    fn rechecks_claims(&self) -> bool {
        self.inner.rechecks_claims()
    }

    fn supports_custom_priorities(&self) -> Result<bool, BackendError> {
        self.inner.supports_custom_priorities()
    }

    fn supports_parent(&self) -> Result<bool, BackendError> {
        self.inner.supports_parent()
    }

    fn has_unrecognized_parent(&self, uid: TaskUid) -> Result<bool, BackendError> {
        self.inner.has_unrecognized_parent(uid)
    }

    fn is_remote(&self) -> bool {
        self.inner.is_remote()
    }

    fn exact_body(&self) -> bool {
        self.inner.exact_body()
    }

    fn exact_tags(&self) -> bool {
        self.inner.exact_tags()
    }

    fn has_pending_write(&self, uid: TaskUid) -> Result<bool, BackendError> {
        self.inner.has_pending_write(uid)
    }

    fn load_project_fresh_for_transfer(&self) -> Result<(ProjectConfig, bool), BackendError> {
        self.inner.load_project_fresh_for_transfer()
    }

    fn lookup_remote_transfer(
        &self,
        key: &TaskKey,
    ) -> Result<Option<RemoteTransferLookup>, BackendError> {
        self.inner.lookup_remote_transfer(key)
    }

    fn store_id(&self) -> Result<Option<String>, BackendError> {
        self.inner.store_id()
    }

    fn drain_warnings(&self) -> Vec<String> {
        self.inner.drain_warnings()
    }

    fn record_transfer(&self, record: cadet_core::TransferRecord) -> Result<(), BackendError> {
        self.require(Capability::TransferOut)?;
        self.inner.record_transfer(record)
    }

    fn remove_transfer(&self, from_key: TaskKey, uid: TaskUid) -> Result<(), BackendError> {
        self.require(Capability::TransferOut)?;
        self.inner.remove_transfer(from_key, uid)
    }

    fn list_transfers(&self) -> Result<cadet_core::TransferRecords, BackendError> {
        self.inner.list_transfers()
    }

    fn hint_path(&self, uid: TaskUid, rel_path: String) {
        self.inner.hint_path(uid, rel_path)
    }

    fn supports_raw_markdown(&self) -> bool {
        self.inner.supports_raw_markdown()
    }

    fn transfer_extras(
        &self,
        uid: TaskUid,
    ) -> Result<Vec<cadet_core::TransferExtra>, BackendError> {
        self.inner.transfer_extras(uid)
    }

    fn preview_transferred_markdown(
        &self,
        task: &Task,
        source_text: &str,
        dropped_fields: &[String],
        state_mapped: bool,
        priority_mapped: bool,
    ) -> Result<Option<Task>, BackendError> {
        self.inner.preview_transferred_markdown(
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
        self.inner.inspect_task_uid_at_path(path)
    }

    fn write_transferred_markdown(
        &self,
        task: Task,
        source_text: String,
        dropped_fields: Vec<String>,
        state_mapped: bool,
        priority_mapped: bool,
        expected: Option<cadet_core::Revision>,
        create_new: bool,
    ) -> Result<cadet_core::Revision, BackendError> {
        self.require(Capability::TransferIn)?;
        self.inner.write_transferred_markdown(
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
        expected: Option<cadet_core::Revision>,
        expected_key: Option<TaskKey>,
    ) -> Result<(), BackendError> {
        self.require(Capability::Delete)?;
        self.inner
            .delete_with_expected_key(uid, expected, expected_key)
    }

    fn last_scan_sub_task_meta(&self) -> cadet_core::ScanSubTaskMeta {
        self.inner.last_scan_sub_task_meta()
    }

    fn supports_prefix_rename(&self) -> bool {
        self.capabilities().supports(Capability::Edit) && self.inner.supports_prefix_rename()
    }

    fn check_prefix_rename(&self, uids: Vec<TaskUid>) -> Result<(), BackendError> {
        self.require(Capability::Edit)?;
        self.inner.check_prefix_rename(uids)
    }

    fn rename_key_prefix(
        &self,
        uids: Vec<TaskUid>,
        from_prefix: String,
        to_prefix: String,
    ) -> Result<usize, BackendError> {
        self.require(Capability::Edit)?;
        self.inner.rename_key_prefix(uids, from_prefix, to_prefix)
    }
}

// Needs no token, project lock or network. `None` when nothing is cached for this address.
pub fn open_cached(reg: &Registry, project: &Project) -> Result<Option<App>, OpenError> {
    open_cached_with_adapters(reg, project, &AdapterRegistry::default())
}

pub fn open_cached_with_adapters(
    reg: &Registry,
    project: &Project,
    adapters: &AdapterRegistry,
) -> Result<Option<App>, OpenError> {
    let path = reg.index_path();
    if !path.exists() {
        return Ok(None);
    }
    let index = SqliteIndex::open(&path).map_err(AppError::from)?;
    if !index
        .is_bound_to(&project.id, &reg.project_location(project))
        .map_err(AppError::from)?
    {
        return Ok(None);
    }
    let app = if project.backend == cadet_registry::BackendKind::Remote {
        let app = App::only_cached_remote(index, project.id.clone());
        match project.source.as_deref() {
            Some(src) => app.with_foreign_reader(Arc::new(SourceForeignReader::new(
                reg, project, src, None, None, None,
            ))),
            None => app,
        }
    } else {
        App::only_cached(index, project.id.clone()).with_foreign_reader(Arc::new(
            ClientLocalForeignReader::new(reg, adapters, false),
        ))
    };
    Ok(Some(app))
}

pub fn open_local_markdown_read_only(
    reg: &Registry,
    project: &Project,
    lock: &File,
) -> Result<Option<App>, OpenError> {
    open_local_markdown_read_only_with_adapters(reg, project, lock, &AdapterRegistry::default())
}

pub fn open_local_markdown_read_only_with_adapters(
    reg: &Registry,
    project: &Project,
    lock: &File,
    adapters: &AdapterRegistry,
) -> Result<Option<App>, OpenError> {
    Ok(reg
        .open_local_markdown_read_only(project, lock)?
        .map(|app| {
            app.with_foreign_reader(Arc::new(ClientLocalForeignReader::new(reg, adapters, true)))
        }))
}

pub fn open_cached_with_source_error(
    reg: &Registry,
    project: &Project,
    reason: SourceError,
) -> Result<Option<App>, OpenError> {
    let path = reg.index_path();
    if !path.exists() {
        return Ok(None);
    }
    let index = SqliteIndex::open(&path).map_err(AppError::from)?;
    if !index
        .is_bound_to(&project.id, &reg.project_location(project))
        .map_err(AppError::from)?
    {
        return Ok(None);
    }
    let app = App::new(
        Box::new(UnavailableRemoteBackend { reason }),
        index,
        None,
        project.id.clone(),
    );
    let app = match project.source.as_deref() {
        Some(src) => app.with_foreign_reader(Arc::new(SourceForeignReader::new(
            reg, project, src, None, None, None,
        ))),
        None => app,
    };
    Ok(Some(app))
}

struct UnavailableRemoteBackend {
    reason: SourceError,
}

impl UnavailableRemoteBackend {
    fn error(&self) -> BackendError {
        match &self.reason {
            SourceError::Unreachable(msg) => {
                let detail = msg
                    .split_once(" is unreachable: ")
                    .map_or(msg.as_str(), |(_, rest)| rest);
                BackendError::Unavailable(detail.to_string())
            }
            SourceError::ProjectUnavailable(msg) => BackendError::ProjectUnavailable(msg.clone()),
            SourceError::AccessLost(msg) => BackendError::AccessLost(msg.clone()),
            SourceError::ProjectDeleted(msg) => BackendError::ProjectDeleted(msg.clone()),
            SourceError::RateLimited {
                message,
                retry_after_ms,
            } => BackendError::RateLimited {
                reason: message.clone(),
                retry_after_ms: *retry_after_ms,
            },
            other => BackendError::Unavailable(other.to_string()),
        }
    }
}

impl Backend for UnavailableRemoteBackend {
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::read_only()
    }

    fn load_project(&self) -> Result<ProjectConfig, BackendError> {
        Err(self.error())
    }

    fn save_project(&self, _cfg: ProjectConfig) -> Result<(), BackendError> {
        Err(self.error())
    }

    fn get(&self, _uid: TaskUid) -> Result<Option<Task>, BackendError> {
        Err(self.error())
    }

    fn get_at(&self, _path: String, _uid: TaskUid) -> Result<Option<Task>, BackendError> {
        Err(self.error())
    }

    fn put(
        &self,
        _task: Task,
        _expected: Option<cadet_core::Revision>,
        _options: cadet_core::PutOptions,
    ) -> Result<cadet_core::Revision, BackendError> {
        Err(self.error())
    }

    fn delete(
        &self,
        _uid: TaskUid,
        _expected: Option<cadet_core::Revision>,
    ) -> Result<(), BackendError> {
        Err(self.error())
    }

    fn adopt(
        &self,
        _path: String,
        _uid: TaskUid,
        _key: TaskKey,
        _now: jiff::Timestamp,
        _possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Task, BackendError> {
        Err(self.error())
    }

    fn adopt_reserving_key(
        &self,
        _path: String,
        _uid: TaskUid,
        _prefix: String,
        _floor: u32,
        _now: jiff::Timestamp,
        _possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Option<Task>, BackendError> {
        Err(self.error())
    }

    fn persisted_high_water(&self) -> Result<Option<u32>, BackendError> {
        Err(self.error())
    }

    fn persist_high_water(&self, _min_value: u32) -> Result<(), BackendError> {
        Err(self.error())
    }

    fn reserve_next_key_number(&self, _floor: u32) -> Result<Option<u32>, BackendError> {
        Err(self.error())
    }

    fn scan(&self, _since: Option<cadet_core::Cursor>) -> Result<ChangeSet, BackendError> {
        Err(self.error())
    }

    fn is_remote(&self) -> bool {
        true
    }
}

pub fn open_project(
    reg: &Registry,
    project: &Project,
    lock: &File,
    remote: Option<Box<dyn SourceBackend>>,
) -> Result<OpenedProject, OpenError> {
    open_project_with_adapters(reg, project, lock, remote, &AdapterRegistry::default())
}

pub fn open_project_with_adapters(
    reg: &Registry,
    project: &Project,
    lock: &File,
    remote: Option<Box<dyn SourceBackend>>,
    adapters: &AdapterRegistry,
) -> Result<OpenedProject, OpenError> {
    if project.backend != BackendKind::Remote {
        if remote.is_some() {
            return Err(OpenError::App(
                BackendError::Unsupported {
                    capability: format!("opening local project `{}` on a server", project.id),
                }
                .into(),
            ));
        }
        let app = reg
            .open_local_app(project, lock)?
            .with_foreign_reader(Arc::new(ClientLocalForeignReader::new(reg, adapters, true)));
        return Ok(OpenedProject {
            app,
            remote: None,
            capabilities: SourceCapabilities::full(),
            token_fingerprint: None,
            warnings: Vec::new(),
        });
    }
    let OpenedRemote {
        backend,
        capabilities,
        binding,
        token_fingerprint,
        warnings,
    } = match remote {
        Some(backend) => OpenedRemote {
            capabilities: backend.capabilities(),
            backend,
            binding: None,
            token_fingerprint: None,
            warnings: Vec::new(),
        },
        None => open_remote_with_adapters(reg, project, adapters)?,
    };
    let conn = backend.connection();
    let backend = backend.with_command(TaskUid::generate());
    let remote_meta = backend.clone_backend().map(RemoteMetadata::new);
    let app = reg.open_app(project, lock, backend.into_backend(), None)?;
    let app = match project.source.as_deref() {
        Some(src) => app.with_foreign_reader(Arc::new(SourceForeignReader::new(
            reg,
            project,
            src,
            conn,
            binding.as_ref().map(SourceBinding::key),
            binding
                .as_ref()
                .and_then(|b| b.account.as_id().map(str::to_string)),
        ))),
        None => app,
    };
    Ok(OpenedProject {
        app,
        remote: remote_meta,
        capabilities,
        token_fingerprint,
        warnings,
    })
}

struct SourceForeignReader {
    source_name: String,
    names: ProjectNames,
    index_path: PathBuf,
    source_binding_key: Option<String>,
    expected_account: Option<String>,
    filter: Option<ProjectFilter>,
    connection: Option<Arc<dyn SourceConnection>>,
    project_ids_cache: Mutex<Option<Vec<String>>>,
    config_cache: Mutex<BTreeMap<String, ProjectConfig>>,
    snapshot_cache: Mutex<BTreeMap<String, ForeignProjectSnapshot>>,
}

impl SourceForeignReader {
    fn new(
        reg: &Registry,
        project: &Project,
        source_name: &str,
        connection: Option<Arc<dyn SourceConnection>>,
        source_binding_key: Option<String>,
        expected_account: Option<String>,
    ) -> Self {
        let source_cfg = reg.source(source_name).ok();
        let filter = source_cfg.and_then(|s| s.filter().ok());
        let expected_account =
            expected_account.or_else(|| source_cfg.and_then(|s| s.account.clone()));
        Self {
            source_name: source_name.to_string(),
            names: ProjectNames::new(reg, &project.id),
            index_path: reg.index_path(),
            source_binding_key,
            expected_account,
            filter,
            connection,
            project_ids_cache: Mutex::new(None),
            config_cache: Mutex::new(BTreeMap::new()),
            snapshot_cache: Mutex::new(BTreeMap::new()),
        }
    }

    fn allowed(&self, remote_id: &str) -> bool {
        self.filter
            .as_ref()
            .is_some_and(|filter| filter.matches(remote_id))
    }

    fn remote_project(
        &self,
        conn: &Arc<dyn SourceConnection>,
        remote_id: &str,
    ) -> Result<Box<dyn SourceBackend>, AppError> {
        let id = format!("{}/{remote_id}", self.source_name);
        let display_key = if self.names.prefix_for(&id).is_some() {
            let names = self.names.clone();
            let id_owned = id.clone();
            Some(Arc::new(move |key: &TaskKey| {
                format!("{id_owned}/{}", names.client_key_in(&id_owned, key))
            })
                as Arc<dyn Fn(&TaskKey) -> String + Send + Sync>)
        } else {
            None
        };
        conn.open_project(
            remote_id,
            OpenProjectOptions {
                display_key,
                queued_errors: false,
                command: None,
                index_path: Some(self.index_path.clone()),
                source_binding_key: self.source_binding_key.clone(),
            },
        )
        .map_err(|err| BackendError::Io(err.to_string()).into())
    }

    fn project_ids_cached(
        &self,
        conn: &Arc<dyn SourceConnection>,
    ) -> Result<Vec<String>, AppError> {
        if let Some(cached) = self
            .project_ids_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Ok(cached);
        }
        let discovery = conn
            .discover(None)
            .map_err(|err| BackendError::Io(err.to_string()))?;
        if discovery.account.as_deref() != self.expected_account.as_deref() {
            return Err(BackendError::Refused(format!(
                "source `{}` switched account during foreign project discovery",
                self.source_name
            ))
            .into());
        }
        if discovery.completeness.is_partial() {
            let detail = discovery
                .completeness
                .reason()
                .unwrap_or("partial project listing");
            return Err(BackendError::Unavailable(format!(
                "source `{}` returned an incomplete project listing ({detail})",
                self.source_name
            ))
            .into());
        }
        let ids: Vec<String> = discovery
            .projects
            .into_iter()
            .filter(|p| p.access == ProjectAccess::Listed)
            .map(|p| p.id)
            .collect();
        *self
            .project_ids_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(ids.clone());
        Ok(ids)
    }

    fn load_config_cached(
        &self,
        conn: &Arc<dyn SourceConnection>,
        remote_id: &str,
    ) -> Result<ProjectConfig, AppError> {
        if let Some(cfg) = self
            .config_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(remote_id)
            .cloned()
        {
            return Ok(cfg);
        }
        let cfg = self.remote_project(conn, remote_id)?.load_project()?;
        self.config_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(remote_id.to_string(), cfg.clone());
        Ok(cfg)
    }

    fn cached_prefixes(
        index: Option<&SqliteIndex>,
        full_id: &str,
    ) -> Option<(String, Vec<String>)> {
        let toml_src = index?.cached_project_config(full_id).ok().flatten()?;
        parse_project_config(&toml_src, Path::new("project.toml"))
            .ok()
            .map(|c| (c.prefix, c.prefix_aliases))
    }
}

impl ForeignProjectReader for SourceForeignReader {
    fn display_key<'a>(&self, id: &str, key: &'a TaskKey) -> std::borrow::Cow<'a, TaskKey> {
        self.names.client_key_in(id, key)
    }

    fn key_for_command(&self, id: &str, key: &TaskKey) -> String {
        if self.names.prefix_for(id).is_some() {
            cadet_app::shell_quote_arg(&format!("{id}/{}", self.display_key(id, key)))
        } else {
            key.to_string()
        }
    }

    fn server_key(
        &self,
        project_id: &str,
        key: &TaskKey,
        tasks: &[Task],
    ) -> Result<TaskKey, AppError> {
        if self.names.prefix_for(project_id).is_none() {
            return Ok(key.clone());
        }
        let remote_id = project_id
            .strip_prefix(&format!("{}/", self.source_name))
            .ok_or_else(|| AppError::Dependency(format!("unknown project `{project_id}`")))?;
        let prefix = self
            .config_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(remote_id)
            .map(|config| config.prefix.clone())
            .ok_or_else(|| AppError::NoCachedProject(project_id.to_string()))?;
        let candidates = tasks
            .iter()
            .filter(|task| task.key.number == key.number)
            .map(|task| task.key.clone());
        self.names
            .server_key_in(project_id, key, &ServerKeys::new(prefix, candidates))
    }

    fn source_name(&self) -> Option<&str> {
        Some(&self.source_name)
    }

    fn is_allowed_in_source(&self, project_id: &str) -> bool {
        project_id
            .strip_prefix(&format!("{}/", self.source_name))
            .is_some_and(|remote_id| self.allowed(remote_id))
    }

    fn has_unshown_projects(&self) -> bool {
        let Some(filter) = &self.filter else {
            return false;
        };
        if filter.projects.is_none() && filter.exclude.is_empty() {
            return false;
        }
        let Some(conn) = &self.connection else {
            return false;
        };
        self.project_ids_cached(conn)
            .is_ok_and(|ids| ids.iter().any(|id| !self.allowed(id)))
    }

    fn lookup_transfer(
        &self,
        project_id: &str,
        key: &TaskKey,
    ) -> Result<Option<RemoteTransferLookup>, AppError> {
        let Some(conn) = &self.connection else {
            return Ok(None);
        };
        let Some(remote_id) = project_id.strip_prefix(&format!("{}/", self.source_name)) else {
            return Ok(None);
        };
        if !self.allowed(remote_id) {
            return Ok(None);
        }
        Ok(self
            .remote_project(conn, remote_id)?
            .lookup_remote_transfer(key)?)
    }

    fn cached_source_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
        let index = if self.index_path.exists() {
            Some(SqliteIndex::open(&self.index_path)?)
        } else {
            None
        };
        let mut ids: BTreeSet<String> = BTreeSet::new();
        if let Some(idx) = &index {
            for id in idx.source_project_ids(&self.source_name)? {
                let remote_id = id
                    .strip_prefix(&format!("{}/", self.source_name))
                    .unwrap_or(&id);
                if self.allowed(remote_id) {
                    ids.insert(id);
                }
            }
        }
        if let Some(filter) = &self.filter
            && let Some(patterns) = &filter.projects
        {
            for pattern in patterns {
                if !pattern.is_wildcard() && filter.matches(pattern.as_str()) {
                    ids.insert(format!("{}/{}", self.source_name, pattern.as_str()));
                }
            }
        }
        Ok(ids
            .into_iter()
            .map(|id| {
                let (prefix, prefix_aliases) = Self::cached_prefixes(index.as_ref(), &id)
                    .map(|(p, a)| (Some(p), a))
                    .unwrap_or((None, Vec::new()));
                ForeignProjectInfo {
                    prefix,
                    prefix_aliases,
                    id,
                    is_local: false,
                    is_served: true,
                }
            })
            .collect())
    }

    fn other_project_ids(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
        let Some(conn) = &self.connection else {
            return self.cached_source_projects();
        };
        let remote_ids = self.project_ids_cached(conn)?;
        Ok(remote_ids
            .into_iter()
            .filter(|remote_id| self.allowed(remote_id))
            .map(|remote_id| ForeignProjectInfo {
                id: format!("{}/{remote_id}", self.source_name),
                prefix: None,
                prefix_aliases: Vec::new(),
                is_local: false,
                is_served: true,
            })
            .collect())
    }

    fn other_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
        let Some(conn) = &self.connection else {
            return self.cached_source_projects();
        };
        let index = if self.index_path.exists() {
            Some(SqliteIndex::open(&self.index_path)?)
        } else {
            None
        };
        let remote_ids = self.project_ids_cached(conn)?;
        let mut out = Vec::new();
        for remote_id in remote_ids {
            if !self.allowed(&remote_id) {
                continue;
            }
            let full_id = format!("{}/{remote_id}", self.source_name);
            let (prefix, prefix_aliases) = match Self::cached_prefixes(index.as_ref(), &full_id) {
                Some((p, a)) => (Some(p), a),
                None => self
                    .load_config_cached(conn, &remote_id)
                    .ok()
                    .map(|c| (Some(c.prefix), c.prefix_aliases))
                    .unwrap_or((None, Vec::new())),
            };
            out.push(ForeignProjectInfo {
                id: full_id,
                prefix,
                prefix_aliases,
                is_local: false,
                is_served: true,
            });
        }
        Ok(out)
    }

    fn read_project_fresh(&self, project_id: &str) -> Result<ForeignProjectSnapshot, AppError> {
        if let Some(cached) = self
            .snapshot_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(project_id)
            .cloned()
        {
            return Ok(cached);
        }
        let conn = self
            .connection
            .as_ref()
            .ok_or_else(|| BackendError::Io(format!("no connection for `{project_id}`")))?;
        let remote_id = project_id
            .strip_prefix(&format!("{}/", self.source_name))
            .ok_or_else(|| {
                BackendError::Io(format!(
                    "project `{project_id}` does not belong to source `{}`",
                    self.source_name
                ))
            })?;
        if !self.allowed(remote_id) {
            return Err(BackendError::Io(format!(
                "project `{project_id}` is not among the projects source `{}` shows",
                self.source_name
            ))
            .into());
        }
        let backend = self.remote_project(conn, remote_id)?;
        let cfg = self.load_config_cached(conn, remote_id)?;
        let ChangeSet::Snapshot {
            snapshot, tasks, ..
        } = backend.scan(None)?
        else {
            return Err(AppError::Dependency(
                "expected a complete project snapshot".into(),
            ));
        };
        let unsafe_uids = snapshot
            .observed
            .iter()
            .filter(|o| o.unsafe_dependency_target)
            .filter_map(|o| o.uid.as_ref().map(|uid| uid.as_str().to_string()))
            .collect();
        let complete = snapshot.complete
            && snapshot.unreadable.is_empty()
            && snapshot.unmaterialised.is_empty();
        let incomplete_paths = snapshot
            .unreadable
            .into_iter()
            .chain(snapshot.unmaterialised)
            .collect();
        let unidentified = snapshot
            .observed
            .into_iter()
            .filter(|o| o.uid.is_none() && !o.unidentified_dependencies.is_empty())
            .map(|o| (o.path, o.unidentified_dependencies))
            .collect();
        let out = ForeignProjectSnapshot {
            prefix: cfg.prefix,
            prefix_aliases: cfg.prefix_aliases,
            complete,
            incomplete_paths,
            states: cfg.workflow.states,
            terminal: cfg.workflow.terminal,
            priorities: cfg.priorities,
            tasks: tasks.into_values().collect(),
            unsafe_uids,
            unidentified,
            unidentified_parents: snapshot.unidentified_parents,
            hidden_sub_task_uids: snapshot.hidden_sub_task_uids,
            sub_tasks_incomplete: snapshot.sub_tasks_incomplete,
            sub_task_projects: snapshot.sub_task_projects,
            transfers: Vec::new(),
        };
        self.snapshot_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(project_id.to_string(), out.clone());
        Ok(out)
    }
}

type CachedSourceConnection = Result<(Arc<dyn SourceConnection>, SourceBinding), String>;
type CachedRemoteBackend = Result<Arc<dyn SourceBackend>, String>;

struct ClientLocalForeignReader {
    local: Arc<dyn ForeignProjectReader>,
    reg: Registry,
    adapters: AdapterRegistry,
    names: ProjectNames,
    index_path: PathBuf,
    allow_network: bool,
    source_connections: Mutex<BTreeMap<String, CachedSourceConnection>>,
    source_project_ids: Mutex<BTreeMap<String, Result<Vec<String>, String>>>,
    remote_backends: Mutex<BTreeMap<String, CachedRemoteBackend>>,
    config_cache: Mutex<BTreeMap<String, ProjectConfig>>,
    snapshot_cache: Mutex<BTreeMap<String, ForeignProjectSnapshot>>,
    warnings: Mutex<Vec<String>>,
}

impl ClientLocalForeignReader {
    fn new(reg: &Registry, adapters: &AdapterRegistry, allow_network: bool) -> Self {
        Self {
            local: reg.local_foreign_reader(None),
            reg: reg.clone(),
            adapters: adapters.clone(),
            names: ProjectNames::all(reg),
            index_path: reg.index_path(),
            allow_network,
            source_connections: Mutex::new(BTreeMap::new()),
            source_project_ids: Mutex::new(BTreeMap::new()),
            remote_backends: Mutex::new(BTreeMap::new()),
            config_cache: Mutex::new(BTreeMap::new()),
            snapshot_cache: Mutex::new(BTreeMap::new()),
            warnings: Mutex::new(Vec::new()),
        }
    }

    fn push_warnings(&self, incoming: impl IntoIterator<Item = String>) {
        let mut guard = self.warnings.lock().unwrap_or_else(|e| e.into_inner());
        for warning in incoming {
            if !guard.contains(&warning) {
                guard.push(warning);
            }
        }
    }

    fn require_network(&self, label: &str) -> Result<(), AppError> {
        if self.allow_network {
            Ok(())
        } else {
            Err(BackendError::Unavailable(format!("only cached tasks are open for {label}")).into())
        }
    }

    fn cached_prefixes(
        index: Option<&SqliteIndex>,
        full_id: &str,
    ) -> Result<Option<(String, Vec<String>)>, AppError> {
        let Some(index) = index else {
            return Ok(None);
        };
        let Some(toml_src) = index.cached_project_config(full_id)? else {
            return Ok(None);
        };
        let cfg = parse_project_config(&toml_src, Path::new("project.toml"))
            .map_err(|err| BackendError::Io(format!("cached config for `{full_id}`: {err}")))?;
        Ok(Some((cfg.prefix, cfg.prefix_aliases)))
    }

    fn source_connection(
        &self,
        source_name: &str,
    ) -> Result<(Arc<dyn SourceConnection>, SourceBinding), AppError> {
        self.require_network(&format!("source `{source_name}`"))?;
        if let Some(cached) = self
            .source_connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(source_name)
            .cloned()
        {
            return cached.map_err(|msg| BackendError::Unavailable(msg).into());
        }
        let res = (|| -> Result<(Arc<dyn SourceConnection>, SourceBinding), String> {
            let config = self.reg.source(source_name)?;
            let adapter = self
                .adapters
                .resolve_configured(source_name, config)
                .map_err(|err| err.to_string())?;
            let descriptor = adapter.descriptor();
            let (_, expected_cached) = saved_listing_state(&self.reg, source_name, config);
            let token = credentials::resolve_source_token_for_binding(
                &self.reg.root,
                source_name,
                &config.kind,
                config.endpoint(),
                config.account.as_deref().or(expected_cached.as_deref()),
                config.token_env.as_deref(),
            )
            .map_err(|err| err.to_string())?;
            let bound_account = token.bound_account.clone();
            let conn = connect_with_adapters(
                &self.reg,
                source_name,
                config,
                token,
                &self.adapters,
                &|note| self.push_warnings([note.to_string()]),
            )
            .map_err(|err| err.to_string())?;
            let live_account = conn.account_id().map_err(|err| err.to_string())?;
            let effective_expected = expected_cached.or(bound_account);
            let account = resolve_account_binding(
                source_name,
                &descriptor,
                config,
                effective_expected.as_deref(),
                live_account.as_deref(),
            )
            .map_err(|err| err.to_string())?;
            let binding = SourceBinding {
                source: source_name.to_string(),
                provider: config.kind.clone(),
                endpoint: conn.endpoint().to_string(),
                account,
            };
            Ok((conn, binding))
        })();
        self.source_connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(source_name.to_string(), res.clone());
        res.map_err(|msg| BackendError::Unavailable(msg).into())
    }

    fn source_project_ids_cached(&self, source_name: &str) -> Result<Vec<String>, AppError> {
        self.require_network(&format!("source `{source_name}`"))?;
        if let Some(cached) = self
            .source_project_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(source_name)
            .cloned()
        {
            return cached.map_err(|msg| BackendError::Unavailable(msg).into());
        }
        let res = (|| -> Result<Vec<String>, AppError> {
            let config = self.reg.source(source_name).map_err(BackendError::Io)?;
            let (conn, binding) = self.source_connection(source_name)?;
            let (_, expected_cached) = saved_listing_state(&self.reg, source_name, config);
            let expected_account = expected_cached
                .as_deref()
                .or_else(|| binding.account.as_id());
            let discovery = ask_discovery(
                source_name,
                config,
                &self.adapters,
                conn.as_ref(),
                None,
                expected_account,
            )
            .map_err(|err| BackendError::Unavailable(err.to_string()))?;
            if discovery.completeness.is_partial() {
                let detail = discovery
                    .completeness
                    .reason()
                    .unwrap_or("partial project listing");
                return Err(BackendError::Unavailable(format!(
                    "source `{source_name}` returned an incomplete project listing ({detail})"
                ))
                .into());
            }
            Ok(discovery
                .projects
                .into_iter()
                .filter(|project| project.access.is_listed())
                .map(|project| project.id)
                .collect())
        })();
        let stored = res.as_ref().map(Clone::clone).map_err(ToString::to_string);
        self.source_project_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(source_name.to_string(), stored);
        res
    }

    fn standalone_remote(&self, project_id: &str) -> Result<Arc<dyn SourceBackend>, AppError> {
        self.require_network(&format!("remote project `{project_id}`"))?;
        if let Some(cached) = self
            .remote_backends
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(project_id)
            .cloned()
        {
            return cached.map_err(|msg| BackendError::Unavailable(msg).into());
        }
        let res = (|| -> Result<Arc<dyn SourceBackend>, String> {
            let project = self
                .reg
                .find(project_id)
                .filter(|p| p.backend == BackendKind::Remote)
                .ok_or_else(|| format!("remote project `{project_id}` is not registered"))?;
            open_remote_with_adapters(&self.reg, project, &self.adapters)
                .map(|opened| {
                    self.push_warnings(opened.warnings);
                    Arc::from(opened.backend)
                })
                .map_err(|err| err.to_string())
        })();
        self.remote_backends
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(project_id.to_string(), res.clone());
        res.map_err(|msg| BackendError::Unavailable(msg).into())
    }

    fn remote_backend_for(
        &self,
        project_id: &str,
    ) -> Result<(Arc<dyn SourceBackend>, Option<String>), AppError> {
        if self
            .reg
            .find(project_id)
            .is_some_and(|p| p.backend == BackendKind::Remote)
        {
            return Ok((self.standalone_remote(project_id)?, None));
        }
        let Some((src, remote_id)) = self.reg.split_source_id(project_id) else {
            return Err(BackendError::Io(format!(
                "project `{project_id}` is not a configured remote project"
            ))
            .into());
        };
        let config = self.reg.source(src).map_err(BackendError::Io)?;
        if !config.offers(remote_id) {
            return Err(BackendError::Io(format!(
                "project `{project_id}` is not among the projects source `{src}` shows"
            ))
            .into());
        }
        let (conn, binding) = self.source_connection(src)?;
        let display_key = if self.names.prefix_for(project_id).is_some() {
            let names = self.names.clone();
            let id_owned = project_id.to_string();
            Some(Arc::new(move |key: &TaskKey| {
                format!("{id_owned}/{}", names.client_key_in(&id_owned, key))
            })
                as Arc<dyn Fn(&TaskKey) -> String + Send + Sync>)
        } else {
            None
        };
        let backend = conn
            .open_project(
                remote_id,
                OpenProjectOptions {
                    display_key,
                    queued_errors: false,
                    command: None,
                    index_path: Some(self.index_path.clone()),
                    source_binding_key: Some(binding.key()),
                },
            )
            .map_err(|err| BackendError::Unavailable(err.to_string()))?;
        Ok((Arc::from(backend), Some(src.to_string())))
    }

    fn load_remote_config_cached(
        &self,
        project_id: &str,
        backend: &dyn SourceBackend,
        source_name: Option<&str>,
    ) -> Result<ProjectConfig, AppError> {
        if let Some(cfg) = self
            .config_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(project_id)
            .cloned()
        {
            return Ok(cfg);
        }
        let cfg = backend.load_project().map_err(|err| match source_name {
            Some(src) => {
                BackendError::Unavailable(SourceError::from_backend(src, &err).to_string())
            }
            None => err,
        })?;
        self.config_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(project_id.to_string(), cfg.clone());
        Ok(cfg)
    }
}

impl ForeignProjectReader for ClientLocalForeignReader {
    fn display_key<'a>(&self, id: &str, key: &'a TaskKey) -> std::borrow::Cow<'a, TaskKey> {
        self.names.client_key_in(id, key)
    }

    fn key_for_command(&self, id: &str, key: &TaskKey) -> String {
        if self.names.prefix_for(id).is_some() {
            cadet_app::shell_quote_arg(&format!("{id}/{}", self.display_key(id, key)))
        } else {
            key.to_string()
        }
    }

    fn server_key(
        &self,
        project_id: &str,
        key: &TaskKey,
        tasks: &[Task],
    ) -> Result<TaskKey, AppError> {
        if self.names.prefix_for(project_id).is_none() {
            return Ok(key.clone());
        }
        let prefix = self
            .config_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(project_id)
            .map(|config| config.prefix.clone())
            .ok_or_else(|| AppError::NoCachedProject(project_id.to_string()))?;
        let candidates = tasks
            .iter()
            .filter(|task| task.key.number == key.number)
            .map(|task| task.key.clone());
        self.names
            .server_key_in(project_id, key, &ServerKeys::new(prefix, candidates))
    }

    fn other_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
        self.local.other_projects()
    }

    fn cached_local_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
        self.local.cached_local_projects()
    }

    fn other_project_ids(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
        self.local.other_project_ids()
    }

    fn is_project_served(&self, project_id: &str) -> bool {
        self.local.is_project_served(project_id)
    }

    fn is_remote_project(&self, project_id: &str) -> bool {
        self.local.is_remote_project(project_id)
    }

    fn unserved_local_project_ids(&self, served: &BTreeSet<String>) -> Vec<String> {
        self.local.unserved_local_project_ids(served)
    }

    fn is_project_config_readable(&self, project_id: &str) -> bool {
        self.local.is_project_config_readable(project_id)
    }

    fn lock_parent_links(&self) -> Result<Option<std::fs::File>, AppError> {
        self.local.lock_parent_links()
    }

    fn supports_remote_dependencies(&self) -> bool {
        true
    }

    fn remote_authority_for_project(&self, project_id: &str) -> Option<DependencyAuthority> {
        if let Some(p) = self.reg.find(project_id) {
            return (p.backend == BackendKind::Remote)
                .then(|| DependencyAuthority::RemoteProject(project_id.to_string()));
        }
        self.reg
            .split_source_id(project_id)
            .map(|(src, _)| DependencyAuthority::Source(src.to_string()))
    }

    fn is_allowed_in_authority(&self, authority: &DependencyAuthority, project_id: &str) -> bool {
        match authority {
            DependencyAuthority::Local => true,
            DependencyAuthority::Source(src) => {
                self.reg
                    .split_source_id(project_id)
                    .is_some_and(|(s, remote_id)| {
                        s == src
                            && self
                                .reg
                                .source(src)
                                .is_ok_and(|config| config.offers(remote_id))
                    })
            }
            DependencyAuthority::RemoteProject(project) => {
                project_id == project
                    && self
                        .reg
                        .find(project)
                        .is_some_and(|p| p.backend == BackendKind::Remote)
            }
        }
    }

    fn remote_authority_projects(
        &self,
        authority: &DependencyAuthority,
    ) -> Result<Vec<ForeignProjectInfo>, AppError> {
        match authority {
            DependencyAuthority::Local => self.local.other_project_ids(),
            DependencyAuthority::Source(src) => {
                let config = self.reg.source(src).map_err(BackendError::Io)?;
                let remote_ids = self.source_project_ids_cached(src)?;
                Ok(remote_ids
                    .into_iter()
                    .filter(|remote_id| {
                        let full_id = format!("{src}/{remote_id}");
                        config.offers(remote_id) && self.reg.find(&full_id).is_none()
                    })
                    .map(|remote_id| ForeignProjectInfo {
                        id: format!("{src}/{remote_id}"),
                        prefix: None,
                        prefix_aliases: Vec::new(),
                        is_local: false,
                        is_served: true,
                    })
                    .collect())
            }
            DependencyAuthority::RemoteProject(project_id) => {
                let Some(project) = self
                    .reg
                    .find(project_id)
                    .filter(|p| p.backend == BackendKind::Remote)
                else {
                    return Err(BackendError::Io(format!(
                        "remote project `{project_id}` is not registered"
                    ))
                    .into());
                };
                self.standalone_remote(&project.id)?;
                Ok(vec![ForeignProjectInfo {
                    id: project.id.clone(),
                    prefix: None,
                    prefix_aliases: Vec::new(),
                    is_local: false,
                    is_served: true,
                }])
            }
        }
    }

    fn find_remote_project(
        &self,
        project_id: &str,
    ) -> Result<Option<ForeignProjectInfo>, AppError> {
        if let Some(project) = self.reg.find(project_id) {
            if project.backend == BackendKind::Remote {
                return Ok(Some(ForeignProjectInfo {
                    id: project.id.clone(),
                    prefix: None,
                    prefix_aliases: Vec::new(),
                    is_local: false,
                    is_served: true,
                }));
            }
            return Ok(None);
        }
        let Some((src, remote_id)) = self.reg.split_source_id(project_id) else {
            return Ok(None);
        };
        self.reg
            .source_project(src, remote_id)
            .map_err(AppError::Dependency)?;
        let remote_ids = self.source_project_ids_cached(src)?;
        if remote_ids.iter().any(|id| id == remote_id) {
            Ok(Some(ForeignProjectInfo {
                id: project_id.to_string(),
                prefix: None,
                prefix_aliases: Vec::new(),
                is_local: false,
                is_served: true,
            }))
        } else {
            Err(AppError::Dependency(format!(
                "project `{project_id}` is not among the projects source `{src}` shows"
            )))
        }
    }

    fn remote_projects_matching_prefix(
        &self,
        prefix: &str,
        live_discovery: bool,
    ) -> Result<(Vec<ForeignProjectInfo>, Vec<String>), AppError> {
        let index = if self.index_path.exists() {
            Some(SqliteIndex::open(&self.index_path)?)
        } else {
            None
        };
        let mut matches: BTreeMap<String, ForeignProjectInfo> = BTreeMap::new();
        let mut unreadable: BTreeSet<String> = BTreeSet::new();

        for project in self
            .reg
            .projects
            .iter()
            .filter(|p| p.source.is_none() && p.backend == BackendKind::Remote)
        {
            if let Some((cached, aliases)) = Self::cached_prefixes(index.as_ref(), &project.id)?
                && (cached.eq_ignore_ascii_case(prefix)
                    || aliases.iter().any(|a| a.eq_ignore_ascii_case(prefix)))
            {
                matches.insert(
                    project.id.clone(),
                    ForeignProjectInfo {
                        id: project.id.clone(),
                        prefix: Some(cached),
                        prefix_aliases: aliases,
                        is_local: false,
                        is_served: true,
                    },
                );
            }
        }

        for source in &self.reg.sources {
            let Ok(config) = &source.config else {
                unreadable.insert(format!("source `{}`", source.name));
                continue;
            };
            if self
                .adapters
                .resolve_configured(&source.name, config)
                .is_err()
            {
                unreadable.insert(format!("source `{}`", source.name));
                continue;
            }
            for (remote_id, rename) in &config.renames {
                if !config.offers(remote_id) {
                    continue;
                }
                let Some(renamed_prefix) = rename.prefix.as_deref() else {
                    continue;
                };
                if !renamed_prefix.eq_ignore_ascii_case(prefix) {
                    continue;
                }
                let full_id = format!("{}/{remote_id}", source.name);
                if self.reg.find(&full_id).is_some() {
                    continue;
                }
                matches.insert(
                    full_id.clone(),
                    ForeignProjectInfo {
                        id: full_id,
                        prefix: Some(renamed_prefix.to_string()),
                        prefix_aliases: Vec::new(),
                        is_local: false,
                        is_served: true,
                    },
                );
            }
            let saved = match index.as_ref() {
                Some(idx) => idx.listing_for_binding(
                    &source.name,
                    &config.kind,
                    config.endpoint(),
                    config.account.as_deref(),
                )?,
                None => None,
            };
            if let Some(saved) = saved {
                for entry in saved
                    .projects
                    .iter()
                    .filter(|p| p.listed && config.offers(&p.id))
                {
                    let full_id = format!("{}/{}", source.name, entry.id);
                    if self.reg.find(&full_id).is_some()
                        || self.names.prefix_for(&full_id).is_some()
                    {
                        continue;
                    }
                    if let Some((cached, aliases)) =
                        Self::cached_prefixes(index.as_ref(), &full_id)?
                        && (cached.eq_ignore_ascii_case(prefix)
                            || aliases.iter().any(|a| a.eq_ignore_ascii_case(prefix)))
                    {
                        matches.insert(
                            full_id.clone(),
                            ForeignProjectInfo {
                                id: full_id,
                                prefix: Some(cached),
                                prefix_aliases: aliases,
                                is_local: false,
                                is_served: true,
                            },
                        );
                    }
                }
            }
        }

        if live_discovery && self.allow_network && matches.is_empty() {
            for project in self
                .reg
                .projects
                .iter()
                .filter(|p| p.source.is_none() && p.backend == BackendKind::Remote)
            {
                if Self::cached_prefixes(index.as_ref(), &project.id)?.is_some() {
                    continue;
                }
                match self.standalone_remote(&project.id).and_then(|backend| {
                    self.load_remote_config_cached(&project.id, backend.as_ref(), None)
                }) {
                    Ok(cfg) if cfg.has_prefix_ignore_case(prefix) => {
                        matches.insert(
                            project.id.clone(),
                            ForeignProjectInfo {
                                id: project.id.clone(),
                                prefix: Some(cfg.prefix),
                                prefix_aliases: cfg.prefix_aliases,
                                is_local: false,
                                is_served: true,
                            },
                        );
                    }
                    Ok(_) => {}
                    Err(_) => {
                        unreadable.insert(project.id.clone());
                    }
                }
            }
            for source in &self.reg.sources {
                let Ok(config) = &source.config else {
                    continue;
                };
                let remote_ids = match self.source_project_ids_cached(&source.name) {
                    Ok(ids) => ids,
                    Err(_) => {
                        unreadable.insert(format!("source `{}`", source.name));
                        continue;
                    }
                };
                for remote_id in remote_ids {
                    if !config.offers(&remote_id) {
                        continue;
                    }
                    let full_id = format!("{}/{remote_id}", source.name);
                    if self.reg.find(&full_id).is_some()
                        || self.names.prefix_for(&full_id).is_some()
                    {
                        continue;
                    }
                    match self
                        .remote_backend_for(&full_id)
                        .and_then(|(backend, src)| {
                            self.load_remote_config_cached(
                                &full_id,
                                backend.as_ref(),
                                src.as_deref(),
                            )
                        }) {
                        Ok(cfg) if cfg.has_prefix_ignore_case(prefix) => {
                            matches.insert(
                                full_id.clone(),
                                ForeignProjectInfo {
                                    id: full_id,
                                    prefix: Some(cfg.prefix),
                                    prefix_aliases: cfg.prefix_aliases,
                                    is_local: false,
                                    is_served: true,
                                },
                            );
                        }
                        Ok(_) => {}
                        Err(_) => {
                            unreadable.insert(full_id);
                        }
                    }
                }
            }
        }

        Ok((
            matches.into_values().collect(),
            unreadable.into_iter().collect(),
        ))
    }

    fn read_project_fresh(&self, project_id: &str) -> Result<ForeignProjectSnapshot, AppError> {
        if self
            .reg
            .find(project_id)
            .is_some_and(|p| p.backend != BackendKind::Remote)
        {
            return self.local.read_project_fresh(project_id);
        }
        if let Some(cached) = self
            .snapshot_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(project_id)
            .cloned()
        {
            return Ok(cached);
        }
        let (backend, source_name) = self.remote_backend_for(project_id)?;
        let cfg =
            self.load_remote_config_cached(project_id, backend.as_ref(), source_name.as_deref())?;
        let ChangeSet::Snapshot {
            snapshot, tasks, ..
        } = backend
            .scan(None)
            .map_err(|err| match source_name.as_deref() {
                Some(src) => {
                    BackendError::Unavailable(SourceError::from_backend(src, &err).to_string())
                }
                None => err,
            })?
        else {
            return Err(AppError::Dependency(
                "expected a complete project snapshot".into(),
            ));
        };
        let unsafe_uids = snapshot
            .observed
            .iter()
            .filter(|o| o.unsafe_dependency_target)
            .filter_map(|o| o.uid.as_ref().map(|uid| uid.as_str().to_string()))
            .collect();
        let complete = snapshot.complete
            && snapshot.unreadable.is_empty()
            && snapshot.unmaterialised.is_empty();
        let incomplete_paths = snapshot
            .unreadable
            .into_iter()
            .chain(snapshot.unmaterialised)
            .collect();
        let unidentified = snapshot
            .observed
            .into_iter()
            .filter(|o| o.uid.is_none() && !o.unidentified_dependencies.is_empty())
            .map(|o| (o.path, o.unidentified_dependencies))
            .collect();
        let out = ForeignProjectSnapshot {
            prefix: cfg.prefix,
            prefix_aliases: cfg.prefix_aliases,
            complete,
            incomplete_paths,
            states: cfg.workflow.states,
            terminal: cfg.workflow.terminal,
            priorities: cfg.priorities,
            tasks: tasks.into_values().collect(),
            unsafe_uids,
            unidentified,
            unidentified_parents: snapshot.unidentified_parents,
            hidden_sub_task_uids: snapshot.hidden_sub_task_uids,
            sub_tasks_incomplete: snapshot.sub_tasks_incomplete,
            sub_task_projects: snapshot.sub_task_projects,
            transfers: Vec::new(),
        };
        self.snapshot_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(project_id.to_string(), out.clone());
        Ok(out)
    }

    fn lookup_transfer(
        &self,
        project_id: &str,
        key: &TaskKey,
    ) -> Result<Option<RemoteTransferLookup>, AppError> {
        if !self.allow_network
            || self
                .reg
                .find(project_id)
                .is_some_and(|p| p.backend != BackendKind::Remote)
        {
            return Ok(None);
        }
        let (backend, source_name) = self.remote_backend_for(project_id)?;
        Ok(backend
            .lookup_remote_transfer(key)
            .map_err(|err| match source_name.as_deref() {
                Some(src) => {
                    BackendError::Unavailable(SourceError::from_backend(src, &err).to_string())
                }
                None => err,
            })?)
    }

    fn drain_warnings(&self) -> Vec<String> {
        let mut guard = self.warnings.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone, Default)]
    struct DefaultSourceBackendStub;

    impl Backend for DefaultSourceBackendStub {
        fn load_project(&self) -> Result<ProjectConfig, BackendError> {
            unimplemented!()
        }

        fn save_project(&self, _cfg: ProjectConfig) -> Result<(), BackendError> {
            unimplemented!()
        }

        fn get(&self, _uid: TaskUid) -> Result<Option<Task>, BackendError> {
            unimplemented!()
        }

        fn put(
            &self,
            _task: Task,
            _expected: Option<cadet_core::Revision>,
            _options: cadet_core::PutOptions,
        ) -> Result<cadet_core::Revision, BackendError> {
            unimplemented!()
        }

        fn delete(
            &self,
            _uid: TaskUid,
            _expected: Option<cadet_core::Revision>,
        ) -> Result<(), BackendError> {
            unimplemented!()
        }

        fn adopt(
            &self,
            _path: String,
            _uid: TaskUid,
            _key: TaskKey,
            _now: jiff::Timestamp,
            _possible_duplicate_of: Option<TaskUid>,
        ) -> Result<Task, BackendError> {
            unimplemented!()
        }

        fn scan(&self, _since: Option<cadet_core::Cursor>) -> Result<ChangeSet, BackendError> {
            unimplemented!()
        }
    }

    impl SourceBackend for DefaultSourceBackendStub {
        fn source_capabilities(&self) -> SourceCapabilities {
            SourceCapabilities::full()
        }

        fn with_command(self: Box<Self>, _command: TaskUid) -> Box<dyn SourceBackend> {
            self
        }

        fn with_queued_errors(self: Box<Self>) -> Box<dyn SourceBackend> {
            self
        }

        fn with_cached_read_timeout(self: Box<Self>) -> Box<dyn SourceBackend> {
            self
        }

        fn into_backend(self: Box<Self>) -> Box<dyn Backend> {
            self
        }
    }

    #[derive(Clone, Default)]
    struct UndoCapableStub {
        cached_calls: Arc<AtomicUsize>,
        preview_calls: Arc<AtomicUsize>,
        execute_calls: Arc<AtomicUsize>,
    }

    fn sample_preview() -> RemoteUndoPreview {
        RemoteUndoPreview {
            actor_id: "alice".into(),
            command_id: TaskUid::generate(),
            op_id: "0123456789abcdef".into(),
            preview_token: "fedcba9876543210".into(),
            at: jiff::Timestamp::UNIX_EPOCH,
            changes: vec!["add WRK-1".into()],
            keys: vec![TaskKey::new("WRK", 1)],
            tasks: Vec::new(),
        }
    }

    impl Backend for UndoCapableStub {
        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities::full()
        }

        fn load_project(&self) -> Result<ProjectConfig, BackendError> {
            unimplemented!()
        }

        fn save_project(&self, _cfg: ProjectConfig) -> Result<(), BackendError> {
            unimplemented!()
        }

        fn get(&self, _uid: TaskUid) -> Result<Option<Task>, BackendError> {
            unimplemented!()
        }

        fn put(
            &self,
            _task: Task,
            _expected: Option<cadet_core::Revision>,
            _options: cadet_core::PutOptions,
        ) -> Result<cadet_core::Revision, BackendError> {
            unimplemented!()
        }

        fn delete(
            &self,
            _uid: TaskUid,
            _expected: Option<cadet_core::Revision>,
        ) -> Result<(), BackendError> {
            unimplemented!()
        }

        fn adopt(
            &self,
            _path: String,
            _uid: TaskUid,
            _key: TaskKey,
            _now: jiff::Timestamp,
            _possible_duplicate_of: Option<TaskUid>,
        ) -> Result<Task, BackendError> {
            unimplemented!()
        }

        fn scan(&self, _since: Option<cadet_core::Cursor>) -> Result<ChangeSet, BackendError> {
            unimplemented!()
        }
    }

    impl SourceBackend for UndoCapableStub {
        fn source_capabilities(&self) -> SourceCapabilities {
            SourceCapabilities::full()
        }

        fn cached_supports_remote_undo(&self) -> Option<bool> {
            self.cached_calls.fetch_add(1, Ordering::SeqCst);
            Some(true)
        }

        fn preview_remote_undo(&self) -> Result<RemoteUndoPreview, BackendError> {
            self.preview_calls.fetch_add(1, Ordering::SeqCst);
            Ok(sample_preview())
        }

        fn execute_remote_undo(
            &self,
            preview: &RemoteUndoPreview,
        ) -> Result<RemoteUndoOutcome, BackendError> {
            self.execute_calls.fetch_add(1, Ordering::SeqCst);
            Ok(RemoteUndoOutcome {
                actor_id: preview.actor_id.clone(),
                command_id: preview.command_id.clone(),
                op_id: preview.op_id.clone(),
                undo_commit_id: "1111111111111111".into(),
                preview_token: preview.preview_token.clone(),
                at: preview.at,
                changes: preview.changes.clone(),
                keys: preview.keys.clone(),
                tasks: preview.tasks.clone(),
                confirmed_after_lost_reply: false,
            })
        }

        fn with_command(self: Box<Self>, _command: TaskUid) -> Box<dyn SourceBackend> {
            self
        }

        fn with_queued_errors(self: Box<Self>) -> Box<dyn SourceBackend> {
            self
        }

        fn with_cached_read_timeout(self: Box<Self>) -> Box<dyn SourceBackend> {
            self
        }

        fn clone_backend(&self) -> Option<Box<dyn SourceBackend>> {
            Some(Box::new(self.clone()))
        }

        fn into_backend(self: Box<Self>) -> Box<dyn Backend> {
            self
        }
    }

    #[test]
    fn default_source_backend_refuses_remote_undo_and_reports_no_identity() {
        let backend = DefaultSourceBackendStub;
        let preview = sample_preview();
        assert_eq!(backend.remote_identity().unwrap(), None);
        assert_eq!(backend.cached_supports_remote_undo(), Some(false));
        assert!(matches!(
            backend.preview_remote_undo(),
            Err(BackendError::Unsupported { ref capability }) if capability == "remote undo"
        ));
        assert!(matches!(
            backend.execute_remote_undo(&preview),
            Err(BackendError::Unsupported { ref capability }) if capability == "remote undo"
        ));
    }

    #[test]
    fn scoped_capabilities_backend_refuses_restricted_remote_undo_without_forwarding_and_allows_full()
     {
        let preview = sample_preview();
        let restricted_cases = [
            SourceCapabilities::read_only(),
            SourceCapabilities {
                change_state: true,
                ..SourceCapabilities::read_only()
            },
            SourceCapabilities {
                create: false,
                ..SourceCapabilities::full()
            },
            SourceCapabilities {
                edit: false,
                ..SourceCapabilities::full()
            },
            SourceCapabilities {
                delete: false,
                ..SourceCapabilities::full()
            },
            SourceCapabilities {
                change_state: false,
                ..SourceCapabilities::full()
            },
            SourceCapabilities {
                change_parent: false,
                ..SourceCapabilities::full()
            },
            SourceCapabilities {
                change_dependencies: false,
                ..SourceCapabilities::full()
            },
            SourceCapabilities {
                claim: false,
                ..SourceCapabilities::full()
            },
        ];

        for caps in restricted_cases {
            let inner = UndoCapableStub::default();
            let scoped = ScopedCapabilitiesBackend {
                inner: Box::new(inner.clone()),
                capabilities: caps,
            };
            assert_eq!(
                scoped.cached_supports_remote_undo(),
                Some(false),
                "{caps:?}"
            );
            let meta = RemoteMetadata::new(scoped.clone_backend().unwrap());
            assert_eq!(meta.cached_supports_remote_undo(), Some(false), "{caps:?}");
            assert!(
                matches!(
                    scoped.preview_remote_undo(),
                    Err(BackendError::Unsupported { ref capability }) if capability == "remote undo"
                ),
                "{caps:?}"
            );
            assert!(
                matches!(
                    scoped.execute_remote_undo(&preview),
                    Err(BackendError::Unsupported { ref capability }) if capability == "remote undo"
                ),
                "{caps:?}"
            );
            assert_eq!(inner.cached_calls.load(Ordering::SeqCst), 0, "{caps:?}");
            assert_eq!(inner.preview_calls.load(Ordering::SeqCst), 0, "{caps:?}");
            assert_eq!(inner.execute_calls.load(Ordering::SeqCst), 0, "{caps:?}");
        }

        let inner = UndoCapableStub::default();
        let scoped = ScopedCapabilitiesBackend {
            inner: Box::new(inner.clone()),
            capabilities: SourceCapabilities::full(),
        };
        assert_eq!(scoped.cached_supports_remote_undo(), Some(true));
        let meta = RemoteMetadata::new(scoped.clone_backend().unwrap());
        assert_eq!(meta.cached_supports_remote_undo(), Some(true));
        let returned_preview = scoped.preview_remote_undo().unwrap();
        let outcome = scoped.execute_remote_undo(&returned_preview).unwrap();
        assert_eq!(outcome.op_id, returned_preview.op_id);
        assert_eq!(inner.cached_calls.load(Ordering::SeqCst), 2);
        assert_eq!(inner.preview_calls.load(Ordering::SeqCst), 1);
        assert_eq!(inner.execute_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn check_project_access_distinguishes_lost_access_and_deleted_without_network() {
        let dir = tempfile::tempdir().unwrap();
        let mut reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
        let url = "http://127.0.0.1:1";
        reg.put_source("team", &cadet_registry::CadetSource::cadet(url), true)
            .unwrap();
        let local_project = Project {
            id: "own".into(),
            path: Some(dir.path().join("own")),
            place: None,
            backend: BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: Vec::new(),
        };
        reg.upsert_project(local_project.clone());
        reg.save().unwrap();
        let remote_project = reg.source_project("team", "work").unwrap();

        assert!(check_project_access(&reg, &local_project).is_ok());
        assert!(check_project_access(&reg, &remote_project).is_ok());

        let record_status = |status: SavedProjectStatus, caps: SourceCapabilities| {
            let index = SqliteIndex::open(&reg.index_path()).unwrap();
            index
                .record_discovery(cadet_store_sqlite::DiscoveryRecord {
                    source: "team",
                    provider: cadet_registry::CADET_SOURCE,
                    url,
                    account_id: None,
                    server_version: None,
                    capabilities: SourceCapabilities::full(),
                    completeness: cadet_store_sqlite::SavedListingCompleteness::Complete,
                    checkpoint: None,
                    projects: &[cadet_store_sqlite::DiscoveredProjectRecord {
                        id: "work".into(),
                        storage: Some("markdown".into()),
                        status,
                        provider_id: Some("work".into()),
                        display_name: None,
                        capabilities: caps,
                    }],
                    now_ms: 1_000,
                })
                .unwrap();
        };

        record_status(SavedProjectStatus::LostAccess, SourceCapabilities::full());
        assert!(matches!(
            check_project_access(&reg, &remote_project),
            Err(SourceError::AccessLost(msg)) if msg.contains("lost access") && !msg.contains("deleted")
        ));
        assert!(check_project_access(&reg, &local_project).is_ok());

        record_status(SavedProjectStatus::Deleted, SourceCapabilities::full());
        assert!(matches!(
            check_project_access(&reg, &remote_project),
            Err(SourceError::ProjectDeleted(msg)) if msg.contains("deleted") && !msg.contains("lost access")
        ));

        record_status(
            SavedProjectStatus::Listed,
            SourceCapabilities {
                change_state: true,
                ..SourceCapabilities::read_only()
            },
        );
        assert!(check_project_access(&reg, &remote_project).is_ok());

        record_status(SavedProjectStatus::Unlisted, SourceCapabilities::full());
        assert!(check_project_access(&reg, &remote_project).is_ok());
    }
}
