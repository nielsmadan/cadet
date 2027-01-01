use super::{
    BoxFuture, DeleteIntent, ProjectRecord, ScanResult, Storage, StorageError, TaskWithPriorities,
    WriteIntent, Written,
};
use crate::config::ProjectCreation;
use cadet_app::{
    App, AppError, ClientDelete, ClientWrite, RemoteUndoOutcome, RemoteUndoPreview,
    RemoteUndoRefusal, RemoteUndoStatus, TransferDestination,
};
use cadet_core::{BackendError, Priorities, ProjectConfig, Revision, Task, TaskKey, TaskUid};
use cadet_registry::{BackendKind, FilterDecision, Project, ProjectFilter, Registry};
use cadet_remote_protocol::{
    StorageKind, TaskDto, TransferHopDto, TransferLookupResponse, validate_new_project_id,
    validate_project_id,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

const LOCAL_ONLY: &str = "this server serves projects configured on its own machine — change \
                          their configuration there";
const CREATION_DISABLED: &str = "no such project is served here, and creating projects from a \
                                 client is disabled on this server — enable \
                                 `allow_project_creation` with `projects_dir` in server.toml, \
                                 or create the project on the server's machine";

// JavaScript and JSON tooling represents integers exactly only up to 53 bits.
const VERSION_MASK: u64 = (1 << 53) - 1;

struct ServedState {
    next_ticket: u64,
    stored_ticket: u64,
    missing: bool,
    registry: Arc<Registry>,
    served: Arc<BTreeSet<String>>,
    last_unservable: BTreeMap<String, String>,
    last_unmatched_excludes: BTreeSet<String>,
    last_overlaps: Vec<(String, String)>,
    last_reload_error: Option<String>,
}

#[derive(Debug)]
enum ReloadError {
    ConfigUnavailable(String),
    Other(StorageError),
}

impl ReloadError {
    fn into_storage_error(self) -> StorageError {
        match self {
            Self::ConfigUnavailable(msg) => StorageError::Unavailable(msg),
            Self::Other(err) => err,
        }
    }
}

struct LoadedSnapshot {
    registry: Arc<Registry>,
    served: Arc<BTreeSet<String>>,
    unservable: BTreeMap<String, String>,
    unmatched_excludes: BTreeSet<String>,
    overlaps: Vec<(String, String)>,
}

#[derive(Clone)]
pub struct ConfiguredStorage {
    home: Arc<Path>,
    filter: Arc<ProjectFilter>,
    project_creation: Option<Arc<Path>>,
    state: Arc<Mutex<ServedState>>,
    logged_incomplete: Arc<Mutex<BTreeMap<String, Vec<String>>>>,
}

fn storage_kind(backend: BackendKind) -> Option<StorageKind> {
    match backend {
        BackendKind::Markdown => Some(StorageKind::Markdown),
        BackendKind::LocalDb => Some(StorageKind::Sqlite),
        BackendKind::Remote => None,
    }
}

fn unservable_reason(project: &Project) -> Option<String> {
    if project.backend == BackendKind::Remote {
        return Some("it is a remote project".into());
    }
    if !project.path.as_ref().is_some_and(|path| path.is_absolute()) {
        return Some("its path is not absolute".into());
    }
    validate_project_id(&project.id).err()
}

fn select_live_projects(
    registry: &Registry,
    filter: &ProjectFilter,
) -> (BTreeSet<String>, BTreeMap<String, String>) {
    let mut served = BTreeSet::new();
    let mut unservable = BTreeMap::new();
    for project in registry
        .projects
        .iter()
        .filter(|project| filter.matches(&project.id))
    {
        match unservable_reason(project) {
            Some(reason) => {
                unservable.insert(project.id.clone(), reason);
            }
            None => {
                served.insert(project.id.clone());
            }
        }
    }
    (served, unservable)
}

fn find_unmatched_excludes(registry: &Registry, filter: &ProjectFilter) -> BTreeSet<String> {
    filter
        .exclude
        .iter()
        .filter(|pat| !registry.projects.iter().any(|p| pat.matches(&p.id)))
        .map(|pat| pat.as_str().to_string())
        .collect()
}

fn resolved_store_path(project: &Project) -> Option<PathBuf> {
    project
        .place()
        .map(|place| place.store)
        .or_else(|| project.path.clone())
}

fn find_overlapping_stores(
    registry: &Registry,
    served: &BTreeSet<String>,
) -> Vec<(String, String)> {
    let shared: Vec<(&Project, PathBuf)> = registry
        .projects
        .iter()
        .filter(|p| served.contains(&p.id))
        .filter_map(|p| resolved_store_path(p).map(|store| (p, store)))
        .collect();
    let unshared: Vec<(&Project, PathBuf)> = registry
        .projects
        .iter()
        .filter(|p| !served.contains(&p.id) && p.backend != BackendKind::Remote)
        .filter_map(|p| resolved_store_path(p).map(|store| (p, store)))
        .collect();
    let mut overlaps = Vec::new();
    for (s_proj, s_store) in &shared {
        for (u_proj, u_store) in &unshared {
            let same_store = u_store == s_store;
            let nested_in_shared_folder = s_proj.backend == BackendKind::Markdown
                && u_proj.backend == BackendKind::Markdown
                && u_store.starts_with(s_store);
            if same_store || nested_in_shared_folder {
                overlaps.push((s_proj.id.clone(), u_proj.id.clone()));
            }
        }
    }
    overlaps.sort();
    overlaps.dedup();
    overlaps
}

struct StartupSelection {
    served: BTreeSet<String>,
    unservable: BTreeMap<String, String>,
    unmatched_excludes: BTreeSet<String>,
    overlaps: Vec<(String, String)>,
}

fn select_projects_at_startup(
    registry: &Registry,
    filter: &ProjectFilter,
) -> Result<StartupSelection, String> {
    let (served, unservable) = select_live_projects(registry, filter);
    for (id, reason) in &unservable {
        tracing::warn!(project = %id, reason, "project not served");
    }
    if let Some(patterns) = &filter.projects {
        for pattern in patterns {
            if pattern.is_wildcard() {
                if !served.iter().any(|id| pattern.matches(id)) {
                    tracing::warn!(
                        pattern = %pattern.as_str(),
                        "project pattern matched no served project"
                    );
                }
                continue;
            }
            let id = pattern.as_str();
            let project = registry
                .find(id)
                .ok_or_else(|| format!("cannot serve `{id}`: no such project is configured"))?;
            if !filter.matches(&project.id) {
                tracing::warn!(
                    project = %id,
                    "project in `projects` is excluded by `exclude`"
                );
            } else if let Some(reason) = unservable_reason(project) {
                return Err(format!("cannot serve `{id}`: {reason}"));
            }
        }
    }
    let unmatched_excludes = find_unmatched_excludes(registry, filter);
    for pattern in &unmatched_excludes {
        tracing::warn!(
            pattern = %pattern,
            "exclude pattern matched no configured project"
        );
    }
    let overlaps = find_overlapping_stores(registry, &served);
    for (shared, unshared) in &overlaps {
        tracing::warn!(
            shared = %shared,
            unshared = %unshared,
            "unshared project lies inside or shares the store of a shared project; its tasks may be visible through the shared project"
        );
    }
    Ok(StartupSelection {
        served,
        unservable,
        unmatched_excludes,
        overlaps,
    })
}

fn config_version(location: &str, config_toml: &str) -> i64 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&(location.len() as u64).to_le_bytes());
    hasher.update(location.as_bytes());
    hasher.update(config_toml.as_bytes());
    let mut head = [0; 8];
    head.copy_from_slice(&hasher.finalize().as_bytes()[..8]);
    (u64::from_le_bytes(head) & VERSION_MASK) as i64
}

fn snapshot_hash(
    location: &str,
    tasks: &[Task],
    priorities: &Priorities,
    hidden_sub_task_uids: &BTreeSet<TaskUid>,
    sub_tasks_incomplete: bool,
    sub_task_projects: &[String],
) -> Result<String, StorageError> {
    let tasks: Vec<TaskDto> = tasks
        .iter()
        .map(|task| {
            TaskDto::from_task(task, priorities)
                .with_hidden_sub_tasks(hidden_sub_task_uids.contains(&task.uid))
        })
        .collect();
    let body = if !sub_tasks_incomplete && sub_task_projects.is_empty() {
        serde_json::to_vec(&(location, tasks))
    } else {
        serde_json::to_vec(&(location, tasks, sub_tasks_incomplete, sub_task_projects))
    }
    .map_err(|err| StorageError::Internal(err.to_string()))?;
    Ok(blake3::hash(&body).to_hex().to_string())
}

fn unavailable(project: &str, message: &str, detail: impl std::fmt::Display) -> StorageError {
    tracing::warn!(project, error = %detail, "{message}");
    StorageError::Unavailable(message.into())
}

fn remote_undo_error(project: &str, err: RemoteUndoRefusal) -> StorageError {
    match err {
        RemoteUndoRefusal::Unavailable(msg) => {
            tracing::warn!(project, error = %msg, "remote undo unavailable");
            StorageError::Unavailable(msg)
        }
        RemoteUndoRefusal::CommandNotFound => StorageError::Conflict(
            "nothing to undo — no recorded change of yours was found in this project".into(),
        ),
        other => StorageError::Conflict(other.to_string()),
    }
}

fn app_error(project: &str, uid: Option<&TaskUid>, err: AppError) -> StorageError {
    match err {
        AppError::Refused(message)
        | AppError::Dependency(message)
        | AppError::Backend(BackendError::Refused(message)) => StorageError::Conflict(message),
        AppError::TransferCheckFailed {
            client_message,
            log_detail,
        } => {
            tracing::warn!(project, detail = %log_detail, "transfer check blocked");
            StorageError::Conflict(client_message)
        }
        err @ AppError::ClaimConflict => StorageError::Conflict(err.to_string()),
        AppError::Core(err) => StorageError::BadRequest(err.to_string()),
        err @ AppError::Incomplete(_) => unavailable(project, &err.to_string(), "incomplete scan"),
        err @ AppError::KeySpaceExhausted { .. } => {
            StorageError::KeySpaceExhausted(err.to_string())
        }
        AppError::Backend(BackendError::RevisionMismatch) => StorageError::RevisionMismatch,
        AppError::Backend(BackendError::NotFound) => {
            StorageError::NotFound(uid.map(TaskUid::as_str).unwrap_or_default().to_string())
        }
        AppError::Backend(BackendError::UnsafeOwnership(reason)) => {
            StorageError::UnsafeOwnership(reason)
        }
        AppError::Busy => unavailable(
            project,
            "the project is busy — try again",
            "parent-links lock timed out or peer project busy",
        ),
        AppError::Backend(BackendError::ProjectBusy) => unavailable(
            project,
            "the project is busy — try again",
            "project folder lock timed out",
        ),
        AppError::Backend(err @ BackendError::Malformed { .. }) => {
            tracing::warn!(project, error = %err, "malformed task file");
            StorageError::Conflict(
                "the task's file is malformed — repair it on the machine that stores this project"
                    .into(),
            )
        }
        AppError::Backend(err @ BackendError::MalformedHighWater { .. }) => {
            tracing::warn!(project, error = %err, "malformed high-water file");
            StorageError::Conflict(
                "the project's high-water file is malformed — repair it on the machine that stores this project"
                    .into(),
            )
        }
        err => unavailable(project, "the project's store is unavailable", err),
    }
}

struct SnapshotData {
    tasks: Vec<Task>,
    cursor: String,
    seq: i64,
    complete: bool,
    priorities: Priorities,
    hidden_sub_task_uids: BTreeSet<TaskUid>,
    sub_tasks_incomplete: bool,
    sub_task_projects: Vec<String>,
}

struct Served<'a> {
    registry: Registry,
    project: Project,
    lock: &'a File,
    served: &'a std::collections::BTreeSet<String>,
    logged_incomplete: &'a Mutex<BTreeMap<String, Vec<String>>>,
}

impl Served<'_> {
    fn config(&self) -> Result<(String, i64), StorageError> {
        let id = &self.project.id;
        let failed =
            |err: String| unavailable(id, "the project's configuration cannot be read", err);
        let path = self
            .project
            .config_path()
            .ok_or_else(|| failed("no config path".into()))?;
        let toml = self
            .project
            .read_config()
            .map_err(|err| failed(format!("{}: {err}", path.display())))?;
        ProjectConfig::parse(&toml).map_err(|err| failed(format!("{}: {err}", path.display())))?;
        let version = config_version(&self.project.location(), &toml);
        Ok((toml, version))
    }

    fn currently_served(&self) -> BTreeSet<String> {
        self.served
            .iter()
            .filter(|id| {
                self.registry
                    .find(id)
                    .is_some_and(|p| unservable_reason(p).is_none())
            })
            .cloned()
            .collect()
    }

    fn open(&self) -> Result<App, StorageError> {
        self.config()?;
        let live_served = self.currently_served();
        self.registry
            .open_local_app_with_served(&self.project, self.lock, Some(&live_served))
            .map_err(|err| app_error(&self.project.id, None, err))
    }

    fn with_reconciled<T>(
        &self,
        uid: Option<&TaskUid>,
        action: impl FnOnce(&App) -> Result<T, AppError>,
    ) -> Result<T, StorageError> {
        let app = self.open()?;
        let now = jiff::Timestamp::now().as_millisecond();
        let result = app
            .reconcile_completely(now)
            .and_then(|()| action(&app))
            .map_err(|err| app_error(&self.project.id, uid, err));
        let (unreadable, unmaterialised) = app.drain_incomplete_paths();
        let mut incomplete_warnings = Vec::new();
        for rel in unreadable {
            let full = Path::new(&self.project.location())
                .join(rel)
                .display()
                .to_string();
            incomplete_warnings.push(format!("incomplete scan: could not read {full}"));
        }
        for rel in unmaterialised {
            let full = Path::new(&self.project.location())
                .join(rel)
                .display()
                .to_string();
            incomplete_warnings.push(format!("incomplete scan: not downloaded yet: {full}"));
        }
        for held in app.drain_held_writes() {
            let full = Path::new(&self.project.location())
                .join(held.path)
                .display()
                .to_string();
            incomplete_warnings.push(format!("could not write {full}: {}", held.reason));
        }
        for warning in app.drain_warnings() {
            tracing::warn!(project = %self.project.id, "{warning}");
        }
        incomplete_warnings.sort();
        let mut logged = self
            .logged_incomplete
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev = logged.get(&self.project.id);
        if prev != Some(&incomplete_warnings) {
            for warning in &incomplete_warnings {
                tracing::warn!(project = %self.project.id, "{warning}");
            }
            if incomplete_warnings.is_empty() {
                logged.remove(&self.project.id);
            } else {
                logged.insert(self.project.id.clone(), incomplete_warnings);
            }
        }
        result
    }

    fn snapshot(&self, app: &App) -> Result<SnapshotData, StorageError> {
        let failed = |err| app_error(&self.project.id, None, err);
        let priorities = app.load_project().map_err(failed)?.priorities;
        let tasks = app.reconciled_tasks().map_err(failed)?;
        let live_served = self.currently_served();
        let (hidden_sub_task_uids, sub_tasks_incomplete, sub_task_projects) = app
            .server_scan_sub_task_info(&tasks, &live_served)
            .map_err(failed)?;
        let hash = snapshot_hash(
            &self.project.location(),
            &tasks,
            &priorities,
            &hidden_sub_task_uids,
            sub_tasks_incomplete,
            &sub_task_projects,
        )?;
        let seq = app.record_snapshot(&hash).map_err(failed)?;
        let complete = !app.scan_incomplete();
        Ok(SnapshotData {
            tasks,
            cursor: format!("snapshot:{hash}"),
            seq,
            complete,
            priorities,
            hidden_sub_task_uids,
            sub_tasks_incomplete,
            sub_task_projects,
        })
    }

    // The write has landed, so nothing after it may turn the answer into a failure.
    fn written(&self, app: &App) -> Written {
        let seq = match self.snapshot(app) {
            Ok(snap) => snap.seq,
            Err(err) => {
                tracing::warn!(project = %self.project.id, error = %err, "change not recorded");
                app.change_seq().unwrap_or_default()
            }
        };
        Written {
            seq,
            unrecorded: app.left_unrecorded(),
        }
    }

    fn record(&self) -> Result<ProjectRecord, StorageError> {
        let (config_toml, config_version) = self.config()?;
        let change_seq = self
            .open()?
            .change_seq()
            .map_err(|err| app_error(&self.project.id, None, err))?;
        Ok(ProjectRecord {
            id: self.project.id.clone(),
            config_toml,
            config_version,
            change_seq,
            not_shared_reason: None,
            storage: storage_kind(self.project.backend),
            supports_remote_undo: self.project.backend == BackendKind::Markdown,
        })
    }
}

struct CancelOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

struct CreatedDirCleanup {
    config_file: Option<PathBuf>,
    dir: Option<PathBuf>,
}

impl CreatedDirCleanup {
    fn new() -> Self {
        Self {
            config_file: None,
            dir: None,
        }
    }

    fn disarm(&mut self) {
        self.config_file = None;
        self.dir = None;
    }

    fn cleanup_now(&mut self) {
        if let Some(file) = self.config_file.take()
            && let Err(err) = std::fs::remove_file(&file)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                path = %file.display(),
                error = %err,
                "failed to clean up project.toml after refused creation"
            );
        }
        if let Some(dir) = self.dir.take()
            && let Err(err) = std::fs::remove_dir(&dir)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                path = %dir.display(),
                error = %err,
                "failed to clean up project directory after refused creation"
            );
        }
    }
}

impl Drop for CreatedDirCleanup {
    fn drop(&mut self) {
        self.cleanup_now();
    }
}

fn validate_confined_project_id(id: &str) -> Result<(), StorageError> {
    validate_new_project_id(id).map_err(StorageError::BadRequest)?;
    let mut components = Path::new(id).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(StorageError::BadRequest(format!(
            "invalid project id `{id}`"
        ))),
    }
}

impl ConfiguredStorage {
    pub fn open(home: PathBuf, allowed: Option<&[String]>) -> Result<Self, String> {
        let filter = ProjectFilter::parse(allowed, None)?;
        Self::open_with_options(home, filter, None)
    }

    pub fn open_with_filter(home: PathBuf, filter: ProjectFilter) -> Result<Self, String> {
        Self::open_with_options(home, filter, None)
    }

    pub fn open_with_options(
        home: PathBuf,
        filter: ProjectFilter,
        project_creation: Option<ProjectCreation>,
    ) -> Result<Self, String> {
        let registry = Registry::load_existing(home.clone()).map_err(|err| err.to_string())?;
        let startup = select_projects_at_startup(&registry, &filter)?;
        Ok(Self {
            home: Arc::from(home),
            filter: Arc::new(filter),
            project_creation: project_creation.map(|c| Arc::from(c.root)),
            state: Arc::new(Mutex::new(ServedState {
                next_ticket: 0,
                stored_ticket: 0,
                missing: false,
                registry: Arc::new(registry),
                served: Arc::new(startup.served),
                last_unservable: startup.unservable,
                last_unmatched_excludes: startup.unmatched_excludes,
                last_overlaps: startup.overlaps,
                last_reload_error: None,
            })),
            logged_incomplete: Arc::default(),
        })
    }

    fn create_configured_project(
        &self,
        id: String,
        config_toml: String,
        force: bool,
    ) -> Result<ProjectRecord, StorageError> {
        let Some(projects_root) = &self.project_creation else {
            return Err(StorageError::Conflict(CREATION_DISABLED.into()));
        };
        validate_confined_project_id(&id)?;
        let cfg = ProjectConfig::parse(&config_toml)
            .map_err(|e| StorageError::BadRequest(e.to_string()))?;
        if cfg.id != id {
            return Err(StorageError::BadRequest(format!(
                "config project id `{}` does not match `{id}`",
                cfg.id
            )));
        }
        let prefix = cfg.prefix.trim();

        let not_shared_reason = match self.filter.decision(&id) {
            FilterDecision::Included => None,
            FilterDecision::Excluded { .. } if !force => {
                return Err(StorageError::Conflict(format!(
                    "project `{id}` is excluded by the server's `exclude` setting in server.toml — pass --force to create it anyway"
                )));
            }
            FilterDecision::NotIncluded if !force => {
                return Err(StorageError::Conflict(format!(
                    "project `{id}` does not match the server's `projects` setting in server.toml — pass --force to create it anyway"
                )));
            }
            FilterDecision::Excluded { .. } => {
                Some("the server's `exclude` setting in server.toml".into())
            }
            FilterDecision::NotIncluded => {
                Some("the server's `projects` setting in server.toml".into())
            }
        };

        let canonical_root = std::fs::canonicalize(projects_root).map_err(|err| {
            tracing::warn!(
                projects_dir = %projects_root.display(),
                error = %err,
                "configured projects_dir cannot be resolved"
            );
            StorageError::Unavailable("the server's folder for new projects is unavailable".into())
        })?;
        if !canonical_root.is_dir() {
            tracing::warn!(
                projects_dir = %canonical_root.display(),
                "configured projects_dir is not a directory"
            );
            return Err(StorageError::Unavailable(
                "the server's folder for new projects is unavailable".into(),
            ));
        }
        let target_dir = canonical_root.join(&id);
        if target_dir.parent() != Some(canonical_root.as_path())
            || target_dir.file_name().and_then(|n| n.to_str()) != Some(id.as_str())
        {
            return Err(StorageError::BadRequest(format!(
                "invalid project id `{id}`"
            )));
        }

        let project_lock =
            cadet_registry::lock_project(&self.home, &id, |_| {}).map_err(|err| {
                match err.kind() {
                    std::io::ErrorKind::TimedOut => {
                        unavailable(&id, "the project is busy — try again", err)
                    }
                    _ => unavailable(&id, "the project cannot be locked", err),
                }
            })?;

        let mut reg = Registry::load_existing(self.home.to_path_buf()).map_err(|err| {
            tracing::warn!(
                home = %self.home.display(),
                error = %err,
                "could not read server's Cadet home config before creating project"
            );
            StorageError::Unavailable("the server's project configuration cannot be read".into())
        })?;

        let cleanup = RefCell::new(CreatedDirCleanup::new());
        let storage_err: RefCell<Option<StorageError>> = RefCell::new(None);
        let update_result = reg.update_with_rollback(
            |current| {
                if let Err(err) = self.home.join("config.toml").symlink_metadata() {
                    tracing::warn!(
                        home = %self.home.display(),
                        error = %err,
                        "server's Cadet home config is missing"
                    );
                    *storage_err.borrow_mut() = Some(StorageError::Unavailable(
                        "the server's project configuration cannot be read".into(),
                    ));
                    return Err(String::new());
                }
                if current.find(&id).is_some() {
                    *storage_err.borrow_mut() = Some(StorageError::Conflict(format!(
                        "project `{id}` already exists on this server"
                    )));
                    return Err(String::new());
                }
                if current.projects.iter().any(|p| {
                    p.place().is_some_and(|pl| {
                        pl.store == target_dir
                            || (p.backend == BackendKind::Markdown
                                && (target_dir.starts_with(&pl.store)
                                    || pl.store.starts_with(&target_dir)))
                    })
                }) {
                    *storage_err.borrow_mut() = Some(StorageError::Conflict(format!(
                        "a folder for project `{id}` overlaps an existing project on this server"
                    )));
                    return Err(String::new());
                }
                match std::fs::symlink_metadata(&target_dir) {
                    Ok(_) => {
                        *storage_err.borrow_mut() = Some(StorageError::Conflict(format!(
                            "a folder for project `{id}` already exists on this server"
                        )));
                        return Err(String::new());
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => {
                        tracing::warn!(
                            path = %target_dir.display(),
                            error = %err,
                            "could not inspect target project folder"
                        );
                        *storage_err.borrow_mut() = Some(StorageError::Unavailable(
                            "the server's folder for new projects is unavailable".into(),
                        ));
                        return Err(String::new());
                    }
                }
                // Client-only remote entries are not server stores; fail closed if any local store is unreadable.
                let mut known_owner: Option<String> = None;
                let mut unreadable_local: Vec<(String, String)> = Vec::new();
                for project in current
                    .projects
                    .iter()
                    .filter(|p| p.source.is_none() && p.backend != BackendKind::Remote)
                {
                    match cadet_registry::load_project_config(project) {
                        Ok((other_cfg, _)) => {
                            if other_cfg.has_prefix_ignore_case(prefix) {
                                known_owner = Some(project.id.clone());
                                break;
                            }
                        }
                        Err(err) => {
                            unreadable_local.push((project.id.clone(), err.to_string()));
                        }
                    }
                }
                if let Some(other) = known_owner {
                    let other_is_served = self.filter.matches(&other)
                        && current
                            .find(&other)
                            .is_some_and(|p| unservable_reason(p).is_none());
                    let msg = if other_is_served {
                        format!(
                            "prefix `{prefix}` is already used by project `{other}` on this server — pass --prefix to choose another"
                        )
                    } else {
                        format!(
                            "prefix `{prefix}` is already in use on this server — pass --prefix to choose another"
                        )
                    };
                    *storage_err.borrow_mut() = Some(StorageError::Conflict(msg));
                    return Err(String::new());
                }
                if !unreadable_local.is_empty() {
                    for (other_id, reason) in &unreadable_local {
                        tracing::warn!(
                            project = %id,
                            unreadable_project = %other_id,
                            error = %reason,
                            "refusing remote project creation because a local project's config cannot be read to verify prefix uniqueness"
                        );
                    }
                    *storage_err.borrow_mut() = Some(StorageError::Unavailable(
                        "cannot verify prefix uniqueness while another project on this server is unreadable — check the server log and try again"
                            .into(),
                    ));
                    return Err(String::new());
                }
                if let Err(err) = std::fs::create_dir(&target_dir) {
                    if err.kind() == std::io::ErrorKind::AlreadyExists {
                        *storage_err.borrow_mut() = Some(StorageError::Conflict(format!(
                            "a folder for project `{id}` already exists on this server"
                        )));
                    } else {
                        tracing::warn!(
                            path = %target_dir.display(),
                            error = %err,
                            "could not create project folder"
                        );
                        *storage_err.borrow_mut() = Some(StorageError::Unavailable(
                            "could not create the project folder on the server".into(),
                        ));
                    }
                    return Err(String::new());
                }
                cleanup.borrow_mut().dir = Some(target_dir.clone());

                let canonical_target = match std::fs::canonicalize(&target_dir) {
                    Ok(path) if path.parent() == Some(canonical_root.as_path()) => path,
                    Ok(path) => {
                        tracing::warn!(
                            path = %path.display(),
                            root = %canonical_root.display(),
                            "created project folder resolved outside projects_dir"
                        );
                        *storage_err.borrow_mut() = Some(StorageError::BadRequest(format!(
                            "invalid project id `{id}`"
                        )));
                        return Err(String::new());
                    }
                    Err(err) => {
                        tracing::warn!(
                            path = %target_dir.display(),
                            error = %err,
                            "could not resolve created project folder"
                        );
                        *storage_err.borrow_mut() = Some(StorageError::Unavailable(
                            "could not verify the project folder on the server".into(),
                        ));
                        return Err(String::new());
                    }
                };

                let config_path = canonical_target.join("project.toml");
                let mut file = match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&config_path)
                {
                    Ok(file) => file,
                    Err(err) => {
                        tracing::warn!(
                            path = %config_path.display(),
                            error = %err,
                            "could not create project.toml"
                        );
                        *storage_err.borrow_mut() = Some(StorageError::Unavailable(
                            "could not write the project configuration on the server".into(),
                        ));
                        return Err(String::new());
                    }
                };
                cleanup.borrow_mut().config_file = Some(config_path.clone());
                if let Err(err) = file
                    .write_all(config_toml.as_bytes())
                    .and_then(|()| file.sync_all())
                {
                    tracing::warn!(
                        path = %config_path.display(),
                        error = %err,
                        "could not write project.toml"
                    );
                    *storage_err.borrow_mut() = Some(StorageError::Unavailable(
                        "could not write the project configuration on the server".into(),
                    ));
                    return Err(String::new());
                }
                drop(file);

                if current.default.is_none() {
                    current.default = Some(id.clone());
                }
                current.upsert_project(Project {
                    id: id.clone(),
                    path: Some(canonical_target.clone()),
                    place: None,
                    backend: BackendKind::Markdown,
                    url: None,
                    remote_project: None,
                    token_env: None,
                    source: None,
                    dirs: Vec::new(),
                });
                Ok(canonical_target)
            },
            || {
                cleanup.borrow_mut().cleanup_now();
            },
        );

        let canonical_target = match update_result {
            Ok(target) => {
                cleanup.borrow_mut().disarm();
                target
            }
            Err(raw_err) => {
                drop(cleanup);
                drop(project_lock);
                return Err(storage_err.into_inner().unwrap_or_else(|| {
                    tracing::warn!(
                        project = %id,
                        error = %raw_err,
                        "could not save server's Cadet registry after creating project"
                    );
                    StorageError::Unavailable(
                        "could not save the server's project configuration".into(),
                    )
                }));
            }
        };
        drop(project_lock);

        let _ = self.current_state();
        tracing::info!(
            project = %id,
            shared = not_shared_reason.is_none(),
            "created configured project from client"
        );
        let location = format!("markdown:{}", canonical_target.to_string_lossy());
        let version = config_version(&location, &config_toml);
        Ok(ProjectRecord {
            id,
            config_toml,
            config_version: version,
            change_seq: 0,
            not_shared_reason,
            storage: Some(StorageKind::Markdown),
            supports_remote_undo: true,
        })
    }

    fn take_ticket(&self) -> u64 {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.next_ticket += 1;
        guard.next_ticket
    }

    fn load_snapshot(&self, loaded: std::io::Result<Registry>) -> std::io::Result<LoadedSnapshot> {
        let registry = loaded?;
        let (served, unservable) = select_live_projects(&registry, &self.filter);
        let unmatched_excludes = find_unmatched_excludes(&registry, &self.filter);
        let overlaps = find_overlapping_stores(&registry, &served);
        Ok(LoadedSnapshot {
            registry: Arc::new(registry),
            served: Arc::new(served),
            unservable,
            unmatched_excludes,
            overlaps,
        })
    }

    fn current_state(&self) -> Result<(Arc<Registry>, Arc<BTreeSet<String>>), ReloadError> {
        let ticket = self.take_ticket();
        let loaded = self.load_snapshot(Registry::load_existing(self.home.to_path_buf()));
        self.commit_reload(ticket, loaded)
    }

    fn commit_reload(
        &self,
        ticket: u64,
        loaded: std::io::Result<LoadedSnapshot>,
    ) -> Result<(Arc<Registry>, Arc<BTreeSet<String>>), ReloadError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let is_newer = ticket > guard.stored_ticket;
        match loaded {
            Ok(snapshot) => {
                if is_newer {
                    guard.stored_ticket = ticket;
                    if *snapshot.served != *guard.served {
                        let added: Vec<&str> = snapshot
                            .served
                            .difference(&guard.served)
                            .map(String::as_str)
                            .collect();
                        let removed: Vec<&str> = guard
                            .served
                            .difference(&snapshot.served)
                            .map(String::as_str)
                            .collect();
                        tracing::info!(
                            added = added.join(", "),
                            removed = removed.join(", "),
                            "shared projects changed"
                        );
                    }
                    if snapshot.unservable != guard.last_unservable {
                        for (id, reason) in &snapshot.unservable {
                            if guard.last_unservable.get(id) != Some(reason) {
                                tracing::warn!(project = %id, reason, "project not served");
                            }
                        }
                        guard.last_unservable = snapshot.unservable;
                    }
                    if snapshot.unmatched_excludes != guard.last_unmatched_excludes {
                        for pattern in snapshot
                            .unmatched_excludes
                            .difference(&guard.last_unmatched_excludes)
                        {
                            tracing::warn!(
                                pattern = %pattern,
                                "exclude pattern matched no configured project"
                            );
                        }
                        guard.last_unmatched_excludes = snapshot.unmatched_excludes;
                    }
                    if snapshot.overlaps != guard.last_overlaps {
                        for (shared, unshared) in &snapshot.overlaps {
                            if !guard
                                .last_overlaps
                                .iter()
                                .any(|(s, u)| s == shared && u == unshared)
                            {
                                tracing::warn!(
                                    shared = %shared,
                                    unshared = %unshared,
                                    "unshared project lies inside or shares the store of a shared project; its tasks may be visible through the shared project"
                                );
                            }
                        }
                        guard.last_overlaps = snapshot.overlaps;
                    }
                    if guard.last_reload_error.take().is_some() || guard.missing {
                        tracing::info!(
                            home = %self.home.display(),
                            "reloaded server's Cadet home after previous read error"
                        );
                    }
                    guard.missing = false;
                    guard.registry = Arc::clone(&snapshot.registry);
                    guard.served = Arc::clone(&snapshot.served);
                }
                Ok((snapshot.registry, snapshot.served))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let message = err.to_string();
                if is_newer {
                    guard.stored_ticket = ticket;
                    if guard.last_reload_error.as_deref() != Some(message.as_str()) {
                        tracing::warn!(
                            home = %self.home.display(),
                            error = %message,
                            "server's Cadet home config is missing; failing closed"
                        );
                        guard.last_reload_error = Some(message);
                    }
                    guard.missing = true;
                    guard.served = Arc::new(BTreeSet::new());
                }
                Err(ReloadError::ConfigUnavailable(
                    "the server's project configuration cannot be read".into(),
                ))
            }
            Err(err) => {
                if is_newer {
                    let message = err.to_string();
                    if guard.last_reload_error.as_deref() != Some(message.as_str()) {
                        let note = if guard.missing {
                            "could not reload server's Cadet home; failing closed"
                        } else {
                            "could not reload server's Cadet home; keeping previously shared projects"
                        };
                        tracing::warn!(
                            home = %self.home.display(),
                            error = %message,
                            "{note}"
                        );
                        guard.last_reload_error = Some(message);
                    }
                }
                if guard.missing {
                    return Err(ReloadError::ConfigUnavailable(
                        "the server's project configuration cannot be read".into(),
                    ));
                }
                Ok((Arc::clone(&guard.registry), Arc::clone(&guard.served)))
            }
        }
    }

    pub fn served(&self) -> impl Iterator<Item = String> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.served.iter().cloned().collect::<Vec<_>>().into_iter()
    }

    fn with_project<T>(
        &self,
        id: &str,
        action: impl FnOnce(Served<'_>) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        self.with_project_checked(id, None, true, action)
            .map_err(ReloadError::into_storage_error)
    }

    fn with_project_checked<T>(
        &self,
        id: &str,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
        check_before_lock: bool,
        action: impl FnOnce(Served<'_>) -> Result<T, StorageError>,
    ) -> Result<T, ReloadError> {
        let hidden = || ReloadError::Other(StorageError::ProjectNotFound(id.to_string()));
        if check_before_lock {
            let (_, initial_served) = self.current_state()?;
            if !initial_served.contains(id) {
                return Err(hidden());
            }
        }
        let lock = cadet_registry::lock_project(&self.home, id, |_| {}).map_err(|err| {
            ReloadError::Other(match err.kind() {
                std::io::ErrorKind::TimedOut => {
                    unavailable(id, "the project is busy — try again", err)
                }
                _ => unavailable(id, "the project cannot be locked", err),
            })
        })?;
        if cancelled.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
            return Err(ReloadError::Other(unavailable(
                id,
                "the client disconnected before the write started",
                "connection closed",
            )));
        }
        let (registry, served) = self.current_state()?;
        if !served.contains(id) {
            return Err(hidden());
        }
        let project = registry
            .find(id)
            .filter(|project| project.backend != BackendKind::Remote)
            .cloned()
            .ok_or_else(hidden)?;
        if let Some(reason) = unservable_reason(&project) {
            return Err(ReloadError::Other(unavailable(
                id,
                "the project's store is unavailable",
                reason,
            )));
        }
        action(Served {
            registry: (*registry).clone(),
            project,
            lock: &lock,
            served: &served,
            logged_incomplete: &self.logged_incomplete,
        })
        .map_err(ReloadError::Other)
    }

    fn run<'a, T: Send + 'static>(
        &self,
        action: impl FnOnce(Self) -> Result<T, StorageError> + Send + 'static,
    ) -> BoxFuture<'a, Result<T, StorageError>> {
        let storage = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || action(storage))
                .await
                .map_err(|err| StorageError::Internal(format!("storage task failed: {err}")))?
        })
    }

    fn on_project<'a, T: Send + 'static>(
        &self,
        id: &str,
        action: impl FnOnce(Served<'_>) -> Result<T, StorageError> + Send + 'static,
    ) -> BoxFuture<'a, Result<T, StorageError>> {
        let id = id.to_string();
        self.run(move |storage| storage.with_project(&id, action))
    }

    fn on_project_write<'a, T: Send + 'static>(
        &self,
        id: &str,
        action: impl FnOnce(Served<'_>) -> Result<T, StorageError> + Send + 'static,
    ) -> BoxFuture<'a, Result<T, StorageError>> {
        let storage = self.clone();
        let id = id.to_string();
        Box::pin(async move {
            let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let _guard = CancelOnDrop(std::sync::Arc::clone(&cancelled));
            tokio::task::spawn_blocking(move || {
                storage
                    .with_project_checked(&id, Some(&cancelled), true, action)
                    .map_err(ReloadError::into_storage_error)
            })
            .await
            .map_err(|err| StorageError::Internal(format!("storage task failed: {err}")))?
        })
    }
}

impl Storage for ConfiguredStorage {
    fn checks_operations(&self) -> bool {
        true
    }

    fn supports_transfer(&self) -> bool {
        true
    }

    fn check_transfer_readiness(
        &self,
        project_id: &str,
    ) -> BoxFuture<'_, Result<(), StorageError>> {
        self.on_project(project_id, move |served| {
            served.with_reconciled(None, |app| app.check_transfer_readiness_on_server())
        })
    }

    fn lookup_transfer(
        &self,
        project_id: &str,
        key: TaskKey,
    ) -> BoxFuture<'_, Result<Option<TransferLookupResponse>, StorageError>> {
        let project_for_log = project_id.to_string();
        self.on_project(project_id, move |served| {
            let resolved =
                match served.with_reconciled(None, |app| app.resolve_transferred_key(&key)) {
                    Ok(resolved) => resolved,
                    Err(StorageError::Conflict(reason)) => {
                        tracing::warn!(
                            project = %project_for_log,
                            key = %key,
                            %reason,
                            "transfer lookup failed on server"
                        );
                        return Err(StorageError::Conflict(format!(
                            "forwarding record for {key} is damaged or unreadable"
                        )));
                    }
                    Err(err) => return Err(err),
                };
            let Some(resolved) = resolved else {
                return Ok(None);
            };
            let uid = resolved.uid.as_str().to_string();
            let from_key = resolved.from_key.to_string();
            let is_served_now = |id: &str| -> bool {
                served.served.contains(id)
                    && served
                        .registry
                        .find(id)
                        .is_some_and(|p| unservable_reason(p).is_none())
            };
            let served_hops = |hops: &[cadet_app::TransferHop]| -> Vec<TransferHopDto> {
                hops.iter()
                    .filter(|h| is_served_now(&h.project))
                    .map(|h| TransferHopDto {
                        project: h.project.clone(),
                        key: h.key.to_string(),
                    })
                    .collect()
            };
            let out = match resolved.destination {
                TransferDestination::Live { project, key, task } => {
                    if is_served_now(&project) {
                        let target_project = served.registry.find(&project).ok_or_else(|| {
                            unavailable(
                                &project,
                                "the project's configuration cannot be read",
                                "target project missing from registry",
                            )
                        })?;
                        let src = target_project.read_config().map_err(|err| {
                            unavailable(&project, "the project's configuration cannot be read", err)
                        })?;
                        let priorities = ProjectConfig::parse(&src)
                            .map_err(|err| {
                                unavailable(
                                    &project,
                                    "the project's configuration cannot be read",
                                    err,
                                )
                            })?
                            .priorities;
                        TransferLookupResponse::Live {
                            uid,
                            from_key,
                            project,
                            key: key.to_string(),
                            task: Box::new(TaskDto::from_task(task.as_ref(), &priorities)),
                            hops: served_hops(&resolved.hops),
                        }
                    } else {
                        TransferLookupResponse::Hidden { uid, from_key }
                    }
                }
                TransferDestination::DeletedAt { project, key } => {
                    if is_served_now(&project) {
                        TransferLookupResponse::Deleted {
                            uid,
                            from_key,
                            project,
                            key: key.to_string(),
                            hops: served_hops(&resolved.hops),
                        }
                    } else {
                        TransferLookupResponse::Hidden { uid, from_key }
                    }
                }
                TransferDestination::Unreadable {
                    project,
                    key,
                    reason,
                } => {
                    if is_served_now(&project) {
                        tracing::warn!(
                            project = %project,
                            key = %key,
                            %reason,
                            "unreadable transfer destination on server"
                        );
                        TransferLookupResponse::Unreadable {
                            uid,
                            from_key,
                            project,
                            key: key.to_string(),
                            reason: "target project cannot be read".into(),
                            hops: served_hops(&resolved.hops),
                        }
                    } else {
                        TransferLookupResponse::Hidden { uid, from_key }
                    }
                }
                TransferDestination::Remote { .. }
                | TransferDestination::RecordedOnly { .. }
                | TransferDestination::Hidden => TransferLookupResponse::Hidden { uid, from_key },
            };
            Ok(Some(out))
        })
    }

    fn health_check(&self) -> BoxFuture<'_, Result<(), StorageError>> {
        self.run(|storage| {
            Registry::load_existing(storage.home.to_path_buf())
                .map(|_| ())
                .map_err(|err| StorageError::Unavailable(err.to_string()))
        })
    }

    fn list_projects(&self) -> BoxFuture<'_, Result<Vec<ProjectRecord>, StorageError>> {
        self.run(|storage| {
            let (_, served) = storage
                .current_state()
                .map_err(ReloadError::into_storage_error)?;
            let mut records = Vec::new();
            for id in served.iter() {
                match storage.with_project_checked(id, None, false, |served| served.record()) {
                    Ok(record) => records.push(record),
                    Err(ReloadError::ConfigUnavailable(msg)) => {
                        return Err(StorageError::Unavailable(msg));
                    }
                    Err(ReloadError::Other(err)) => {
                        tracing::warn!(project = %id, error = %err, "project left out of the list");
                    }
                }
            }
            Ok(records)
        })
    }

    fn create_project(
        &self,
        id: String,
        config_toml: String,
    ) -> BoxFuture<'_, Result<ProjectRecord, StorageError>> {
        self.create_project_with_options(id, config_toml, false)
    }

    fn create_project_with_options(
        &self,
        id: String,
        config_toml: String,
        force: bool,
    ) -> BoxFuture<'_, Result<ProjectRecord, StorageError>> {
        self.run(move |storage| storage.create_configured_project(id, config_toml, force))
    }

    fn get_project(
        &self,
        project_id: &str,
    ) -> BoxFuture<'_, Result<Option<ProjectRecord>, StorageError>> {
        self.on_project(project_id, |served| {
            let (config_toml, config_version) = served.config()?;
            Ok(Some(ProjectRecord {
                id: served.project.id.clone(),
                config_toml,
                config_version,
                change_seq: 0,
                not_shared_reason: None,
                storage: storage_kind(served.project.backend),
                supports_remote_undo: served.project.backend == BackendKind::Markdown,
            }))
        })
    }

    fn save_project_config(
        &self,
        project_id: &str,
        _config_toml: String,
        _expected_version: Option<i64>,
    ) -> BoxFuture<'_, Result<ProjectRecord, StorageError>> {
        self.on_project(project_id, |_| {
            Err(StorageError::Conflict(LOCAL_ONLY.into()))
        })
    }

    fn allocate_key_number(
        &self,
        project_id: &str,
        prefix: &str,
    ) -> BoxFuture<'_, Result<u32, StorageError>> {
        let prefix = prefix.to_string();
        self.on_project(project_id, move |served| {
            served.with_reconciled(None, |app| app.reserve_key(&prefix))
        })
    }

    fn get_task_with_priorities(
        &self,
        project_id: &str,
        uid: TaskUid,
    ) -> BoxFuture<'_, Result<Option<TaskWithPriorities>, StorageError>> {
        self.on_project(project_id, move |served| {
            served.with_reconciled(Some(&uid), |app| {
                let Some(task) = app.get_by_uid(&uid)? else {
                    return Ok(None);
                };
                let priorities = app.load_project()?.priorities;
                Ok(Some(TaskWithPriorities {
                    task,
                    priorities,
                    priority_undeclared: false,
                }))
            })
        })
    }

    fn get_task(
        &self,
        project_id: &str,
        uid: TaskUid,
    ) -> BoxFuture<'_, Result<Option<Task>, StorageError>> {
        self.on_project(project_id, move |served| {
            served.with_reconciled(Some(&uid), |app| app.get_by_uid(&uid))
        })
    }

    fn put_task(
        &self,
        project_id: &str,
        task: Task,
        expected: Option<Revision>,
        intent: WriteIntent,
    ) -> BoxFuture<'_, Result<(Revision, Written), StorageError>> {
        self.on_project_write(project_id, move |served| {
            let uid = task.uid.clone();
            served.with_reconciled(Some(&uid), |app| {
                let revision = app.apply_client_write(ClientWrite {
                    task,
                    expected,
                    operation: intent.operation,
                    command: intent.command,
                    actor: intent.actor,
                    normalize_due_spelling: intent.normalize_due_spelling,
                    set: intent.set,
                    transfer_from: intent.transfer_from,
                    priority_from_client_name: intent.priority_from_client_name,
                    parent_aware: intent.parent_aware,
                    allow_open_sub_tasks: intent.allow_open_sub_tasks,
                })?;
                Ok((revision, served.written(app)))
            })
        })
    }

    fn delete_task(
        &self,
        project_id: &str,
        uid: TaskUid,
        expected: Option<Revision>,
        command: Option<TaskUid>,
    ) -> BoxFuture<'_, Result<Written, StorageError>> {
        self.delete_task_with_key(project_id, uid, expected, None, false, false, command)
    }

    fn delete_task_with_key(
        &self,
        project_id: &str,
        uid: TaskUid,
        expected: Option<Revision>,
        expected_key: Option<TaskKey>,
        strict_revision: bool,
        parent_aware: bool,
        command: Option<TaskUid>,
    ) -> BoxFuture<'_, Result<Written, StorageError>> {
        self.delete_task_with_intent(
            project_id,
            uid,
            DeleteIntent {
                expected,
                expected_key,
                strict_revision,
                parent_aware,
                command,
                actor: None,
            },
        )
    }

    fn delete_task_with_intent(
        &self,
        project_id: &str,
        uid: TaskUid,
        intent: DeleteIntent,
    ) -> BoxFuture<'_, Result<Written, StorageError>> {
        self.on_project_write(project_id, move |served| {
            served.with_reconciled(Some(&uid), |app| {
                app.delete_for_client(ClientDelete {
                    uid: &uid,
                    expected: intent.expected,
                    expected_key: intent.expected_key,
                    strict_revision: intent.strict_revision,
                    parent_aware: intent.parent_aware,
                    command: intent.command,
                    actor: intent.actor,
                })?;
                Ok(served.written(app))
            })
        })
    }

    fn preview_remote_undo(
        &self,
        project_id: &str,
        actor_id: &str,
    ) -> BoxFuture<'_, Result<RemoteUndoPreview, StorageError>> {
        let actor_id = actor_id.to_string();
        self.on_project(project_id, move |served| {
            if served.project.backend != BackendKind::Markdown {
                return Err(remote_undo_error(
                    &served.project.id,
                    RemoteUndoRefusal::UnsupportedStorage,
                ));
            }
            let preview = served
                .with_reconciled(None, |app| Ok(app.preview_remote_undo_for_actor(&actor_id)))?;
            preview.map_err(|err| remote_undo_error(&served.project.id, err))
        })
    }

    fn execute_remote_undo(
        &self,
        project_id: &str,
        actor_id: &str,
        command_id: TaskUid,
        op_id: String,
        preview_token: String,
    ) -> BoxFuture<'_, Result<RemoteUndoOutcome, StorageError>> {
        let actor_id = actor_id.to_string();
        self.on_project_write(project_id, move |served| {
            if served.project.backend != BackendKind::Markdown {
                return Err(remote_undo_error(
                    &served.project.id,
                    RemoteUndoRefusal::UnsupportedStorage,
                ));
            }
            let outcome = served.with_reconciled(None, |app| {
                let res = app.execute_remote_undo_for_actor(
                    &actor_id,
                    &command_id,
                    &op_id,
                    &preview_token,
                    jiff::Timestamp::now().as_millisecond(),
                );
                if res.is_ok()
                    && let Err(err) = served.snapshot(app)
                {
                    tracing::warn!(
                        project = %served.project.id,
                        error = %err,
                        "undo snapshot not recorded"
                    );
                }
                Ok(res)
            })?;
            outcome.map_err(|err| remote_undo_error(&served.project.id, err))
        })
    }

    fn remote_undo_status(
        &self,
        project_id: &str,
        actor_id: &str,
        command_id: TaskUid,
        op_id: String,
        preview_token: String,
    ) -> BoxFuture<'_, Result<RemoteUndoStatus, StorageError>> {
        let actor_id = actor_id.to_string();
        self.on_project(project_id, move |served| {
            if served.project.backend != BackendKind::Markdown {
                return Err(remote_undo_error(
                    &served.project.id,
                    RemoteUndoRefusal::UnsupportedStorage,
                ));
            }
            let app = served.open()?;
            let res =
                app.remote_undo_status_for_actor(&actor_id, &command_id, &op_id, &preview_token);
            for warning in app.drain_warnings() {
                tracing::warn!(project = %served.project.id, "{warning}");
            }
            res.map_err(|err| remote_undo_error(&served.project.id, err))
        })
    }

    fn scan(
        &self,
        project_id: &str,
        _since: Option<&str>,
    ) -> BoxFuture<'_, Result<ScanResult, StorageError>> {
        self.on_project(project_id, |served| {
            let snap = served.with_reconciled(None, |app| Ok(served.snapshot(app)))??;
            Ok(ScanResult::Snapshot {
                complete: snap.complete,
                tasks: snap.tasks,
                priorities: snap.priorities,
                cursor: snap.cursor,
                hidden_sub_task_uids: snap.hidden_sub_task_uids,
                sub_tasks_incomplete: snap.sub_tasks_incomplete,
                sub_task_projects: snap.sub_task_projects,
            })
        })
    }

    fn unowned_task_uids(
        &self,
        project_id: &str,
    ) -> BoxFuture<'_, Result<Vec<TaskUid>, StorageError>> {
        self.on_project(project_id, |served| {
            served.with_reconciled(None, |app| {
                Ok(app.unowned_task_uids()?.into_iter().collect())
            })
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_request_uses_one_database_with_its_own_config_when_a_link_moves() {
        let dir = tempfile::tempdir().unwrap();
        let [first, second, link] = ["first", "second", "link"].map(|name| dir.path().join(name));
        let point = |to: &Path| {
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(to, &link).unwrap();
        };
        let registry_toml = format!(
            "[projects.work]\nbackend = \"local-db\"\npath = '{}'\n",
            link.join("work.db").display()
        );
        std::fs::write(dir.path().join("config.toml"), registry_toml).unwrap();
        let load = || Registry::load_existing(dir.path().to_path_buf()).unwrap();
        for (folder, prefix, initial) in [(&second, "TWO", "inbox"), (&first, "ONE", "todo")] {
            std::fs::create_dir(folder).unwrap();
            let config = format!(
                "[project]\nid = \"work\"\nprefix = \"{prefix}\"\n[workflow]\n\
                 states = [\"{initial}\", \"done\"]\ninitial = \"{initial}\"\n"
            );
            std::fs::write(folder.join("work.toml"), config).unwrap();
            point(folder);
            let registry = load();
            let project = registry.find("work").unwrap();
            let lock = registry.lock_tasks(project, |_| {}).unwrap();
            cadet_backend_local_db::LocalDbBackend::initialize(&project.place().unwrap()).unwrap();
            let app = registry.open_local_app(project, &lock);
            app.unwrap().add("already here").unwrap();
        }

        let lock = cadet_registry::lock_project(dir.path(), "work", |_| {}).unwrap();
        let logged_incomplete = Mutex::default();
        let served_ids = std::collections::BTreeSet::new();
        let served = || {
            let registry = load();
            Served {
                project: registry.find("work").unwrap().clone(),
                registry,
                lock: &lock,
                served: &served_ids,
                logged_incomplete: &logged_incomplete,
            }
        };
        let request = served();
        point(&second);
        assert!(request.config().unwrap().0.contains("ONE"));
        let added = request.with_reconciled(None, |app| app.add("new"));
        assert_eq!(added.unwrap().key.to_string(), "ONE-3");
        let stored = |request: Served| -> Vec<(String, String)> {
            let tasks = request.with_reconciled(None, |app| app.reconciled_tasks());
            let tasks = tasks.unwrap().into_iter();
            tasks.map(|t| (t.key.to_string(), t.state)).collect()
        };
        let of = |key: &str, state: &str| (key.to_owned(), state.to_owned());
        assert_eq!(stored(served()), [of("TWO-1", "inbox")]);
        point(&first);
        let mut ours = stored(served());
        ours.sort();
        assert_eq!(ours, [of("ONE-2", "todo"), of("ONE-3", "todo")]);
    }

    #[test]
    fn a_request_stops_when_another_directory_takes_the_place_of_the_configs() {
        let dir = tempfile::tempdir().unwrap();
        let [home, other, aside] = ["home", "other", "aside"].map(|name| dir.path().join(name));
        let database = dir.path().join("data.db");
        for (folder, prefix) in [(&home, "ONE"), (&other, "TWO")] {
            std::fs::create_dir(folder).unwrap();
            let config = format!(
                "[project]\nid = \"work\"\nprefix = \"{prefix}\"\n[workflow]\n\
                 states = [\"todo\", \"done\"]\ninitial = \"todo\"\n"
            );
            std::fs::write(folder.join("work.toml"), config).unwrap();
            std::os::unix::fs::symlink(&database, folder.join("work.db")).unwrap();
        }
        let registry_toml = format!(
            "[projects.work]\nbackend = \"local-db\"\npath = '{}'\n",
            home.join("work.db").display()
        );
        std::fs::write(dir.path().join("config.toml"), registry_toml).unwrap();
        let load = || Registry::load_existing(dir.path().to_path_buf()).unwrap();
        let registry = load();
        let project = registry.find("work").unwrap();
        let lock = registry.lock_tasks(project, |_| {}).unwrap();
        cadet_backend_local_db::LocalDbBackend::initialize(&project.place().unwrap()).unwrap();
        let app = registry.open_local_app(project, &lock);
        let ours = app.unwrap().add("already here").unwrap();
        let logged_incomplete = Mutex::default();
        let served_ids = std::collections::BTreeSet::new();
        let served = || {
            let registry = load();
            Served {
                project: registry.find("work").unwrap().clone(),
                registry,
                lock: &lock,
                served: &served_ids,
                logged_incomplete: &logged_incomplete,
            }
        };
        let swap = || {
            std::fs::rename(&home, &aside).unwrap();
            std::fs::rename(&other, &home).unwrap();
        };
        let restore = || {
            std::fs::rename(&home, &other).unwrap();
            std::fs::rename(&aside, &home).unwrap();
        };

        let request = served();
        swap();
        assert!(matches!(
            request.config(),
            Err(StorageError::Unavailable(_))
        ));
        assert!(matches!(
            request.with_reconciled(None, |app| app.add("new")),
            Err(StorageError::Unavailable(_))
        ));
        restore();
        let refused = served().with_reconciled(None, |app| {
            swap();
            app.add("new")
        });
        assert!(refused.is_err());
        restore();
        let tasks = served().with_reconciled(None, |app| app.reconciled_tasks());
        let kept: Vec<_> = tasks
            .unwrap()
            .into_iter()
            .map(|t| (t.uid, t.key.to_string(), t.state))
            .collect();
        assert_eq!(kept, [(ours.uid, "ONE-1".to_owned(), "todo".to_owned())]);
    }

    #[test]
    fn a_request_with_an_open_database_stops_at_a_restore_and_the_next_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("work.db");
        let registry_toml = format!(
            "[projects.work]\nbackend = 'local-db'\npath = '{}'\n",
            db.display()
        );
        std::fs::write(dir.path().join("config.toml"), registry_toml).unwrap();
        std::fs::write(
            dir.path().join("work.toml"),
            concat!(
                "[project]\nid = 'work'\nprefix = 'W'\n",
                "[workflow]\nstates = ['todo', 'done']\ninitial = 'todo'\n",
            ),
        )
        .unwrap();
        let registry = Registry::load_existing(dir.path().to_path_buf()).unwrap();
        let project = registry.find("work").unwrap();
        let lock = registry.lock_tasks(project, |_| {}).unwrap();
        cadet_backend_local_db::LocalDbBackend::initialize(&project.place().unwrap()).unwrap();
        let logged_incomplete = Mutex::default();
        let served_ids = std::collections::BTreeSet::new();
        let served = || Served {
            project: project.clone(),
            registry: registry.clone(),
            lock: &lock,
            served: &served_ids,
            logged_incomplete: &logged_incomplete,
        };
        let original = served()
            .with_reconciled(None, |app| app.add("original"))
            .unwrap();
        let backup = dir.path().join("backup.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("VACUUM INTO ?1", [backup.to_str().unwrap()])
            .unwrap();
        drop(conn);
        served()
            .with_reconciled(None, |app| app.add("later"))
            .unwrap();

        let result = served().with_reconciled(None, |app| {
            std::fs::rename(&backup, &db).unwrap();
            app.get_by_uid(&original.uid)
        });
        assert!(
            matches!(result, Err(StorageError::Unavailable(_))),
            "{result:?}"
        );
        let tasks = served()
            .with_reconciled(None, |app| app.reconciled_tasks())
            .unwrap();
        assert_eq!(tasks, [original]);
    }

    #[test]
    fn a_request_never_pairs_a_database_with_the_config_of_another_selection() {
        for target in ["direct", "sub/tasks.db", "chain.db", "../home/sub/tasks.db"] {
            check_selection(target);
        }
    }

    fn check_selection(target: &str) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let [home, other, aside] = ["home", "other", "aside"].map(|name| root.join(name));
        let registry_toml = format!(
            "[projects.work]\nbackend = \"local-db\"\npath = '{}'\n",
            home.join("work.db").display()
        );
        std::fs::write(root.join("config.toml"), registry_toml).unwrap();
        let swap = || {
            std::fs::rename(&home, &aside).unwrap();
            std::fs::rename(&other, &home).unwrap();
        };
        let restore = || {
            std::fs::rename(&home, &other).unwrap();
            std::fs::rename(&aside, &home).unwrap();
        };
        let load = || Registry::load_existing(root.clone()).unwrap();
        let lock = cadet_registry::lock_project(&root, "work", |_| {}).unwrap();
        for (folder, prefix, initial) in [(&other, "TWO", "inbox"), (&home, "ONE", "todo")] {
            let data = root.join(prefix);
            std::fs::create_dir(folder).unwrap();
            std::fs::create_dir(&data).unwrap();
            let config = format!(
                "[project]\nid = \"work\"\nprefix = \"{prefix}\"\n[workflow]\n\
                 states = [\"{initial}\", \"done\"]\ninitial = \"{initial}\"\n"
            );
            std::fs::write(folder.join("work.toml"), config).unwrap();
            let link = |to: &Path, name| std::os::unix::fs::symlink(to, folder.join(name)).unwrap();
            link(&Path::new("..").join(prefix), "sub");
            link(Path::new("sub/tasks.db"), "chain.db");
            match target {
                "direct" => link(&data.join("tasks.db"), "work.db"),
                _ => link(Path::new(target), "work.db"),
            }
        }
        let logged_incomplete = Mutex::default();
        let served_ids = std::collections::BTreeSet::new();
        let request = |project: Option<cadet_registry::Project>| {
            let registry = load();
            Served {
                project: project.unwrap_or_else(|| registry.find("work").unwrap().clone()),
                registry,
                lock: &lock,
                served: &served_ids,
                logged_incomplete: &logged_incomplete,
            }
        };
        let add = |title: &'static str| {
            let registry = load();
            let project = registry.find("work").unwrap();
            if !project.place().unwrap().store.exists() {
                cadet_backend_local_db::LocalDbBackend::initialize(&project.place().unwrap())
                    .unwrap();
            }
            let app = registry.open_local_app(project, &lock);
            let task = app.unwrap().add(title).unwrap();
            (task.uid, task.key.to_string(), task.state)
        };
        let stored = || {
            let tasks = request(None).with_reconciled(None, |app| app.reconciled_tasks());
            let tasks = tasks.unwrap().into_iter();
            tasks
                .map(|t| (t.uid, t.key.to_string(), t.state))
                .collect::<Vec<_>>()
        };
        let ours = add("ours");
        swap();
        let theirs = add("theirs");
        restore();

        let select = |resolve: &dyn Fn(&Path) -> PathBuf| {
            let mut project = load().find("work").unwrap().clone();
            let name = "work.db".as_ref();
            project.place = Some(cadet_registry::Place::select(&home, name, resolve));
            request(Some(project))
        };

        let only_while_resolving = select(&|path| {
            swap();
            let found = path.canonicalize().unwrap();
            restore();
            found
        });
        assert!(
            only_while_resolving.config().unwrap().0.contains("ONE"),
            "{target}"
        );
        let tasks = only_while_resolving.with_reconciled(None, |app| app.reconciled_tasks());
        assert_eq!(tasks.unwrap()[0].uid, ours.0, "{target}");

        let swapped = std::cell::Cell::new(false);
        let once_resolved = select(&|path| {
            let found = path.canonicalize().unwrap();
            if !swapped.replace(true) {
                swap();
            }
            found
        });
        assert!(matches!(
            once_resolved.config(),
            Err(StorageError::Unavailable(_))
        ));
        let refused = once_resolved.with_reconciled(None, |app| app.add("new"));
        assert!(matches!(refused, Err(StorageError::Unavailable(_))));
        assert_eq!(stored(), [theirs]);
        restore();
        assert_eq!(stored(), [ours]);
    }

    #[tokio::test]
    async fn scan_keeps_unreadable_known_task_and_tracks_completeness_and_log_dedup() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("proj");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(
            folder.join("project.toml"),
            "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\
             [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            format!(
                "[projects.p]\nbackend = \"markdown\"\npath = '{}'\n",
                folder.display()
            ),
        )
        .unwrap();
        let registry = Registry::load_existing(dir.path().to_path_buf()).unwrap();
        let project = registry.find("p").unwrap();
        let lock = registry.lock_tasks(project, |_| {}).unwrap();
        let app = registry.open_local_app(project, &lock).unwrap();
        let t1 = app.add("first").unwrap();
        let t2 = app.add("second").unwrap();
        app.reconcile(1_000).unwrap();
        drop(lock);
        drop(app);

        let storage = ConfiguredStorage::open(dir.path().to_path_buf(), None).unwrap();

        let t2_path = folder.join("second.md");
        std::fs::set_permissions(&t2_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let ScanResult::Snapshot {
            complete, tasks, ..
        } = storage.scan("p", None).await.unwrap()
        else {
            panic!("expected snapshot");
        };
        assert!(!complete);
        assert!(tasks.iter().any(|t| t.uid == t2.uid));
        let logged_first = storage
            .logged_incomplete
            .lock()
            .unwrap()
            .get("p")
            .cloned()
            .unwrap();
        assert_eq!(logged_first.len(), 1);
        assert!(logged_first[0].contains(&t2_path.display().to_string()));

        let _ = storage.scan("p", None).await.unwrap();
        assert_eq!(
            storage.logged_incomplete.lock().unwrap().get("p").unwrap(),
            &logged_first
        );

        let unknown = folder.join("unknown.md");
        std::fs::write(&unknown, b"---\nstate: todo\ntitle: bad\xe9\n---\n").unwrap();
        let ScanResult::Snapshot { complete, .. } = storage.scan("p", None).await.unwrap() else {
            panic!("expected snapshot");
        };
        assert!(!complete);
        let next_num = storage.allocate_key_number("p", "P").await.unwrap();
        assert_eq!(next_num, 3);
        let mut t1_edit = t1.clone();
        t1_edit.title = "updated".into();
        storage
            .put_task(
                "p",
                t1_edit,
                Some(cadet_core::revision(&t1)),
                WriteIntent {
                    operation: Some(cadet_core::WriteOperation::Edit),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        std::fs::set_permissions(&t2_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_file(&unknown).unwrap();
        let ScanResult::Snapshot { complete, .. } = storage.scan("p", None).await.unwrap() else {
            panic!("expected snapshot");
        };
        assert!(complete);
        assert!(storage.logged_incomplete.lock().unwrap().get("p").is_none());
    }

    #[tokio::test]
    async fn held_write_logs_once_per_distinct_set_and_keeps_serving() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("proj");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(
            folder.join("project.toml"),
            "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\
             [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            format!(
                "[projects.p]\nbackend = \"markdown\"\npath = '{}'\n",
                folder.display()
            ),
        )
        .unwrap();
        let registry = Registry::load_existing(dir.path().to_path_buf()).unwrap();
        let project = registry.find("p").unwrap();
        let lock = registry.lock_tasks(project, |_| {}).unwrap();
        let app = registry.open_local_app(project, &lock).unwrap();
        app.add("first").unwrap();
        let ro = folder.join("ro");
        std::fs::create_dir(&ro).unwrap();
        let ro_note = ro.join("n.md");
        std::fs::write(&ro_note, "---\ntitle: RO\nstate: todo\n---\n").unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        app.reconcile(1_000).unwrap();
        drop(lock);
        drop(app);

        let age_pending = || {
            let conn = rusqlite::Connection::open(dir.path().join("index.db")).unwrap();
            conn.execute("UPDATE pending SET since_ms = since_ms - 120000", [])
                .unwrap();
        };
        age_pending();

        let storage = ConfiguredStorage::open(dir.path().to_path_buf(), None).unwrap();
        storage.scan("p", None).await.unwrap();
        let logged_first = storage
            .logged_incomplete
            .lock()
            .unwrap()
            .get("p")
            .cloned()
            .unwrap();
        assert_eq!(logged_first.len(), 1);
        assert!(logged_first[0].contains("could not write"));
        assert!(logged_first[0].contains("Permission denied"));

        storage.scan("p", None).await.unwrap();
        assert_eq!(
            storage.logged_incomplete.lock().unwrap().get("p").unwrap(),
            &logged_first
        );

        let dup = folder.join("dup.md");
        std::fs::write(
            &dup,
            "---\nuid: bad\nuid: worse\ntitle: Dup\nstate: todo\n---\n",
        )
        .unwrap();
        storage.scan("p", None).await.unwrap();
        age_pending();
        storage.scan("p", None).await.unwrap();
        let logged_second = storage
            .logged_incomplete
            .lock()
            .unwrap()
            .get("p")
            .cloned()
            .unwrap();
        assert_eq!(logged_second.len(), 2);
        assert_ne!(logged_second, logged_first);

        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_file(&dup).unwrap();
        storage.scan("p", None).await.unwrap();
        assert!(storage.logged_incomplete.lock().unwrap().get("p").is_none());

        std::fs::write(
            &dup,
            "---\nuid: bad\nuid: worse\ntitle: Dup\nstate: todo\n---\n",
        )
        .unwrap();
        storage.scan("p", None).await.unwrap();
        age_pending();
        storage.scan("p", None).await.unwrap();
        let logged_third = storage
            .logged_incomplete
            .lock()
            .unwrap()
            .get("p")
            .cloned()
            .unwrap();
        assert_eq!(logged_third.len(), 1);
        assert!(logged_third[0].contains("dup.md"));
    }

    #[tokio::test]
    async fn claim_checks_unserved_project_without_leaking_its_details() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let served_dir = dir.path().join("served");
        let unserved_dir = dir.path().join("unserved");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&served_dir).unwrap();
        std::fs::create_dir_all(&unserved_dir).unwrap();

        let cfg = |id: &str, prefix: &str| {
            format!(
                "[project]\nid = \"{id}\"\nprefix = \"{prefix}\"\n[workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n[[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n"
            )
        };
        std::fs::write(served_dir.join("project.toml"), cfg("served", "SRV")).unwrap();
        std::fs::write(unserved_dir.join("project.toml"), cfg("unserved", "UNS")).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[projects.served]\nbackend = \"markdown\"\npath = \"{}\"\n[projects.unserved]\nbackend = \"markdown\"\npath = \"{}\"\n",
                served_dir.display(),
                unserved_dir.display()
            ),
        )
        .unwrap();

        let uns_uid = TaskUid::generate();
        let srv_uid = TaskUid::generate();
        std::fs::write(
            unserved_dir.join("uns.md"),
            format!(
                "---\nuid: {}\nkey: UNS-1\ntitle: Secret unserved title\nstate: todo\n---\n",
                uns_uid.as_str()
            ),
        )
        .unwrap();
        std::fs::write(
            served_dir.join("srv.md"),
            format!(
                "---\nuid: {}\nkey: SRV-1\ntitle: Served task\nstate: todo\ndepends_on: [\"{}\"]\n---\n",
                srv_uid.as_str(),
                uns_uid.as_str()
            ),
        )
        .unwrap();

        let storage = ConfiguredStorage::open(home, Some(&["served".to_string()])).unwrap();
        storage.scan("served", None).await.unwrap();
        let current = storage
            .get_task("served", srv_uid.clone())
            .await
            .unwrap()
            .unwrap();
        let rev = cadet_core::revision(&current);

        let mut claim = current.clone();
        claim.state = "doing".into();
        claim
            .fields
            .insert("owner".into(), cadet_core::FieldValue::Str("bob".into()));
        let err = storage
            .put_task(
                "served",
                claim.clone(),
                Some(rev.clone()),
                WriteIntent {
                    command: None,
                    operation: Some(cadet_core::WriteOperation::Claim),
                    normalize_due_spelling: false,
                    set: std::collections::BTreeSet::new(),
                    transfer_from: None,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("SRV-1"), "{err}");
        assert!(err.contains(uns_uid.as_str()), "{err}");
        assert!(err.contains("unfinished"), "{err}");
        assert!(!err.contains("unserved"), "{err}");
        assert!(!err.contains("UNS-1"), "{err}");
        assert!(!err.contains("Secret unserved title"), "{err}");

        std::fs::write(
            unserved_dir.join("uns.md"),
            format!(
                "---\nuid: {}\nkey: UNS-1\ntitle: Secret unserved title\nstate: done\n---\n",
                uns_uid.as_str()
            ),
        )
        .unwrap();
        storage
            .put_task(
                "served",
                claim,
                Some(rev),
                WriteIntent {
                    command: None,
                    operation: Some(cadet_core::WriteOperation::Claim),
                    normalize_due_spelling: false,
                    set: std::collections::BTreeSet::new(),
                    transfer_from: None,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn put_task_cannot_link_to_unserved_project_without_leaking_details() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().to_path_buf();
        let served_dir = home.join("served-md");
        let unserved_dir = home.join("unserved-md");
        std::fs::create_dir_all(&served_dir).unwrap();
        std::fs::create_dir_all(&unserved_dir).unwrap();
        std::fs::write(
            served_dir.join("project.toml"),
            "[project]\nid = \"served\"\nname = \"Served\"\nprefix = \"SRV\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
        )
        .unwrap();
        std::fs::write(
            unserved_dir.join("project.toml"),
            "[project]\nid = \"unserved\"\nname = \"Unserved\"\nprefix = \"UNS\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
        )
        .unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[projects.served]\nbackend = \"markdown\"\npath = \"{}\"\n\n[projects.unserved]\nbackend = \"markdown\"\npath = \"{}\"\n",
                served_dir.display(),
                unserved_dir.display()
            ),
        )
        .unwrap();

        let srv_uid = cadet_core::TaskUid::generate();
        let uns_uid = cadet_core::TaskUid::generate();
        std::fs::write(
            unserved_dir.join("uns.md"),
            format!(
                "---\nuid: {}\nkey: UNS-1\ntitle: Secret unserved title\nstate: todo\n---\n",
                uns_uid.as_str()
            ),
        )
        .unwrap();
        std::fs::write(
            served_dir.join("srv.md"),
            format!(
                "---\nuid: {}\nkey: SRV-1\ntitle: Served task\nstate: todo\n---\n",
                srv_uid.as_str()
            ),
        )
        .unwrap();

        let storage = ConfiguredStorage::open(home, Some(&["served".to_string()])).unwrap();
        storage.scan("served", None).await.unwrap();
        let current = storage
            .get_task("served", srv_uid.clone())
            .await
            .unwrap()
            .unwrap();
        let rev = cadet_core::revision(&current);

        let mut linked = current.clone();
        linked.depends_on.push(uns_uid.as_str().to_string());
        let err = storage
            .put_task(
                "served",
                linked,
                Some(rev.clone()),
                WriteIntent {
                    command: None,
                    operation: Some(cadet_core::WriteOperation::Edit),
                    normalize_due_spelling: false,
                    set: std::collections::BTreeSet::new(),
                    transfer_from: None,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(!err.contains("unserved"), "{err}");
        assert!(!err.contains("UNS-1"), "{err}");
        assert!(!err.contains("Secret unserved title"), "{err}");
        assert!(!err.contains("todo"), "{err}");

        let unknown_uid = cadet_core::TaskUid::generate();
        let mut linked_unknown = current.clone();
        linked_unknown
            .depends_on
            .push(unknown_uid.as_str().to_string());
        let unknown_err = storage
            .put_task(
                "served",
                linked_unknown,
                Some(rev),
                WriteIntent {
                    command: None,
                    operation: Some(cadet_core::WriteOperation::Edit),
                    normalize_due_spelling: false,
                    set: std::collections::BTreeSet::new(),
                    transfer_from: None,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err.replace(uns_uid.as_str(), "<UID>"),
            unknown_err.replace(unknown_uid.as_str(), "<UID>")
        );
    }

    #[tokio::test]
    async fn open_transfer_blocks_server_put_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let served_dir = dir.path().join("served");
        std::fs::create_dir_all(&served_dir).unwrap();
        std::fs::write(
            served_dir.join("project.toml"),
            "[project]\nid = \"served\"\nname = \"Served\"\nprefix = \"SRV\"\n\n\
             [tasks]\nmatch = \"frontmatter\"\n\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\n\
             initial = \"todo\"\nterminal = [\"done\"]\n",
        )
        .unwrap();
        let peer_dir = dir.path().join("peer");
        std::fs::create_dir_all(&peer_dir).unwrap();
        std::fs::write(
            peer_dir.join("project.toml"),
            "[project]\nid = \"peer\"\nname = \"Peer\"\nprefix = \"PER\"\n\n\
             [tasks]\nmatch = \"frontmatter\"\n\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\n\
             initial = \"todo\"\nterminal = [\"done\"]\n",
        )
        .unwrap();
        let mut reg = Registry::load_from(home.clone()).unwrap();
        reg.upsert_project(cadet_registry::Project {
            id: "served".into(),
            path: Some(served_dir.clone()),
            place: None,
            backend: BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.upsert_project(cadet_registry::Project {
            id: "peer".into(),
            path: Some(peer_dir.clone()),
            place: None,
            backend: BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.save().unwrap();

        let uid = cadet_core::TaskUid::generate();
        std::fs::write(
            served_dir.join("SRV-1-open-transfer.md"),
            format!(
                "---\nuid: {}\nkey: SRV-1\ntitle: Open transfer\nstate: todo\n---\n",
                uid.as_str()
            ),
        )
        .unwrap();

        let storage = ConfiguredStorage::open(
            home.clone(),
            Some(&["served".to_string(), "peer".to_string()]),
        )
        .unwrap();
        storage.scan("served", None).await.unwrap();
        let current = storage
            .get_task("served", uid.clone())
            .await
            .unwrap()
            .unwrap();
        let rev = cadet_core::revision(&current);

        let make_intent = |target_project: &str, target_key: &str| cadet_app::OpenTransfer {
            version: 1,
            uid: uid.as_str().to_string(),
            source_project: "served".into(),
            source_key: "SRV-1".into(),
            source_revision: rev.as_str().to_string(),
            target_project: target_project.into(),
            target_is_remote: false,
            reserved_key: Some(target_key.into()),
            target_key: Some(target_key.into()),
            target_written_revision: None,
            target_written_text_hash: None,
            target_committed: false,
            with_sub_tasks: false,
            source_path: None,
            source_text_hash: None,
            source_text: None,
            dropped_frontmatter_keys: Vec::new(),
            stage: cadet_app::TransferStage::Written,
            state_override: Some("doing".into()),
            priority_override: Some("high".into()),
            drop_fields: false,
            dropped_fields: Vec::new(),
            state_mapped_from: None,
            priority_mapped_from: None,
            batch_uids: vec![uid.as_str().to_string()],
            target_task: None,
            created_at: jiff::Timestamp::now().to_string(),
        };

        cadet_app::save_open_transfer(&home.join("transfers"), &make_intent("other", "OTH-1"))
            .unwrap();

        let mut edited = current.clone();
        edited.title = "Attempted server edit".into();
        let put_hidden = storage
            .put_task(
                "served",
                edited.clone(),
                Some(rev.clone()),
                WriteIntent {
                    command: None,
                    operation: Some(cadet_core::WriteOperation::Edit),
                    normalize_due_spelling: false,
                    set: std::collections::BTreeSet::new(),
                    transfer_from: None,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(put_hidden.contains("unfinished transfer"), "{put_hidden}");
        assert!(
            !put_hidden.contains("other")
                && !put_hidden.contains("OTH-1")
                && !put_hidden.contains("doing")
                && !put_hidden.contains("high")
                && !put_hidden.contains("cadet --project"),
            "{put_hidden}"
        );

        let del_hidden = storage
            .delete_task("served", uid.clone(), Some(rev.clone()), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(del_hidden.contains("unfinished transfer"), "{del_hidden}");
        assert!(
            !del_hidden.contains("other")
                && !del_hidden.contains("OTH-1")
                && !del_hidden.contains("doing")
                && !del_hidden.contains("high")
                && !del_hidden.contains("cadet --project"),
            "{del_hidden}"
        );

        cadet_app::save_open_transfer(&home.join("transfers"), &make_intent("peer", "PER-1"))
            .unwrap();

        let put_shared = storage
            .put_task(
                "served",
                edited,
                Some(rev.clone()),
                WriteIntent {
                    command: None,
                    operation: Some(cadet_core::WriteOperation::Edit),
                    normalize_due_spelling: false,
                    set: std::collections::BTreeSet::new(),
                    transfer_from: None,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            put_shared.contains("cadet --project served transfer SRV-1 --to peer"),
            "{put_shared}"
        );

        let del_shared = storage
            .delete_task("served", uid, Some(rev), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            del_shared.contains("cadet --project served transfer SRV-1 --to peer"),
            "{del_shared}"
        );
    }

    #[tokio::test]
    async fn reload_tickets_keep_newer_state_in_both_commit_orders_and_across_errors() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let a_dir = dir.path().join("a");
        let b_dir = dir.path().join("b");
        for (folder, id, prefix) in [(&a_dir, "a", "AAA"), (&b_dir, "b", "BBB")] {
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(
                folder.join("project.toml"),
                format!(
                    "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{prefix}\"\n\n\
                     [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
                ),
            )
            .unwrap();
        }
        let ab = format!(
            "[projects.a]\nbackend = \"markdown\"\npath = \"{}\"\n\
             [projects.b]\nbackend = \"markdown\"\npath = \"{}\"\n",
            a_dir.display(),
            b_dir.display()
        );
        let only_a = format!(
            "[projects.a]\nbackend = \"markdown\"\npath = \"{}\"\n",
            a_dir.display()
        );
        std::fs::write(home.join("config.toml"), &ab).unwrap();

        let storage = ConfiguredStorage::open(home.clone(), None).unwrap();

        let t1 = storage.take_ticket();
        let s1 = storage
            .load_snapshot(Registry::load_existing(home.clone()))
            .unwrap();
        std::fs::write(home.join("config.toml"), &only_a).unwrap();
        let t2 = storage.take_ticket();
        let s2 = storage
            .load_snapshot(Registry::load_existing(home.clone()))
            .unwrap();
        assert!(t2 > t1);

        let (_, after_t1) = storage.commit_reload(t1, Ok(s1)).unwrap();
        assert_eq!(after_t1.iter().cloned().collect::<Vec<_>>(), vec!["a", "b"]);
        let (_, after_t2) = storage.commit_reload(t2, Ok(s2)).unwrap();
        assert_eq!(after_t2.iter().cloned().collect::<Vec<_>>(), vec!["a"]);
        assert_eq!(storage.served().collect::<Vec<_>>(), vec!["a"]);

        std::fs::write(home.join("config.toml"), &ab).unwrap();
        let t3 = storage.take_ticket();
        let s3 = storage
            .load_snapshot(Registry::load_existing(home.clone()))
            .unwrap();
        std::fs::write(home.join("config.toml"), &only_a).unwrap();
        let t4 = storage.take_ticket();
        let s4 = storage
            .load_snapshot(Registry::load_existing(home.clone()))
            .unwrap();

        let (_, after_t4) = storage.commit_reload(t4, Ok(s4)).unwrap();
        assert_eq!(after_t4.iter().cloned().collect::<Vec<_>>(), vec!["a"]);
        let (_, after_t3) = storage.commit_reload(t3, Ok(s3)).unwrap();
        assert_eq!(after_t3.iter().cloned().collect::<Vec<_>>(), vec!["a", "b"]);
        assert_eq!(storage.served().collect::<Vec<_>>(), vec!["a"]);

        let t5 = storage.take_ticket();
        let t6 = storage.take_ticket();
        let t7 = storage.take_ticket();
        let err_missing = storage.commit_reload(
            t6,
            Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing")),
        );
        assert!(matches!(
            err_missing,
            Err(ReloadError::ConfigUnavailable(_))
        ));
        assert!(storage.served().next().is_none());
        let s5 = storage
            .load_snapshot(Registry::load_existing(home.clone()))
            .unwrap();
        let (_, after_t5) = storage.commit_reload(t5, Ok(s5)).unwrap();
        assert_eq!(after_t5.iter().cloned().collect::<Vec<_>>(), vec!["a"]);
        assert!(storage.served().next().is_none());
        let err_invalid = storage.commit_reload(
            t7,
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "bad toml",
            )),
        );
        assert!(matches!(
            err_invalid,
            Err(ReloadError::ConfigUnavailable(_))
        ));
        assert!(storage.served().next().is_none());
        let t8 = storage.take_ticket();
        let t9 = storage.take_ticket();
        let s9 = storage
            .load_snapshot(Registry::load_existing(home))
            .unwrap();
        let (_, recovered) = storage.commit_reload(t9, Ok(s9)).unwrap();
        assert_eq!(recovered.iter().cloned().collect::<Vec<_>>(), vec!["a"]);
        let (_, stale_err) = storage
            .commit_reload(
                t8,
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "stale bad toml",
                )),
            )
            .unwrap();
        assert_eq!(stale_err.iter().cloned().collect::<Vec<_>>(), vec!["a"]);
        assert!(storage.state.lock().unwrap().last_reload_error.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn list_projects_rechecks_registry_after_acquiring_project_lock() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let a_dir = dir.path().join("a");
        let b_dir = dir.path().join("b");
        for (folder, id, prefix) in [(&a_dir, "a", "AAA"), (&b_dir, "b", "BBB")] {
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(
                folder.join("project.toml"),
                format!(
                    "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{prefix}\"\n\n\
                     [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
                ),
            )
            .unwrap();
        }
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[projects.a]\nbackend = \"markdown\"\npath = \"{}\"\n\
                 [projects.b]\nbackend = \"markdown\"\npath = \"{}\"\n",
                a_dir.display(),
                b_dir.display()
            ),
        )
        .unwrap();

        let storage = ConfiguredStorage::open(home.clone(), None).unwrap();
        let lock = cadet_registry::lock_project(&home, "b", |_| {}).unwrap();
        let storage_bg = storage.clone();
        let list_task = tokio::spawn(async move { storage_bg.list_projects().await.unwrap() });

        let locks_dir = home.join("locks");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let queued = std::fs::read_dir(&locks_dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.ends_with(".queue"))
                })
                .any(|entry| {
                    std::fs::read_dir(entry.path())
                        .into_iter()
                        .flatten()
                        .next()
                        .is_some()
                });
            if queued {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "list_projects did not queue on b's project lock"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        std::fs::write(
            home.join("config.toml"),
            format!(
                "[projects.a]\nbackend = \"markdown\"\npath = \"{}\"\n",
                a_dir.display()
            ),
        )
        .unwrap();
        drop(lock);

        let listed = list_task.await.unwrap();
        let ids: Vec<String> = listed.into_iter().map(|p| p.id).collect();
        assert_eq!(ids, vec!["a"]);
    }

    #[test]
    fn overlapping_stores_are_detected_for_same_store_and_nested_folder() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let shared_dir = dir.path().join("shared");
        let nested_dir = shared_dir.join("private");
        let separate_dir = dir.path().join("separate");
        for (folder, id, prefix) in [
            (&shared_dir, "shared", "SHR"),
            (&nested_dir, "nested", "NST"),
            (&separate_dir, "separate", "SEP"),
        ] {
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(
                folder.join("project.toml"),
                format!(
                    "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{prefix}\"\n\n\
                     [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
                ),
            )
            .unwrap();
        }
        let nested_db_dir = shared_dir.join("private-db");
        std::fs::create_dir_all(&nested_db_dir).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[projects.shared]\nbackend = \"markdown\"\npath = \"{}\"\n\
                 [projects.alias]\nbackend = \"markdown\"\npath = \"{}\"\n\
                 [projects.nested]\nbackend = \"markdown\"\npath = \"{}\"\n\
                 [projects.nested-db]\nbackend = \"local-db\"\npath = \"{}\"\n\
                 [projects.separate]\nbackend = \"markdown\"\npath = \"{}\"\n",
                shared_dir.display(),
                shared_dir.display(),
                nested_dir.display(),
                nested_db_dir.display(),
                separate_dir.display(),
            ),
        )
        .unwrap();
        let reg = Registry::load_existing(home).unwrap();
        let served: BTreeSet<String> = ["shared".to_string()].into_iter().collect();
        assert_eq!(
            find_overlapping_stores(&reg, &served),
            vec![
                ("shared".to_string(), "alias".to_string()),
                ("shared".to_string(), "nested".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn transfer_put_records_cadet_transfer_reallocates_taken_key_is_idempotent_and_rejects_dup_uid()
     {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let target_dir = home.join("target");
        let peer_dir = home.join("peer");
        let hidden_dir = home.join("hidden");
        for (folder, id, prefix) in [
            (&target_dir, "target", "TGT"),
            (&peer_dir, "peer", "PER"),
            (&hidden_dir, "hidden", "HID"),
        ] {
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(
                folder.join("project.toml"),
                format!(
                    "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{prefix}\"\n\
                     [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
                ),
            )
            .unwrap();
        }
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[projects.target]\nbackend = \"markdown\"\npath = \"{}\"\n\n\
                 [projects.peer]\nbackend = \"markdown\"\npath = \"{}\"\n\n\
                 [projects.hidden]\nbackend = \"markdown\"\npath = \"{}\"\n",
                target_dir.display(),
                peer_dir.display(),
                hidden_dir.display(),
            ),
        )
        .unwrap();

        let storage =
            ConfiguredStorage::open(home.clone(), Some(&["target".into(), "peer".into()])).unwrap();
        assert!(storage.supports_transfer());

        // Seed existing task in peer and hidden to test duplicate UID checks.
        let peer_uid = TaskUid::generate();
        let hidden_uid = TaskUid::generate();
        std::fs::write(
            peer_dir.join("PER-1.md"),
            format!(
                "---\nuid: {}\nkey: PER-1\ntitle: Peer task\nstate: todo\n---\n",
                peer_uid.as_str()
            ),
        )
        .unwrap();
        std::fs::write(
            hidden_dir.join("HID-1.md"),
            format!(
                "---\nuid: {}\nkey: HID-1\ntitle: Secret hidden task\nstate: todo\n---\n",
                hidden_uid.as_str()
            ),
        )
        .unwrap();

        // Reserve TGT-1 and transfer in a task.
        let n1 = storage.allocate_key_number("target", "TGT").await.unwrap();
        assert_eq!(n1, 1);
        let moved_uid = TaskUid::generate();
        let now = jiff::Timestamp::now();
        let moved = Task {
            uid: moved_uid.clone(),
            key: TaskKey::new("TGT", n1),
            title: "Incoming transferred task".into(),
            state: "todo".into(),
            created: now,
            updated: now,
            due: None,
            priority: cadet_core::Priority::Normal,
            tags: vec![],
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: vec![],
            parent: None,
            fields: BTreeMap::new(),
            body: "body".into(),
        };
        let transfer_intent = WriteIntent {
            command: None,
            operation: Some(cadet_core::WriteOperation::Edit),
            normalize_due_spelling: true,
            set: BTreeSet::new(),
            transfer_from: Some("laptop/LAP-1".into()),
            ..Default::default()
        };
        let (rev1, _) = storage
            .put_task("target", moved.clone(), None, transfer_intent.clone())
            .await
            .unwrap();
        // Idempotent retry with expected: None returns Ok with same revision.
        let (rev1_retry, _) = storage
            .put_task("target", moved.clone(), None, transfer_intent.clone())
            .await
            .unwrap();
        assert_eq!(rev1_retry, rev1);

        // Undo on the server target refuses (even with force) because commit is marked cadet-transfer.
        {
            let reg = Registry::load_existing(home.clone()).unwrap();
            let proj = reg.find("target").unwrap();
            let lock = reg.lock_tasks(proj, |_| {}).unwrap();
            let app = reg.open_local_app(proj, &lock).unwrap();
            let undo_err = app.undo_change(None, true).unwrap_err().to_string();
            assert!(
                undo_err.contains("laptop/LAP-1") && undo_err.contains("cannot be undone"),
                "expected transfer undo refusal: {undo_err}"
            );
        }

        // If target copy is edited, retry with expected: None must fail with RevisionMismatch (never clobber).
        let mut edited = moved.clone();
        edited.title = "Edited on server".into();
        storage
            .put_task(
                "target",
                edited,
                Some(rev1),
                WriteIntent {
                    command: None,
                    operation: Some(cadet_core::WriteOperation::Edit),
                    normalize_due_spelling: false,
                    set: BTreeSet::from(["title".into()]),
                    transfer_from: None,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let clobber = storage
            .put_task("target", moved.clone(), None, transfer_intent.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(clobber, StorageError::RevisionMismatch),
            "expected RevisionMismatch, got {clobber:?}"
        );

        // Reserved key taken by another task meanwhile: server must NOT overwrite TGT-2,
        // and must store the transferred copy under a fresh key (TGT-3).
        let n2 = storage.allocate_key_number("target", "TGT").await.unwrap();
        assert_eq!(n2, 2);
        let squatter_uid = TaskUid::generate();
        std::fs::write(
            target_dir.join("TGT-2-squatter.md"),
            format!(
                "---\nuid: {}\nkey: TGT-2\ntitle: Squatter task\nstate: todo\n---\n",
                squatter_uid.as_str()
            ),
        )
        .unwrap();
        let moved2_uid = TaskUid::generate();
        let moved2 = Task {
            uid: moved2_uid.clone(),
            key: TaskKey::new("TGT", n2),
            title: "Should get fresh key".into(),
            state: "todo".into(),
            created: now,
            updated: now,
            due: None,
            priority: cadet_core::Priority::Normal,
            tags: vec![],
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: vec![],
            parent: None,
            fields: BTreeMap::new(),
            body: String::new(),
        };
        let (rev2, _) = storage
            .put_task("target", moved2.clone(), None, transfer_intent.clone())
            .await
            .unwrap();
        let stored2 = storage
            .get_task("target", moved2_uid.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored2.key, TaskKey::new("TGT", 3));
        // Squatter TGT-2 must be untouched!
        let squatter = storage
            .get_task("target", squatter_uid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(squatter.title, "Squatter task");
        // Retrying the original PUT (still carrying TGT-2) after lost answer is idempotent!
        let (rev2_retry, _) = storage
            .put_task("target", moved2, None, transfer_intent.clone())
            .await
            .unwrap();
        assert_eq!(rev2_retry, rev2);

        // Duplicate UID in served peer project refuses naming peer.
        let n_dup = storage.allocate_key_number("target", "TGT").await.unwrap();
        let dup_peer = Task {
            uid: peer_uid,
            key: TaskKey::new("TGT", n_dup),
            title: "Dup peer".into(),
            state: "todo".into(),
            created: now,
            updated: now,
            due: None,
            priority: cadet_core::Priority::Normal,
            tags: vec![],
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: vec![],
            parent: None,
            fields: BTreeMap::new(),
            body: String::new(),
        };
        let dup_peer_err = storage
            .put_task("target", dup_peer, None, transfer_intent.clone())
            .await
            .unwrap_err()
            .to_string();
        assert!(dup_peer_err.contains("peer"), "{dup_peer_err}");

        // Duplicate UID in UNSERVED hidden project refuses WITHOUT leaking project name or key.
        let n_hid = storage.allocate_key_number("target", "TGT").await.unwrap();
        let dup_hid = Task {
            uid: hidden_uid,
            key: TaskKey::new("TGT", n_hid),
            title: "Dup hidden".into(),
            state: "todo".into(),
            created: now,
            updated: now,
            due: None,
            priority: cadet_core::Priority::Normal,
            tags: vec![],
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: vec![],
            parent: None,
            fields: BTreeMap::new(),
            body: String::new(),
        };
        let dup_hid_err = storage
            .put_task("target", dup_hid, None, transfer_intent)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            dup_hid_err.contains("another project on this server"),
            "{dup_hid_err}"
        );
        assert!(!dup_hid_err.contains("hidden"), "{dup_hid_err}");
        assert!(!dup_hid_err.contains("HID-1"), "{dup_hid_err}");
    }

    #[tokio::test]
    async fn lookup_transfer_follows_hops_and_hides_unserved_destinations() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let a_dir = home.join("a");
        let b_dir = home.join("b");
        let c_dir = home.join("c");
        let secret_dir = home.join("secret");
        for (folder, id, prefix) in [
            (&a_dir, "a", "AAA"),
            (&b_dir, "b", "BBB"),
            (&c_dir, "c", "CCC"),
            (&secret_dir, "secret", "SEC"),
        ] {
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(
                folder.join("project.toml"),
                format!(
                    "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{prefix}\"\n\
                     [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
                ),
            )
            .unwrap();
        }
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[projects.a]\nbackend = \"markdown\"\npath = \"{}\"\n\n\
                 [projects.b]\nbackend = \"markdown\"\npath = \"{}\"\n\n\
                 [projects.c]\nbackend = \"markdown\"\npath = \"{}\"\n\n\
                 [projects.secret]\nbackend = \"markdown\"\npath = \"{}\"\n",
                a_dir.display(),
                b_dir.display(),
                c_dir.display(),
                secret_dir.display(),
            ),
        )
        .unwrap();

        let now = jiff::Timestamp::now();
        // 1) Multi-hop served: a/AAA-1 -> b/BBB-1 -> c/CCC-1 (live)
        let uid_live = TaskUid::generate();
        std::fs::create_dir_all(a_dir.join("transferred")).unwrap();
        std::fs::create_dir_all(b_dir.join("transferred")).unwrap();
        std::fs::create_dir_all(secret_dir.join("transferred")).unwrap();
        std::fs::write(
            a_dir.join("transferred/AAA-1.toml"),
            cadet_core::TransferRecord {
                from_key: TaskKey::new("AAA", 1),
                uid: uid_live.clone(),
                to_project: "b".into(),
                to_key: TaskKey::new("BBB", 1),
                transferred_at: now,
            }
            .render_toml(),
        )
        .unwrap();
        std::fs::write(
            b_dir.join("transferred/BBB-1.toml"),
            cadet_core::TransferRecord {
                from_key: TaskKey::new("BBB", 1),
                uid: uid_live.clone(),
                to_project: "c".into(),
                to_key: TaskKey::new("CCC", 1),
                transferred_at: now,
            }
            .render_toml(),
        )
        .unwrap();
        std::fs::write(
            c_dir.join("CCC-1.md"),
            format!(
                "---\nuid: {}\nkey: CCC-1\ntitle: Live at C\nstate: todo\n---\n",
                uid_live.as_str()
            ),
        )
        .unwrap();

        // 2) Served -> unserved: a/AAA-2 -> secret/SEC-1
        let uid_hidden = TaskUid::generate();
        std::fs::write(
            a_dir.join("transferred/AAA-2.toml"),
            cadet_core::TransferRecord {
                from_key: TaskKey::new("AAA", 2),
                uid: uid_hidden.clone(),
                to_project: "secret".into(),
                to_key: TaskKey::new("SEC", 1),
                transferred_at: now,
            }
            .render_toml(),
        )
        .unwrap();
        std::fs::write(
            secret_dir.join("SEC-1.md"),
            format!(
                "---\nuid: {}\nkey: SEC-1\ntitle: Classified\nstate: todo\n---\n",
                uid_hidden.as_str()
            ),
        )
        .unwrap();

        // 3) Served -> unserved -> served: a/AAA-3 -> secret/SEC-2 -> c/CCC-2 (must NOT leak secret in hops!)
        let uid_through_hidden = TaskUid::generate();
        std::fs::write(
            a_dir.join("transferred/AAA-3.toml"),
            cadet_core::TransferRecord {
                from_key: TaskKey::new("AAA", 3),
                uid: uid_through_hidden.clone(),
                to_project: "secret".into(),
                to_key: TaskKey::new("SEC", 2),
                transferred_at: now,
            }
            .render_toml(),
        )
        .unwrap();
        std::fs::write(
            secret_dir.join("transferred/SEC-2.toml"),
            cadet_core::TransferRecord {
                from_key: TaskKey::new("SEC", 2),
                uid: uid_through_hidden.clone(),
                to_project: "c".into(),
                to_key: TaskKey::new("CCC", 2),
                transferred_at: now,
            }
            .render_toml(),
        )
        .unwrap();
        std::fs::write(
            c_dir.join("CCC-2.md"),
            format!(
                "---\nuid: {}\nkey: CCC-2\ntitle: Back in C\nstate: todo\n---\n",
                uid_through_hidden.as_str()
            ),
        )
        .unwrap();

        // 4) Served -> served (deleted): a/AAA-4 -> b/BBB-9
        let uid_deleted = TaskUid::generate();
        std::fs::write(
            a_dir.join("transferred/AAA-4.toml"),
            cadet_core::TransferRecord {
                from_key: TaskKey::new("AAA", 4),
                uid: uid_deleted.clone(),
                to_project: "b".into(),
                to_key: TaskKey::new("BBB", 9),
                transferred_at: now,
            }
            .render_toml(),
        )
        .unwrap();

        let storage =
            ConfiguredStorage::open(home, Some(&["a".into(), "b".into(), "c".into()])).unwrap();

        // Non-transferred key -> None
        assert!(
            storage
                .lookup_transfer("a", TaskKey::new("AAA", 99))
                .await
                .unwrap()
                .is_none()
        );

        // Multi-hop served -> Live
        let res1 = storage
            .lookup_transfer("a", TaskKey::new("AAA", 1))
            .await
            .unwrap()
            .unwrap();
        match res1 {
            TransferLookupResponse::Live {
                project,
                key,
                task,
                hops,
                ..
            } => {
                assert_eq!(project, "c");
                assert_eq!(key, "CCC-1");
                assert_eq!(task.title, "Live at C");
                assert_eq!(hops.len(), 2);
            }
            other => panic!("expected Live, got {other:?}"),
        }

        // Hidden destination -> Hidden with zero leakage
        let res2 = storage
            .lookup_transfer("a", TaskKey::new("AAA", 2))
            .await
            .unwrap()
            .unwrap();
        let json2 = serde_json::to_string(&res2).unwrap();
        assert!(
            matches!(res2, TransferLookupResponse::Hidden { .. }),
            "expected Hidden, got {res2:?}"
        );
        assert!(
            !json2.contains("secret") && !json2.contains("SEC-1"),
            "{json2}"
        );

        // Through unserved back to served -> Live at C, with secret stripped from hops
        let res3 = storage
            .lookup_transfer("a", TaskKey::new("AAA", 3))
            .await
            .unwrap()
            .unwrap();
        let json3 = serde_json::to_string(&res3).unwrap();
        assert!(matches!(res3, TransferLookupResponse::Live { ref project, .. } if project == "c"));
        assert!(
            !json3.contains("secret") && !json3.contains("SEC-2"),
            "{json3}"
        );

        // Deleted at served destination -> Deleted
        let res4 = storage
            .lookup_transfer("a", TaskKey::new("AAA", 4))
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(res4, TransferLookupResponse::Deleted { ref project, ref key, .. } if project == "b" && key == "BBB-9"),
            "expected Deleted, got {res4:?}"
        );

        // 5) Malformed forwarding record returns sanitized Conflict without server filesystem paths.
        std::fs::write(a_dir.join("transferred/AAA-5.toml"), "not valid toml [[[").unwrap();
        let err5 = storage
            .lookup_transfer("a", TaskKey::new("AAA", 5))
            .await
            .unwrap_err();
        let err5_msg = err5.to_string();
        assert!(
            matches!(err5, StorageError::Conflict(_))
                && !err5_msg.contains(a_dir.to_str().unwrap()),
            "{err5_msg}"
        );
    }

    #[tokio::test]
    async fn configured_storage_transfer_guards_prefix_transitions_and_transfer_records() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("cadet");
        let work_dir = dir.path().join("work");
        std::fs::create_dir_all(&work_dir).unwrap();
        std::fs::write(
            work_dir.join("project.toml"),
            "[project]\nid = \"work\"\nname = \"work\"\nprefix = \"WRK\"\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n\
             [workflow.transitions]\ntodo = [\"doing\"]\ndoing = [\"done\"]\ndone = []\n",
        )
        .unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[projects.work]\nbackend = \"markdown\"\npath = \"{}\"\n",
                work_dir.display()
            ),
        )
        .unwrap();

        // Pre-seed a transferred record at WRK-1 so key_taken_by_transfer_record triggers reallocation.
        let now = jiff::Timestamp::now();
        std::fs::create_dir_all(work_dir.join("transferred")).unwrap();
        std::fs::write(
            work_dir.join("transferred/WRK-1.toml"),
            cadet_core::TransferRecord {
                from_key: TaskKey::new("WRK", 1),
                uid: TaskUid::generate(),
                to_project: "other".into(),
                to_key: TaskKey::new("OTH", 1),
                transferred_at: now,
            }
            .render_toml(),
        )
        .unwrap();

        let storage = ConfiguredStorage::open(home, Some(&["work".into()])).unwrap();

        // Blank / unsafe transfer_from is refused.
        let bad_uid = TaskUid::generate();
        let bad_task = Task {
            uid: bad_uid,
            key: TaskKey::new("WRK", 1),
            title: "Bad from".into(),
            state: "todo".into(),
            created: now,
            updated: now,
            due: None,
            priority: cadet_core::Priority::Normal,
            tags: Vec::new(),
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
            fields: BTreeMap::new(),
            body: String::new(),
        };
        let blank_err = storage
            .put_task(
                "work",
                bad_task.clone(),
                None,
                WriteIntent {
                    command: None,
                    operation: Some(cadet_core::WriteOperation::Edit),
                    normalize_due_spelling: true,
                    set: BTreeSet::new(),
                    transfer_from: Some("   ".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(blank_err, StorageError::Conflict(_)),
            "{blank_err:?}"
        );

        // Incoming transfer requesting WRK-1 (taken by transferred/WRK-1.toml) reallocates to WRK-2.
        let mut t = bad_task;
        t.uid = TaskUid::generate();
        t.title = "Incoming".into();
        let transfer_intent = WriteIntent {
            command: None,
            operation: Some(cadet_core::WriteOperation::Edit),
            normalize_due_spelling: true,
            set: BTreeSet::new(),
            transfer_from: Some("own".into()),
            ..Default::default()
        };
        let (rev, _) = storage
            .put_task("work", t.clone(), None, transfer_intent.clone())
            .await
            .unwrap();
        let stored = storage
            .get_task("work", t.uid.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.key, TaskKey::new("WRK", 2));

        // Retry with wrong prefix and transfer_from must NOT fall through to revision-only match!
        let mut wrong_prefix = stored.clone();
        wrong_prefix.key = TaskKey::new("OTH", 2);
        let prefix_err = storage
            .put_task("work", wrong_prefix, None, transfer_intent.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(prefix_err, StorageError::RevisionMismatch),
            "{prefix_err:?}"
        );

        // Non-direct workflow transition (todo -> done) succeeds on transfer update (transfer_from = Some),
        // while a normal edit without transfer_from is refused by workflow.transitions.
        let mut jumped = stored.clone();
        jumped.state = "done".into();
        let normal_err = storage
            .put_task(
                "work",
                jumped.clone(),
                Some(rev.clone()),
                WriteIntent {
                    command: None,
                    operation: Some(cadet_core::WriteOperation::Edit),
                    normalize_due_spelling: true,
                    set: BTreeSet::new(),
                    transfer_from: None,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(normal_err, StorageError::BadRequest(_)),
            "{normal_err:?}"
        );
        storage
            .put_task("work", jumped, Some(rev), transfer_intent)
            .await
            .unwrap();
        let after = storage.get_task("work", t.uid).await.unwrap().unwrap();
        assert_eq!(after.state, "done");
    }

    #[tokio::test]
    async fn configured_storage_transfer_readiness_and_delete_expected_key() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("cadet");
        let work_dir = dir.path().join("work");
        let served_broken = dir.path().join("broken");
        let unserved_broken = dir.path().join("secret");
        for (p, id, pref) in [
            (&work_dir, "work", "WRK"),
            (&served_broken, "broken", "BRK"),
            (&unserved_broken, "secret", "SEC"),
        ] {
            std::fs::create_dir_all(p).unwrap();
            std::fs::write(
                p.join("project.toml"),
                format!(
                    "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{pref}\"\n\
                     [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
                ),
            )
            .unwrap();
        }
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[projects.work]\nbackend = \"markdown\"\npath = \"{}\"\n\
                 [projects.broken]\nbackend = \"markdown\"\npath = \"{}\"\n\
                 [projects.secret]\nbackend = \"markdown\"\npath = \"{}\"\n",
                work_dir.display(),
                served_broken.display(),
                unserved_broken.display(),
            ),
        )
        .unwrap();

        let storage =
            ConfiguredStorage::open(home, Some(&["work".into(), "broken".into()])).unwrap();

        // Healthy: readiness passes.
        storage.check_transfer_readiness("work").await.unwrap();

        // Break served `broken`: readiness names `broken` (no raw server paths).
        let broken_toml = std::fs::read_to_string(served_broken.join("project.toml")).unwrap();
        std::fs::write(served_broken.join("project.toml"), "invalid toml [[[").unwrap();
        let err_served = storage
            .check_transfer_readiness("work")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err_served.contains("`broken`")
                && !err_served.contains(served_broken.to_str().unwrap()),
            "{err_served}"
        );
        std::fs::write(served_broken.join("project.toml"), broken_toml).unwrap();
        storage.check_transfer_readiness("work").await.unwrap();

        // Break unserved `secret`: readiness AND PUT both return the neutral message (zero mention of `secret` or another project!).
        let secret_toml = std::fs::read_to_string(unserved_broken.join("project.toml")).unwrap();
        std::fs::write(unserved_broken.join("project.toml"), "invalid toml [[[").unwrap();
        let err_unserved = match storage.check_transfer_readiness("work").await.unwrap_err() {
            StorageError::Conflict(msg) => msg,
            other => panic!("expected Conflict, got {other:?}"),
        };
        assert_eq!(
            err_unserved,
            "the server cannot check for duplicate tasks right now — see the server log"
        );
        assert!(
            !err_unserved.contains("secret") && !err_unserved.contains("another project"),
            "{err_unserved}"
        );
        let now = jiff::Timestamp::now();
        let incoming = Task {
            uid: TaskUid::generate(),
            key: TaskKey::new("WRK", 1),
            title: "Blocked incoming".into(),
            state: "todo".into(),
            created: now,
            updated: now,
            due: None,
            priority: cadet_core::Priority::Normal,
            tags: Vec::new(),
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
            fields: BTreeMap::new(),
            body: String::new(),
        };
        let err_put = match storage
            .put_task(
                "work",
                incoming.clone(),
                None,
                WriteIntent {
                    command: None,
                    operation: Some(cadet_core::WriteOperation::Edit),
                    normalize_due_spelling: true,
                    set: BTreeSet::new(),
                    transfer_from: Some("own".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err()
        {
            StorageError::Conflict(msg) => msg,
            other => panic!("expected Conflict, got {other:?}"),
        };
        assert_eq!(
            err_put,
            "the server cannot check for duplicate tasks right now — see the server log"
        );

        // Fix `secret`, store task at WRK-1, verify delete_task_with_key refuses wrong key and deletes matching key.
        std::fs::write(unserved_broken.join("project.toml"), secret_toml).unwrap();
        let (rev, _) = storage
            .put_task(
                "work",
                incoming.clone(),
                None,
                WriteIntent {
                    command: None,
                    operation: Some(cadet_core::WriteOperation::Edit),
                    normalize_due_spelling: true,
                    set: BTreeSet::new(),
                    transfer_from: Some("own".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let wrong_del = storage
            .delete_task_with_key(
                "work",
                incoming.uid.clone(),
                Some(rev.clone()),
                Some(TaskKey::new("WRK", 99)),
                false,
                true,
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(wrong_del, StorageError::Conflict(_)),
            "{wrong_del:?}"
        );
        assert!(
            storage
                .get_task("work", incoming.uid.clone())
                .await
                .unwrap()
                .is_some()
        );
        storage
            .delete_task_with_key(
                "work",
                incoming.uid.clone(),
                Some(rev),
                Some(TaskKey::new("WRK", 1)),
                false,
                true,
                None,
            )
            .await
            .unwrap();
        assert!(
            storage
                .get_task("work", incoming.uid)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn list_projects_skips_project_with_malformed_due_default_instead_of_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let good = dir.path().join("good");
        let bad = dir.path().join("bad");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&good).unwrap();
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[projects.good]\nbackend = \"markdown\"\npath = '{}'\n\
                 [projects.bad]\nbackend = \"markdown\"\npath = '{}'\n",
                good.display(),
                bad.display()
            ),
        )
        .unwrap();
        std::fs::write(
            good.join("project.toml"),
            "[project]\nid = \"good\"\nname = \"Good\"\nprefix = \"GD\"\n\
             [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
        )
        .unwrap();
        std::fs::write(
            bad.join("project.toml"),
            "[project]\nid = \"bad\"\nname = \"Bad\"\nprefix = \"BD\"\n\
             [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n\
             [defaults]\ndue = \"10é\"\n",
        )
        .unwrap();

        let storage = ConfiguredStorage::open(home, None).unwrap();
        let projects = storage.list_projects().await.unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].id, "good");
    }

    #[tokio::test]
    async fn configured_put_allows_edits_on_tasks_with_bad_missing_and_odd_fields() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[projects.work]\nbackend = \"markdown\"\npath = '{}'\n",
                work.display()
            ),
        )
        .unwrap();
        std::fs::write(
            work.join("project.toml"),
            "[project]\nid = \"work\"\nname = \"Work\"\nprefix = \"WRK\"\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n\
             [[fields]]\nname = \"owner\"\ntype = \"str\"\n\
             [[fields]]\nname = \"estimate\"\ntype = \"int\"\n\
             [[fields]]\nname = \"size\"\ntype = \"enum\"\nvalues = [\"s\", \"m\"]\n\
             [[fields]]\nname = \"flag\"\ntype = \"bool\"\n\
             [[fields]]\nname = \"note\"\ntype = \"str\"\n\
             [[fields]]\nname = \"req\"\ntype = \"str\"\nrequired = true\n",
        )
        .unwrap();

        let uid_prereq = TaskUid::generate();
        std::fs::write(
            work.join("prereq.md"),
            format!(
                "---\nuid: {}\nkey: WRK-1\ntitle: \"Prereq\"\nstate: done\n\
                 created: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\nreq: ok\n---\n",
                uid_prereq.as_str()
            ),
        )
        .unwrap();
        let uid = TaskUid::generate();
        let path = work.join("odd.md");
        std::fs::write(
            &path,
            format!(
                "---\nuid: {}\nkey: WRK-2\ntitle: \"Odd\"\nstate: todo\n\
                 created: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\n\
                 estimate: 3h\nsize: xxl\nflag: True # checked\nnote: null\n---\n",
                uid.as_str()
            ),
        )
        .unwrap();

        let storage = ConfiguredStorage::open(home, None).unwrap();
        let current = storage
            .get_task("work", uid.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            current.fields.get("flag"),
            Some(&cadet_core::FieldValue::Bool(true))
        );
        assert!(!current.fields.contains_key("note"));

        let mut claimed = current.clone();
        claimed.state = "doing".into();
        claimed
            .fields
            .insert("owner".into(), cadet_core::FieldValue::Str("alice".into()));
        let (rev, _) = storage
            .put_task(
                "work",
                claimed.clone(),
                Some(cadet_core::revision(&current)),
                WriteIntent {
                    operation: Some(cadet_core::WriteOperation::Claim),
                    set: BTreeSet::from(["state".into(), "owner".into()]),
                    ..WriteIntent::default()
                },
            )
            .await
            .unwrap();

        let mut released = claimed.clone();
        released.state = "todo".into();
        released.fields.remove("owner");
        let (rev, _) = storage
            .put_task(
                "work",
                released.clone(),
                Some(rev),
                WriteIntent {
                    operation: Some(cadet_core::WriteOperation::Release),
                    set: BTreeSet::from(["state".into(), "owner".into()]),
                    ..WriteIntent::default()
                },
            )
            .await
            .unwrap();

        let mut linked = released.clone();
        linked.depends_on.push(uid_prereq.as_str().to_string());
        let (rev, _) = storage
            .put_task(
                "work",
                linked.clone(),
                Some(rev),
                WriteIntent {
                    operation: Some(cadet_core::WriteOperation::Edit),
                    ..WriteIntent::default()
                },
            )
            .await
            .unwrap();

        let mut done = linked.clone();
        done.state = "done".into();
        let (rev, _) = storage
            .put_task(
                "work",
                done.clone(),
                Some(rev),
                WriteIntent {
                    operation: Some(cadet_core::WriteOperation::Edit),
                    ..WriteIntent::default()
                },
            )
            .await
            .unwrap();

        let mut bad_edit = done.clone();
        bad_edit
            .fields
            .insert("size".into(), cadet_core::FieldValue::Str("giant".into()));
        let err = storage
            .put_task(
                "work",
                bad_edit,
                Some(rev.clone()),
                WriteIntent {
                    operation: Some(cadet_core::WriteOperation::Edit),
                    set: BTreeSet::from(["size".into()]),
                    ..WriteIntent::default()
                },
            )
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("size") && msg.contains("giant"), "{msg}");

        let unchanged_bad_set = storage
            .put_task(
                "work",
                done.clone(),
                Some(rev.clone()),
                WriteIntent {
                    operation: Some(cadet_core::WriteOperation::Edit),
                    set: BTreeSet::from(["estimate".into()]),
                    ..WriteIntent::default()
                },
            )
            .await
            .unwrap_err();
        let msg = unchanged_bad_set.to_string();
        assert!(msg.contains("estimate") && msg.contains("3h"), "{msg}");

        let absent_req_set = storage
            .put_task(
                "work",
                done.clone(),
                Some(rev.clone()),
                WriteIntent {
                    operation: Some(cadet_core::WriteOperation::Edit),
                    set: BTreeSet::from(["req".into()]),
                    ..WriteIntent::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            absent_req_set.to_string().contains("req"),
            "{absent_req_set}"
        );

        let transfer_err = storage
            .put_task(
                "work",
                done.clone(),
                Some(rev.clone()),
                WriteIntent {
                    operation: Some(cadet_core::WriteOperation::Edit),
                    transfer_from: Some("other".into()),
                    ..WriteIntent::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(transfer_err, StorageError::BadRequest(ref msg) if msg.contains("req")),
            "transfer update must keep full validation: {transfer_err:?}"
        );

        let mut repaired = done.clone();
        repaired
            .fields
            .insert("estimate".into(), cadet_core::FieldValue::Int(4));
        storage
            .put_task(
                "work",
                repaired,
                Some(rev),
                WriteIntent {
                    operation: Some(cadet_core::WriteOperation::Edit),
                    set: BTreeSet::from(["estimate".into()]),
                    ..WriteIntent::default()
                },
            )
            .await
            .unwrap();

        let disk = std::fs::read_to_string(&path).unwrap();
        assert!(disk.contains("state: done\n"), "{disk}");
        assert!(disk.contains(uid_prereq.as_str()), "{disk}");
        assert!(disk.contains("estimate: 4\n"), "{disk}");
        assert!(disk.contains("size: xxl\n"), "{disk}");
        assert!(disk.contains("flag: True # checked\n"), "{disk}");
        assert!(disk.contains("note: null\n"), "{disk}");

        let uid_due = TaskUid::generate();
        let due_path = work.join("bad-due.md");
        std::fs::write(
            &due_path,
            format!(
                "---\nuid: {}\nkey: WRK-3\ntitle: \"Bad due\"\nstate: todo\n\
                 due: \"2026-08-10\\nstate: done\"\n\
                 req:\n  nested: true\n---\n",
                uid_due.as_str()
            ),
        )
        .unwrap();
        let bad_due_task = storage
            .get_task("work", uid_due.clone())
            .await
            .unwrap()
            .unwrap();
        let bad_due_rev = cadet_core::revision(&bad_due_task);

        let due_err = storage
            .put_task(
                "work",
                bad_due_task.clone(),
                Some(bad_due_rev.clone()),
                WriteIntent {
                    operation: Some(cadet_core::WriteOperation::Edit),
                    normalize_due_spelling: false,
                    set: BTreeSet::from(["due".into()]),
                    ..WriteIntent::default()
                },
            )
            .await
            .unwrap_err();
        assert!(due_err.to_string().contains("due"), "{due_err}");

        let nested_req_err = storage
            .put_task(
                "work",
                bad_due_task,
                Some(bad_due_rev),
                WriteIntent {
                    operation: Some(cadet_core::WriteOperation::Edit),
                    set: BTreeSet::from(["req".into()]),
                    ..WriteIntent::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            nested_req_err.to_string().contains("req"),
            "{nested_req_err}"
        );
        let due_disk = std::fs::read_to_string(&due_path).unwrap();
        assert!(due_disk.contains("req:\n  nested: true\n"), "{due_disk}");
    }

    #[test]
    fn app_error_preserves_busy_parent_lock_timeout_message() {
        let mapped = app_error("work", None, AppError::Busy);
        assert!(
            matches!(mapped, StorageError::Unavailable(ref msg) if msg == "the project is busy — try again"),
            "unexpected mapped error: {mapped:?}"
        );
    }

    #[test]
    fn app_error_preserves_busy_backend_lock_timeout_message() {
        let mapped = app_error("work", None, AppError::Backend(BackendError::ProjectBusy));
        assert!(
            matches!(mapped, StorageError::Unavailable(ref msg) if msg == "the project is busy — try again"),
            "unexpected mapped error: {mapped:?}"
        );
    }

    #[test]
    fn app_error_hides_backend_unavailable_local_path() {
        let mapped = app_error(
            "work",
            None,
            AppError::Backend(BackendError::Unavailable(
                "/private/secret/tasks.db was moved or replaced while this command ran".into(),
            )),
        );
        assert!(
            matches!(mapped, StorageError::Unavailable(ref msg) if msg == "the project's store is unavailable"),
            "unexpected mapped error: {mapped:?}"
        );
    }

    #[test]
    fn served_local_db_preserves_high_water_after_delete_and_index_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("work.db");
        let cfg = dir.path().join("work.toml");
        std::fs::write(
            &cfg,
            "[project]\nid = \"work\"\nprefix = \"ONE\"\n\
             [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            format!(
                "[projects.work]\nbackend = \"local-db\"\npath = '{}'\n",
                db.display()
            ),
        )
        .unwrap();

        let registry = Registry::load_existing(dir.path().to_path_buf()).unwrap();
        let project = registry.find("work").unwrap().clone();
        cadet_backend_local_db::LocalDbBackend::initialize(&project.place().unwrap()).unwrap();
        let lock = cadet_registry::lock_project(dir.path(), "work", |_| {}).unwrap();
        let logged_incomplete = Mutex::default();
        let served_ids = std::collections::BTreeSet::new();
        let served = || {
            let registry = Registry::load_existing(dir.path().to_path_buf()).unwrap();
            Served {
                project: registry.find("work").unwrap().clone(),
                registry,
                lock: &lock,
                served: &served_ids,
                logged_incomplete: &logged_incomplete,
            }
        };

        served()
            .with_reconciled(None, |app| app.add("one"))
            .unwrap();
        let two = served()
            .with_reconciled(None, |app| app.add("two"))
            .unwrap();
        served()
            .with_reconciled(None, |app| app.delete(&two.key))
            .unwrap();

        for suffix in ["", "-wal", "-shm"] {
            let path = dir.path().join(format!("index.db{suffix}"));
            if path.exists() {
                std::fs::remove_file(path).unwrap();
            }
        }

        let reserved = served()
            .with_reconciled(None, |app| app.reserve_key("ONE"))
            .unwrap();
        assert_eq!(reserved, 3);
    }

    #[tokio::test]
    async fn create_project_refuses_prefix_matching_existing_project_alias() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let existing_dir = dir.path().join("alpha");
        let new_root = dir.path().join("new-projects");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&existing_dir).unwrap();
        std::fs::create_dir_all(&new_root).unwrap();
        std::fs::write(
            existing_dir.join("project.toml"),
            "[project]\nid = \"alpha\"\nname = \"Alpha\"\nprefix = \"NEW\"\nprefix_aliases = [\"OLD\"]\n\
             [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
        )
        .unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[projects.alpha]\nbackend = \"markdown\"\npath = '{}'\n",
                existing_dir.display()
            ),
        )
        .unwrap();

        let storage = ConfiguredStorage::open_with_options(
            home,
            ProjectFilter::parse(None, None).unwrap(),
            Some(ProjectCreation { root: new_root }),
        )
        .unwrap();
        let err = storage
            .create_project(
                "beta".into(),
                "[project]\nid = \"beta\"\nname = \"Beta\"\nprefix = \"OLD\"\n\
                 [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
                    .into(),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("already used by project `alpha`"),
            "{err}"
        );
    }
}
