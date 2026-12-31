use crate::{BackendKind, Project, Registry};
use cadet_app::{
    App, AppError, ForeignProjectInfo, ForeignProjectReader, ForeignProjectSnapshot, GitNet,
};
use cadet_backend_local_db::LocalDbBackend;
use cadet_backend_markdown::MarkdownBackend;
use cadet_core::{Backend, BackendError, ChangeSet, ProjectConfig};
use cadet_store_sqlite::SqliteIndex;
use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixCheck {
    pub owner: Option<String>,
    pub unreadable: Vec<String>,
}

impl Registry {
    pub fn open_index_if_present(&self) -> Result<Option<SqliteIndex>, String> {
        let path = self.index_path();
        if !path.exists() {
            return Ok(None);
        }
        SqliteIndex::open(&path)
            .map(Some)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))
    }

    pub fn project_prefixes_with_index(
        project: &Project,
        index: Option<&SqliteIndex>,
    ) -> Result<Option<(String, Vec<String>)>, String> {
        match project.backend {
            BackendKind::Markdown | BackendKind::LocalDb => load_project_config(project)
                .map(|(cfg, _)| Some((cfg.prefix, cfg.prefix_aliases)))
                .map_err(|e| format!("project `{}`: {e}", project.id)),
            BackendKind::Remote => {
                let Some(index) = index else {
                    return Ok(None);
                };
                let Some(raw) = index
                    .cached_project_config(&project.id)
                    .map_err(|e| format!("project `{}` cached config: {e}", project.id))?
                else {
                    return Ok(None);
                };
                ProjectConfig::parse(&raw)
                    .map(|cfg| Some((cfg.prefix, cfg.prefix_aliases)))
                    .map_err(|e| format!("project `{}` cached config: {e}", project.id))
            }
        }
    }

    pub fn project_prefix_with_index(
        project: &Project,
        index: Option<&SqliteIndex>,
    ) -> Result<Option<String>, String> {
        Self::project_prefixes_with_index(project, index)
            .map(|found| found.map(|(prefix, _)| prefix))
    }

    pub fn project_prefix(&self, project: &Project) -> Result<Option<String>, String> {
        let index = match project.backend {
            BackendKind::Remote => self.open_index_if_present()?,
            BackendKind::Markdown | BackendKind::LocalDb => None,
        };
        Self::project_prefix_with_index(project, index.as_ref())
    }

    pub fn find_prefix_owner(&self, prefix: &str, exclude_project_id: Option<&str>) -> PrefixCheck {
        let wanted = prefix.trim();
        if wanted.is_empty() {
            return PrefixCheck {
                owner: None,
                unreadable: Vec::new(),
            };
        }
        let mut unreadable = Vec::new();
        let has_remote = self
            .projects
            .iter()
            .any(|p| p.source.is_none() && p.backend == BackendKind::Remote);
        let index = if has_remote {
            match self.open_index_if_present() {
                Ok(ix) => ix,
                Err(e) => {
                    unreadable.push(e);
                    None
                }
            }
        } else {
            None
        };
        let mut owner = None;
        for p in self
            .projects
            .iter()
            .filter(|p| p.source.is_none() && Some(p.id.as_str()) != exclude_project_id)
        {
            match Self::project_prefixes_with_index(p, index.as_ref()) {
                Ok(Some((existing, aliases)))
                    if existing.eq_ignore_ascii_case(wanted)
                        || aliases.iter().any(|a| a.eq_ignore_ascii_case(wanted)) =>
                {
                    owner = Some(p.id.clone());
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) => {
                    if p.backend == BackendKind::Remote {
                        unreadable.push(p.id.clone());
                    }
                }
                Err(_) => {
                    unreadable.push(p.id.clone());
                }
            }
        }
        PrefixCheck { owner, unreadable }
    }

    pub fn duplicate_prefixes(&self) -> (Vec<(String, Vec<String>)>, Vec<String>) {
        let mut by_prefix: std::collections::BTreeMap<String, (String, Vec<String>)> =
            std::collections::BTreeMap::new();
        let mut errors = Vec::new();
        let index = match self.open_index_if_present() {
            Ok(ix) => ix,
            Err(e) => {
                errors.push(e);
                None
            }
        };
        for p in self.projects.iter().filter(|p| p.source.is_none()) {
            match Self::project_prefixes_with_index(p, index.as_ref()) {
                Ok(Some((prefix, aliases))) => {
                    for candidate in std::iter::once(prefix).chain(aliases) {
                        let key = candidate.to_ascii_lowercase();
                        let entry = by_prefix
                            .entry(key)
                            .or_insert_with(|| (candidate, Vec::new()));
                        if !entry.1.contains(&p.id) {
                            entry.1.push(p.id.clone());
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => errors.push(e),
            }
        }
        let dups = by_prefix
            .into_values()
            .filter(|(_, ids)| ids.len() > 1)
            .collect();
        (dups, errors)
    }

    pub fn local_foreign_reader(
        &self,
        served: Option<BTreeSet<String>>,
    ) -> Arc<dyn ForeignProjectReader> {
        Arc::new(RegistryForeignReader {
            registry: self.clone(),
            served,
        })
    }

    pub fn with_local_peers(&self, app: App) -> App {
        app.with_foreign_reader(self.local_foreign_reader(None))
    }

    pub fn open_local_markdown_read_only(
        &self,
        project: &Project,
        _lock: &File,
    ) -> Result<Option<App>, AppError> {
        if project.backend != BackendKind::Markdown {
            return Ok(None);
        }
        let Some(place) = project.place() else {
            return Ok(None);
        };
        let mut resolved = project.clone();
        resolved.place = Some(place.clone());
        let Some(index) = SqliteIndex::open_read_only_if_current(&self.index_path())? else {
            return Ok(None);
        };
        if !index.source_matches(&project.id, &resolved.location(), None)? {
            return Ok(None);
        }
        let app = App::new(
            Box::new(MarkdownBackend::new(place.store)),
            index,
            None,
            project.id.clone(),
        )
        .with_transfers_dir(self.root.join("transfers"))
        .with_migrations_dir(self.root.join("migrations"));
        Ok(Some(self.with_local_peers(app)))
    }

    pub fn open_local_app(&self, project: &Project, lock: &File) -> Result<App, AppError> {
        self.open_local_app_with_served(project, lock, None)
    }

    pub fn open_local_app_with_served(
        &self,
        project: &Project,
        lock: &File,
        served: Option<&BTreeSet<String>>,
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
        let app = match project.backend {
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
                )?
            }
            // No work tree, so nothing for git to hold.
            BackendKind::LocalDb => {
                let backend = LocalDbBackend::open_existing(&place)?;
                self.open_app(project, lock, Box::new(backend), None)?
            }
            BackendKind::Remote => {
                return Err(BackendError::Unsupported {
                    capability: format!("opening remote project `{}` as a local store", project.id),
                }
                .into());
            }
        };
        Ok(app.with_foreign_reader(Arc::new(RegistryForeignReader {
            registry: self.clone(),
            served: served.cloned(),
        })))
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
            &self.project_location(project),
            backend.store_id()?.as_deref(),
        )?;
        Ok(App::new(backend, index, git, project.id.clone())
            .with_transfers_dir(self.root.join("transfers"))
            .with_migrations_dir(self.root.join("migrations")))
    }
}

struct RegistryForeignReader {
    registry: Registry,
    served: Option<BTreeSet<String>>,
}

impl ForeignProjectReader for RegistryForeignReader {
    fn is_project_served(&self, project_id: &str) -> bool {
        self.served
            .as_ref()
            .is_none_or(|served| served.contains(project_id))
    }

    fn is_remote_project(&self, project_id: &str) -> bool {
        self.registry
            .find(project_id)
            .is_some_and(|p| p.backend == BackendKind::Remote)
            || self.registry.split_source_id(project_id).is_some()
    }

    fn unserved_local_project_ids(&self, served: &BTreeSet<String>) -> Vec<String> {
        self.registry
            .projects
            .iter()
            .filter(|p| {
                p.source.is_none()
                    && matches!(p.backend, BackendKind::Markdown | BackendKind::LocalDb)
                    && !served.contains(&p.id)
            })
            .map(|p| p.id.clone())
            .collect()
    }

    fn is_project_config_readable(&self, project_id: &str) -> bool {
        self.registry
            .find(project_id)
            .is_some_and(|p| load_project_config(p).is_ok())
    }

    fn lock_parent_links(&self) -> Result<Option<std::fs::File>, AppError> {
        let file =
            crate::lock_parent_links(&self.registry.root, |_| {}).map_err(map_parent_lock_error)?;
        Ok(Some(file))
    }

    fn cached_local_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
        let index = self
            .registry
            .open_index_if_present()
            .map_err(BackendError::Io)?;
        self.registry
            .projects
            .iter()
            .filter(|p| p.source.is_none() && p.backend != BackendKind::Remote)
            .map(|p| {
                let (prefix, prefix_aliases) = match &index {
                    Some(index) => index
                        .cached_project_config(&p.id)?
                        .and_then(|toml| ProjectConfig::parse(&toml).ok())
                        .map(|config| (Some(config.prefix), config.prefix_aliases))
                        .unwrap_or((None, Vec::new())),
                    None => (None, Vec::new()),
                };
                Ok(ForeignProjectInfo {
                    id: p.id.clone(),
                    prefix,
                    prefix_aliases,
                    is_local: true,
                    is_served: self.is_project_served(&p.id),
                })
            })
            .collect()
    }

    fn other_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
        let index = self
            .registry
            .open_index_if_present()
            .map_err(BackendError::Io)?;
        Ok(self
            .registry
            .projects
            .iter()
            .map(|p| {
                let is_local = p.source.is_none()
                    && matches!(p.backend, BackendKind::Markdown | BackendKind::LocalDb);
                let is_served = self
                    .served
                    .as_ref()
                    .is_none_or(|served| served.contains(&p.id));
                let (prefix, prefix_aliases) =
                    Registry::project_prefixes_with_index(p, index.as_ref())
                        .ok()
                        .flatten()
                        .map(|(prefix, aliases)| (Some(prefix), aliases))
                        .unwrap_or((None, Vec::new()));
                ForeignProjectInfo {
                    id: p.id.clone(),
                    prefix,
                    prefix_aliases,
                    is_local,
                    is_served,
                }
            })
            .collect())
    }

    fn read_project_fresh(&self, project_id: &str) -> Result<ForeignProjectSnapshot, AppError> {
        let project = self
            .registry
            .find(project_id)
            .ok_or_else(|| BackendError::Io(format!("project `{project_id}` is not registered")))?;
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
        let backend: Box<dyn Backend> = match project.backend {
            BackendKind::Markdown => Box::new(MarkdownBackend::new(place.store)),
            BackendKind::LocalDb => Box::new(LocalDbBackend::open_read_only(&place)?),
            BackendKind::Remote => {
                return Err(BackendError::Unsupported {
                    capability: format!("reading remote project `{}` locally", project.id),
                }
                .into());
            }
        };
        let cfg = backend.load_project()?;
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
        let transfers = backend.list_transfers()?.records;
        Ok(ForeignProjectSnapshot {
            prefix: cfg.prefix,
            prefix_aliases: cfg.prefix_aliases,
            complete: snapshot.complete,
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
            transfers,
        })
    }
}

fn map_parent_lock_error(err: std::io::Error) -> AppError {
    if err.kind() == std::io::ErrorKind::TimedOut {
        AppError::Busy
    } else {
        AppError::Backend(BackendError::Io(err.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_md_project(dir: &Path, id: &str, prefix: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("project.toml"),
            format!(
                "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{prefix}\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
            ),
        )
        .unwrap();
    }

    fn md_project(id: &str, path: PathBuf, source: Option<&str>) -> Project {
        Project {
            id: id.into(),
            path: Some(path),
            place: None,
            backend: BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: source.map(str::to_string),
            dirs: Vec::new(),
        }
    }

    #[test]
    fn find_prefix_owner_matches_exact_prefix_and_ignores_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let alpha_dir = tmp.path().join("alpha");
        let studio_dir = tmp.path().join("studio");
        write_md_project(&alpha_dir, "alpha", "WRK");
        write_md_project(&studio_dir, "studio/beta", "SRC");

        let mut reg = Registry::load_from(home).unwrap();
        reg.projects.push(md_project("alpha", alpha_dir, None));
        reg.projects
            .push(md_project("studio/beta", studio_dir, Some("studio")));

        assert_eq!(
            reg.find_prefix_owner("WRK", None).owner.as_deref(),
            Some("alpha")
        );
        assert_eq!(
            reg.find_prefix_owner("wrk", None).owner.as_deref(),
            Some("alpha")
        );
        assert_eq!(reg.find_prefix_owner("WRK", Some("alpha")).owner, None);
        assert_eq!(reg.find_prefix_owner("SRC", None).owner, None);
    }

    #[test]
    fn duplicate_prefixes_reports_only_local_home_collisions() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        let c = tmp.path().join("c");
        write_md_project(&a, "a", "DUP");
        write_md_project(&b, "b", "dup");
        write_md_project(&c, "studio/c", "DUP");

        let mut reg = Registry::load_from(home).unwrap();
        reg.projects.push(md_project("a", a, None));
        reg.projects.push(md_project("b", b, None));
        reg.projects.push(md_project("studio/c", c, Some("studio")));

        assert_eq!(
            reg.duplicate_prefixes(),
            (vec![("DUP".into(), vec!["a".into(), "b".into()])], vec![])
        );
    }

    #[test]
    fn find_prefix_owner_skips_unreadable_and_still_finds_taken_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let missing = tmp.path().join("missing");
        let alpha_dir = tmp.path().join("alpha");
        write_md_project(&alpha_dir, "alpha", "WRK");

        let mut reg = Registry::load_from(home).unwrap();
        reg.projects.push(md_project("missing", missing, None));
        reg.projects.push(md_project("alpha", alpha_dir, None));

        assert_eq!(
            reg.find_prefix_owner("WRK", None),
            PrefixCheck {
                owner: Some("alpha".into()),
                unreadable: vec!["missing".into()],
            }
        );
        assert_eq!(
            reg.find_prefix_owner("NEW", None),
            PrefixCheck {
                owner: None,
                unreadable: vec!["missing".into()],
            }
        );
    }

    #[test]
    fn find_prefix_owner_reads_cached_remote_prefix_and_ignores_source_remote() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let index = SqliteIndex::open(&home.join("index.db")).unwrap();
        index
            .cache_project_config(
                "rem",
                "[project]\nid = \"rem\"\nprefix = \"REM\"\n\n[workflow]\nstates = [\"todo\"]\ninitial = \"todo\"\nterminal = []\n",
            )
            .unwrap();
        index
            .cache_project_config(
                "studio/rem",
                "[project]\nid = \"rem\"\nprefix = \"SRC\"\n\n[workflow]\nstates = [\"todo\"]\ninitial = \"todo\"\nterminal = []\n",
            )
            .unwrap();

        let mut reg = Registry::load_from(home).unwrap();
        reg.projects.push(Project {
            id: "rem".into(),
            path: None,
            place: None,
            backend: BackendKind::Remote,
            url: Some("http://127.0.0.1:1".into()),
            remote_project: None,
            token_env: None,
            source: None,
            dirs: Vec::new(),
        });
        reg.projects.push(Project {
            id: "studio/rem".into(),
            path: None,
            place: None,
            backend: BackendKind::Remote,
            url: Some("http://127.0.0.1:1".into()),
            remote_project: Some("rem".into()),
            token_env: None,
            source: Some("studio".into()),
            dirs: Vec::new(),
        });

        assert_eq!(
            reg.find_prefix_owner("REM", None).owner.as_deref(),
            Some("rem")
        );
        assert_eq!(reg.find_prefix_owner("SRC", None).owner, None);
    }

    #[test]
    fn parent_lock_timeout_maps_to_app_error_busy() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let _held = crate::lock_parent_links(&home, |_| {}).unwrap();
        let io_err =
            crate::lock_parent_links_for(&home, std::time::Duration::from_millis(10), |_| {})
                .unwrap_err();
        let mapped = map_parent_lock_error(io_err);
        assert!(
            matches!(mapped, AppError::Busy),
            "unexpected error: {mapped:?}"
        );
    }
}
