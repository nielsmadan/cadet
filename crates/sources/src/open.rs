use crate::{OpenError, SourceError, credentials};
use cadet_app::{App, AppError};
use cadet_backend_remote::RemoteBackend;
use cadet_core::{BackendError, TaskUid};
use cadet_registry::{BackendKind, Project, Registry};
use cadet_store_sqlite::SqliteIndex;
use std::fs::File;

pub struct OpenedRemote {
    pub backend: RemoteBackend,
    pub warnings: Vec<String>,
}

pub struct OpenedProject {
    pub app: App,
    pub warnings: Vec<String>,
}

pub fn open_remote(reg: &Registry, project: &Project) -> Result<OpenedRemote, SourceError> {
    let url = project.url.as_deref().ok_or_else(|| {
        SourceError::Config(format!("remote project `{}` is missing `url`", project.id))
    })?;
    let token = match project.source.as_deref() {
        Some(name) => {
            credentials::resolve_source_token(&reg.root, name, url, project.token_env.as_deref())
        }
        None => credentials::resolve_token(
            &reg.root,
            Some(&project.id),
            url,
            project.token_env.as_deref(),
        ),
    }?;
    let mut warnings = token.warnings.clone();
    warnings.extend(credentials::insecure_url_warning(url));
    let backend = credentials::connect_project(reg, project, url, token)?;
    Ok(OpenedRemote { backend, warnings })
}

// Needs no token, project lock or network. `None` when nothing is cached for this address.
pub fn open_cached(reg: &Registry, project: &Project) -> Result<Option<App>, OpenError> {
    let path = reg.index_path();
    if !path.exists() {
        return Ok(None);
    }
    let index = SqliteIndex::open(&path).map_err(AppError::from)?;
    if !index
        .is_bound_to(&project.id, &project.location())
        .map_err(AppError::from)?
    {
        return Ok(None);
    }
    let app = if project.backend == cadet_registry::BackendKind::Remote {
        App::only_cached_remote(index, project.id.clone())
    } else {
        App::only_cached(index, project.id.clone())
    };
    Ok(Some(app))
}

pub fn open_project(
    reg: &Registry,
    project: &Project,
    lock: &File,
    remote: Option<RemoteBackend>,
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
        return Ok(OpenedProject {
            app: reg.open_local_app(project, lock)?,
            warnings: Vec::new(),
        });
    }
    let OpenedRemote { backend, warnings } = match remote {
        Some(backend) => OpenedRemote {
            backend,
            warnings: Vec::new(),
        },
        None => open_remote(reg, project)?,
    };
    let backend = backend.for_command(TaskUid::generate());
    Ok(OpenedProject {
        app: reg.open_app(project, lock, Box::new(backend), None)?,
        warnings,
    })
}
