use crate::adapter::{
    AccountBinding, AdapterRegistry, SourceBackend, SourceBinding, resolve_account_binding,
};
use crate::discover::recover_empty_capabilities_for_binding;
use crate::{SourceError, open_remote_with_adapters, project_capabilities_with_adapters};
use cadet_app::AppError;
use cadet_app::outbox::{
    ChangeId, Outbox, OutboxError, OutboxProject, PendingProjectChanges, ProjectedTask, SyncStep,
    TaskChange,
};
use cadet_core::{Backend, BackendError, Capability, ProjectConfig, Task, TaskUid};
use cadet_registry::{BackendKind, CADET_SOURCE, Project, Registry, parse_project_config};
use cadet_store_sqlite::{IndexError, SavedProjectStatus, SqliteIndex};
use jiff::Timestamp;
use std::path::Path;
use std::time::Duration;

const EXPLICIT_PROJECT_PREFIX: char = '@';

pub const WAITING_UNDO_REFUSAL: &str = "Wait for queued changes to finish syncing (or use Take back in Task sync) before undoing on the server.";
pub const PROBLEMS_UNDO_REFUSAL: &str =
    "Resolve or drop pending changes in Task sync before undoing on the server.";

/// The server's configuration and task keys, before display through `ProjectNames`.
pub struct QueuedProject {
    pub config: Option<ProjectConfig>,
    pub tasks: Vec<ProjectedTask>,
    pub synced_ms: Option<i64>,
}

pub fn target(project: &Project) -> Result<OutboxProject, OutboxError> {
    target_for_identity(project, None)
}

pub fn target_for_identity(
    project: &Project,
    identity: Option<&str>,
) -> Result<OutboxProject, OutboxError> {
    if let (BackendKind::Remote, Some(address)) = (project.backend, project.url.as_deref()) {
        match project.source.as_deref() {
            Some(source) => {
                OutboxProject::for_identity(source, address, identity, project.remote_id())
            }
            None => OutboxProject::for_identity(
                &format!("{EXPLICIT_PROJECT_PREFIX}{}", project.id),
                address,
                identity,
                project.remote_id(),
            ),
        }
    } else {
        Err(OutboxError::Change(
            "only remote projects use the task outbox".into(),
        ))
    }
}

pub fn client_project_id(project: &OutboxProject) -> String {
    project
        .source()
        .strip_prefix(EXPLICIT_PROJECT_PREFIX)
        .map_or_else(
            || format!("{}/{}", project.source(), project.project()),
            str::to_owned,
        )
}

fn clear_active_targets(
    home: &Path,
    clear: impl FnOnce(&Outbox) -> Result<(), OutboxError>,
) -> Result<(), OutboxError> {
    let path = home.join("outbox/changes.sqlite3");
    if !path.try_exists()? {
        return Ok(());
    }
    let queue = Outbox::open(home)?;
    clear(&queue)
}

pub fn clear_source_active_targets(home: &Path, source: &str) -> Result<(), OutboxError> {
    clear_active_targets(home, |queue| queue.clear_active_targets_for_source(source))
}

pub fn clear_source_project_active_target(
    home: &Path,
    source: &str,
    remote_project: &str,
) -> Result<(), OutboxError> {
    clear_active_targets(home, |queue| {
        queue.clear_active_target_for_project(source, remote_project)
    })
}

pub fn clear_explicit_project_active_target(
    home: &Path,
    project_id: &str,
) -> Result<(), OutboxError> {
    let source = format!("{EXPLICIT_PROJECT_PREFIX}{project_id}");
    clear_active_targets(home, |queue| queue.clear_active_targets_for_source(&source))
}

pub fn target_for_registry(
    reg: &Registry,
    project: &Project,
    adapters: &AdapterRegistry,
) -> Result<OutboxProject, OutboxError> {
    if project.backend != BackendKind::Remote {
        return Err(OutboxError::Change(
            "only remote projects use the task outbox".into(),
        ));
    }
    let Some(source_name) = project.source.as_deref() else {
        return target(project);
    };
    let config = reg.source(source_name).map_err(OutboxError::Change)?;
    let adapter = adapters
        .resolve_configured(source_name, config)
        .map_err(|err| OutboxError::Change(err.to_string()))?;
    let descriptor = adapter.descriptor();
    let caps = project_capabilities_with_adapters(reg, project, adapters)
        .map_err(|err| OutboxError::Change(err.to_string()))?;
    if !caps.supports(Capability::Outbox) {
        return Err(OutboxError::Change(format!(
            "project `{}` does not support {}",
            project.id,
            Capability::Outbox.label()
        )));
    }
    let cached_account = reg
        .open_index_if_present()
        .map_err(OutboxError::Cache)?
        .and_then(|index| {
            index
                .listing_for_binding(
                    source_name,
                    &config.kind,
                    config.endpoint(),
                    config.account.as_deref(),
                )
                .ok()
                .flatten()
                .and_then(|saved| saved.account_id)
        });
    let account = match (config.account.as_deref(), cached_account.as_deref()) {
        (Some(cfg_acct), Some(saved_acct)) if cfg_acct != saved_acct => {
            return Err(OutboxError::Change(format!(
                "source `{source_name}` has conflicting account bindings (`{cfg_acct}` vs `{saved_acct}`)"
            )));
        }
        (Some(acct), _) | (None, Some(acct)) => AccountBinding::parse_explicit(acct)
            .map_err(|err| OutboxError::Change(err.to_string()))?,
        (None, None) if !descriptor.requires_explicit_account => AccountBinding::LegacyEndpoint,
        (None, None) => {
            return Err(OutboxError::Change(format!(
                "source `{source_name}` has no verified account identity — refresh the source before queueing changes"
            )));
        }
    };
    let binding = SourceBinding {
        source: source_name.to_string(),
        provider: config.kind.clone(),
        endpoint: config.endpoint().to_string(),
        account,
    };
    binding.outbox_project(project.remote_id())
}

pub fn enqueue_with_adapters(
    outbox: &Outbox,
    reg: &Registry,
    project: &Project,
    change: TaskChange,
    adapters: &AdapterRegistry,
) -> Result<ChangeId, OutboxError> {
    let caps = project_capabilities_with_adapters(reg, project, adapters)
        .map_err(|err| OutboxError::Change(err.to_string()))?;
    for required in change.required_capabilities() {
        if !caps.supports(required) {
            return Err(OutboxError::Change(format!(
                "project `{}` does not support {}",
                project.id,
                required.label()
            )));
        }
    }
    let target = target_for_registry(reg, project, adapters)?;
    outbox.enqueue(&target, change)
}

fn project_expected_location(home: &Path, project: &Project) -> String {
    Registry::load_from(home.to_path_buf())
        .ok()
        .as_ref()
        .map_or_else(|| project.location(), |reg| reg.project_location(project))
}

struct CachedProjectMeta {
    config: Option<ProjectConfig>,
    synced_ms: Option<i64>,
}

fn load_cached_project(
    home: &Path,
    project: &Project,
    expected_location: &str,
) -> Result<(Vec<Task>, CachedProjectMeta), OutboxError> {
    let path = home.join("index.db");
    if !path.try_exists()? {
        return Ok((
            Vec::new(),
            CachedProjectMeta {
                config: None,
                synced_ms: None,
            },
        ));
    }
    let index = SqliteIndex::open(&path).map_err(cache_error)?;
    index
        .read_together(|| -> Result<_, AppError> {
            if !index.is_bound_to(&project.id, expected_location)? {
                return Ok((
                    Vec::new(),
                    CachedProjectMeta {
                        config: None,
                        synced_ms: None,
                    },
                ));
            }
            let config = index
                .cached_project_config(&project.id)?
                .map(|text| parse_project_config(&text, Path::new("cached project.toml")))
                .transpose()
                .map_err(|err| AppError::Refused(err.to_string()))?;
            Ok((
                index.list_cached_tasks(&project.id)?,
                CachedProjectMeta {
                    config,
                    synced_ms: index.last_sync(&project.id)?,
                },
            ))
        })
        .map_err(cache_error)
}

fn load_cached_task(
    home: &Path,
    project: &Project,
    expected_location: &str,
    uid: &TaskUid,
) -> Result<(Option<Task>, Option<ProjectConfig>), OutboxError> {
    let path = home.join("index.db");
    if !path.try_exists()? {
        return Ok((None, None));
    }
    let index = SqliteIndex::open(&path).map_err(cache_error)?;
    index
        .read_together(|| -> Result<_, AppError> {
            if !index.is_bound_to(&project.id, expected_location)? {
                return Ok((None, None));
            }
            let config = index
                .cached_project_config(&project.id)?
                .map(|text| parse_project_config(&text, Path::new("cached project.toml")))
                .transpose()
                .map_err(|error| AppError::Refused(error.to_string()))?;
            Ok((index.get_cached_task(&project.id, uid)?, config))
        })
        .map_err(cache_error)
}

pub fn pending_for_identity(
    home: &Path,
    project: &Project,
    identity: Option<&str>,
) -> Result<PendingProjectChanges, OutboxError> {
    let target = target_for_identity(project, identity)?;
    let path = home.join("outbox/changes.sqlite3");
    if !path.try_exists()? {
        return Ok(PendingProjectChanges::default());
    }
    let queue = Outbox::open(home)?;
    queue.pending_for_project(&target)
}

pub fn check_remote_undo_outbox(
    home: &Path,
    project: &Project,
    actor_id: &str,
) -> Result<(), String> {
    let pending =
        pending_for_identity(home, project, Some(actor_id)).map_err(|err| err.to_string())?;
    if pending.waiting {
        return Err(WAITING_UNDO_REFUSAL.into());
    }
    if pending.problems {
        return Err(PROBLEMS_UNDO_REFUSAL.into());
    }
    Ok(())
}

pub fn read_project(outbox: &Outbox, project: &Project) -> Result<QueuedProject, OutboxError> {
    read_project_with_adapters(outbox, project, &AdapterRegistry::default())
}

pub fn read_project_with_adapters(
    outbox: &Outbox,
    project: &Project,
    adapters: &AdapterRegistry,
) -> Result<QueuedProject, OutboxError> {
    let reg = Registry::load_from(outbox.home().to_path_buf()).ok();
    let expected_location = reg
        .as_ref()
        .map_or_else(|| project.location(), |reg| reg.project_location(project));
    let target = match &reg {
        Some(reg) if project.source.is_some() => {
            let caps = project_capabilities_with_adapters(reg, project, adapters)
                .map_err(|err| OutboxError::Change(err.to_string()))?;
            if !caps.supports(Capability::Outbox) {
                let (cached_tasks, meta) =
                    load_cached_project(outbox.home(), project, &expected_location)?;
                let tasks = cached_tasks
                    .into_iter()
                    .map(ProjectedTask::cached)
                    .collect();
                return Ok(QueuedProject {
                    config: meta.config,
                    tasks,
                    synced_ms: meta.synced_ms,
                });
            }
            target_for_registry(reg, project, adapters)?
        }
        _ => target(project)?,
    };
    let (tasks, meta) = outbox.project_tasks(&target, || {
        load_cached_project(outbox.home(), project, &expected_location)
    })?;
    Ok(QueuedProject {
        config: meta.config,
        tasks,
        synced_ms: meta.synced_ms,
    })
}

pub fn read_project_for_identity(
    outbox: &Outbox,
    project: &Project,
    identity: Option<&str>,
) -> Result<QueuedProject, OutboxError> {
    let target = target_for_identity(project, identity)?;
    read_project_for_target(outbox, project, &target)
}

pub fn read_project_for_target(
    outbox: &Outbox,
    project: &Project,
    target: &OutboxProject,
) -> Result<QueuedProject, OutboxError> {
    let expected_location = project_expected_location(outbox.home(), project);
    let (tasks, meta) = outbox.project_tasks(target, || {
        load_cached_project(outbox.home(), project, &expected_location)
    })?;
    Ok(QueuedProject {
        config: meta.config,
        tasks,
        synced_ms: meta.synced_ms,
    })
}

pub fn read_task(
    outbox: &Outbox,
    project: &Project,
    uid: &TaskUid,
) -> Result<(Option<ProjectedTask>, Option<ProjectConfig>), OutboxError> {
    read_task_with_adapters(outbox, project, uid, &AdapterRegistry::default())
}

pub fn read_task_with_adapters(
    outbox: &Outbox,
    project: &Project,
    uid: &TaskUid,
    adapters: &AdapterRegistry,
) -> Result<(Option<ProjectedTask>, Option<ProjectConfig>), OutboxError> {
    let reg = Registry::load_from(outbox.home().to_path_buf()).ok();
    let expected_location = reg
        .as_ref()
        .map_or_else(|| project.location(), |reg| reg.project_location(project));
    let target = match &reg {
        Some(reg) if project.source.is_some() => {
            let caps = project_capabilities_with_adapters(reg, project, adapters)
                .map_err(|err| OutboxError::Change(err.to_string()))?;
            if !caps.supports(Capability::Outbox) {
                let (task, config) =
                    load_cached_task(outbox.home(), project, &expected_location, uid)?;
                return Ok((task.map(ProjectedTask::cached), config));
            }
            target_for_registry(reg, project, adapters)?
        }
        _ => target(project)?,
    };
    outbox.project_task(&target, uid, || {
        load_cached_task(outbox.home(), project, &expected_location, uid)
    })
}

pub fn read_task_for_identity(
    outbox: &Outbox,
    project: &Project,
    identity: Option<&str>,
    uid: &TaskUid,
) -> Result<(Option<ProjectedTask>, Option<ProjectConfig>), OutboxError> {
    let target = target_for_identity(project, identity)?;
    read_task_for_target(outbox, project, &target, uid)
}

pub fn read_task_for_target(
    outbox: &Outbox,
    project: &Project,
    target: &OutboxProject,
    uid: &TaskUid,
) -> Result<(Option<ProjectedTask>, Option<ProjectConfig>), OutboxError> {
    let expected_location = project_expected_location(outbox.home(), project);
    outbox.project_task(target, uid, || {
        load_cached_task(outbox.home(), project, &expected_location, uid)
    })
}

pub struct ServerTasks {
    registry: Registry,
    index: Option<SqliteIndex>,
    adapters: AdapterRegistry,
}

impl ServerTasks {
    pub fn open(home: &Path) -> Result<Self, OutboxError> {
        Self::open_with_adapters(home, AdapterRegistry::default())
    }

    pub fn open_with_adapters(home: &Path, adapters: AdapterRegistry) -> Result<Self, OutboxError> {
        let registry = Registry::load_existing(home.to_path_buf()).map_err(cache_error)?;
        let path = registry.index_path();
        let index = path
            .try_exists()?
            .then(|| SqliteIndex::open(&path))
            .transpose()
            .map_err(cache_error)?;
        Ok(Self {
            registry,
            index,
            adapters,
        })
    }

    pub fn read(&self, target: &OutboxProject, uid: &TaskUid) -> Result<Option<Task>, OutboxError> {
        let project = bound_project(&self.registry, target, &self.adapters).map_err(cache_error)?;
        let Some(index) = &self.index else {
            return Ok(None);
        };
        let expected_location = self.registry.project_location(&project);
        index
            .read_together(|| -> Result<_, AppError> {
                if !index.is_bound_to(&project.id, &expected_location)? {
                    return Ok(None);
                }
                Ok(index.get_cached_task(&project.id, uid)?)
            })
            .map_err(cache_error)
    }
}

pub fn sync_project(
    outbox: &Outbox,
    target: &OutboxProject,
    now: Timestamp,
    warn: &dyn Fn(&str),
) -> Result<SyncStep, OutboxError> {
    sync_project_with_adapters(outbox, target, now, &AdapterRegistry::default(), warn)
}

pub fn sync_project_with_adapters(
    outbox: &Outbox,
    target: &OutboxProject,
    now: Timestamp,
    adapters: &AdapterRegistry,
    warn: &dyn Fn(&str),
) -> Result<SyncStep, OutboxError> {
    outbox.sync_project(
        target,
        now,
        |id| {
            let (reg, project) = current_project(outbox.home(), target, adapters)?;
            match reg.open_index_if_present() {
                Ok(None) => {}
                Ok(Some(index)) => {
                    if let Some(source_name) = project.source.as_deref()
                        && let Ok(config) = reg.source(source_name)
                    {
                        adapters
                            .resolve_configured(source_name, config)
                            .map_err(source_error)?;
                        let check_cached =
                            |index: &SqliteIndex| -> Result<Option<bool>, BackendError> {
                                match index.listing_for_binding(
                                    source_name,
                                    &config.kind,
                                    config.endpoint(),
                                    config.account.as_deref(),
                                ) {
                                    Ok(Some(saved)) => {
                                        if let Some(proj) = saved
                                            .projects
                                            .iter()
                                            .find(|p| p.id == project.remote_id())
                                        {
                                            match proj.status {
                                                SavedProjectStatus::LostAccess => {
                                                    return Err(BackendError::AccessLost(format!(
                                                        "source `{source_name}` lost access to `{}`",
                                                        project.remote_id()
                                                    )));
                                                }
                                                SavedProjectStatus::Deleted => {
                                                    return Err(BackendError::ProjectDeleted(
                                                        format!(
                                                            "source `{source_name}` deleted `{}`",
                                                            project.remote_id()
                                                        ),
                                                    ));
                                                }
                                                SavedProjectStatus::Listed
                                                | SavedProjectStatus::Unlisted => {}
                                            }
                                        }
                                        let caps = project_capabilities_with_adapters(
                                            &reg, &project, adapters,
                                        )
                                        .map_err(source_error)?;
                                        Ok(Some(caps.supports(Capability::Outbox)))
                                    }
                                    Ok(None) => Ok(None),
                                    Err(err) => Err(BackendError::Io(err.to_string())),
                                }
                            };
                        if check_cached(&index)? == Some(false) {
                            let recovered = recover_empty_capabilities_for_binding(
                                &reg,
                                source_name,
                                Some(project.remote_id()),
                                Some(Capability::Outbox),
                                adapters,
                                warn,
                            )
                            .map_err(source_error)?;
                            if !recovered || check_cached(&index)? == Some(false) {
                                return Err(BackendError::Unsupported {
                                    capability: Capability::Outbox.label().to_string(),
                                });
                            }
                        }
                    }
                }
                Err(err) => return Err(BackendError::Io(err)),
            }
            let remote =
                open_remote_with_adapters(&reg, &project, adapters).map_err(source_error)?;
            for warning in remote.warnings {
                warn(&warning);
            }
            verify_live_outbox_binding(
                &reg,
                &project,
                target,
                remote.binding.as_ref(),
                remote.backend.as_ref(),
                adapters,
            )?;
            if !remote.capabilities.supports(Capability::Outbox)
                || !remote.backend.capabilities().supports(Capability::Outbox)
            {
                return Err(BackendError::Unsupported {
                    capability: Capability::Outbox.label().to_string(),
                });
            }
            Ok(remote.backend.with_queued_errors().with_command(id.clone()))
        },
        |backend| {
            let (reg, project) = current_project(outbox.home(), target, adapters)?;
            let lock = reg
                .lock_tasks_for(&project, Duration::ZERO, |_| {})
                .map_err(|err| {
                    if err.kind() == std::io::ErrorKind::TimedOut {
                        BackendError::ProjectBusy
                    } else {
                        BackendError::Io(err.to_string())
                    }
                })?;
            let app = reg
                .open_app(&project, &lock, backend.into_backend(), None)
                .map_err(publish_error)?;
            let refresh = app.refresh_outbox_cache(Timestamp::now().max(now).as_millisecond());
            for warning in app.drain_warnings() {
                warn(&warning);
            }
            refresh.map_err(publish_error)
        },
        warn,
    )
}

fn cadet_identity_mismatch_error(
    project: &Project,
    queued: &OutboxProject,
    live_actor: Option<&str>,
) -> BackendError {
    let legacy_matches = target(project)
        .as_ref()
        .is_ok_and(|legacy| legacy == queued);
    let subject = match queued.source().strip_prefix(EXPLICIT_PROJECT_PREFIX) {
        Some(id) => format!("remote project `{id}`"),
        None => format!("source `{}`", queued.source()),
    };
    BackendError::Refused(match (live_actor, legacy_matches) {
        (Some(actor_id), true) => format!(
            "{subject} now authenticates as identity `{actor_id}`, which does not match the earlier shared login for this queued change"
        ),
        (Some(actor_id), false) => format!(
            "{subject} now authenticates as identity `{actor_id}`, which does not match the identity for this queued change"
        ),
        (None, _) => format!(
            "{subject} now authenticates with a shared or unidentified login, which does not match the identity for this queued change"
        ),
    })
}

fn verify_live_outbox_binding(
    reg: &Registry,
    project: &Project,
    queued: &OutboxProject,
    live_binding: Option<&SourceBinding>,
    backend: &dyn SourceBackend,
    adapters: &AdapterRegistry,
) -> Result<(), BackendError> {
    let Some(source_name) = project.source.as_deref() else {
        let matches = project.backend == BackendKind::Remote
            && project.remote_id() == queued.project()
            && project
                .url
                .as_deref()
                .is_some_and(|url| queued.matches_address(url).unwrap_or(false));
        if !matches {
            return Err(BackendError::Refused(format!(
                "remote project `{}` has changed its target",
                project.id
            )));
        }
        let live_actor = backend.server_identity()?;
        let live_target = target_for_identity(project, live_actor.as_deref())
            .map_err(|err| BackendError::Refused(err.to_string()))?;
        if &live_target == queued {
            return Ok(());
        }
        return Err(cadet_identity_mismatch_error(
            project,
            queued,
            live_actor.as_deref(),
        ));
    };
    let config = reg.source(source_name).map_err(BackendError::Refused)?;
    let adapter = adapters
        .resolve_configured(source_name, config)
        .map_err(|err| BackendError::Refused(err.to_string()))?;
    let descriptor = adapter.descriptor();
    let Some(binding) = live_binding else {
        return Err(BackendError::Refused(format!(
            "source `{source_name}` did not provide a verifiable account binding"
        )));
    };
    let verified = resolve_account_binding(
        source_name,
        &descriptor,
        config,
        None,
        binding.account.as_id(),
    )
    .map_err(|err| BackendError::Refused(err.to_string()))?;
    if binding.provider == CADET_SOURCE && verified == AccountBinding::LegacyEndpoint {
        let live_actor = backend.server_identity()?;
        let live_target = OutboxProject::for_binding(
            &binding.source,
            &binding.provider,
            &binding.endpoint,
            live_actor.as_deref(),
            project.remote_id(),
        )
        .map_err(|err| BackendError::Refused(err.to_string()))?;
        if &live_target == queued {
            return Ok(());
        }
        if !queued
            .matches_address(&binding.endpoint)
            .map_err(|err| BackendError::Refused(err.to_string()))?
        {
            return Err(BackendError::Refused(format!(
                "source `{source_name}` now connects to a different account or endpoint — queued changes were not replayed"
            )));
        }
        return Err(cadet_identity_mismatch_error(
            project,
            queued,
            live_actor.as_deref(),
        ));
    }
    let live_target = SourceBinding {
        source: binding.source.clone(),
        provider: binding.provider.clone(),
        endpoint: binding.endpoint.clone(),
        account: verified,
    }
    .outbox_project(project.remote_id())
    .map_err(|err| BackendError::Refused(err.to_string()))?;
    if &live_target != queued {
        return Err(BackendError::Refused(format!(
            "source `{source_name}` now connects to a different account or endpoint — queued changes were not replayed"
        )));
    }
    Ok(())
}

fn current_project(
    home: &Path,
    queued: &OutboxProject,
    adapters: &AdapterRegistry,
) -> Result<(Registry, Project), BackendError> {
    let reg = Registry::load_existing(home.to_path_buf()).map_err(|err| {
        BackendError::Io(format!("the source configuration cannot be read: {err}"))
    })?;
    let project = bound_project(&reg, queued, adapters)?;
    Ok((reg, project))
}

fn bound_project(
    reg: &Registry,
    queued: &OutboxProject,
    adapters: &AdapterRegistry,
) -> Result<Project, BackendError> {
    if let Some(id) = queued.source().strip_prefix(EXPLICIT_PROJECT_PREFIX) {
        let project = reg.find(id).cloned().ok_or_else(|| {
            BackendError::Refused(format!("remote project `{id}` is no longer configured"))
        })?;
        let matches = project.backend == BackendKind::Remote
            && project.source.is_none()
            && project.remote_id() == queued.project()
            && project
                .url
                .as_deref()
                .is_some_and(|url| queued.matches_address(url).unwrap_or(false));
        if matches {
            return Ok(project);
        }
        return Err(BackendError::Refused(format!(
            "remote project `{id}` has changed its target"
        )));
    }
    if let Some(reason) = &reg.sources_error {
        return Err(BackendError::Io(reason.clone()));
    }
    let config = if reg.has_source(queued.source()) {
        reg.source(queued.source()).map_err(BackendError::Io)?
    } else {
        return Err(BackendError::Refused(
            reg.source(queued.source()).unwrap_err(),
        ));
    };
    let adapter = adapters
        .resolve_configured(queued.source(), config)
        .map_err(|err| BackendError::Refused(err.to_string()))?;
    let descriptor = adapter.descriptor();
    let project = reg
        .source_project(queued.source(), queued.project())
        .map_err(BackendError::Refused)?;
    if reg.find(&project.id).is_some() {
        return Err(BackendError::Refused(format!(
            "a local project hides source project `{}`",
            project.id,
        )));
    }
    if !descriptor.capabilities.supports(Capability::Outbox) {
        return Err(BackendError::Unsupported {
            capability: Capability::Outbox.label().to_string(),
        });
    }
    let cached_account = reg
        .open_index_if_present()
        .ok()
        .flatten()
        .and_then(|index| {
            index
                .listing_for_binding(
                    queued.source(),
                    &config.kind,
                    config.endpoint(),
                    config.account.as_deref(),
                )
                .ok()
                .flatten()
                .and_then(|saved| saved.account_id)
        });
    if queued.is_legacy_endpoint() {
        if descriptor.requires_explicit_account
            || config.account.is_some()
            || cached_account.is_some()
        {
            return Err(BackendError::Refused(format!(
                "source `{}` has changed its account, provider, or address",
                queued.source()
            )));
        }
        if target(&project)
            .as_ref()
            .is_ok_and(|current| current == queued)
        {
            return Ok(project);
        }
        return Err(BackendError::Refused(format!(
            "source `{}` has changed its address",
            queued.source()
        )));
    }
    if let Some(account) = config.account.as_deref().or(cached_account.as_deref()) {
        let expected_target = OutboxProject::for_binding(
            queued.source(),
            &config.kind,
            config.endpoint(),
            Some(account),
            project.remote_id(),
        )
        .map_err(|err| BackendError::Refused(err.to_string()))?;
        if &expected_target != queued {
            return Err(BackendError::Refused(format!(
                "source `{}` has changed its account, provider, or address",
                queued.source()
            )));
        }
    } else if config.kind == CADET_SOURCE && !descriptor.requires_explicit_account {
        let url = project.url.as_deref().ok_or_else(|| {
            BackendError::Refused(format!("source `{}` has no address", queued.source()))
        })?;
        if !queued
            .matches_address(url)
            .map_err(|err| BackendError::Refused(err.to_string()))?
        {
            return Err(BackendError::Refused(format!(
                "source `{}` has changed its address",
                queued.source()
            )));
        }
    } else if !descriptor.requires_explicit_account {
        return Err(BackendError::Refused(format!(
            "source `{}` has changed its account, provider, or address",
            queued.source()
        )));
    }
    Ok(project)
}

fn source_error(error: SourceError) -> BackendError {
    match error {
        SourceError::Unreachable(reason) => BackendError::Unavailable(reason),
        SourceError::ProjectUnavailable(reason) => BackendError::ProjectUnavailable(reason),
        SourceError::NotServed(_) => BackendError::ProjectNotShared,
        SourceError::AccessLost(reason) => BackendError::AccessLost(reason),
        SourceError::ProjectDeleted(reason) => BackendError::ProjectDeleted(reason),
        SourceError::RateLimited {
            message,
            retry_after_ms,
        } => BackendError::RateLimited {
            reason: message,
            retry_after_ms,
        },
        SourceError::TokenRejected(_) => BackendError::TokenRejected,
        SourceError::AccountMismatch(reason) => BackendError::Refused(reason),
        SourceError::Unsupported(reason) => BackendError::Unsupported { capability: reason },
        other => BackendError::Io(other.to_string()),
    }
}

fn publish_error(error: AppError) -> BackendError {
    match error {
        AppError::Backend(error) => error,
        AppError::Index(IndexError::Sqlite(error))
            if error.sqlite_error_code().is_some_and(|code| {
                matches!(
                    code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
            }) =>
        {
            BackendError::ProjectBusy
        }
        other => BackendError::Io(other.to_string()),
    }
}

fn cache_error(error: impl std::fmt::Display) -> OutboxError {
    OutboxError::Cache(error.to_string())
}
