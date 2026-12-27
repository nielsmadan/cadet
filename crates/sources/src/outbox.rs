use crate::{SourceError, open_remote};
use cadet_app::AppError;
use cadet_app::outbox::{Outbox, OutboxError, OutboxProject, ProjectedTask, SyncStep};
use cadet_core::{BackendError, ProjectConfig};
use cadet_registry::{BackendKind, Project, Registry, parse_project_config};
use cadet_store_sqlite::{IndexError, SqliteIndex};
use jiff::Timestamp;
use std::path::Path;
use std::time::Duration;

/// The server's configuration and task keys, before display through `ProjectNames`.
pub struct QueuedProject {
    pub config: Option<ProjectConfig>,
    pub tasks: Vec<ProjectedTask>,
    pub synced_ms: Option<i64>,
}

pub fn target(project: &Project) -> Result<OutboxProject, OutboxError> {
    if let (BackendKind::Remote, Some(source), Some(address)) = (
        project.backend,
        project.source.as_deref(),
        project.url.as_deref(),
    ) {
        OutboxProject::new(source, address, project.remote_id())
    } else {
        Err(OutboxError::Change(
            "only projects of a source use the task outbox".into(),
        ))
    }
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
            let refresh = app.refresh_outbox_cache(now.as_millisecond());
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
        return Ok((reg, project));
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
