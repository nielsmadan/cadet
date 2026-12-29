use crate::{App, AppError, TaskEligibility};
use cadet_core::*;
use cadet_store_sqlite::{SqliteIndex, TaskSummary};
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct CachedList {
    pub config: ProjectConfig,
    pub tasks: Vec<TaskSummary>,
    pub eligibility: BTreeMap<String, TaskEligibility>,
    pub synced_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct CachedDetail {
    pub config: ProjectConfig,
    pub task: Task,
    pub dependencies: Vec<Dependency>,
}

struct OnlyCached {
    remote: bool,
}

impl OnlyCached {
    fn refuse<T>() -> Result<T, BackendError> {
        Err(BackendError::Unavailable(
            "only cached tasks are open".into(),
        ))
    }
}

impl Backend for OnlyCached {
    fn load_project(&self) -> Result<ProjectConfig, BackendError> {
        Self::refuse()
    }

    fn save_project(&self, _cfg: ProjectConfig) -> Result<(), BackendError> {
        Self::refuse()
    }

    fn get(&self, _uid: TaskUid) -> Result<Option<Task>, BackendError> {
        Self::refuse()
    }

    fn put(
        &self,
        _task: Task,
        _expected: Option<Revision>,
        _options: PutOptions,
    ) -> Result<Revision, BackendError> {
        Self::refuse()
    }

    fn delete(&self, _uid: TaskUid, _expected: Option<Revision>) -> Result<(), BackendError> {
        Self::refuse()
    }

    fn adopt(
        &self,
        _path: String,
        _uid: TaskUid,
        _key: TaskKey,
        _now: jiff::Timestamp,
        _possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Task, BackendError> {
        Self::refuse()
    }

    fn scan(&self, _since: Option<Cursor>) -> Result<ChangeSet, BackendError> {
        Self::refuse()
    }

    fn has_authoritative_snapshots(&self) -> bool {
        true
    }

    fn is_remote(&self) -> bool {
        self.remote
    }
}

impl App {
    pub fn only_cached(index: SqliteIndex, project: String) -> Self {
        Self::new(Box::new(OnlyCached { remote: false }), index, None, project)
    }

    pub fn only_cached_remote(index: SqliteIndex, project: String) -> Self {
        Self::new(Box::new(OnlyCached { remote: true }), index, None, project)
    }

    pub fn read_together<T, E>(&self, read: impl FnOnce() -> Result<T, E>) -> Result<T, E>
    where
        E: From<cadet_store_sqlite::IndexError>,
    {
        self.index.read_together(read)
    }

    pub fn cached_list(&self) -> Result<CachedList, AppError> {
        self.index.read_together(|| {
            let config = self.load_cached_project()?;
            let tasks = self.list_cached_filtered(true, &TaskFilter::default())?;
            let mut snapshot = self.cached_dependency_snapshot()?;
            let all_links: Vec<String> = tasks
                .iter()
                .flat_map(|t| t.depends_on.iter().cloned())
                .collect();
            self.populate_foreign_cached(&mut snapshot, &all_links);
            Ok(CachedList {
                eligibility: Self::eligibility_with(&tasks, &snapshot, &config),
                tasks,
                config,
                synced_ms: self.last_sync_ms()?,
            })
        })
    }

    pub fn cache_written(&self, task: &Task) -> Result<(), AppError> {
        self.index
            .cache_upsert_tasks(&self.project, std::slice::from_ref(task))?;
        Ok(())
    }

    pub fn cached_detail(&self, uid: &TaskUid) -> Result<CachedDetail, AppError> {
        self.index.read_together(|| {
            let config = self.load_cached_project()?;
            let task = self
                .index
                .get_cached_task(&self.project, uid)?
                .ok_or(BackendError::NotFound)?;
            Ok(CachedDetail {
                dependencies: self.cached_task_dependencies(&task)?,
                task,
                config,
            })
        })
    }
}
