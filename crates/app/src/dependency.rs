use crate::{App, AppError};
use cadet_core::{
    BackendError, ChangeSet, Dependency, DependencyGraph, ProjectConfig, Snapshot, Task, TaskKey,
    TaskUid,
};
use cadet_store_sqlite::TaskSummary;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskEligibility {
    pub waits: Vec<Dependency>,
    pub is_eligible: bool,
    pub eligibility_unknown: bool,
}

pub(crate) struct DependencySnapshot {
    pub complete: bool,
    pub tasks: Vec<Task>,
    pub cached: Vec<TaskSummary>,
    pub unsafe_uids: BTreeSet<String>,
    pub unidentified: Vec<(String, Vec<String>)>,
    pub incomplete_paths: Vec<String>,
}

impl DependencySnapshot {
    pub fn incomplete_suffix(&self) -> String {
        if self.incomplete_paths.is_empty() {
            " (the server's log names the files)".to_string()
        } else {
            format!(" ({})", crate::format_path_list(&self.incomplete_paths))
        }
    }
    pub fn graph<'a>(&'a self, terminal: &'a [String]) -> DependencyGraph<'a> {
        DependencyGraph::new(self.tasks.iter(), terminal, &self.unsafe_uids)
    }

    pub fn resolve_prerequisite(
        &self,
        task: &Task,
        target: &str,
        terminal: &[String],
    ) -> Result<TaskUid, AppError> {
        let graph = self.graph(terminal);
        let uid = TaskUid::parse(target)
            .filter(|uid| graph.contains(uid.as_str()))
            .ok_or_else(|| {
                AppError::Dependency(format!(
                    "prerequisite {target} does not identify a unique task in this project"
                ))
            })?;
        if uid == task.uid {
            return Err(AppError::Dependency(format!(
                "{} cannot depend on itself",
                task.key
            )));
        }
        Ok(uid)
    }

    pub fn link_prerequisite(
        &mut self,
        task: &mut Task,
        target: &TaskUid,
        terminal: &[String],
    ) -> Result<(), AppError> {
        let graph = self.graph(terminal);
        if let Some(reason) = graph.invalid_reason(task.uid.as_str()) {
            return Err(AppError::Dependency(format!(
                "{} already has invalid prerequisites ({reason}); repair them before adding another",
                task.key
            )));
        }
        let link = target.as_str().to_string();
        let target_key = graph
            .direct(std::slice::from_ref(&link))
            .into_iter()
            .find_map(|dependency| dependency.key)
            .unwrap_or_else(|| link.clone());
        task.depends_on.push(link);
        self.tasks.retain(|t| t.uid != task.uid);
        self.tasks.push(task.clone());
        match self.graph(terminal).invalid_reason(task.uid.as_str()) {
            Some(reason) => Err(AppError::Dependency(format!(
                "{} cannot depend on {target_key}: {reason}",
                task.key
            ))),
            None => Ok(()),
        }
    }
}

impl App {
    pub(crate) fn cached_dependency_snapshot(&self) -> Result<DependencySnapshot, AppError> {
        let tasks = self.index.list_cached_tasks(&self.project)?;
        let cached = self.index.list_tasks(&self.project, true, &[])?;
        Ok(DependencySnapshot {
            complete: true,
            tasks,
            cached,
            unsafe_uids: BTreeSet::new(),
            unidentified: Vec::new(),
            incomplete_paths: Vec::new(),
        })
    }

    pub(crate) fn dependency_snapshot(&self) -> Result<DependencySnapshot, AppError> {
        if self.backend.has_authoritative_snapshots()
            && self
                .cache_complete
                .load(std::sync::atomic::Ordering::Relaxed)
            && self.index.cursor(&self.project)?.is_some()
        {
            return self.cached_dependency_snapshot();
        }
        let ChangeSet::Snapshot {
            snapshot, tasks, ..
        } = self.backend.scan(None)?
        else {
            return Err(AppError::Dependency(
                "expected a complete project snapshot".into(),
            ));
        };
        self.dependency_snapshot_from(snapshot, tasks)
    }

    fn dependency_snapshot_from(
        &self,
        snapshot: Snapshot,
        tasks: BTreeMap<String, Task>,
    ) -> Result<DependencySnapshot, AppError> {
        let cached = self.index.list_tasks(&self.project, true, &[])?;
        let keys: BTreeMap<_, _> = cached.iter().map(|t| (t.uid.as_str(), &t.key)).collect();
        let tasks = tasks
            .into_values()
            .map(|mut task| {
                if let Some(key) = keys.get(task.uid.as_str()) {
                    task.key = (*key).clone();
                }
                task
            })
            .collect();
        let unsafe_uids = snapshot
            .observed
            .iter()
            .filter(|o| o.unsafe_dependency_target)
            .filter_map(|o| o.uid.as_ref().map(|uid| uid.as_str().to_string()))
            .collect();
        let incomplete_paths: Vec<String> = snapshot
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
        Ok(DependencySnapshot {
            complete: snapshot.complete,
            tasks,
            cached,
            unsafe_uids,
            unidentified,
            incomplete_paths,
        })
    }

    pub fn list_eligibility(
        &self,
        tasks: &[TaskSummary],
    ) -> Result<BTreeMap<String, TaskEligibility>, AppError> {
        let snapshot = match self.take_cached_dependency_snapshot() {
            Some((snap, raw_tasks)) => Some(self.dependency_snapshot_from(snap, raw_tasks)?),
            None if tasks.iter().all(|task| task.depends_on.is_empty()) => None,
            None => Some(self.dependency_snapshot()?),
        };
        let Some(snapshot) = snapshot else {
            let pending_deletions = self.index.view(&self.project)?.pending_deletions;
            return Ok(tasks
                .iter()
                .map(|task| {
                    let is_eligible = TaskUid::parse(&task.uid)
                        .is_some_and(|uid| !pending_deletions.contains_key(&uid));
                    (
                        task.uid.clone(),
                        TaskEligibility {
                            waits: Vec::new(),
                            is_eligible,
                            eligibility_unknown: false,
                        },
                    )
                })
                .collect());
        };
        let cfg = self.backend.load_project()?;
        Ok(Self::eligibility_with(tasks, &snapshot, &cfg))
    }

    pub(crate) fn eligibility_with(
        tasks: &[TaskSummary],
        snapshot: &DependencySnapshot,
        cfg: &ProjectConfig,
    ) -> BTreeMap<String, TaskEligibility> {
        let graph = snapshot.graph(&cfg.workflow.terminal);
        tasks
            .iter()
            .map(|task| {
                let links = graph.links(&task.uid).unwrap_or(&task.depends_on);
                let mut direct = graph.direct(links);
                if !snapshot.complete {
                    for dependency in &mut direct {
                        dependency.reason = Some("incomplete_snapshot");
                    }
                }
                let waits: Vec<Dependency> = direct
                    .into_iter()
                    .filter(|dependency| dependency.reason.is_some())
                    .collect();
                let is_eligible = snapshot.complete
                    && graph.contains(&task.uid)
                    && graph.invalid_reason(&task.uid).is_none()
                    && waits.is_empty();
                (
                    task.uid.clone(),
                    TaskEligibility {
                        waits,
                        is_eligible,
                        eligibility_unknown: !snapshot.complete,
                    },
                )
            })
            .collect()
    }

    pub fn load_detail_by_uid(
        &self,
        uid: &TaskUid,
    ) -> Result<(Task, Vec<Dependency>, Option<String>), AppError> {
        if let Some(git) = &self.git {
            let ChangeSet::Snapshot {
                snapshot, tasks, ..
            } = self.backend.scan(None)?
            else {
                return Err(AppError::Dependency(
                    "expected a complete project snapshot".into(),
                ));
            };
            let matching_paths: Vec<&str> = snapshot
                .observed
                .iter()
                .filter(|o| o.uid.as_ref() == Some(uid))
                .map(|o| o.path.as_str())
                .collect();
            if matching_paths.is_empty() {
                return Err(BackendError::NotFound.into());
            }
            let chosen_path = if matching_paths.len() > 1 {
                let recorded = self
                    .index
                    .view(&self.project)?
                    .entries
                    .into_iter()
                    .find(|entry| &entry.uid == uid)
                    .map(|entry| entry.path);
                matching_paths
                    .iter()
                    .copied()
                    .find(|p| Some(*p) == recorded.as_deref())
                    .unwrap_or(matching_paths[0])
            } else {
                matching_paths[0]
            };
            let task = tasks
                .get(chosen_path)
                .cloned()
                .ok_or(BackendError::NotFound)?;
            let file_path = Some(
                git.work_tree()
                    .join(chosen_path)
                    .to_string_lossy()
                    .to_string(),
            );
            let deps = if task.depends_on.is_empty() {
                Vec::new()
            } else {
                let cfg = self.backend.load_project()?;
                let dep_snapshot = self.dependency_snapshot_from(snapshot, tasks)?;
                let mut direct = dep_snapshot
                    .graph(&cfg.workflow.terminal)
                    .direct(&task.depends_on);
                if !dep_snapshot.complete {
                    for dependency in &mut direct {
                        dependency.reason = Some("incomplete_snapshot");
                    }
                }
                direct
            };
            return Ok((task, deps, file_path));
        }

        let task = self.get_by_uid(uid)?.ok_or(BackendError::NotFound)?;
        let deps = self.task_dependencies(&task)?;
        Ok((task, deps, None))
    }

    fn list_dependencies_with(
        tasks: &mut Vec<TaskSummary>,
        eligible: bool,
        snapshot: &DependencySnapshot,
        cfg: &ProjectConfig,
    ) -> BTreeMap<String, Vec<Dependency>> {
        let graph = snapshot.graph(&cfg.workflow.terminal);
        let statuses: BTreeMap<_, _> = tasks
            .iter()
            .map(|task| {
                let links = graph.links(&task.uid).unwrap_or(&task.depends_on);
                let mut direct = graph.direct(links);
                if !snapshot.complete {
                    for dependency in &mut direct {
                        dependency.reason = Some("incomplete_snapshot");
                    }
                }
                (task.uid.clone(), direct)
            })
            .collect();
        if eligible {
            tasks.retain(|task| {
                graph.contains(&task.uid)
                    && graph.invalid_reason(&task.uid).is_none()
                    && statuses
                        .get(&task.uid)
                        .is_none_or(|links| links.iter().all(|link| link.reason.is_none()))
            });
        }
        statuses
    }

    pub fn list_dependencies(
        &self,
        tasks: &mut Vec<TaskSummary>,
        eligible: bool,
    ) -> Result<BTreeMap<String, Vec<Dependency>>, AppError> {
        if !eligible && tasks.iter().all(|task| task.depends_on.is_empty()) {
            return Ok(BTreeMap::new());
        }
        let snapshot = self.dependency_snapshot()?;
        if eligible && !snapshot.complete {
            return Err(AppError::Dependency(format!(
                "cannot check prerequisites from an incomplete project snapshot{}",
                snapshot.incomplete_suffix()
            )));
        }
        let cfg = self.backend.load_project()?;
        Ok(Self::list_dependencies_with(
            tasks, eligible, &snapshot, &cfg,
        ))
    }

    pub fn cached_list_dependencies(
        &self,
        tasks: &mut Vec<TaskSummary>,
    ) -> Result<BTreeMap<String, Vec<Dependency>>, AppError> {
        if tasks.iter().all(|task| task.depends_on.is_empty()) {
            return Ok(BTreeMap::new());
        }
        let snapshot = self.cached_dependency_snapshot()?;
        let cfg = self.load_cached_project()?;
        Ok(Self::list_dependencies_with(tasks, false, &snapshot, &cfg))
    }

    fn task_dependencies_with(
        task: &Task,
        snapshot: &DependencySnapshot,
        cfg: &ProjectConfig,
    ) -> Vec<Dependency> {
        let graph = snapshot.graph(&cfg.workflow.terminal);
        let mut direct = graph.direct(&task.depends_on);
        if !snapshot.complete {
            for dependency in &mut direct {
                dependency.reason = Some("incomplete_snapshot");
            }
        }
        direct
    }

    pub fn task_dependencies(&self, task: &Task) -> Result<Vec<Dependency>, AppError> {
        if task.depends_on.is_empty() {
            return Ok(Vec::new());
        }
        let snapshot = self.dependency_snapshot()?;
        let cfg = self.backend.load_project()?;
        Ok(Self::task_dependencies_with(task, &snapshot, &cfg))
    }

    pub fn cached_task_dependencies(&self, task: &Task) -> Result<Vec<Dependency>, AppError> {
        if task.depends_on.is_empty() {
            return Ok(Vec::new());
        }
        let snapshot = self.cached_dependency_snapshot()?;
        let cfg = self.load_cached_project()?;
        Ok(Self::task_dependencies_with(task, &snapshot, &cfg))
    }

    pub(crate) fn check_prerequisites(&self, task: &Task) -> Result<(), AppError> {
        for dependency in self.task_dependencies(task)? {
            if let Some(reason) = dependency.reason {
                return Err(AppError::Dependency(format!(
                    "{} is waiting for {} ({reason})",
                    task.key,
                    dependency.key.unwrap_or(dependency.uid)
                )));
            }
        }
        Ok(())
    }

    pub fn dependency_target(&self, key: &TaskKey) -> Result<TaskUid, AppError> {
        match self.get_by_key(key) {
            Ok(task) if task.key == *key => Ok(task.uid),
            Ok(_) => Err(AppError::Dependency(format!(
                "{key} is being renumbered; retry after reconciliation"
            ))),
            Err(AppError::NoSuchKey(_)) if key.prefix != self.backend.load_project()?.prefix => {
                Err(AppError::Dependency(format!(
                    "{key} is outside this project; prerequisites must be in the same project"
                )))
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn completion_snapshot(&self, reconciled: bool) -> Option<DependencySnapshot> {
        if !reconciled {
            self.warn("unblocked tasks unavailable: incomplete reconciliation".into());
            return None;
        }
        match self.dependency_snapshot() {
            Ok(snapshot) if snapshot.complete => Some(snapshot),
            Ok(_) => {
                self.warn("unblocked tasks unavailable: incomplete project snapshot".into());
                None
            }
            Err(error) => {
                self.warn(format!("unblocked tasks unavailable: {error}"));
                None
            }
        }
    }

    pub(crate) fn newly_unblocked(
        &self,
        before: Option<DependencySnapshot>,
        completed: &[Task],
        terminal: &[String],
    ) -> Option<Vec<Task>> {
        if completed.is_empty() {
            return Some(Vec::new());
        }
        let before = before?;
        let previous_states: BTreeMap<_, _> = before
            .tasks
            .iter()
            .map(|task| (&task.uid, &task.state))
            .collect();
        let changed: BTreeSet<_> = completed
            .iter()
            .filter(|task| {
                terminal.contains(&task.state)
                    && previous_states
                        .get(&task.uid)
                        .is_some_and(|state| !terminal.contains(state))
            })
            .map(|task| &task.uid)
            .collect();
        if changed.is_empty() {
            return Some(Vec::new());
        }
        let old_graph = before.graph(terminal);
        let waiting: BTreeSet<_> = before
            .tasks
            .iter()
            .filter(|task| {
                old_graph.contains(task.uid.as_str())
                    && task
                        .depends_on
                        .iter()
                        .any(|link| TaskUid::parse(link).is_some_and(|uid| changed.contains(&uid)))
                    && old_graph
                        .direct(&task.depends_on)
                        .iter()
                        .any(|link| link.reason.is_some())
            })
            .map(|task| &task.uid)
            .collect();
        if waiting.is_empty() {
            return Some(Vec::new());
        }
        let after = self.completion_snapshot(true)?;
        let new_graph = after.graph(terminal);
        let mut unblocked: Vec<_> = after
            .tasks
            .iter()
            .filter(|task| {
                waiting.contains(&task.uid)
                    && new_graph.contains(task.uid.as_str())
                    && new_graph.invalid_reason(task.uid.as_str()).is_none()
                    && new_graph
                        .direct(&task.depends_on)
                        .iter()
                        .all(|link| link.reason.is_none())
            })
            .cloned()
            .collect();
        unblocked.sort_by_key(|task| task.key.clone());
        Some(unblocked)
    }

    pub(crate) fn check_deletion_dependencies(&self, tasks: &[Task]) -> Result<(), AppError> {
        let snapshot = self.dependency_snapshot()?;
        if !snapshot.complete {
            return Err(AppError::Dependency(format!(
                "cannot check references from an incomplete project snapshot{}",
                snapshot.incomplete_suffix()
            )));
        }
        let keys = self.listed_keys(tasks)?;
        let deleting: BTreeMap<_, _> = tasks.iter().map(|task| &task.uid).zip(&keys).collect();
        let live_uids: BTreeSet<_> = snapshot
            .tasks
            .iter()
            .map(|task| task.uid.as_str())
            .collect();
        let references = snapshot
            .tasks
            .iter()
            .map(|task| (task.key.to_string(), &task.depends_on))
            .chain(
                snapshot
                    .cached
                    .iter()
                    .filter(|task| !live_uids.contains(task.uid.as_str()))
                    .map(|task| (task.key.to_string(), &task.depends_on)),
            )
            .chain(
                snapshot
                    .unidentified
                    .iter()
                    .map(|(path, links)| (path.clone(), links)),
            );
        for (dependent, links) in references {
            for target in links {
                if let Some(key) = TaskUid::parse(target).and_then(|uid| deleting.get(&uid)) {
                    return Err(AppError::Dependency(format!(
                        "cannot delete {key}: {dependent} depends on it; remove the prerequisite first"
                    )));
                }
            }
        }
        Ok(())
    }
}
