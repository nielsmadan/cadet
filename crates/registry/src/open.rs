use crate::{BackendKind, Project, Registry};
use cadet_app::{App, AppError, GitNet};
use cadet_backend_local_db::LocalDbBackend;
use cadet_backend_markdown::MarkdownBackend;
use cadet_core::{Backend, BackendError};
use cadet_store_sqlite::SqliteIndex;
use std::fs::File;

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
        match project.backend {
            BackendKind::Markdown => {
                let git = GitNet::new(self.repo_dir(&project.id), path.to_path_buf());
                let backend = MarkdownBackend::new(path.to_path_buf());
                self.open_app(project, lock, Box::new(backend), Some(git))
            }
            // No work tree, so nothing for git to hold.
            BackendKind::LocalDb => {
                let backend = match missing {
                    MissingStore::Create => LocalDbBackend::open(path)?,
                    MissingStore::Refuse => LocalDbBackend::open_existing(path)?,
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
