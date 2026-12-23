use crate::{BackendKind, Project, Registry};
use cadet_app::{App, AppError, GitNet};
use cadet_backend_local_db::LocalDbBackend;
use cadet_backend_markdown::MarkdownBackend;
use cadet_core::{Backend, BackendError, ProjectConfig};
use cadet_store_sqlite::SqliteIndex;
use std::fs::File;
use std::path::{Path, PathBuf};

pub fn parse_project_config(src: &str, config_path: &Path) -> Result<ProjectConfig, BackendError> {
    ProjectConfig::parse(src).map_err(|e| BackendError::malformed_project_config(config_path, e))
}

pub fn load_project_config(project: &Project) -> Result<(ProjectConfig, PathBuf), AppError> {
    let config_path = project
        .config_path()
        .ok_or_else(|| BackendError::Unsupported {
            capability: format!("reading local project config for `{}`", project.id),
        })?;
    let src = project
        .read_config()
        .map_err(|e| BackendError::Io(e.to_string()))?;
    let cfg = parse_project_config(&src, &config_path)?;
    Ok((cfg, config_path))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingStore {
    Create,
    Refuse,
}

impl Registry {
    pub fn open_local_app(
        &self,
        project: &Project,
        lock: &File,
        missing: MissingStore,
    ) -> Result<App, AppError> {
        let path = project.path.as_deref().ok_or_else(|| {
            BackendError::Io(format!(
                "{} project `{}` is missing `path`",
                project.backend.as_str(),
                project.id
            ))
        })?;
        let place = project.place().ok_or_else(|| {
            BackendError::Io(format!("cannot tell where {} leads", path.display()))
        })?;
        let project = &Project {
            place: Some(place.clone()),
            ..project.clone()
        };
        match project.backend {
            BackendKind::Markdown => {
                let git =
                    GitNet::for_folder(&self.root.join("repos"), &project.id, path, &place.store)
                        .map_err(|e| {
                        BackendError::Io(format!("cannot open {}: {e}", path.display()))
                    })?;
                self.open_app(
                    project,
                    lock,
                    Box::new(MarkdownBackend::new(place.store)),
                    Some(git),
                )
            }
            // No work tree, so nothing for git to hold.
            BackendKind::LocalDb => {
                let backend = match missing {
                    MissingStore::Create => LocalDbBackend::open_at(&place)?,
                    MissingStore::Refuse => LocalDbBackend::open_existing(&place)?,
                };
                self.open_app(project, lock, Box::new(backend), None)
            }
            BackendKind::Remote => Err(BackendError::Unsupported {
                capability: format!("opening remote project `{}` as a local store", project.id),
            }
            .into()),
        }
    }

    pub fn open_app(
        &self,
        project: &Project,
        _lock: &File,
        backend: Box<dyn Backend>,
        git: Option<GitNet>,
    ) -> Result<App, AppError> {
        let index = SqliteIndex::open(&self.index_path())?;
        index.bind_source(
            &project.id,
            &project.location(),
            backend.store_id()?.as_deref(),
        )?;
        Ok(App::new(backend, index, git, project.id.clone()))
    }
}
