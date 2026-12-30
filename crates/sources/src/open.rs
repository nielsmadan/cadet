use crate::{OpenError, ProjectNames, ServerKeys, SourceError, credentials};
use cadet_app::{App, AppError, ForeignProjectInfo, ForeignProjectReader, ForeignProjectSnapshot};
use cadet_backend_remote::{RemoteBackend, RemoteServer};
use cadet_core::{
    Backend, BackendError, ChangeSet, DependencyAuthority, ProjectConfig, RemoteTransferLookup,
    Task, TaskKey, TaskUid,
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
    pub remote: Option<RemoteBackend>,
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
        App::only_cached(index, project.id.clone())
            .with_foreign_reader(Arc::new(ClientLocalForeignReader::new(reg, false)))
    };
    Ok(Some(app))
}

pub fn open_local_markdown_read_only(
    reg: &Registry,
    project: &Project,
    lock: &File,
) -> Result<Option<App>, OpenError> {
    Ok(reg
        .open_local_markdown_read_only(project, lock)?
        .map(|app| app.with_foreign_reader(Arc::new(ClientLocalForeignReader::new(reg, true)))))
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
        let app = reg
            .open_local_app(project, lock)?
            .with_foreign_reader(Arc::new(ClientLocalForeignReader::new(reg, true)));
        return Ok(OpenedProject {
            app,
            remote: None,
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
    let remote_handle = backend.clone();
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
    Ok(OpenedProject {
        app,
        remote: Some(remote_handle),
        warnings,
    })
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
                prefix_aliases: Vec::new(),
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
            let (prefix, prefix_aliases) = match Self::cached_prefixes(index.as_ref(), &full_id) {
                Some((p, a)) => (Some(p), a),
                None => self
                    .load_config_cached(server, &remote_id)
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

struct ClientLocalForeignReader {
    local: Arc<dyn ForeignProjectReader>,
    reg: Registry,
    names: ProjectNames,
    index_path: PathBuf,
    allow_network: bool,
    source_servers: Mutex<BTreeMap<String, Result<RemoteServer, String>>>,
    source_project_ids: Mutex<BTreeMap<String, Result<Vec<String>, String>>>,
    remote_backends: Mutex<BTreeMap<String, Result<RemoteBackend, String>>>,
    config_cache: Mutex<BTreeMap<String, ProjectConfig>>,
    snapshot_cache: Mutex<BTreeMap<String, ForeignProjectSnapshot>>,
    warnings: Mutex<Vec<String>>,
}

impl ClientLocalForeignReader {
    fn new(reg: &Registry, allow_network: bool) -> Self {
        Self {
            local: reg.local_foreign_reader(None),
            reg: reg.clone(),
            names: ProjectNames::all(reg),
            index_path: reg.index_path(),
            allow_network,
            source_servers: Mutex::new(BTreeMap::new()),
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

    fn source_server(&self, source_name: &str) -> Result<RemoteServer, AppError> {
        self.require_network(&format!("source `{source_name}`"))?;
        if let Some(cached) = self
            .source_servers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(source_name)
            .cloned()
        {
            return cached.map_err(|msg| BackendError::Unavailable(msg).into());
        }
        let res = (|| -> Result<RemoteServer, String> {
            let config = self.reg.source(source_name)?;
            let token = credentials::resolve_source_token(
                &self.reg.root,
                source_name,
                &config.url,
                config.token_env.as_deref(),
            )
            .map_err(|err| err.to_string())?;
            let mut warnings = token.warnings.clone();
            warnings.extend(credentials::insecure_url_warning(&config.url));
            self.push_warnings(warnings);
            RemoteServer::new(&config.url, token.value).map_err(|err| err.to_string())
        })();
        self.source_servers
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
        let res = self.source_server(source_name).and_then(|server| {
            server.project_ids().map_err(|err| {
                BackendError::Unavailable(SourceError::from_backend(source_name, &err).to_string())
                    .into()
            })
        });
        let stored = res.as_ref().map(Clone::clone).map_err(ToString::to_string);
        self.source_project_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(source_name.to_string(), stored);
        res
    }

    fn standalone_remote(&self, project_id: &str) -> Result<RemoteBackend, AppError> {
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
        let res = (|| -> Result<RemoteBackend, String> {
            let project = self
                .reg
                .find(project_id)
                .filter(|p| p.backend == BackendKind::Remote)
                .ok_or_else(|| format!("remote project `{project_id}` is not registered"))?;
            open_remote(&self.reg, project)
                .map(|opened| {
                    self.push_warnings(opened.warnings);
                    opened.backend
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
    ) -> Result<(RemoteBackend, Option<String>), AppError> {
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
        let server = self.source_server(src)?;
        let backend = client_messages(server.project(remote_id)?, &self.names, project_id);
        Ok((backend, Some(src.to_string())))
    }

    fn load_remote_config_cached(
        &self,
        project_id: &str,
        backend: &RemoteBackend,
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
                Some(idx) => idx.listing(&source.name, &config.url)?,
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
                match self
                    .standalone_remote(&project.id)
                    .and_then(|backend| self.load_remote_config_cached(&project.id, &backend, None))
                {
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
                            self.load_remote_config_cached(&full_id, &backend, src.as_deref())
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
        let cfg = self.load_remote_config_cached(project_id, &backend, source_name.as_deref())?;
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
