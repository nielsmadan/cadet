use crate::{SourceError, open_remote};
use cadet_app::AppError;
use cadet_app::outbox::{Outbox, OutboxError, OutboxProject, ProjectedTask, SyncStep};
use cadet_core::{BackendError, ProjectConfig, Task, TaskUid};
use cadet_registry::{BackendKind, Project, Registry, parse_project_config};
use cadet_store_sqlite::{IndexError, SqliteIndex};
use jiff::Timestamp;
use std::path::Path;
use std::time::Duration;

const EXPLICIT_PROJECT_PREFIX: char = '@';

/// The server's configuration and task keys, before display through `ProjectNames`.
pub struct QueuedProject {
    pub config: Option<ProjectConfig>,
    pub tasks: Vec<ProjectedTask>,
    pub synced_ms: Option<i64>,
}

pub fn target(project: &Project) -> Result<OutboxProject, OutboxError> {
    if let (BackendKind::Remote, Some(address)) = (project.backend, project.url.as_deref()) {
        match project.source.as_deref() {
            Some(source) => OutboxProject::new(source, address, project.remote_id()),
            None => OutboxProject::new(
                &format!("{EXPLICIT_PROJECT_PREFIX}{}", project.id),
                address,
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

pub fn read_project(outbox: &Outbox, project: &Project) -> Result<QueuedProject, OutboxError> {
    let target = target(project)?;
    let (tasks, (config, synced_ms)) = outbox.project_tasks(&target, || {
        let path = outbox.home().join("index.db");
        if !path.try_exists()? {
            return Ok((Vec::new(), (None, None)));
        }
        let index = SqliteIndex::open(&path).map_err(cache_error)?;
        index
            .read_together(|| -> Result<_, AppError> {
                if !index.is_bound_to(&project.id, &project.location())? {
                    return Ok((Vec::new(), (None, None)));
                }
                let config = index
                    .cached_project_config(&project.id)?
                    .map(|text| parse_project_config(&text, Path::new("cached project.toml")))
                    .transpose()
                    .map_err(|err| AppError::Refused(err.to_string()))?;
                Ok((
                    index.list_cached_tasks(&project.id)?,
                    (config, index.last_sync(&project.id)?),
                ))
            })
            .map_err(cache_error)
    })?;
    Ok(QueuedProject {
        config,
        tasks,
        synced_ms,
    })
}

pub fn read_task(
    outbox: &Outbox,
    project: &Project,
    uid: &TaskUid,
) -> Result<(Option<ProjectedTask>, Option<ProjectConfig>), OutboxError> {
    let target = target(project)?;
    outbox.project_task(&target, uid, || {
        let path = outbox.home().join("index.db");
        if !path.try_exists()? {
            return Ok((None, None));
        }
        let index = SqliteIndex::open(&path).map_err(cache_error)?;
        index
            .read_together(|| -> Result<_, AppError> {
                if !index.is_bound_to(&project.id, &project.location())? {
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
    })
}

pub struct ServerTasks {
    registry: Registry,
    index: Option<SqliteIndex>,
}

impl ServerTasks {
    pub fn open(home: &Path) -> Result<Self, OutboxError> {
        let registry = Registry::load_existing(home.to_path_buf()).map_err(cache_error)?;
        let path = registry.index_path();
        let index = path
            .try_exists()?
            .then(|| SqliteIndex::open(&path))
            .transpose()
            .map_err(cache_error)?;
        Ok(Self { registry, index })
    }

    pub fn read(&self, target: &OutboxProject, uid: &TaskUid) -> Result<Option<Task>, OutboxError> {
        let project = bound_project(&self.registry, target).map_err(cache_error)?;
        let Some(index) = &self.index else {
            return Ok(None);
        };
        index
            .read_together(|| -> Result<_, AppError> {
                if !index.is_bound_to(&project.id, &project.location())? {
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
    outbox.sync_project(
        target,
        now,
        |id| {
            let (reg, project) = current_project(outbox.home(), target)?;
            let remote = open_remote(&reg, &project).map_err(source_error)?;
            for warning in remote.warnings {
                warn(&warning);
            }
            Ok(remote.backend.with_queued_errors().for_command(id.clone()))
        },
        |backend| {
            let (reg, project) = current_project(outbox.home(), target)?;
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
                .open_app(&project, &lock, Box::new(backend), None)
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

fn current_project(
    home: &Path,
    queued: &OutboxProject,
) -> Result<(Registry, Project), BackendError> {
    let reg = Registry::load_existing(home.to_path_buf()).map_err(|err| {
        BackendError::Io(format!("the source configuration cannot be read: {err}"))
    })?;
    let project = bound_project(&reg, queued)?;
    Ok((reg, project))
}

fn bound_project(reg: &Registry, queued: &OutboxProject) -> Result<Project, BackendError> {
    if let Some(id) = queued.source().strip_prefix(EXPLICIT_PROJECT_PREFIX) {
        let project = reg.find(id).cloned().ok_or_else(|| {
            BackendError::Refused(format!("remote project `{id}` is no longer configured"))
        })?;
        if target(&project)
            .as_ref()
            .is_ok_and(|current| current == queued)
        {
            return Ok(project);
        }
        return Err(BackendError::Refused(format!(
            "remote project `{id}` has changed its target"
        )));
    }
    if let Some(reason) = &reg.sources_error {
        return Err(BackendError::Io(reason.clone()));
    }
    if reg.has_source(queued.source()) {
        reg.source(queued.source()).map_err(BackendError::Io)?;
    }
    let project = reg
        .source_project(queued.source(), queued.project())
        .map_err(BackendError::Refused)?;
    if reg.find(&project.id).is_some() {
        return Err(BackendError::Refused(format!(
            "a local project hides source project `{}`",
            project.id,
        )));
    }
    if target(&project)
        .as_ref()
        .is_ok_and(|current| current == queued)
    {
        return Ok(project);
    }
    Err(BackendError::Refused(format!(
        "source `{}` has changed its address",
        queued.source()
    )))
}

fn source_error(error: SourceError) -> BackendError {
    match error {
        SourceError::Unreachable(reason) => BackendError::Unavailable(reason),
        SourceError::ProjectUnavailable(reason) => BackendError::ProjectUnavailable(reason),
        SourceError::NotServed(_) => BackendError::ProjectNotShared,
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
