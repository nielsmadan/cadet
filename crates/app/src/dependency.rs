use crate::{App, AppError};
use cadet_core::{
    BackendError, ChangeSet, Dependency, DependencyGraph, ForeignTask, ProjectConfig, Snapshot,
    Task, TaskKey, TaskUid,
};
use cadet_store_sqlite::TaskSummary;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskEligibility {
    pub waits: Vec<Dependency>,
    pub is_eligible: bool,
    pub eligibility_unknown: bool,
}

#[derive(Debug, Clone)]
pub struct ForeignProjectInfo {
    pub id: String,
    pub prefix: Option<String>,
    pub is_local: bool,
    pub is_served: bool,
}

#[derive(Debug, Clone)]
pub struct ForeignProjectSnapshot {
    pub complete: bool,
    pub incomplete_paths: Vec<String>,
    pub terminal: Vec<String>,
    pub tasks: Vec<Task>,
    pub unsafe_uids: BTreeSet<String>,
    pub unidentified: Vec<(String, Vec<String>)>,
}

pub trait ForeignProjectReader: Send + Sync {
    fn other_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError>;
    fn read_project_fresh(&self, project_id: &str) -> Result<ForeignProjectSnapshot, AppError>;
    fn source_name(&self) -> Option<&str> {
        None
    }
    fn cached_source_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
        Ok(Vec::new())
    }
}

pub(crate) struct ForeignResolution {
    pub tasks: Vec<(String, Task, Vec<String>)>,
    pub unsafe_uids: BTreeSet<String>,
    pub errors: BTreeMap<String, (Option<String>, &'static str)>,
    pub missing_reason: &'static str,
    pub unreadable_details: Vec<String>,
    pub unserved_projects: BTreeSet<String>,
}

impl Default for ForeignResolution {
    fn default() -> Self {
        Self {
            tasks: Vec::new(),
            unsafe_uids: BTreeSet::new(),
            errors: BTreeMap::new(),
            missing_reason: "missing",
            unreadable_details: Vec::new(),
            unserved_projects: BTreeSet::new(),
        }
    }
}

pub(crate) struct DependencySnapshot {
    pub complete: bool,
    pub tasks: Vec<Task>,
    pub cached: Vec<TaskSummary>,
    pub unsafe_uids: BTreeSet<String>,
    pub unidentified: Vec<(String, Vec<String>)>,
    pub incomplete_paths: Vec<String>,
    pub foreign: ForeignResolution,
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
        DependencyGraph::with_foreign(
            self.tasks.iter(),
            terminal,
            &self.unsafe_uids,
            self.foreign
                .tasks
                .iter()
                .map(|(project, task, term)| ForeignTask {
                    project: project.as_str(),
                    task,
                    terminal: term.as_slice(),
                }),
            self.foreign.unsafe_uids.iter().map(String::as_str),
            self.foreign.errors.clone(),
            self.foreign.missing_reason,
        )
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
            foreign: ForeignResolution::default(),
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
            foreign: ForeignResolution::default(),
        })
    }

    pub(crate) fn populate_foreign(
        &self,
        snapshot: &mut DependencySnapshot,
        root_links: &[String],
    ) {
        let Some(reader) = &self.foreign_reader else {
            return;
        };
        struct ForeignWalk<'a> {
            local_map: BTreeMap<&'a str, &'a Task>,
            visited_local: BTreeSet<String>,
            queue: VecDeque<String>,
            queued: BTreeSet<String>,
            pending_local_dups: Vec<String>,
        }

        impl<'a> ForeignWalk<'a> {
            fn new(tasks: &'a [Task]) -> Self {
                Self {
                    local_map: tasks.iter().map(|t| (t.uid.as_str(), t)).collect(),
                    visited_local: BTreeSet::new(),
                    queue: VecDeque::new(),
                    queued: BTreeSet::new(),
                    pending_local_dups: Vec::new(),
                }
            }

            fn expand(&mut self, links: &[String]) {
                let mut stack = Vec::new();
                self.push_links(links, &mut stack);
                while let Some(local_uid) = stack.pop() {
                    if let Some(task) = self.local_map.get(local_uid.as_str()) {
                        self.push_links(&task.depends_on, &mut stack);
                    }
                }
            }

            fn push_links(&mut self, links: &[String], stack: &mut Vec<String>) {
                for raw in links {
                    let Some(uid) = TaskUid::parse(raw) else {
                        continue;
                    };
                    let s = uid.as_str().to_string();
                    if self.local_map.contains_key(s.as_str()) {
                        if self.visited_local.insert(s.clone()) {
                            self.pending_local_dups.push(s.clone());
                            stack.push(s);
                        }
                    } else if self.queued.insert(s.clone()) {
                        self.queue.push_back(s);
                    }
                }
            }
        }

        let mut walk = ForeignWalk::new(&snapshot.tasks);
        walk.expand(root_links);

        if walk.queue.is_empty() && walk.pending_local_dups.is_empty() {
            return;
        }
        let source_name = reader.source_name();
        let source_prefix = source_name.map(|s| format!("{s}/"));
        if source_name.is_some() {
            snapshot.foreign.missing_reason = "not_found_in_source";
        }
        let mut other_uids = self
            .index
            .other_project_uids(&self.project)
            .unwrap_or_default();
        if let Some(sp) = &source_prefix {
            for hints in other_uids.values_mut() {
                hints.retain(|p| p.starts_with(sp));
            }
        }
        let mut initial_dups: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for uid in walk.pending_local_dups.drain(..) {
            if let Some(hints) = other_uids.get(&uid)
                && !hints.is_empty()
            {
                initial_dups.insert(uid, hints.clone());
            }
        }
        if walk.queue.is_empty() && initial_dups.is_empty() {
            return;
        }
        let others = match reader.other_projects() {
            Ok(list) => list,
            Err(e) => {
                snapshot.foreign.missing_reason = "unreadable_project";
                snapshot.foreign.unreadable_details.push(e.to_string());
                return;
            }
        };
        let local_others: Vec<ForeignProjectInfo> = others
            .into_iter()
            .filter(|p| {
                if source_name.is_some() {
                    p.id != self.project
                } else {
                    p.is_local && p.id != self.project
                }
            })
            .collect();
        let served_map: BTreeMap<&str, bool> = local_others
            .iter()
            .map(|p| (p.id.as_str(), p.is_served))
            .collect();
        for p in &local_others {
            if !p.is_served {
                snapshot.foreign.unserved_projects.insert(p.id.clone());
            }
        }
        let mut loaded: BTreeMap<String, Result<ForeignProjectSnapshot, String>> = BTreeMap::new();
        let mut scanned_all = false;
        let mut recorded_task_uids: BTreeSet<String> = BTreeSet::new();
        let mut retried_hints: BTreeSet<String> = BTreeSet::new();

        let load_one = |loaded: &mut BTreeMap<String, Result<ForeignProjectSnapshot, String>>,
                        project_id: &str| {
            if !loaded.contains_key(project_id) {
                loaded.insert(
                    project_id.to_string(),
                    reader
                        .read_project_fresh(project_id)
                        .map_err(|e| e.to_string()),
                );
            }
        };

        let record_local_dups = |dups: BTreeMap<String, Vec<String>>,
                                 loaded: &mut BTreeMap<
            String,
            Result<ForeignProjectSnapshot, String>,
        >,
                                 foreign: &mut ForeignResolution| {
            for (uid, hints) in dups {
                let mut recorded = false;
                for hint_id in hints {
                    if !served_map.contains_key(hint_id.as_str()) {
                        continue;
                    }
                    load_one(loaded, &hint_id);
                    let is_served = served_map.get(hint_id.as_str()).copied().unwrap_or(true);
                    match loaded.get(&hint_id) {
                        Some(Ok(snap)) if !snap.complete => {
                            let proj = is_served.then(|| hint_id.clone());
                            foreign
                                .errors
                                .insert(uid.clone(), (proj, "incomplete_snapshot"));
                            if is_served {
                                let detail = format!(
                                    "project `{hint_id}` has incomplete files ({})",
                                    crate::format_path_list(&snap.incomplete_paths)
                                );
                                if !foreign.unreadable_details.contains(&detail) {
                                    foreign.unreadable_details.push(detail);
                                }
                            }
                        }
                        Some(Err(err)) => {
                            let proj = is_served.then(|| hint_id.clone());
                            foreign
                                .errors
                                .insert(uid.clone(), (proj, "unreadable_project"));
                            if is_served {
                                let detail = format!("project `{hint_id}`: {err}");
                                if !foreign.unreadable_details.contains(&detail) {
                                    foreign.unreadable_details.push(detail);
                                }
                            }
                        }
                        Some(Ok(snap)) if !recorded => {
                            if let Some(task) = snap.tasks.iter().find(|t| t.uid.as_str() == uid) {
                                foreign
                                    .tasks
                                    .push((hint_id, task.clone(), snap.terminal.clone()));
                                recorded = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
        };

        record_local_dups(initial_dups, &mut loaded, &mut snapshot.foreign);

        while let Some(uid) = walk.queue.pop_front() {
            let mut found_in: Vec<String> = Vec::new();
            let mut hinted_errors: Vec<(Option<String>, &'static str, Option<String>)> = Vec::new();

            let hints = other_uids.get(&uid).map(Vec::as_slice).unwrap_or(&[]);
            for hint_id in hints {
                if !served_map.contains_key(hint_id.as_str()) {
                    continue;
                }
                load_one(&mut loaded, hint_id);
                let mut found_here = false;
                if let Some(Ok(snap)) = loaded.get(hint_id) {
                    found_here = snap.tasks.iter().any(|t| t.uid.as_str() == uid);
                    if !found_here && snap.complete && retried_hints.insert(hint_id.clone()) {
                        // Moving-picture rule: re-read once more if index hinted this project.
                        loaded.insert(
                            hint_id.clone(),
                            reader
                                .read_project_fresh(hint_id)
                                .map_err(|e| e.to_string()),
                        );
                        if let Some(Ok(snap2)) = loaded.get(hint_id) {
                            found_here = snap2.tasks.iter().any(|t| t.uid.as_str() == uid);
                        }
                    }
                }
                if found_here {
                    found_in.push(hint_id.clone());
                } else {
                    match loaded.get(hint_id) {
                        Some(Ok(snap)) if !snap.complete => {
                            let is_served =
                                served_map.get(hint_id.as_str()).copied().unwrap_or(true);
                            let proj = is_served.then(|| hint_id.clone());
                            let detail = is_served.then(|| {
                                format!(
                                    "project `{hint_id}` has incomplete files ({})",
                                    crate::format_path_list(&snap.incomplete_paths)
                                )
                            });
                            hinted_errors.push((proj, "incomplete_snapshot", detail));
                        }
                        Some(Err(err)) => {
                            let is_served =
                                served_map.get(hint_id.as_str()).copied().unwrap_or(true);
                            let proj = is_served.then(|| hint_id.clone());
                            let detail = is_served.then(|| format!("project `{hint_id}`: {err}"));
                            hinted_errors.push((proj, "unreadable_project", detail));
                        }
                        _ => {}
                    }
                }
            }

            if found_in.is_empty() {
                for (proj_id, res) in &loaded {
                    if let Ok(snap) = res
                        && snap.tasks.iter().any(|t| t.uid.as_str() == uid)
                    {
                        found_in.push(proj_id.clone());
                    }
                }
            }

            if found_in.is_empty() && !scanned_all {
                for info in &local_others {
                    if !loaded.contains_key(&info.id) {
                        load_one(&mut loaded, &info.id);
                        if let Some(Ok(snap)) = loaded.get(&info.id)
                            && snap.tasks.iter().any(|t| t.uid.as_str() == uid)
                        {
                            found_in.push(info.id.clone());
                        }
                    }
                }
                scanned_all = true;
            }

            if found_in.len() > 1 {
                snapshot.foreign.errors.insert(uid, (None, "ambiguous_uid"));
                continue;
            }
            if !hinted_errors.is_empty() {
                let (proj, reason, _) = hinted_errors[0].clone();
                snapshot.foreign.errors.insert(uid, (proj, reason));
                for (_, _, detail) in hinted_errors {
                    if let Some(detail) = detail
                        && !snapshot.foreign.unreadable_details.contains(&detail)
                    {
                        snapshot.foreign.unreadable_details.push(detail);
                    }
                }
                continue;
            }
            if let Some(proj_id) = found_in.into_iter().next() {
                let is_served = served_map.get(proj_id.as_str()).copied().unwrap_or(true);
                if let Some(Ok(snap)) = loaded.get(&proj_id) {
                    if !snap.complete {
                        snapshot.foreign.errors.insert(
                            uid,
                            (is_served.then(|| proj_id.clone()), "incomplete_snapshot"),
                        );
                        if is_served {
                            let detail = format!(
                                "project `{proj_id}` has incomplete files ({})",
                                crate::format_path_list(&snap.incomplete_paths)
                            );
                            if !snapshot.foreign.unreadable_details.contains(&detail) {
                                snapshot.foreign.unreadable_details.push(detail);
                            }
                        }
                        continue;
                    }
                    let matching: Vec<&Task> = snap
                        .tasks
                        .iter()
                        .filter(|t| t.uid.as_str() == uid)
                        .collect();
                    if matching.len() > 1 {
                        snapshot.foreign.errors.insert(uid, (None, "ambiguous_uid"));
                        continue;
                    }
                    if let Some(task) = matching.into_iter().next() {
                        if snap.unsafe_uids.contains(uid.as_str()) {
                            snapshot.foreign.unsafe_uids.insert(uid.clone());
                        }
                        if recorded_task_uids.insert(uid.clone()) {
                            snapshot.foreign.tasks.push((
                                proj_id.clone(),
                                task.clone(),
                                snap.terminal.clone(),
                            ));
                            walk.expand(&task.depends_on);
                            let mut more_dups: BTreeMap<String, Vec<String>> = BTreeMap::new();
                            for local_uid in walk.pending_local_dups.drain(..) {
                                if let Some(hints) = other_uids.get(&local_uid)
                                    && !hints.is_empty()
                                {
                                    more_dups.insert(local_uid, hints.clone());
                                }
                            }
                            record_local_dups(more_dups, &mut loaded, &mut snapshot.foreign);
                        }
                    }
                }
                continue;
            }

            let mut bad_reason: Option<&'static str> = None;
            for (proj_id, res) in &loaded {
                let is_served = served_map.get(proj_id.as_str()).copied().unwrap_or(true);
                match res {
                    Err(e) => {
                        bad_reason = Some("unreadable_project");
                        if is_served {
                            let detail = format!("project `{proj_id}`: {e}");
                            if !snapshot.foreign.unreadable_details.contains(&detail) {
                                snapshot.foreign.unreadable_details.push(detail);
                            }
                        }
                    }
                    Ok(snap) if !snap.complete => {
                        bad_reason.get_or_insert("incomplete_snapshot");
                        if is_served {
                            let detail = format!(
                                "project `{proj_id}` has incomplete files ({})",
                                crate::format_path_list(&snap.incomplete_paths)
                            );
                            if !snapshot.foreign.unreadable_details.contains(&detail) {
                                snapshot.foreign.unreadable_details.push(detail);
                            }
                        }
                    }
                    Ok(_) => {}
                }
            }
            if let Some(reason) = bad_reason {
                snapshot.foreign.errors.insert(uid, (None, reason));
            }
        }
    }

    pub(crate) fn populate_foreign_cached(
        &self,
        snapshot: &mut DependencySnapshot,
        root_links: &[String],
    ) {
        let Some(reader) = &self.foreign_reader else {
            return;
        };
        let Some(source_name) = reader.source_name() else {
            return;
        };
        let source_prefix = format!("{source_name}/");

        let local_map: BTreeMap<&str, &Task> =
            snapshot.tasks.iter().map(|t| (t.uid.as_str(), t)).collect();
        let mut visited_local: BTreeSet<String> = BTreeSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        let mut queued: BTreeSet<String> = BTreeSet::new();
        let mut pending_local_dups: Vec<String> = Vec::new();
        let expand = |links: &[String],
                      visited_local: &mut BTreeSet<String>,
                      queue: &mut VecDeque<String>,
                      queued: &mut BTreeSet<String>,
                      pending_local_dups: &mut Vec<String>| {
            let mut stack = Vec::new();
            for raw in links {
                if let Some(uid) = TaskUid::parse(raw) {
                    let s = uid.as_str().to_string();
                    if local_map.contains_key(s.as_str()) {
                        if visited_local.insert(s.clone()) {
                            pending_local_dups.push(s.clone());
                            stack.push(s);
                        }
                    } else if queued.insert(s.clone()) {
                        queue.push_back(s);
                    }
                }
            }
            while let Some(local_uid) = stack.pop() {
                if let Some(task) = local_map.get(local_uid.as_str()) {
                    for dep in &task.depends_on {
                        if let Some(uid) = TaskUid::parse(dep) {
                            let s = uid.as_str().to_string();
                            if local_map.contains_key(s.as_str()) {
                                if visited_local.insert(s.clone()) {
                                    pending_local_dups.push(s.clone());
                                    stack.push(s);
                                }
                            } else if queued.insert(s.clone()) {
                                queue.push_back(s);
                            }
                        }
                    }
                }
            }
        };
        expand(
            root_links,
            &mut visited_local,
            &mut queue,
            &mut queued,
            &mut pending_local_dups,
        );
        if queue.is_empty() && pending_local_dups.is_empty() {
            return;
        }
        let mut other_uids = self
            .index
            .other_project_uids(&self.project)
            .unwrap_or_default();
        for hints in other_uids.values_mut() {
            hints.retain(|p| p.starts_with(&source_prefix));
        }
        let peers = reader.cached_source_projects().unwrap_or_default();
        let any_unloaded = peers.iter().filter(|p| p.id != self.project).any(|p| {
            self.index
                .cached_project_config(&p.id)
                .ok()
                .flatten()
                .is_none()
        });
        type CachedPeerMap = BTreeMap<String, Option<(Vec<Task>, Vec<String>)>>;
        let mut loaded: CachedPeerMap = BTreeMap::new();
        let load_cached = |loaded: &mut CachedPeerMap, project_id: &str| {
            if !loaded.contains_key(project_id) {
                let entry = (|| {
                    let toml_src = self
                        .index
                        .cached_project_config(project_id)
                        .ok()
                        .flatten()?;
                    let cfg = ProjectConfig::parse(&toml_src).ok()?;
                    let tasks = self.index.list_cached_tasks(project_id).ok()?;
                    Some((tasks, cfg.workflow.terminal))
                })();
                loaded.insert(project_id.to_string(), entry);
            }
        };

        for local_uid in pending_local_dups.drain(..) {
            if let Some(hints) = other_uids.get(&local_uid) {
                for hint_id in hints {
                    load_cached(&mut loaded, hint_id);
                    if let Some(Some((tasks, terminal))) = loaded.get(hint_id)
                        && let Some(task) = tasks.iter().find(|t| t.uid.as_str() == local_uid)
                    {
                        snapshot.foreign.tasks.push((
                            hint_id.clone(),
                            task.clone(),
                            terminal.clone(),
                        ));
                        break;
                    }
                }
            }
        }

        let mut recorded_task_uids: BTreeSet<String> = BTreeSet::new();
        while let Some(uid) = queue.pop_front() {
            let mut found_in: Vec<String> = Vec::new();
            if let Some(hints) = other_uids.get(&uid) {
                for hint_id in hints {
                    load_cached(&mut loaded, hint_id);
                    if let Some(Some((tasks, _))) = loaded.get(hint_id)
                        && tasks.iter().any(|t| t.uid.as_str() == uid)
                    {
                        found_in.push(hint_id.clone());
                    }
                }
            }
            if found_in.len() > 1 {
                snapshot.foreign.errors.insert(uid, (None, "ambiguous_uid"));
                continue;
            }
            if let Some(proj_id) = found_in.into_iter().next() {
                if let Some(Some((tasks, terminal))) = loaded.get(&proj_id) {
                    let matching: Vec<&Task> =
                        tasks.iter().filter(|t| t.uid.as_str() == uid).collect();
                    if matching.len() > 1 {
                        snapshot.foreign.errors.insert(uid, (None, "ambiguous_uid"));
                        continue;
                    }
                    if let Some(task) = matching.into_iter().next()
                        && recorded_task_uids.insert(uid.clone())
                    {
                        snapshot
                            .foreign
                            .tasks
                            .push((proj_id, task.clone(), terminal.clone()));
                        expand(
                            &task.depends_on,
                            &mut visited_local,
                            &mut queue,
                            &mut queued,
                            &mut pending_local_dups,
                        );
                        for local_uid in pending_local_dups.drain(..) {
                            if let Some(hints) = other_uids.get(&local_uid) {
                                for hint_id in hints {
                                    load_cached(&mut loaded, hint_id);
                                    if let Some(Some((tasks, terminal))) = loaded.get(hint_id)
                                        && let Some(t) =
                                            tasks.iter().find(|t| t.uid.as_str() == local_uid)
                                    {
                                        snapshot.foreign.tasks.push((
                                            hint_id.clone(),
                                            t.clone(),
                                            terminal.clone(),
                                        ));
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                continue;
            }
            let reason = if any_unloaded {
                "not_loaded_yet"
            } else {
                "not_found_in_source"
            };
            snapshot.foreign.errors.insert(uid, (None, reason));
        }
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
        let Some(mut snapshot) = snapshot else {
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
        let all_links: Vec<String> = tasks
            .iter()
            .flat_map(|t| t.depends_on.iter().cloned())
            .collect();
        self.populate_foreign(&mut snapshot, &all_links);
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
                let mut dep_snapshot = self.dependency_snapshot_from(snapshot, tasks)?;
                self.populate_foreign(&mut dep_snapshot, &task.depends_on);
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
        let mut snapshot = self.dependency_snapshot()?;
        if eligible && !snapshot.complete {
            return Err(AppError::Dependency(format!(
                "cannot check prerequisites from an incomplete project snapshot{}",
                snapshot.incomplete_suffix()
            )));
        }
        let all_links: Vec<String> = tasks
            .iter()
            .flat_map(|t| t.depends_on.iter().cloned())
            .collect();
        self.populate_foreign(&mut snapshot, &all_links);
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
        let mut snapshot = self.cached_dependency_snapshot()?;
        let all_links: Vec<String> = tasks
            .iter()
            .flat_map(|t| t.depends_on.iter().cloned())
            .collect();
        self.populate_foreign_cached(&mut snapshot, &all_links);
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
        let mut snapshot = self.dependency_snapshot()?;
        self.populate_foreign(&mut snapshot, &task.depends_on);
        let cfg = self.backend.load_project()?;
        Ok(Self::task_dependencies_with(task, &snapshot, &cfg))
    }

    pub fn cached_task_dependencies(&self, task: &Task) -> Result<Vec<Dependency>, AppError> {
        if task.depends_on.is_empty() {
            return Ok(Vec::new());
        }
        let mut snapshot = self.cached_dependency_snapshot()?;
        self.populate_foreign_cached(&mut snapshot, &task.depends_on);
        let cfg = self.load_cached_project()?;
        Ok(Self::task_dependencies_with(task, &snapshot, &cfg))
    }

    pub(crate) fn check_prerequisites(&self, task: &Task) -> Result<(), AppError> {
        self.check_prerequisites_inner(
            task,
            self.backend.is_remote() && self.backend.rechecks_claims(),
        )
    }

    pub(crate) fn check_prerequisites_on_server(&self, task: &Task) -> Result<(), AppError> {
        self.check_prerequisites_inner(task, false)
    }

    fn check_prerequisites_inner(
        &self,
        task: &Task,
        allow_missing_for_remote: bool,
    ) -> Result<(), AppError> {
        if task.depends_on.is_empty() {
            return Ok(());
        }
        let mut snapshot = self.dependency_snapshot()?;
        self.populate_foreign(&mut snapshot, &task.depends_on);
        let cfg = self.backend.load_project()?;
        let graph = snapshot.graph(&cfg.workflow.terminal);
        let deps = Self::task_dependencies_with(task, &snapshot, &cfg);
        for dependency in deps {
            if let Some(reason) = dependency.reason {
                if allow_missing_for_remote
                    && (matches!(
                        reason,
                        "missing"
                            | "not_loaded_yet"
                            | "not_found_in_source"
                            | "unreadable_project"
                            | "incomplete_snapshot"
                    ) || (reason == "invalid_dependency"
                        && graph.is_terminal(&dependency.uid)
                        && graph.invalid_only_due_to_missing(&dependency.uid)))
                {
                    continue;
                }
                let is_unserved = dependency
                    .project
                    .as_deref()
                    .is_some_and(|p| snapshot.foreign.unserved_projects.contains(p));
                if is_unserved {
                    return Err(AppError::Dependency(format!(
                        "{} is waiting for {} ({reason})",
                        task.key, dependency.uid
                    )));
                }
                let label = match (&dependency.project, &dependency.key) {
                    (Some(proj), Some(key)) => format!("{proj}/{key}"),
                    (Some(proj), None) => format!("{proj}/{}", dependency.uid),
                    (None, Some(key)) => key.clone(),
                    (None, None) => dependency.uid.clone(),
                };
                let detail = if snapshot.foreign.unreadable_details.is_empty()
                    || !matches!(reason, "unreadable_project" | "incomplete_snapshot")
                {
                    String::new()
                } else {
                    format!(": {}", snapshot.foreign.unreadable_details.join("; "))
                };
                return Err(AppError::Dependency(format!(
                    "{} is waiting for {label} ({reason}){detail}",
                    task.key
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
            Err(AppError::NoSuchKey(_))
                if !key
                    .prefix
                    .eq_ignore_ascii_case(&self.backend.load_project()?.prefix) =>
            {
                self.foreign_dependency_target_by_key(key)
            }
            Err(error) => Err(error),
        }
    }

    pub fn dependency_target_in_project(
        &self,
        project_id: &str,
        key: &TaskKey,
    ) -> Result<TaskUid, AppError> {
        if project_id == self.project {
            return match self.get_by_key(key) {
                Ok(task) if task.key == *key => Ok(task.uid),
                Ok(_) => Err(AppError::Dependency(format!(
                    "{key} is being renumbered; retry after reconciliation"
                ))),
                Err(error) => Err(error),
            };
        }
        let Some(reader) = &self.foreign_reader else {
            return Err(AppError::Dependency(format!(
                "cannot resolve {project_id}/{key} from this project"
            )));
        };
        let others = reader.other_projects()?;
        let Some(info) = others.into_iter().find(|p| {
            p.id == project_id
                || reader.source_name().is_some_and(|src| {
                    !project_id.contains('/') && p.id == format!("{src}/{project_id}")
                })
        }) else {
            if let Some(src) = reader.source_name() {
                return Err(AppError::Dependency(format!(
                    "project `{project_id}` is not among the projects source `{src}` shows"
                )));
            }
            return Err(AppError::Dependency(format!(
                "unknown project `{project_id}`"
            )));
        };
        if reader.source_name().is_none() && !info.is_local {
            return Err(AppError::Dependency(format!(
                "cannot depend on `{project_id}`: prerequisites must be in a local project on this machine"
            )));
        }
        let resolved_id = info.id;
        let snap = reader.read_project_fresh(&resolved_id)?;
        if !snap.complete {
            return Err(AppError::Dependency(format!(
                "cannot resolve {resolved_id}/{key}: project `{resolved_id}` has incomplete files ({})",
                crate::format_path_list(&snap.incomplete_paths)
            )));
        }
        let matching: Vec<&Task> = snap.tasks.iter().filter(|t| t.key == *key).collect();
        match matching.as_slice() {
            [task] => Ok(task.uid.clone()),
            [] => {
                let ci_hint = snap
                    .tasks
                    .iter()
                    .find(|t| {
                        t.key.number == key.number && t.key.prefix.eq_ignore_ascii_case(&key.prefix)
                    })
                    .map(|t| format!("; did you mean {resolved_id}/{}?", t.key))
                    .unwrap_or_default();
                Err(AppError::Dependency(format!(
                    "no task with key {resolved_id}/{key}{ci_hint}"
                )))
            }
            _ => Err(AppError::Dependency(format!(
                "{resolved_id}/{key} matches multiple tasks; repair duplicate keys first"
            ))),
        }
    }

    fn foreign_dependency_target_by_key(&self, key: &TaskKey) -> Result<TaskUid, AppError> {
        let Some(reader) = &self.foreign_reader else {
            return Err(AppError::Dependency(format!(
                "{key} is outside this project; prerequisites must be in a local project on this machine"
            )));
        };
        let others = reader.other_projects()?;
        let is_source = reader.source_name().is_some();
        let local_matches: Vec<&ForeignProjectInfo> = others
            .iter()
            .filter(|p| {
                (is_source || p.is_local)
                    && p.id != self.project
                    && p.prefix
                        .as_deref()
                        .is_some_and(|pref| pref.eq_ignore_ascii_case(&key.prefix))
            })
            .collect();
        match local_matches.as_slice() {
            [only] => {
                let snap = reader.read_project_fresh(&only.id)?;
                if !snap.complete {
                    return Err(AppError::Dependency(format!(
                        "cannot resolve {key}: project `{}` has incomplete files ({})",
                        only.id,
                        crate::format_path_list(&snap.incomplete_paths)
                    )));
                }
                let exact: Vec<&Task> = snap.tasks.iter().filter(|t| t.key == *key).collect();
                if let [task] = exact.as_slice() {
                    return Ok(task.uid.clone());
                }
                if exact.len() > 1 {
                    return Err(AppError::Dependency(format!(
                        "{key} matches multiple tasks in `{}`; repair duplicate keys first",
                        only.id
                    )));
                }
                let ci = snap
                    .tasks
                    .iter()
                    .find(|t| {
                        t.key.number == key.number && t.key.prefix.eq_ignore_ascii_case(&key.prefix)
                    })
                    .map(|t| format!("; did you mean {}?", t.key))
                    .unwrap_or_default();
                Err(AppError::Dependency(format!(
                    "no task with key {key} in project `{}`{ci}",
                    only.id
                )))
            }
            [] => {
                if let Some(src) = reader.source_name() {
                    return Err(AppError::Dependency(format!(
                        "{key} does not match any project source `{src}` shows"
                    )));
                }
                if let Some(remote) = others.iter().find(|p| {
                    !p.is_local
                        && p.prefix
                            .as_deref()
                            .is_some_and(|pref| pref.eq_ignore_ascii_case(&key.prefix))
                }) {
                    return Err(AppError::Dependency(format!(
                        "cannot depend on `{}` ({key}): prerequisites must be in a local project on this machine",
                        remote.id
                    )));
                }
                Err(AppError::Dependency(format!(
                    "{key} does not match any project in this home"
                )))
            }
            many => {
                if reader.source_name().is_some() {
                    let names: Vec<String> =
                        many.iter().map(|p| format!("{}/{key}", p.id)).collect();
                    return Err(AppError::Dependency(format!(
                        "{key} matches multiple projects ({}) — pass <source>/<project>/{key}",
                        names.join(", ")
                    )));
                }
                let names: Vec<&str> = many.iter().map(|p| p.id.as_str()).collect();
                Err(AppError::Dependency(format!(
                    "{key} matches multiple projects ({}) — pass <project>/{key}",
                    names.join(", ")
                )))
            }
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
        let mut before = before?;
        let before_links: Vec<String> = before
            .tasks
            .iter()
            .flat_map(|t| t.depends_on.iter().cloned())
            .collect();
        self.populate_foreign(&mut before, &before_links);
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
            .map(|task| task.uid.clone())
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
            .map(|task| task.uid.clone())
            .collect();
        if waiting.is_empty() {
            return Some(Vec::new());
        }
        let mut after = self.completion_snapshot(true)?;
        let after_links: Vec<String> = after
            .tasks
            .iter()
            .filter(|t| waiting.contains(&t.uid))
            .flat_map(|t| t.depends_on.iter().cloned())
            .collect();
        self.populate_foreign(&mut after, &after_links);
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
        if !self.backend.is_remote()
            && let Some(reader) = &self.foreign_reader
        {
            for info in reader.other_projects()? {
                if !info.is_local || info.id == self.project {
                    continue;
                }
                let snap = match reader.read_project_fresh(&info.id) {
                    Ok(snap) => snap,
                    Err(e) => {
                        if info.is_served {
                            return Err(AppError::Dependency(format!(
                                "cannot check references from project `{}`: {e}",
                                info.id
                            )));
                        }
                        return Err(AppError::Dependency(
                            "cannot check references from another project".into(),
                        ));
                    }
                };
                if !snap.complete {
                    if info.is_served {
                        return Err(AppError::Dependency(format!(
                            "cannot check references from project `{}` ({})",
                            info.id,
                            crate::format_path_list(&snap.incomplete_paths)
                        )));
                    }
                    return Err(AppError::Dependency(
                        "cannot check references from another project".into(),
                    ));
                }
                let foreign_live_uids: BTreeSet<&str> =
                    snap.tasks.iter().map(|task| task.uid.as_str()).collect();
                let cached_foreign = self.index.list_tasks(&info.id, true, &[])?;
                let foreign_refs = snap
                    .tasks
                    .iter()
                    .map(|task| (task.key.to_string(), &task.depends_on))
                    .chain(
                        cached_foreign
                            .iter()
                            .filter(|task| !foreign_live_uids.contains(task.uid.as_str()))
                            .map(|task| (task.key.to_string(), &task.depends_on)),
                    )
                    .chain(
                        snap.unidentified
                            .iter()
                            .map(|(path, links)| (path.clone(), links)),
                    );
                for (dependent, links) in foreign_refs {
                    for target in links {
                        if let Some(key) = TaskUid::parse(target).and_then(|uid| deleting.get(&uid))
                        {
                            if info.is_served {
                                return Err(AppError::Dependency(format!(
                                    "cannot delete {key}: {dependent} (in {}) depends on it; remove the prerequisite first",
                                    info.id
                                )));
                            }
                            return Err(AppError::Dependency(format!(
                                "cannot delete {key}: another task depends on it; remove the prerequisite first"
                            )));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod source_tests {
    use super::*;
    use cadet_backend_markdown::MarkdownBackend;
    use cadet_core::{Backend, Priority};
    use cadet_store_sqlite::SqliteIndex;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingReader {
        source: Option<String>,
        peers: Vec<ForeignProjectInfo>,
        snaps: BTreeMap<String, ForeignProjectSnapshot>,
        other_calls: AtomicUsize,
        read_calls: AtomicUsize,
    }

    impl ForeignProjectReader for CountingReader {
        fn source_name(&self) -> Option<&str> {
            self.source.as_deref()
        }

        fn cached_source_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
            Ok(self.peers.clone())
        }

        fn other_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
            self.other_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.peers.clone())
        }

        fn read_project_fresh(&self, project_id: &str) -> Result<ForeignProjectSnapshot, AppError> {
            self.read_calls.fetch_add(1, Ordering::SeqCst);
            self.snaps
                .get(project_id)
                .cloned()
                .ok_or_else(|| BackendError::Io(format!("unreachable {project_id}")).into())
        }
    }

    fn make_task(uid: &TaskUid, prefix: &str, num: u32, state: &str, deps: Vec<String>) -> Task {
        Task {
            uid: uid.clone(),
            key: TaskKey {
                prefix: prefix.into(),
                number: num,
            },
            title: format!("Task {num}"),
            state: state.into(),
            priority: Priority::Normal,
            tags: Vec::new(),
            due: None,
            created: jiff::Timestamp::UNIX_EPOCH,
            updated: jiff::Timestamp::UNIX_EPOCH,
            depends_on: deps,
            fields: BTreeMap::new(),
            body: String::new(),
            renumbered_from: None,
            possible_duplicate_of: None,
        }
    }

    #[test]
    fn list_eligibility_with_ten_links_into_one_neighbour_reads_it_once() {
        let dir = tempfile::TempDir::new().unwrap();
        let alf_dir = dir.path().join("alf");
        std::fs::create_dir_all(&alf_dir).unwrap();
        std::fs::write(
            alf_dir.join("project.toml"),
            "[project]\nid = \"studio/alf\"\nname = \"Alf\"\nprefix = \"ALF\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
        )
        .unwrap();
        let index = SqliteIndex::open(&dir.path().join("index.db")).unwrap();
        let backend = MarkdownBackend::new(alf_dir);
        let target_uids: Vec<TaskUid> = (0..10).map(|_| TaskUid::generate()).collect();
        let target_tasks: Vec<Task> = target_uids
            .iter()
            .enumerate()
            .map(|(i, u)| make_task(u, "BET", (i + 1) as u32, "done", Vec::new()))
            .collect();

        for (i, tu) in target_uids.iter().enumerate() {
            let t = make_task(
                &TaskUid::generate(),
                "ALF",
                (i + 1) as u32,
                "todo",
                vec![tu.as_str().to_string()],
            );
            backend.put(t, None, Default::default()).unwrap();
        }

        let reader = Arc::new(CountingReader {
            source: Some("studio".into()),
            peers: vec![ForeignProjectInfo {
                id: "studio/bet".into(),
                prefix: Some("BET".into()),
                is_local: false,
                is_served: true,
            }],
            snaps: BTreeMap::from([(
                "studio/bet".into(),
                ForeignProjectSnapshot {
                    complete: true,
                    incomplete_paths: Vec::new(),
                    terminal: vec!["done".into()],
                    tasks: target_tasks,
                    unsafe_uids: BTreeSet::new(),
                    unidentified: Vec::new(),
                },
            )]),
            other_calls: AtomicUsize::new(0),
            read_calls: AtomicUsize::new(0),
        });

        let app = App::new(Box::new(backend), index, None, "studio/alf".into())
            .with_foreign_reader(reader.clone());
        app.reconcile(0).unwrap();
        let local_summaries = app.list(true).unwrap();
        let elig = app.list_eligibility(&local_summaries).unwrap();
        assert_eq!(elig.len(), 10);
        assert!(elig.values().all(|e| e.is_eligible));
        assert_eq!(reader.other_calls.load(Ordering::SeqCst), 1);
        assert_eq!(reader.read_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cached_source_resolution_uses_index_without_network_and_distinguishes_unloaded() {
        let dir = tempfile::TempDir::new().unwrap();
        let index = SqliteIndex::open(&dir.path().join("index.db")).unwrap();

        let bet_uid = TaskUid::generate();
        let other_uid = TaskUid::generate();
        let missing_uid = TaskUid::generate();
        let bet_task = make_task(&bet_uid, "BET", 1, "shipped", Vec::new());
        let other_task = make_task(&other_uid, "OTH", 1, "done", Vec::new());

        index.cache_tasks("studio/bet", &[bet_task]).unwrap();
        index
            .cache_project_config(
                "studio/bet",
                "[project]\nid = \"studio/bet\"\nprefix = \"BET\"\n\n[workflow]\nstates = [\"todo\", \"shipped\"]\ninitial = \"todo\"\nterminal = [\"shipped\"]\n",
            )
            .unwrap();
        index.cache_tasks("other/bet", &[other_task]).unwrap();
        index
            .cache_project_config(
                "other/bet",
                "[project]\nid = \"other/bet\"\nprefix = \"OTH\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
            )
            .unwrap();

        let local_task = make_task(
            &TaskUid::generate(),
            "ALF",
            1,
            "todo",
            vec![
                bet_uid.as_str().to_string(),
                other_uid.as_str().to_string(),
                missing_uid.as_str().to_string(),
            ],
        );
        index
            .cache_tasks("studio/alf", std::slice::from_ref(&local_task))
            .unwrap();
        index
            .cache_project_config(
                "studio/alf",
                "[project]\nid = \"studio/alf\"\nprefix = \"ALF\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
            )
            .unwrap();
        index.record_sync("studio/alf", 1000).unwrap();

        let reader = Arc::new(CountingReader {
            source: Some("studio".into()),
            peers: vec![
                ForeignProjectInfo {
                    id: "studio/bet".into(),
                    prefix: Some("BET".into()),
                    is_local: false,
                    is_served: true,
                },
                ForeignProjectInfo {
                    id: "studio/gam".into(),
                    prefix: Some("GAM".into()),
                    is_local: false,
                    is_served: true,
                },
            ],
            snaps: BTreeMap::new(),
            other_calls: AtomicUsize::new(0),
            read_calls: AtomicUsize::new(0),
        });

        let app =
            App::only_cached_remote(index, "studio/alf".into()).with_foreign_reader(reader.clone());
        let deps = app.cached_task_dependencies(&local_task).unwrap();
        assert_eq!(deps[0].project.as_deref(), Some("studio/bet"));
        assert_eq!(deps[0].reason, None);
        assert_eq!(deps[1].reason, Some("not_loaded_yet"));
        assert_eq!(deps[2].reason, Some("not_loaded_yet"));
        assert_eq!(reader.other_calls.load(Ordering::SeqCst), 0);
        assert_eq!(reader.read_calls.load(Ordering::SeqCst), 0);
    }
}
