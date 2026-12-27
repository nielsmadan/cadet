use crate::{OpenError, ProjectNames, ServerKeys, SourceError, credentials};
use cadet_app::{App, AppError, ForeignProjectInfo, ForeignProjectReader, ForeignProjectSnapshot};
use cadet_backend_remote::{RemoteBackend, RemoteServer};
use cadet_core::{
    Backend, BackendError, ChangeSet, ProjectConfig, RemoteTransferLookup, Task, TaskKey, TaskUid,
};
use cadet_registry::{BackendKind, Project, ProjectFilter, Registry, parse_project_config};
use cadet_store_sqlite::SqliteIndex;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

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
    let backend = if reg.client_prefix(&project.id).is_some() {
        client_messages(backend, &ProjectNames::new(reg, &project.id), &project.id)
    } else {
        backend
    };
    Ok(OpenedRemote { backend, warnings })
}

fn client_messages(backend: RemoteBackend, names: &ProjectNames, id: &str) -> RemoteBackend {
    if names.prefix_for(id).is_none() {
        return backend;
    }
    let names = names.clone();
    let id = id.to_string();
    backend.with_client_messages(move |key| format!("{id}/{}", names.client_key_in(&id, key)))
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
        let app = App::only_cached_remote(index, project.id.clone());
        match project.source.as_deref() {
            Some(src) => {
                app.with_foreign_reader(Arc::new(SourceForeignReader::new(reg, project, src, None)))
            }
            None => app,
        }
    } else {
        reg.with_local_peers(App::only_cached(index, project.id.clone()))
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
    let server = backend.server().clone();
    let backend = backend.for_command(TaskUid::generate());
    let app = reg.open_app(project, lock, Box::new(backend), None)?;
    let app = match project.source.as_deref() {
        Some(src) => app.with_foreign_reader(Arc::new(SourceForeignReader::new(
            reg,
            project,
            src,
            Some(server),
        ))),
        None => app,
    };
    Ok(OpenedProject { app, warnings })
}

struct SourceForeignReader {
    source_name: String,
    names: ProjectNames,
    index_path: PathBuf,
    filter: Option<ProjectFilter>,
    server: Option<RemoteServer>,
    project_ids_cache: Mutex<Option<Vec<String>>>,
    config_cache: Mutex<BTreeMap<String, ProjectConfig>>,
    snapshot_cache: Mutex<BTreeMap<String, ForeignProjectSnapshot>>,
}

impl SourceForeignReader {
    fn new(
        reg: &Registry,
        project: &Project,
        source_name: &str,
        server: Option<RemoteServer>,
    ) -> Self {
        let filter = reg.source(source_name).ok().and_then(|s| s.filter().ok());
        Self {
            source_name: source_name.to_string(),
            names: ProjectNames::new(reg, &project.id),
            index_path: reg.index_path(),
            filter,
            server,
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
        server: &RemoteServer,
        remote_id: &str,
    ) -> Result<RemoteBackend, AppError> {
        let id = format!("{}/{remote_id}", self.source_name);
        Ok(client_messages(
            server.project(remote_id)?,
            &self.names,
            &id,
        ))
    }

    fn project_ids_cached(&self, server: &RemoteServer) -> Result<Vec<String>, AppError> {
        if let Some(cached) = self
            .project_ids_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Ok(cached);
        }
        let ids = server.project_ids()?;
        *self
            .project_ids_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(ids.clone());
        Ok(ids)
    }

    fn load_config_cached(
        &self,
        server: &RemoteServer,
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
        let cfg = self.remote_project(server, remote_id)?.load_project()?;
        self.config_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(remote_id.to_string(), cfg.clone());
        Ok(cfg)
    }

    fn cached_prefix(index: Option<&SqliteIndex>, full_id: &str) -> Option<String> {
        let toml_src = index?.cached_project_config(full_id).ok().flatten()?;
        parse_project_config(&toml_src, Path::new("project.toml"))
            .ok()
            .map(|c| c.prefix)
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
        let Some(server) = &self.server else {
            return false;
        };
        self.project_ids_cached(server)
            .is_ok_and(|ids| ids.iter().any(|id| !self.allowed(id)))
    }

    fn lookup_transfer(
        &self,
        project_id: &str,
        key: &TaskKey,
    ) -> Result<Option<RemoteTransferLookup>, AppError> {
        let Some(server) = &self.server else {
            return Ok(None);
        };
        let Some(remote_id) = project_id.strip_prefix(&format!("{}/", self.source_name)) else {
            return Ok(None);
        };
        if !self.allowed(remote_id) {
            return Ok(None);
        }
        Ok(self
            .remote_project(server, remote_id)?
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
            .map(|id| ForeignProjectInfo {
                prefix: Self::cached_prefix(index.as_ref(), &id),
                id,
                is_local: false,
                is_served: true,
            })
            .collect())
    }

    fn other_project_ids(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
        let Some(server) = &self.server else {
            return self.cached_source_projects();
        };
        let remote_ids = self.project_ids_cached(server)?;
        Ok(remote_ids
            .into_iter()
            .filter(|remote_id| self.allowed(remote_id))
            .map(|remote_id| ForeignProjectInfo {
                id: format!("{}/{remote_id}", self.source_name),
                prefix: None,
                is_local: false,
                is_served: true,
            })
            .collect())
    }

    fn other_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
        let Some(server) = &self.server else {
            return self.cached_source_projects();
        };
        let index = if self.index_path.exists() {
            Some(SqliteIndex::open(&self.index_path)?)
        } else {
            None
        };
        let remote_ids = self.project_ids_cached(server)?;
        let mut out = Vec::new();
        for remote_id in remote_ids {
            if !self.allowed(&remote_id) {
                continue;
            }
            let full_id = format!("{}/{remote_id}", self.source_name);
            let prefix = match Self::cached_prefix(index.as_ref(), &full_id) {
                Some(p) => Some(p),
                None => self
                    .load_config_cached(server, &remote_id)
                    .ok()
                    .map(|c| c.prefix),
            };
            out.push(ForeignProjectInfo {
                id: full_id,
                prefix,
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
        let server = self
            .server
            .as_ref()
            .ok_or_else(|| BackendError::Io(format!("no server connection for `{project_id}`")))?;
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
        let backend = self.remote_project(server, remote_id)?;
        let cfg = self.load_config_cached(server, remote_id)?;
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
