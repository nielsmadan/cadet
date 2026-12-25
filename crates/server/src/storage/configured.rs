use super::{BoxFuture, ProjectRecord, ScanResult, Storage, StorageError, WriteIntent, Written};
use cadet_app::{App, AppError, ClientWrite};
use cadet_core::{BackendError, ProjectConfig, Revision, Task, TaskUid};
use cadet_registry::{BackendKind, Project, Registry};
use cadet_remote_protocol::{TaskDto, validate_project_id};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const LOCAL_ONLY: &str = "this server serves projects configured on its own machine — create \
                          projects and change their configuration there";

// JavaScript and JSON tooling represents integers exactly only up to 53 bits.
const VERSION_MASK: u64 = (1 << 53) - 1;

#[derive(Clone)]
pub struct ConfiguredStorage {
    home: Arc<Path>,
    served: Arc<BTreeSet<String>>,
    logged_incomplete: Arc<Mutex<BTreeMap<String, Vec<String>>>>,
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

fn select_projects(
    registry: &Registry,
    allowed: Option<&[String]>,
) -> Result<BTreeSet<String>, String> {
    let Some(allowed) = allowed else {
        return Ok(registry
            .projects
            .iter()
            .filter(|project| match unservable_reason(project) {
                Some(reason) => {
                    tracing::warn!(project = %project.id, reason, "project not served");
                    false
                }
                None => true,
            })
            .map(|project| project.id.clone())
            .collect());
    };
    allowed
        .iter()
        .map(|id| {
            let project = registry
                .find(id)
                .ok_or_else(|| format!("cannot serve `{id}`: no such project is configured"))?;
            match unservable_reason(project) {
                Some(reason) => Err(format!("cannot serve `{id}`: {reason}")),
                None => Ok(id.clone()),
            }
        })
        .collect()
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

fn snapshot_hash(location: &str, tasks: &[Task]) -> Result<String, StorageError> {
    let tasks: Vec<TaskDto> = tasks.iter().map(TaskDto::from).collect();
    let body = serde_json::to_vec(&(location, tasks))
        .map_err(|err| StorageError::Internal(err.to_string()))?;
    Ok(blake3::hash(&body).to_hex().to_string())
}

fn unavailable(project: &str, message: &str, detail: impl std::fmt::Display) -> StorageError {
    tracing::warn!(project, error = %detail, "{message}");
    StorageError::Unavailable(message.into())
}

fn app_error(project: &str, uid: Option<&TaskUid>, err: AppError) -> StorageError {
    match err {
        AppError::Refused(message) | AppError::Dependency(message) => {
            StorageError::Conflict(message)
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
        AppError::Backend(err @ BackendError::Malformed { .. }) => {
            tracing::warn!(project, error = %err, "malformed task file");
            StorageError::Conflict(
                "the task's file is malformed — repair it on the machine that stores this project"
                    .into(),
            )
        }
        err => unavailable(project, "the project's store is unavailable", err),
    }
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

    fn open(&self) -> Result<App, StorageError> {
        self.config()?;
        self.registry
            .open_local_app_with_served(&self.project, self.lock, Some(self.served))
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

    fn snapshot(&self, app: &App) -> Result<(Vec<Task>, String, i64, bool), StorageError> {
        let failed = |err| app_error(&self.project.id, None, err);
        let tasks = app.reconciled_tasks().map_err(failed)?;
        let hash = snapshot_hash(&self.project.location(), &tasks)?;
        let seq = app.record_snapshot(&hash).map_err(failed)?;
        let complete = !app.scan_incomplete();
        Ok((tasks, format!("snapshot:{hash}"), seq, complete))
    }

    // The write has landed, so nothing after it may turn the answer into a failure.
    fn written(&self, app: &App) -> Written {
        let seq = match self.snapshot(app) {
            Ok((_, _, seq, _)) => seq,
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
        })
    }
}

struct CancelOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

impl ConfiguredStorage {
    pub fn open(home: PathBuf, allowed: Option<&[String]>) -> Result<Self, String> {
        let registry = Registry::load_existing(home.clone()).map_err(|err| err.to_string())?;
        Ok(Self {
            home: Arc::from(home),
            served: Arc::new(select_projects(&registry, allowed)?),
            logged_incomplete: Arc::default(),
        })
    }

    pub fn served(&self) -> impl Iterator<Item = &str> {
        self.served.iter().map(String::as_str)
    }

    fn with_project<T>(
        &self,
        id: &str,
        action: impl FnOnce(Served<'_>) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        self.with_project_checked(id, None, action)
    }

    fn with_project_checked<T>(
        &self,
        id: &str,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
        action: impl FnOnce(Served<'_>) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        let hidden = || StorageError::ProjectNotFound(id.to_string());
        if !self.served.contains(id) {
            return Err(hidden());
        }
        let lock = cadet_registry::lock_project(&self.home, id, |_| {}).map_err(|err| match err
            .kind()
        {
            std::io::ErrorKind::TimedOut => unavailable(id, "the project is busy — try again", err),
            _ => unavailable(id, "the project cannot be locked", err),
        })?;
        if cancelled.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
            return Err(unavailable(
                id,
                "the client disconnected before the write started",
                "connection closed",
            ));
        }
        let registry = Registry::load_existing(self.home.to_path_buf()).map_err(|err| {
            unavailable(id, "the server's project configuration cannot be read", err)
        })?;
        let project = registry
            .find(id)
            .filter(|project| project.backend != BackendKind::Remote)
            .cloned()
            .ok_or_else(hidden)?;
        if let Some(reason) = unservable_reason(&project) {
            return Err(unavailable(
                id,
                "the project's store is unavailable",
                reason,
            ));
        }
        action(Served {
            registry,
            project,
            lock: &lock,
            served: &self.served,
            logged_incomplete: &self.logged_incomplete,
        })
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
                storage.with_project_checked(&id, Some(&cancelled), action)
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

    fn health_check(&self) -> BoxFuture<'_, Result<(), StorageError>> {
        self.run(|storage| {
            Registry::load_existing(storage.home.to_path_buf())
                .map(|_| ())
                .map_err(|err| StorageError::Unavailable(err.to_string()))
        })
    }

    fn list_projects(&self) -> BoxFuture<'_, Result<Vec<ProjectRecord>, StorageError>> {
        self.run(|storage| {
            Ok(storage
                .served
                .iter()
                .filter_map(|id| {
                    storage
                        .with_project(id, |served| served.record())
                        .inspect_err(|err| {
                            tracing::warn!(project = %id, error = %err, "project left out of the list");
                        })
                        .ok()
                })
                .collect())
        })
    }

    fn create_project(
        &self,
        _id: String,
        _config_toml: String,
    ) -> BoxFuture<'_, Result<ProjectRecord, StorageError>> {
        Box::pin(async {
            Err(StorageError::Conflict(format!(
                "no such project is served here, and {LOCAL_ONLY}"
            )))
        })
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
                    normalize_due_spelling: intent.normalize_due_spelling,
                    set: intent.set,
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
        self.on_project_write(project_id, move |served| {
            served.with_reconciled(Some(&uid), |app| {
                app.delete_for_client(&uid, expected, command)?;
                Ok(served.written(app))
            })
        })
    }

    fn scan(
        &self,
        project_id: &str,
        _since: Option<&str>,
    ) -> BoxFuture<'_, Result<ScanResult, StorageError>> {
        self.on_project(project_id, |served| {
            let (tasks, cursor, _, complete) =
                served.with_reconciled(None, |app| Ok(served.snapshot(app)))??;
            Ok(ScanResult::Snapshot {
                complete,
                tasks,
                cursor,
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

        let storage = ConfiguredStorage::open(home.clone(), Some(&["served".to_string()])).unwrap();
        storage.scan("served", None).await.unwrap();
        let current = storage
            .get_task("served", uid.clone())
            .await
            .unwrap()
            .unwrap();
        let rev = cadet_core::revision(&current);

        // Write an open transfer intent for SRV-1 in the same CADET_HOME.
        let intent = cadet_app::OpenTransfer {
            version: 1,
            uid: uid.as_str().to_string(),
            source_project: "served".into(),
            source_key: "SRV-1".into(),
            source_revision: rev.as_str().to_string(),
            target_project: "other".into(),
            target_is_remote: false,
            target_key: Some("OTH-1".into()),
            target_written_revision: None,
            target_written_text_hash: None,
            target_committed: false,
            source_path: None,
            source_text_hash: None,
            source_text: None,
            dropped_frontmatter_keys: Vec::new(),
            stage: cadet_app::TransferStage::Written,
            state_override: None,
            drop_fields: false,
            dropped_fields: Vec::new(),
            state_mapped_from: None,
            batch_uids: vec![uid.as_str().to_string()],
            target_task: None,
            created_at: jiff::Timestamp::now().to_string(),
        };
        cadet_app::save_open_transfer(&home.join("transfers"), &intent).unwrap();

        let mut edited = current.clone();
        edited.title = "Attempted server edit".into();
        let put_err = storage
            .put_task(
                "served",
                edited,
                Some(rev.clone()),
                WriteIntent {
                    command: None,
                    operation: Some(cadet_core::WriteOperation::Edit),
                    normalize_due_spelling: false,
                    set: std::collections::BTreeSet::new(),
                },
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            put_err.contains("cadet --project served transfer SRV-1 --to other"),
            "put_task should refuse naming resume command: {put_err}"
        );

        let del_err = storage
            .delete_task("served", uid, Some(rev), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            del_err.contains("cadet --project served transfer SRV-1 --to other"),
            "delete_task should refuse naming resume command: {del_err}"
        );
    }
}
