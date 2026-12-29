use crate::{App, AppError};
use cadet_core::{
    BackendError, ChangeSet, Dependency, DependencyAuthority, DependencyGraph, DependencyLink,
    ForeignTask, ProjectConfig, RemoteTransferLookup, Snapshot, Task, TaskKey, TaskUid,
    TransferRecord,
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
    pub prefix_aliases: Vec<String>,
    pub is_local: bool,
    pub is_served: bool,
}

impl ForeignProjectInfo {
    pub fn has_prefix_ignore_case(&self, prefix: &str) -> bool {
        self.prefix
            .as_deref()
            .is_some_and(|pref| pref.eq_ignore_ascii_case(prefix))
            || self
                .prefix_aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(prefix))
    }
}

#[derive(Debug, Clone)]
pub struct ForeignProjectSnapshot {
    pub prefix: String,
    pub prefix_aliases: Vec<String>,
    pub complete: bool,
    pub incomplete_paths: Vec<String>,
    pub states: Vec<String>,
    pub terminal: Vec<String>,
    pub priorities: cadet_core::Priorities,
    pub tasks: Vec<Task>,
    pub unsafe_uids: BTreeSet<String>,
    pub unidentified: Vec<(String, Vec<String>)>,
    pub unidentified_parents: Vec<(String, TaskUid)>,
    pub hidden_sub_task_uids: BTreeSet<TaskUid>,
    pub sub_tasks_incomplete: bool,
    pub sub_task_projects: Vec<String>,
    pub transfers: Vec<TransferRecord>,
}

impl ForeignProjectSnapshot {
    pub fn resolve_alias_key(&self, key: &TaskKey) -> Option<TaskKey> {
        (!self.prefix.is_empty() && self.prefix_aliases.iter().any(|alias| alias == &key.prefix))
            .then(|| TaskKey::new(self.prefix.clone(), key.number))
    }

    pub fn has_prefix_ignore_case(&self, prefix: &str) -> bool {
        (!self.prefix.is_empty() && self.prefix.eq_ignore_ascii_case(prefix))
            || self
                .prefix_aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(prefix))
    }

    pub fn incomplete_suffix(&self) -> String {
        if self.incomplete_paths.is_empty() {
            String::new()
        } else {
            format!(" ({})", crate::format_path_list(&self.incomplete_paths))
        }
    }
}

pub trait ForeignProjectReader: Send + Sync {
    fn display_key<'a>(
        &self,
        _project_id: &str,
        key: &'a TaskKey,
    ) -> std::borrow::Cow<'a, TaskKey> {
        std::borrow::Cow::Borrowed(key)
    }
    fn key_for_command(&self, project_id: &str, key: &TaskKey) -> String {
        self.display_key(project_id, key).to_string()
    }
    fn server_key(
        &self,
        _project_id: &str,
        key: &TaskKey,
        _tasks: &[Task],
    ) -> Result<TaskKey, AppError> {
        Ok(key.clone())
    }
    fn other_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError>;
    fn cached_local_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
        self.other_projects()
    }
    fn other_project_ids(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
        self.other_projects()
    }
    fn read_project_fresh(&self, project_id: &str) -> Result<ForeignProjectSnapshot, AppError>;
    fn source_name(&self) -> Option<&str> {
        None
    }
    fn cached_source_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
        Ok(Vec::new())
    }
    fn is_project_served(&self, _project_id: &str) -> bool {
        true
    }
    fn is_allowed_in_source(&self, _project_id: &str) -> bool {
        true
    }
    fn is_remote_project(&self, _project_id: &str) -> bool {
        false
    }
    fn has_unshown_projects(&self) -> bool {
        false
    }
    fn unserved_local_project_ids(&self, _served: &BTreeSet<String>) -> Vec<String> {
        Vec::new()
    }
    fn is_project_config_readable(&self, _project_id: &str) -> bool {
        true
    }
    fn lookup_transfer(
        &self,
        _project_id: &str,
        _key: &TaskKey,
    ) -> Result<Option<RemoteTransferLookup>, AppError> {
        Ok(None)
    }
    fn lock_parent_links(&self) -> Result<Option<std::fs::File>, AppError> {
        Ok(None)
    }
    fn supports_remote_dependencies(&self) -> bool {
        false
    }
    fn remote_authority_for_project(&self, _project_id: &str) -> Option<DependencyAuthority> {
        None
    }
    fn remote_authority_projects(
        &self,
        _authority: &DependencyAuthority,
    ) -> Result<Vec<ForeignProjectInfo>, AppError> {
        Err(AppError::Dependency(
            "remote prerequisites are not available in this context".into(),
        ))
    }
    fn is_allowed_in_authority(&self, authority: &DependencyAuthority, project_id: &str) -> bool {
        match authority {
            DependencyAuthority::Local => self.is_allowed_in_source(project_id),
            DependencyAuthority::Source(_) | DependencyAuthority::RemoteProject(_) => false,
        }
    }
    fn find_remote_project(
        &self,
        _project_id: &str,
    ) -> Result<Option<ForeignProjectInfo>, AppError> {
        Ok(None)
    }
    fn remote_projects_matching_prefix(
        &self,
        _prefix: &str,
        _live_discovery: bool,
    ) -> Result<(Vec<ForeignProjectInfo>, Vec<String>), AppError> {
        Ok((Vec::new(), Vec::new()))
    }

    fn drain_warnings(&self) -> Vec<String> {
        Vec::new()
    }
}

pub(crate) struct ForeignResolution {
    pub tasks: Vec<(String, DependencyAuthority, Task, Vec<String>)>,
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
    project: String,
    reader: Option<std::sync::Arc<dyn ForeignProjectReader>>,
    pub complete: bool,
    pub tasks: Vec<Task>,
    pub cached: Vec<TaskSummary>,
    pub unsafe_uids: BTreeSet<String>,
    pub unidentified: Vec<(String, Vec<String>)>,
    pub unidentified_parents: Vec<(String, TaskUid)>,
    pub incomplete_paths: Vec<String>,
    pub foreign: ForeignResolution,
}

impl DependencySnapshot {
    fn display_key<'a>(
        &self,
        project: Option<&str>,
        key: &'a TaskKey,
    ) -> std::borrow::Cow<'a, TaskKey> {
        match &self.reader {
            Some(reader) => reader.display_key(project.unwrap_or(&self.project), key),
            None => std::borrow::Cow::Borrowed(key),
        }
    }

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
                .map(|(project, authority, task, term)| ForeignTask {
                    project: project.as_str(),
                    authority: authority.clone(),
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
    ) -> Result<DependencyLink, AppError> {
        let graph = self.graph(terminal);
        let link = DependencyLink::parse(target)
            .filter(|link| graph.contains(&link.canonical()))
            .ok_or_else(|| {
                AppError::Dependency(format!(
                    "prerequisite {target} does not identify a unique task in this project"
                ))
            })?;
        if link.authority.is_local() && link.uid == task.uid {
            return Err(AppError::Dependency(format!(
                "{} cannot depend on itself",
                self.display_key(None, &task.key)
            )));
        }
        Ok(link)
    }

    pub fn link_prerequisite(
        &mut self,
        task: &mut Task,
        target: &DependencyLink,
        terminal: &[String],
    ) -> Result<(), AppError> {
        let graph = self.graph(terminal);
        if let Some(reason) = graph.invalid_reason(task.uid.as_str()) {
            return Err(AppError::Dependency(format!(
                "{} already has invalid prerequisites ({reason}); repair them before adding another",
                self.display_key(None, &task.key)
            )));
        }
        let link = target.canonical();
        let target_key = graph
            .direct(std::slice::from_ref(&link))
            .into_iter()
            .find_map(|dependency| {
                let raw = dependency.key?;
                Some(match TaskKey::parse(&raw) {
                    Some(key) => self
                        .display_key(dependency.project.as_deref(), &key)
                        .to_string(),
                    None => raw,
                })
            })
            .unwrap_or_else(|| link.clone());
        task.depends_on.push(link);
        self.tasks.retain(|t| t.uid != task.uid);
        self.tasks.push(task.clone());
        match self.graph(terminal).invalid_reason(task.uid.as_str()) {
            Some(reason) => Err(AppError::Dependency(format!(
                "{} cannot depend on {target_key}: {reason}",
                self.display_key(None, &task.key)
            ))),
            None => Ok(()),
        }
    }
}

fn authority_detail_label(authority: &DependencyAuthority) -> String {
    match authority {
        DependencyAuthority::Local => "local projects".to_string(),
        DependencyAuthority::Source(src) => format!("source `{src}`"),
        DependencyAuthority::RemoteProject(project) => format!("remote project `{project}`"),
    }
}

fn project_matches_authority(authority: &DependencyAuthority, project_id: &str) -> bool {
    match authority {
        DependencyAuthority::Local => true,
        DependencyAuthority::Source(src) => project_id
            .strip_prefix(src.as_str())
            .is_some_and(|rest| rest.starts_with('/')),
        DependencyAuthority::RemoteProject(project) => project_id == project,
    }
}

impl App {
    pub(crate) fn cached_dependency_snapshot(&self) -> Result<DependencySnapshot, AppError> {
        let tasks = self.index.list_cached_tasks(&self.project)?;
        let cached = self.index.list_tasks(&self.project, true, &[])?;
        Ok(DependencySnapshot {
            project: self.project.clone(),
            reader: self.foreign_reader.clone(),
            complete: true,
            tasks,
            cached,
            unsafe_uids: BTreeSet::new(),
            unidentified: Vec::new(),
            unidentified_parents: Vec::new(),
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
            project: self.project.clone(),
            reader: self.foreign_reader.clone(),
            complete: snapshot.complete,
            tasks,
            cached,
            unsafe_uids,
            unidentified,
            unidentified_parents: snapshot.unidentified_parents,
            incomplete_paths,
            foreign: ForeignResolution::default(),
        })
    }

    pub(crate) fn populate_foreign(
        &self,
        snapshot: &mut DependencySnapshot,
        root_links: &[String],
    ) {
        self.populate_foreign_with(snapshot, root_links, false);
    }

    pub(crate) fn populate_foreign_cached(
        &self,
        snapshot: &mut DependencySnapshot,
        root_links: &[String],
    ) {
        self.populate_foreign_with(snapshot, root_links, true);
    }

    fn populate_foreign_with(
        &self,
        snapshot: &mut DependencySnapshot,
        root_links: &[String],
        cached_only: bool,
    ) {
        struct ForeignWalk<'a> {
            local_map: BTreeMap<&'a str, &'a Task>,
            visited_local: BTreeSet<String>,
            queue: VecDeque<String>,
            queued: BTreeSet<String>,
            pending_local_dups: Vec<String>,
            remote_queue: VecDeque<(DependencyAuthority, TaskUid)>,
            queued_remote: BTreeSet<String>,
        }

        impl<'a> ForeignWalk<'a> {
            fn new(tasks: &'a [Task]) -> Self {
                Self {
                    local_map: tasks.iter().map(|t| (t.uid.as_str(), t)).collect(),
                    visited_local: BTreeSet::new(),
                    queue: VecDeque::new(),
                    queued: BTreeSet::new(),
                    pending_local_dups: Vec::new(),
                    remote_queue: VecDeque::new(),
                    queued_remote: BTreeSet::new(),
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
                    let Some(link) = DependencyLink::parse(raw) else {
                        continue;
                    };
                    if !link.authority.is_local() {
                        let canonical = link.canonical();
                        if self.queued_remote.insert(canonical) {
                            self.remote_queue.push_back((link.authority, link.uid));
                        }
                        continue;
                    }
                    let s = link.uid.as_str().to_string();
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

        if walk.queue.is_empty()
            && walk.pending_local_dups.is_empty()
            && walk.remote_queue.is_empty()
        {
            return;
        }
        let Some(reader) = &self.foreign_reader else {
            for (authority, uid) in walk.remote_queue.drain(..) {
                let key = DependencyLink::new(authority.clone(), uid).canonical();
                snapshot.foreign.errors.insert(
                    key,
                    (
                        authority.label().map(str::to_string),
                        if cached_only {
                            "not_loaded_yet"
                        } else {
                            "unreadable_project"
                        },
                    ),
                );
            }
            return;
        };
        let source_name = reader.source_name();
        if cached_only && source_name.is_none() {
            for (authority, uid) in walk.remote_queue.drain(..) {
                let key = DependencyLink::new(authority.clone(), uid).canonical();
                snapshot.foreign.errors.insert(
                    key,
                    (authority.label().map(str::to_string), "not_loaded_yet"),
                );
            }
            return;
        }
        let source_prefix = source_name.map(|s| format!("{s}/"));
        let mut other_uids = match self.index.other_project_uids(&self.project) {
            Ok(map) => map,
            Err(e) => {
                snapshot.foreign.missing_reason = "unreadable_project";
                snapshot.foreign.unreadable_details.push(e.to_string());
                for (authority, uid) in walk.remote_queue.drain(..) {
                    let key = DependencyLink::new(authority.clone(), uid).canonical();
                    snapshot.foreign.errors.insert(
                        key,
                        (authority.label().map(str::to_string), "unreadable_project"),
                    );
                }
                return;
            }
        };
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
        let need_local = !walk.queue.is_empty() || !initial_dups.is_empty();
        if need_local {
            let others = match if cached_only {
                reader.cached_source_projects()
            } else {
                reader.other_project_ids()
            } {
                Ok(list) => Some(list),
                Err(e) => {
                    snapshot.foreign.missing_reason = "unreadable_project";
                    snapshot.foreign.unreadable_details.push(e.to_string());
                    None
                }
            };
            if let Some(others) = others {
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
                if cached_only {
                    let any_unloaded = local_others
                        .iter()
                        .any(|p| !self.index.has_synced_project(&p.id).unwrap_or(false));
                    snapshot.foreign.missing_reason = if any_unloaded {
                        "not_loaded_yet"
                    } else {
                        "not_found_in_source"
                    };
                } else if source_name.is_some() {
                    snapshot.foreign.missing_reason = "not_found_in_source";
                }
                let served_map: BTreeMap<&str, bool> = local_others
                    .iter()
                    .map(|p| (p.id.as_str(), p.is_served))
                    .collect();
                for p in &local_others {
                    if !p.is_served {
                        snapshot.foreign.unserved_projects.insert(p.id.clone());
                    }
                }
                let mut loaded: BTreeMap<String, Result<ForeignProjectSnapshot, String>> =
                    BTreeMap::new();
                let mut scanned_all = cached_only;
                let mut recorded_task_uids: BTreeSet<String> = BTreeSet::new();
                let mut retried_hints: BTreeSet<String> = BTreeSet::new();

                let load_one =
                    |loaded: &mut BTreeMap<String, Result<ForeignProjectSnapshot, String>>,
                     project_id: &str| {
                        if !loaded.contains_key(project_id) {
                            let res = if cached_only {
                                (|| -> Result<ForeignProjectSnapshot, AppError> {
                                    if !self.index.has_synced_project(project_id)? {
                                        return Ok(ForeignProjectSnapshot {
                                            prefix: String::new(),
                                            prefix_aliases: Vec::new(),
                                            complete: true,
                                            incomplete_paths: Vec::new(),
                                            states: Vec::new(),
                                            terminal: Vec::new(),
                                            priorities: cadet_core::Priorities::default(),
                                            tasks: Vec::new(),
                                            unsafe_uids: BTreeSet::new(),
                                            unidentified: Vec::new(),
                                            unidentified_parents: Vec::new(),
                                            hidden_sub_task_uids: BTreeSet::new(),
                                            sub_tasks_incomplete: false,
                                            sub_task_projects: Vec::new(),
                                            transfers: Vec::new(),
                                        });
                                    }
                                    let toml_src = self
                                        .index
                                        .cached_project_config(project_id)?
                                        .ok_or_else(|| {
                                            BackendError::Io(format!(
                                                "missing cached config for `{project_id}`"
                                            ))
                                        })?;
                                    let cfg = ProjectConfig::parse(&toml_src)?;
                                    let tasks = self.index.list_cached_tasks(project_id)?;
                                    Ok(ForeignProjectSnapshot {
                                        prefix: cfg.prefix,
                                        prefix_aliases: cfg.prefix_aliases,
                                        complete: true,
                                        incomplete_paths: Vec::new(),
                                        states: cfg.workflow.states,
                                        terminal: cfg.workflow.terminal,
                                        priorities: cfg.priorities,
                                        tasks,
                                        unsafe_uids: BTreeSet::new(),
                                        unidentified: Vec::new(),
                                        unidentified_parents: Vec::new(),
                                        hidden_sub_task_uids: BTreeSet::new(),
                                        sub_tasks_incomplete: false,
                                        sub_task_projects: Vec::new(),
                                        transfers: Vec::new(),
                                    })
                                })()
                            } else {
                                reader.read_project_fresh(project_id)
                            };
                            loaded.insert(project_id.to_string(), res.map_err(|e| e.to_string()));
                        }
                    };

                let record_local_dups =
                    |dups: BTreeMap<String, Vec<String>>,
                     loaded: &mut BTreeMap<String, Result<ForeignProjectSnapshot, String>>,
                     foreign: &mut ForeignResolution| {
                        for (uid, hints) in dups {
                            let mut recorded = false;
                            for hint_id in hints {
                                if !served_map.contains_key(hint_id.as_str()) {
                                    continue;
                                }
                                load_one(loaded, &hint_id);
                                let is_served =
                                    served_map.get(hint_id.as_str()).copied().unwrap_or(true);
                                match loaded.get(&hint_id) {
                                    Some(Ok(snap)) if !snap.complete => {
                                        let proj = is_served.then(|| hint_id.clone());
                                        foreign
                                            .errors
                                            .insert(uid.clone(), (proj, "incomplete_snapshot"));
                                        if is_served {
                                            let detail = format!(
                                                "project `{hint_id}` has incomplete files{}",
                                                snap.incomplete_suffix()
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
                                        if let Some(task) =
                                            snap.tasks.iter().find(|t| t.uid.as_str() == uid)
                                        {
                                            foreign.tasks.push((
                                                hint_id,
                                                DependencyAuthority::Local,
                                                task.clone(),
                                                snap.terminal.clone(),
                                            ));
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
                    let mut hinted_errors: Vec<(Option<String>, &'static str, Option<String>)> =
                        Vec::new();
                    let mut unlisted_hinted_errors: Vec<(
                        Option<String>,
                        &'static str,
                        Option<String>,
                    )> = Vec::new();

                    let hints = other_uids.get(&uid).map(Vec::as_slice).unwrap_or(&[]);
                    for hint_id in hints {
                        if !served_map.contains_key(hint_id.as_str()) {
                            if !cached_only
                                && source_name.is_some()
                                && reader.is_allowed_in_source(hint_id)
                            {
                                unlisted_hinted_errors.push((
                                    Some(hint_id.clone()),
                                    "unreadable_project",
                                    Some(format!("project `{hint_id}` is not listed by source")),
                                ));
                            }
                            continue;
                        }
                        load_one(&mut loaded, hint_id);
                        let mut found_here = false;
                        if let Some(Ok(snap)) = loaded.get(hint_id) {
                            found_here = snap.tasks.iter().any(|t| t.uid.as_str() == uid);
                            if !cached_only
                                && !found_here
                                && snap.complete
                                && retried_hints.insert(hint_id.clone())
                            {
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
                                            "project `{hint_id}` has incomplete files{}",
                                            snap.incomplete_suffix()
                                        )
                                    });
                                    hinted_errors.push((proj, "incomplete_snapshot", detail));
                                }
                                Some(Err(err)) => {
                                    let is_served =
                                        served_map.get(hint_id.as_str()).copied().unwrap_or(true);
                                    let proj = is_served.then(|| hint_id.clone());
                                    let detail =
                                        is_served.then(|| format!("project `{hint_id}`: {err}"));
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
                    if found_in.is_empty() && !unlisted_hinted_errors.is_empty() {
                        let (proj, reason, _) = unlisted_hinted_errors[0].clone();
                        snapshot.foreign.errors.insert(uid, (proj, reason));
                        for (_, _, detail) in unlisted_hinted_errors {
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
                                        "project `{proj_id}` has incomplete files{}",
                                        snap.incomplete_suffix()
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
                                        DependencyAuthority::Local,
                                        task.clone(),
                                        snap.terminal.clone(),
                                    ));
                                    walk.expand(&task.depends_on);
                                    let mut more_dups: BTreeMap<String, Vec<String>> =
                                        BTreeMap::new();
                                    for local_uid in walk.pending_local_dups.drain(..) {
                                        if let Some(hints) = other_uids.get(&local_uid)
                                            && !hints.is_empty()
                                        {
                                            more_dups.insert(local_uid, hints.clone());
                                        }
                                    }
                                    record_local_dups(
                                        more_dups,
                                        &mut loaded,
                                        &mut snapshot.foreign,
                                    );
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
                                        "project `{proj_id}` has incomplete files{}",
                                        snap.incomplete_suffix()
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
        }

        if walk.remote_queue.is_empty() {
            return;
        }
        if cached_only || source_name.is_some() || !reader.supports_remote_dependencies() {
            let reason = if cached_only {
                "not_loaded_yet"
            } else {
                "unreadable_project"
            };
            for (authority, uid) in walk.remote_queue.drain(..) {
                let node_key = DependencyLink::new(authority.clone(), uid).canonical();
                snapshot
                    .foreign
                    .errors
                    .insert(node_key, (authority.label().map(str::to_string), reason));
                if !cached_only {
                    let detail = format!(
                        "{} cannot be verified from this context",
                        authority_detail_label(&authority)
                    );
                    if !snapshot.foreign.unreadable_details.contains(&detail) {
                        snapshot.foreign.unreadable_details.push(detail);
                    }
                }
            }
            return;
        }

        let mut authority_projects: BTreeMap<
            DependencyAuthority,
            Result<Vec<ForeignProjectInfo>, String>,
        > = BTreeMap::new();
        let mut authority_scanned_all: BTreeSet<DependencyAuthority> = BTreeSet::new();
        let mut remote_loaded: BTreeMap<String, Result<ForeignProjectSnapshot, String>> =
            BTreeMap::new();
        let mut remote_retried_hints: BTreeSet<String> = BTreeSet::new();
        let mut recorded_remote_keys: BTreeSet<String> = BTreeSet::new();

        let load_remote_one =
            |loaded: &mut BTreeMap<String, Result<ForeignProjectSnapshot, String>>,
             project_id: &str| {
                if !loaded.contains_key(project_id) {
                    let res = reader.read_project_fresh(project_id);
                    loaded.insert(project_id.to_string(), res.map_err(|e| e.to_string()));
                }
            };

        while let Some((authority, uid)) = walk.remote_queue.pop_front() {
            let uid_str = uid.as_str().to_string();
            let node_key = DependencyLink::new(authority.clone(), uid).canonical();
            if !authority_projects.contains_key(&authority) {
                let list = reader
                    .remote_authority_projects(&authority)
                    .map_err(|e| e.to_string());
                authority_projects.insert(authority.clone(), list);
            }
            let listed_projects = match authority_projects.get(&authority) {
                Some(Ok(list)) => list.clone(),
                Some(Err(err)) => {
                    snapshot.foreign.errors.insert(
                        node_key,
                        (authority.label().map(str::to_string), "unreadable_project"),
                    );
                    let detail = format!("{}: {err}", authority_detail_label(&authority));
                    if !snapshot.foreign.unreadable_details.contains(&detail) {
                        snapshot.foreign.unreadable_details.push(detail);
                    }
                    continue;
                }
                None => unreachable!(),
            };
            let listed_ids: BTreeSet<&str> =
                listed_projects.iter().map(|p| p.id.as_str()).collect();
            let mut found_in: Vec<String> = Vec::new();
            let mut hinted_errors: Vec<(Option<String>, &'static str, Option<String>)> = Vec::new();
            let mut unlisted_hinted_errors: Vec<(Option<String>, &'static str, Option<String>)> =
                Vec::new();

            let hints = other_uids.get(&uid_str).map(Vec::as_slice).unwrap_or(&[]);
            for hint_id in hints {
                if !project_matches_authority(&authority, hint_id) {
                    continue;
                }
                if !listed_ids.contains(hint_id.as_str()) {
                    if reader.is_allowed_in_authority(&authority, hint_id) {
                        unlisted_hinted_errors.push((
                            Some(hint_id.clone()),
                            "unreadable_project",
                            Some(format!("project `{hint_id}` is not listed by source")),
                        ));
                    }
                    continue;
                }
                load_remote_one(&mut remote_loaded, hint_id);
                let mut found_here = false;
                if let Some(Ok(snap)) = remote_loaded.get(hint_id) {
                    found_here = snap.tasks.iter().any(|t| t.uid.as_str() == uid_str);
                    if !found_here && snap.complete && remote_retried_hints.insert(hint_id.clone())
                    {
                        remote_loaded.insert(
                            hint_id.clone(),
                            reader
                                .read_project_fresh(hint_id)
                                .map_err(|e| e.to_string()),
                        );
                        if let Some(Ok(snap2)) = remote_loaded.get(hint_id) {
                            found_here = snap2.tasks.iter().any(|t| t.uid.as_str() == uid_str);
                        }
                    }
                }
                if found_here {
                    found_in.push(hint_id.clone());
                } else {
                    match remote_loaded.get(hint_id) {
                        Some(Ok(snap)) if !snap.complete => {
                            let detail = format!(
                                "project `{hint_id}` has incomplete files{}",
                                snap.incomplete_suffix()
                            );
                            hinted_errors.push((
                                Some(hint_id.clone()),
                                "incomplete_snapshot",
                                Some(detail),
                            ));
                        }
                        Some(Err(err)) => {
                            let detail = format!("project `{hint_id}`: {err}");
                            hinted_errors.push((
                                Some(hint_id.clone()),
                                "unreadable_project",
                                Some(detail),
                            ));
                        }
                        _ => {}
                    }
                }
            }

            if found_in.is_empty() {
                for info in &listed_projects {
                    if let Some(Ok(snap)) = remote_loaded.get(&info.id)
                        && snap.tasks.iter().any(|t| t.uid.as_str() == uid_str)
                    {
                        found_in.push(info.id.clone());
                    }
                }
            }

            if found_in.is_empty() && !authority_scanned_all.contains(&authority) {
                for info in &listed_projects {
                    if !remote_loaded.contains_key(&info.id) {
                        load_remote_one(&mut remote_loaded, &info.id);
                        if let Some(Ok(snap)) = remote_loaded.get(&info.id)
                            && snap.tasks.iter().any(|t| t.uid.as_str() == uid_str)
                        {
                            found_in.push(info.id.clone());
                        }
                    }
                }
                authority_scanned_all.insert(authority.clone());
            }

            if found_in.len() > 1 {
                snapshot.foreign.errors.insert(
                    node_key,
                    (authority.label().map(str::to_string), "ambiguous_uid"),
                );
                continue;
            }
            if !hinted_errors.is_empty() {
                let (proj, reason, _) = hinted_errors[0].clone();
                snapshot.foreign.errors.insert(node_key, (proj, reason));
                for (_, _, detail) in hinted_errors {
                    if let Some(detail) = detail
                        && !snapshot.foreign.unreadable_details.contains(&detail)
                    {
                        snapshot.foreign.unreadable_details.push(detail);
                    }
                }
                continue;
            }
            if found_in.is_empty() && !unlisted_hinted_errors.is_empty() {
                let (proj, reason, _) = unlisted_hinted_errors[0].clone();
                snapshot.foreign.errors.insert(node_key, (proj, reason));
                for (_, _, detail) in unlisted_hinted_errors {
                    if let Some(detail) = detail
                        && !snapshot.foreign.unreadable_details.contains(&detail)
                    {
                        snapshot.foreign.unreadable_details.push(detail);
                    }
                }
                continue;
            }
            if let Some(proj_id) = found_in.into_iter().next() {
                if let Some(Ok(snap)) = remote_loaded.get(&proj_id) {
                    if !snap.complete {
                        snapshot
                            .foreign
                            .errors
                            .insert(node_key, (Some(proj_id.clone()), "incomplete_snapshot"));
                        let detail = format!(
                            "project `{proj_id}` has incomplete files{}",
                            snap.incomplete_suffix()
                        );
                        if !snapshot.foreign.unreadable_details.contains(&detail) {
                            snapshot.foreign.unreadable_details.push(detail);
                        }
                        continue;
                    }
                    let matching: Vec<&Task> = snap
                        .tasks
                        .iter()
                        .filter(|t| t.uid.as_str() == uid_str)
                        .collect();
                    if matching.len() > 1 {
                        snapshot
                            .foreign
                            .errors
                            .insert(node_key, (Some(proj_id.clone()), "ambiguous_uid"));
                        continue;
                    }
                    if let Some(task) = matching.into_iter().next() {
                        if snap.unsafe_uids.contains(uid_str.as_str()) {
                            snapshot.foreign.unsafe_uids.insert(node_key.clone());
                        }
                        if recorded_remote_keys.insert(node_key) {
                            snapshot.foreign.tasks.push((
                                proj_id,
                                authority.clone(),
                                task.clone(),
                                snap.terminal.clone(),
                            ));
                            for dep_raw in &task.depends_on {
                                if let Some(dep_uid) = TaskUid::parse(dep_raw) {
                                    let dep_key =
                                        DependencyLink::new(authority.clone(), dep_uid.clone())
                                            .canonical();
                                    if walk.queued_remote.insert(dep_key) {
                                        walk.remote_queue.push_back((authority.clone(), dep_uid));
                                    }
                                }
                            }
                        }
                    }
                }
                continue;
            }

            let mut bad_reason: Option<&'static str> = None;
            for info in &listed_projects {
                match remote_loaded.get(&info.id) {
                    Some(Err(e)) => {
                        bad_reason = Some("unreadable_project");
                        let detail = format!("project `{}`: {e}", info.id);
                        if !snapshot.foreign.unreadable_details.contains(&detail) {
                            snapshot.foreign.unreadable_details.push(detail);
                        }
                    }
                    Some(Ok(snap)) if !snap.complete => {
                        bad_reason.get_or_insert("incomplete_snapshot");
                        let detail = format!(
                            "project `{}` has incomplete files{}",
                            info.id,
                            snap.incomplete_suffix()
                        );
                        if !snapshot.foreign.unreadable_details.contains(&detail) {
                            snapshot.foreign.unreadable_details.push(detail);
                        }
                    }
                    _ => {}
                }
            }
            if let Some(reason) = bad_reason {
                snapshot
                    .foreign
                    .errors
                    .insert(node_key, (authority.label().map(str::to_string), reason));
            }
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
                if let Some(detail) = incomplete_scan_detail(&snapshot) {
                    return Err(AppError::Incomplete(detail));
                }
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
            let task = match tasks.get(chosen_path).cloned() {
                Some(task) => task,
                None => {
                    if let Some(detail) = incomplete_scan_detail(&snapshot) {
                        return Err(AppError::Incomplete(detail));
                    }
                    return Err(BackendError::NotFound.into());
                }
            };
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

    fn read_dependency_snapshot(&self) -> Result<DependencySnapshot, AppError> {
        if let Some((snap, tasks)) = self.peek_cached_dependency_snapshot()
            && snap.complete
        {
            return self.dependency_snapshot_from(snap, tasks);
        }
        self.dependency_snapshot()
    }

    pub fn list_dependencies(
        &self,
        tasks: &mut Vec<TaskSummary>,
        eligible: bool,
    ) -> Result<BTreeMap<String, Vec<Dependency>>, AppError> {
        if !eligible && tasks.iter().all(|task| task.depends_on.is_empty()) {
            return Ok(BTreeMap::new());
        }
        let mut snapshot = self.read_dependency_snapshot()?;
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
        let mut snapshot = self.read_dependency_snapshot()?;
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
                        self.display_key(&task.key),
                        dependency.uid
                    )));
                }
                let target = dependency.key.as_deref().unwrap_or(&dependency.uid);
                let shown = match TaskKey::parse(target) {
                    Some(key) => snapshot
                        .display_key(dependency.project.as_deref(), &key)
                        .to_string(),
                    None => target.to_string(),
                };
                let label = match &dependency.project {
                    Some(proj) => format!("{proj}/{shown}"),
                    None => shown,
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
                    self.display_key(&task.key)
                )));
            }
        }
        Ok(())
    }

    pub fn dependency_target(&self, key: &TaskKey) -> Result<TaskUid, AppError> {
        self.dependency_link_target_inner(key, true, false)
            .map(|link| link.uid)
    }

    pub fn dependency_target_for_remove(&self, key: &TaskKey) -> Result<TaskUid, AppError> {
        self.dependency_link_target_inner(key, false, false)
            .map(|link| link.uid)
    }

    pub fn dependency_link_target(&self, key: &TaskKey) -> Result<DependencyLink, AppError> {
        self.dependency_link_target_inner(key, true, true)
    }

    pub fn dependency_link_target_for_remove(
        &self,
        key: &TaskKey,
    ) -> Result<DependencyLink, AppError> {
        self.dependency_link_target_inner(key, false, true)
    }

    fn dependency_link_target_inner(
        &self,
        key: &TaskKey,
        require_live: bool,
        allow_remote: bool,
    ) -> Result<DependencyLink, AppError> {
        let cfg = self.backend.load_project()?;
        let canonical = self.canonicalize_key(key)?;
        let alias = cfg.resolve_alias_key(key);
        match self.get_by_key(&canonical) {
            Ok(task) if task.key == canonical => Ok(DependencyLink::local(task.uid)),
            Ok(_) => Err(AppError::Dependency(format!(
                "{} is being renumbered; retry after reconciliation",
                self.display_key(key)
            ))),
            Err(AppError::NoSuchKey(_)) => {
                if require_live {
                    if let Some(resolved) = self.resolve_transferred_key(key)? {
                        return self.dependency_link_from_transfer(
                            &resolved,
                            &DependencyAuthority::Local,
                            allow_remote,
                        );
                    }
                } else if self.backend.is_remote() {
                    if let Some(resolved) = self.resolve_transferred_key(key)? {
                        return Ok(DependencyLink::local(resolved.uid));
                    }
                } else if let Some(rec) = self
                    .backend
                    .list_transfers()?
                    .records
                    .into_iter()
                    .find(|r| r.from_key == *key || alias.as_ref() == Some(&r.from_key))
                {
                    if allow_remote
                        && let Some(reader) = &self.foreign_reader
                        && let Some(authority) =
                            reader.remote_authority_for_project(&rec.to_project)
                    {
                        return Ok(DependencyLink::new(authority, rec.uid));
                    }
                    return Ok(DependencyLink::local(rec.uid));
                }
                if !cfg.has_prefix_ignore_case(&key.prefix) {
                    return self.foreign_dependency_link_target_by_key(
                        key,
                        require_live,
                        allow_remote,
                    );
                }
                Err(AppError::NoSuchKey(key.to_string()))
            }
            Err(error) => Err(error),
        }
    }

    pub fn dependency_target_in_project_for_remove(
        &self,
        project_id: &str,
        key: &TaskKey,
    ) -> Result<TaskUid, AppError> {
        self.dependency_link_target_in_project_inner(project_id, key, false, false)
            .map(|link| link.uid)
    }

    pub fn dependency_link_target_in_project(
        &self,
        project_id: &str,
        key: &TaskKey,
    ) -> Result<DependencyLink, AppError> {
        self.dependency_link_target_in_project_inner(project_id, key, true, true)
    }

    pub fn dependency_link_target_in_project_for_remove(
        &self,
        project_id: &str,
        key: &TaskKey,
    ) -> Result<DependencyLink, AppError> {
        self.dependency_link_target_in_project_inner(project_id, key, false, true)
    }

    fn dependency_link_from_transfer(
        &self,
        resolved: &crate::transfer::ResolvedTransfer,
        authority: &DependencyAuthority,
        allow_remote: bool,
    ) -> Result<DependencyLink, AppError> {
        let target = |project: &str, key: &TaskKey| match self.foreign_reader() {
            Some(reader) => reader.display_key(project, key).to_string(),
            None => key.to_string(),
        };
        let from = target(&resolved.from_project, &resolved.from_key);
        match &resolved.destination {
            crate::transfer::TransferDestination::Live { .. } => {
                Ok(DependencyLink::new(authority.clone(), resolved.uid.clone()))
            }
            crate::transfer::TransferDestination::Hidden => Err(AppError::Dependency(format!(
                "{} moved to a project this server does not show",
                from
            ))),
            crate::transfer::TransferDestination::Remote { project, key } => {
                if allow_remote
                    && self
                        .foreign_reader
                        .as_ref()
                        .is_some_and(|r| r.supports_remote_dependencies())
                {
                    return self.dependency_link_target_in_project_inner(project, key, true, true);
                }
                Err(AppError::Dependency(format!(
                    "{} was transferred to `{project}` ({}): prerequisites must be in a local project on this machine",
                    from,
                    target(project, key)
                )))
            }
            crate::transfer::TransferDestination::DeletedAt { project, key } => {
                Err(AppError::Dependency(format!(
                    "{} was transferred to `{project}` ({}), where it is no longer present",
                    from,
                    target(project, key)
                )))
            }
            crate::transfer::TransferDestination::Unreadable {
                project,
                key,
                reason,
            } => Err(AppError::Dependency(format!(
                "{} was transferred to `{project}` ({}), which cannot be read: {reason}",
                from,
                target(project, key)
            ))),
            crate::transfer::TransferDestination::RecordedOnly { project, key } => {
                Err(AppError::Dependency(format!(
                    "{} was transferred to `{project}` ({}), which is not available on this machine",
                    from,
                    target(project, key)
                )))
            }
        }
    }

    pub fn dependency_target_in_project(
        &self,
        project_id: &str,
        key: &TaskKey,
    ) -> Result<TaskUid, AppError> {
        self.dependency_link_target_in_project_inner(project_id, key, true, false)
            .map(|link| link.uid)
    }

    fn dependency_link_target_in_project_inner(
        &self,
        project_id: &str,
        key: &TaskKey,
        require_live: bool,
        allow_remote: bool,
    ) -> Result<DependencyLink, AppError> {
        if project_id == self.project {
            let cfg = self.backend.load_project()?;
            let canonical = self.canonicalize_key(key)?;
            let alias = cfg.resolve_alias_key(key);
            return match self.get_by_key(&canonical) {
                Ok(task) if task.key == canonical => Ok(DependencyLink::local(task.uid)),
                Ok(_) => Err(AppError::Dependency(format!(
                    "{} is being renumbered; retry after reconciliation",
                    self.display_key(key)
                ))),
                Err(AppError::NoSuchKey(_)) => {
                    if require_live {
                        if let Some(resolved) = self.resolve_transferred_key(key)? {
                            return self.dependency_link_from_transfer(
                                &resolved,
                                &DependencyAuthority::Local,
                                allow_remote,
                            );
                        }
                    } else if self.backend.is_remote() {
                        if let Some(resolved) = self.resolve_transferred_key(key)? {
                            return Ok(DependencyLink::local(resolved.uid));
                        }
                    } else if let Some(rec) = self
                        .backend
                        .list_transfers()?
                        .records
                        .into_iter()
                        .find(|r| r.from_key == *key || alias.as_ref() == Some(&r.from_key))
                    {
                        if allow_remote
                            && let Some(reader) = &self.foreign_reader
                            && let Some(authority) =
                                reader.remote_authority_for_project(&rec.to_project)
                        {
                            return Ok(DependencyLink::new(authority, rec.uid));
                        }
                        return Ok(DependencyLink::local(rec.uid));
                    }
                    Err(AppError::NoSuchKey(key.to_string()))
                }
                Err(error) => Err(error),
            };
        }
        let Some(reader) = &self.foreign_reader else {
            return Err(AppError::Dependency(format!(
                "cannot resolve {project_id}/{key} from this project"
            )));
        };
        let others = reader.other_project_ids()?;
        let found = others.into_iter().find(|p| {
            p.id == project_id
                || reader.source_name().is_some_and(|src| {
                    !project_id.contains('/') && p.id == format!("{src}/{project_id}")
                })
        });
        let (resolved_id, authority) = match found {
            Some(info) if reader.source_name().is_some() || info.is_local => {
                (info.id, DependencyAuthority::Local)
            }
            Some(info) => {
                if allow_remote
                    && reader.source_name().is_none()
                    && reader.supports_remote_dependencies()
                    && let Some(authority) = reader.remote_authority_for_project(&info.id)
                {
                    (info.id, authority)
                } else {
                    return Err(AppError::Dependency(format!(
                        "cannot depend on `{project_id}`: prerequisites must be in a local project on this machine"
                    )));
                }
            }
            None => {
                if let Some(src) = reader.source_name() {
                    return Err(AppError::Dependency(format!(
                        "project `{project_id}` is not among the projects source `{src}` shows"
                    )));
                }
                if allow_remote
                    && reader.supports_remote_dependencies()
                    && let Some(remote_info) = reader.find_remote_project(project_id)?
                    && let Some(authority) = reader.remote_authority_for_project(&remote_info.id)
                {
                    (remote_info.id, authority)
                } else if !allow_remote && reader.is_remote_project(project_id) {
                    return Err(AppError::Dependency(format!(
                        "cannot depend on `{project_id}`: prerequisites must be in a local project on this machine"
                    )));
                } else {
                    return Err(AppError::Dependency(format!(
                        "unknown project `{project_id}`"
                    )));
                }
            }
        };
        let shown = reader.display_key(&resolved_id, key);
        let snap = reader.read_project_fresh(&resolved_id)?;
        if !snap.complete {
            return Err(AppError::Dependency(format!(
                "cannot resolve {resolved_id}/{shown}: project `{resolved_id}` has incomplete files{}",
                snap.incomplete_suffix()
            )));
        }
        let server_key = reader.server_key(&resolved_id, key, &snap.tasks)?;
        let alias = snap.resolve_alias_key(&server_key);
        let matches_key = |candidate: &TaskKey| {
            *candidate == server_key
                || alias
                    .as_ref()
                    .is_some_and(|canonical| candidate == canonical)
        };
        let matching: Vec<&Task> = snap.tasks.iter().filter(|t| matches_key(&t.key)).collect();
        match matching.as_slice() {
            [task] => Ok(DependencyLink::new(authority, task.uid.clone())),
            [] => {
                if let Some(rec) = snap
                    .transfers
                    .iter()
                    .find(|r| r.from_key == server_key)
                    .or_else(|| snap.transfers.iter().find(|r| matches_key(&r.from_key)))
                    .cloned()
                {
                    if !require_live {
                        return Ok(DependencyLink::new(authority, rec.uid));
                    }
                    let followed = self.follow_transfer_record(rec)?;
                    return self.dependency_link_from_transfer(&followed, &authority, allow_remote);
                }
                let remote_lookup = match reader.lookup_transfer(&resolved_id, &server_key)? {
                    Some(found) => Some(found),
                    None => match &alias {
                        Some(canonical) => reader.lookup_transfer(&resolved_id, canonical)?,
                        None => None,
                    },
                };
                if let Some(lookup) = remote_lookup {
                    let resolved = if authority.is_local() {
                        self.resolved_from_remote_lookup(&resolved_id, lookup)
                    } else {
                        self.resolved_from_remote_lookup_in(&resolved_id, &authority, lookup)
                    };
                    if !require_live {
                        return Ok(DependencyLink::new(authority, resolved.uid));
                    }
                    return self.dependency_link_from_transfer(&resolved, &authority, allow_remote);
                }
                let ci_hint = snap
                    .tasks
                    .iter()
                    .find(|t| {
                        t.key.number == server_key.number
                            && (t.key.prefix.eq_ignore_ascii_case(&server_key.prefix)
                                || (snap.has_prefix_ignore_case(&server_key.prefix)
                                    && t.key.prefix == snap.prefix))
                    })
                    .map(|t| {
                        format!(
                            "; did you mean {resolved_id}/{}?",
                            reader.display_key(&resolved_id, &t.key)
                        )
                    })
                    .unwrap_or_default();
                Err(AppError::Dependency(format!(
                    "no task with key {resolved_id}/{shown}{ci_hint}"
                )))
            }
            _ => Err(AppError::Dependency(format!(
                "{resolved_id}/{shown} matches multiple tasks; repair duplicate keys first"
            ))),
        }
    }

    fn foreign_dependency_link_target_by_key(
        &self,
        key: &TaskKey,
        require_live: bool,
        allow_remote: bool,
    ) -> Result<DependencyLink, AppError> {
        let Some(reader) = &self.foreign_reader else {
            return Err(AppError::Dependency(format!(
                "{key} is outside this project; prerequisites must be in a local project on this machine"
            )));
        };
        let others = reader.other_projects()?;
        let is_source = reader.source_name().is_some();
        let mut matches: Vec<ForeignProjectInfo> = others
            .iter()
            .filter(|p| {
                (is_source || p.is_local)
                    && p.id != self.project
                    && p.has_prefix_ignore_case(&key.prefix)
            })
            .cloned()
            .collect();
        let mut unreadable_sources = Vec::new();
        if !is_source && allow_remote && reader.supports_remote_dependencies() {
            let (remote_matches, unreadable) =
                reader.remote_projects_matching_prefix(&key.prefix, matches.is_empty())?;
            matches.extend(remote_matches);
            unreadable_sources = unreadable;
        }
        match matches.as_slice() {
            [only] if only.is_local || is_source => {
                let snap = reader.read_project_fresh(&only.id)?;
                if !snap.complete {
                    return Err(AppError::Dependency(format!(
                        "cannot resolve {key}: project `{}` has incomplete files{}",
                        only.id,
                        snap.incomplete_suffix()
                    )));
                }
                let server_key = reader.server_key(&only.id, key, &snap.tasks)?;
                let alias = snap.resolve_alias_key(&server_key);
                let matches_key = |candidate: &TaskKey| {
                    *candidate == server_key
                        || alias
                            .as_ref()
                            .is_some_and(|canonical| candidate == canonical)
                };
                let exact: Vec<&Task> = snap.tasks.iter().filter(|t| matches_key(&t.key)).collect();
                if let [task] = exact.as_slice() {
                    return Ok(DependencyLink::local(task.uid.clone()));
                }
                if exact.len() > 1 {
                    return Err(AppError::Dependency(format!(
                        "{key} matches multiple tasks in `{}`; repair duplicate keys first",
                        only.id
                    )));
                }
                if let Some(rec) = snap
                    .transfers
                    .iter()
                    .find(|r| r.from_key == server_key)
                    .or_else(|| snap.transfers.iter().find(|r| matches_key(&r.from_key)))
                    .cloned()
                {
                    if !require_live {
                        return Ok(DependencyLink::local(rec.uid));
                    }
                    let followed = self.follow_transfer_record(rec)?;
                    return self.dependency_link_from_transfer(
                        &followed,
                        &DependencyAuthority::Local,
                        allow_remote,
                    );
                }
                let remote_lookup = match reader.lookup_transfer(&only.id, &server_key)? {
                    Some(found) => Some(found),
                    None => match &alias {
                        Some(canonical) => reader.lookup_transfer(&only.id, canonical)?,
                        None => None,
                    },
                };
                if let Some(lookup) = remote_lookup {
                    let resolved = self.resolved_from_remote_lookup(&only.id, lookup);
                    if !require_live {
                        return Ok(DependencyLink::local(resolved.uid));
                    }
                    return self.dependency_link_from_transfer(
                        &resolved,
                        &DependencyAuthority::Local,
                        allow_remote,
                    );
                }
                let ci = snap
                    .tasks
                    .iter()
                    .find(|t| {
                        t.key.number == server_key.number
                            && (t.key.prefix.eq_ignore_ascii_case(&server_key.prefix)
                                || (snap.has_prefix_ignore_case(&server_key.prefix)
                                    && t.key.prefix == snap.prefix))
                    })
                    .map(|t| format!("; did you mean {}?", reader.display_key(&only.id, &t.key)))
                    .unwrap_or_default();
                Err(AppError::Dependency(format!(
                    "no task with key {key} in project `{}`{ci}",
                    only.id
                )))
            }
            [only] => {
                let shown = reader.display_key(&only.id, key);
                if shown.prefix.eq_ignore_ascii_case(&key.prefix) && shown.prefix != key.prefix {
                    return Err(AppError::Dependency(format!(
                        "no task with key {key}; did you mean {shown}?"
                    )));
                }
                self.dependency_link_target_in_project_inner(&only.id, key, require_live, true)
            }
            [] => {
                if let Some(src) = reader.source_name() {
                    return Err(AppError::Dependency(format!(
                        "{key} does not match any project source `{src}` shows"
                    )));
                }
                if !allow_remote
                    && let Some(remote) = others
                        .iter()
                        .find(|p| !p.is_local && p.has_prefix_ignore_case(&key.prefix))
                {
                    return Err(AppError::Dependency(format!(
                        "cannot depend on `{}` ({key}): prerequisites must be in a local project on this machine",
                        remote.id
                    )));
                }
                if !unreadable_sources.is_empty() {
                    return Err(AppError::Dependency(format!(
                        "{key} does not match any reachable project (could not check: {})",
                        unreadable_sources.join(", ")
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

    pub(crate) fn check_deletion_dependencies(
        &self,
        tasks: &[Task],
        on_server: bool,
    ) -> Result<Option<Vec<(ForeignProjectInfo, ForeignProjectSnapshot)>>, AppError> {
        self.check_deletion_dependencies_inner(tasks, on_server, false, None)
    }

    pub(crate) fn check_deletion_dependencies_for_undo(
        &self,
        tasks: &[Task],
        on_server: bool,
        pre_scanned: Option<(&Snapshot, &BTreeMap<String, Task>)>,
    ) -> Result<Option<Vec<(ForeignProjectInfo, ForeignProjectSnapshot)>>, AppError> {
        self.check_deletion_dependencies_inner(tasks, on_server, true, pre_scanned)
    }

    fn check_deletion_dependencies_inner(
        &self,
        tasks: &[Task],
        on_server: bool,
        ignore_self_batch: bool,
        pre_scanned: Option<(&Snapshot, &BTreeMap<String, Task>)>,
    ) -> Result<Option<Vec<(ForeignProjectInfo, ForeignProjectSnapshot)>>, AppError> {
        let snapshot = match pre_scanned {
            Some((snap, tasks_map)) => {
                self.dependency_snapshot_from(snap.clone(), tasks_map.clone())?
            }
            None => self.dependency_snapshot()?,
        };
        if !snapshot.complete {
            let suffix = if on_server {
                String::new()
            } else {
                snapshot.incomplete_suffix()
            };
            return Err(AppError::Dependency(format!(
                "cannot check references from an incomplete project snapshot{suffix}"
            )));
        }
        let keys = self.listed_keys(tasks)?;
        let deleting: BTreeMap<_, _> = tasks.iter().map(|task| &task.uid).zip(&keys).collect();
        let deleting_strs: BTreeSet<&str> = tasks.iter().map(|task| task.uid.as_str()).collect();
        let live_uids: BTreeSet<_> = snapshot
            .tasks
            .iter()
            .map(|task| task.uid.as_str())
            .collect();
        let references = snapshot
            .tasks
            .iter()
            .filter(|task| !ignore_self_batch || !deleting_strs.contains(task.uid.as_str()))
            .map(|task| (self.display_key(&task.key).to_string(), &task.depends_on))
            .chain(
                snapshot
                    .cached
                    .iter()
                    .filter(|task| {
                        !live_uids.contains(task.uid.as_str())
                            && (!ignore_self_batch || !deleting_strs.contains(task.uid.as_str()))
                    })
                    .map(|task| (self.display_key(&task.key).to_string(), &task.depends_on)),
            )
            .chain(snapshot.unidentified.iter().map(|(path, links)| {
                let label = if on_server {
                    "an unadopted task".to_string()
                } else {
                    path.clone()
                };
                (label, links)
            }));
        for (dependent, links) in references {
            for target in links {
                if let Some(key) = TaskUid::parse(target).and_then(|uid| deleting.get(&uid)) {
                    return Err(AppError::Dependency(format!(
                        "cannot delete {}: {dependent} depends on it; remove the prerequisite first",
                        self.display_key(key)
                    )));
                }
            }
        }
        let is_remote = self.backend.is_remote();
        if (!is_remote || !self.backend.rechecks_claims())
            && let Some(reader) = &self.foreign_reader
        {
            let mut loaded_peers = Vec::new();
            for info in reader.other_projects()? {
                if (!is_remote && !info.is_local) || info.id == self.project {
                    continue;
                }
                let snap = match reader.read_project_fresh(&info.id) {
                    Ok(snap) => snap,
                    Err(e) => {
                        if on_server && !is_remote && is_transient_peer_busy(&e) {
                            return Err(AppError::Busy);
                        }
                        if info.is_served && on_server {
                            return Err(AppError::Dependency(format!(
                                "cannot check references from project `{}`",
                                info.id
                            )));
                        }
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
                        let suffix = if on_server {
                            String::new()
                        } else {
                            snap.incomplete_suffix()
                        };
                        return Err(AppError::Dependency(format!(
                            "cannot check references from project `{}`{suffix}",
                            info.id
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
                    .map(|task| {
                        (
                            reader.display_key(&info.id, &task.key).to_string(),
                            &task.depends_on,
                        )
                    })
                    .chain(
                        cached_foreign
                            .iter()
                            .filter(|task| !foreign_live_uids.contains(task.uid.as_str()))
                            .map(|task| {
                                (
                                    reader.display_key(&info.id, &task.key).to_string(),
                                    &task.depends_on,
                                )
                            }),
                    )
                    .chain(snap.unidentified.iter().map(|(path, links)| {
                        let label = if on_server {
                            "an unadopted task".to_string()
                        } else {
                            path.clone()
                        };
                        (label, links)
                    }));
                for (dependent, links) in foreign_refs {
                    for target in links {
                        if let Some(key) = TaskUid::parse(target).and_then(|uid| deleting.get(&uid))
                        {
                            if info.is_served {
                                return Err(AppError::Dependency(format!(
                                    "cannot delete {}: {dependent} (in {}) depends on it; remove the prerequisite first",
                                    self.display_key(key),
                                    info.id
                                )));
                            }
                            return Err(AppError::Dependency(format!(
                                "cannot delete {}: another task depends on it; remove the prerequisite first",
                                self.display_key(key)
                            )));
                        }
                    }
                }
                loaded_peers.push((info, snap));
            }
            return Ok(Some(loaded_peers));
        }
        Ok(None)
    }
}

pub(crate) fn is_transient_peer_busy(err: &AppError) -> bool {
    matches!(
        err,
        AppError::Busy
            | AppError::Backend(BackendError::ProjectBusy | BackendError::Unavailable(_))
    )
}

fn incomplete_scan_detail(snapshot: &Snapshot) -> Option<String> {
    if snapshot.complete && snapshot.unreadable.is_empty() && snapshot.unmaterialised.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if !snapshot.unreadable.is_empty() {
        parts.push(format!(
            "unreadable file(s): {}",
            snapshot.unreadable.join(", ")
        ));
    }
    if !snapshot.unmaterialised.is_empty() {
        parts.push(format!(
            "cloud-only file(s): {}",
            snapshot.unmaterialised.join(", ")
        ));
    }
    if parts.is_empty() {
        Some("project scan was incomplete".into())
    } else {
        Some(parts.join("; "))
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
            parent: None,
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
                prefix_aliases: Vec::new(),
                is_local: false,
                is_served: true,
            }],
            snaps: BTreeMap::from([(
                "studio/bet".into(),
                ForeignProjectSnapshot {
                    prefix: "BET".into(),
                    prefix_aliases: Vec::new(),
                    complete: true,
                    incomplete_paths: Vec::new(),
                    states: vec!["todo".into(), "done".into()],
                    terminal: vec!["done".into()],
                    priorities: cadet_core::Priorities::default(),
                    tasks: target_tasks,
                    unsafe_uids: BTreeSet::new(),
                    unidentified: Vec::new(),
                    unidentified_parents: Vec::new(),
                    hidden_sub_task_uids: BTreeSet::new(),
                    sub_tasks_incomplete: false,
                    sub_task_projects: Vec::new(),
                    transfers: Vec::new(),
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
        index.record_sync("studio/bet", 1000).unwrap();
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
                    prefix_aliases: Vec::new(),
                    is_local: false,
                    is_served: true,
                },
                ForeignProjectInfo {
                    id: "studio/gam".into(),
                    prefix: Some("GAM".into()),
                    prefix_aliases: Vec::new(),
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

    struct RemoteNoRecheckBackend(MarkdownBackend);

    impl Backend for RemoteNoRecheckBackend {
        fn capabilities(&self) -> cadet_core::SourceCapabilities {
            self.0.capabilities()
        }
        fn load_project(&self) -> Result<cadet_core::ProjectConfig, BackendError> {
            self.0.load_project()
        }
        fn save_project(&self, cfg: cadet_core::ProjectConfig) -> Result<(), BackendError> {
            self.0.save_project(cfg)
        }
        fn get(&self, uid: TaskUid) -> Result<Option<Task>, BackendError> {
            self.0.get(uid)
        }
        fn put(
            &self,
            task: Task,
            expected: Option<cadet_core::Revision>,
            options: cadet_core::PutOptions,
        ) -> Result<cadet_core::Revision, BackendError> {
            self.0.put(task, expected, options)
        }
        fn delete(
            &self,
            uid: TaskUid,
            expected: Option<cadet_core::Revision>,
        ) -> Result<(), BackendError> {
            self.0.delete(uid, expected)
        }
        fn adopt(
            &self,
            path: String,
            uid: TaskUid,
            key: TaskKey,
            now: jiff::Timestamp,
            possible_duplicate_of: Option<TaskUid>,
        ) -> Result<Task, BackendError> {
            self.0.adopt(path, uid, key, now, possible_duplicate_of)
        }
        fn scan(
            &self,
            since: Option<cadet_core::Cursor>,
        ) -> Result<cadet_core::ChangeSet, BackendError> {
            self.0.scan(since)
        }
        fn has_authoritative_snapshots(&self) -> bool {
            true
        }
        fn is_remote(&self) -> bool {
            true
        }
        fn rechecks_claims(&self) -> bool {
            false
        }
    }

    #[test]
    fn check_deletion_dependencies_checks_source_peers_when_server_does_not_recheck_claims() {
        let dir = tempfile::TempDir::new().unwrap();
        let bet_dir = dir.path().join("bet");
        std::fs::create_dir_all(&bet_dir).unwrap();
        std::fs::write(
            bet_dir.join("project.toml"),
            "[project]\nid = \"studio/bet\"\nname = \"Bet\"\nprefix = \"BET\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
        )
        .unwrap();
        let index = SqliteIndex::open(&dir.path().join("index.db")).unwrap();
        let backend = RemoteNoRecheckBackend(MarkdownBackend::new(bet_dir.clone()));
        let bet_task = make_task(&TaskUid::generate(), "BET", 1, "todo", Vec::new());
        backend
            .put(bet_task.clone(), None, Default::default())
            .unwrap();
        index.record_sync("studio/bet", 1000).unwrap();

        let alf_uid = TaskUid::generate();
        let alf_task = make_task(
            &alf_uid,
            "ALF",
            1,
            "todo",
            vec![bet_task.uid.as_str().to_string()],
        );
        let reader_refusing = Arc::new(CountingReader {
            source: Some("studio".into()),
            peers: vec![ForeignProjectInfo {
                id: "studio/alf".into(),
                prefix: Some("ALF".into()),
                prefix_aliases: Vec::new(),
                is_local: false,
                is_served: true,
            }],
            snaps: BTreeMap::from([(
                "studio/alf".into(),
                ForeignProjectSnapshot {
                    prefix: "ALF".into(),
                    prefix_aliases: Vec::new(),
                    complete: true,
                    incomplete_paths: Vec::new(),
                    states: vec!["todo".into(), "done".into()],
                    terminal: vec!["done".into()],
                    priorities: cadet_core::Priorities::default(),
                    tasks: vec![alf_task],
                    unsafe_uids: BTreeSet::new(),
                    unidentified: Vec::new(),
                    unidentified_parents: Vec::new(),
                    hidden_sub_task_uids: BTreeSet::new(),
                    sub_tasks_incomplete: false,
                    sub_task_projects: Vec::new(),
                    transfers: Vec::new(),
                },
            )]),
            other_calls: AtomicUsize::new(0),
            read_calls: AtomicUsize::new(0),
        });
        let app_refusing = App::new(Box::new(backend), index, None, "studio/bet".into())
            .with_foreign_reader(reader_refusing);
        let err = app_refusing
            .check_deletion_dependencies(std::slice::from_ref(&bet_task), false)
            .unwrap_err();
        assert!(
            matches!(err, AppError::Dependency(ref msg) if msg.contains("ALF-1") && msg.contains("studio/alf")),
            "{err}"
        );

        let reader_unlinked = Arc::new(CountingReader {
            source: Some("studio".into()),
            peers: vec![ForeignProjectInfo {
                id: "studio/alf".into(),
                prefix: Some("ALF".into()),
                prefix_aliases: Vec::new(),
                is_local: false,
                is_served: true,
            }],
            snaps: BTreeMap::from([(
                "studio/alf".into(),
                ForeignProjectSnapshot {
                    prefix: "ALF".into(),
                    prefix_aliases: Vec::new(),
                    complete: true,
                    incomplete_paths: Vec::new(),
                    states: vec!["todo".into(), "done".into()],
                    terminal: vec!["done".into()],
                    priorities: cadet_core::Priorities::default(),
                    tasks: vec![make_task(&alf_uid, "ALF", 1, "todo", Vec::new())],
                    unsafe_uids: BTreeSet::new(),
                    unidentified: Vec::new(),
                    unidentified_parents: Vec::new(),
                    hidden_sub_task_uids: BTreeSet::new(),
                    sub_tasks_incomplete: false,
                    sub_task_projects: Vec::new(),
                    transfers: Vec::new(),
                },
            )]),
            other_calls: AtomicUsize::new(0),
            read_calls: AtomicUsize::new(0),
        });
        let app_ok = App::new(
            Box::new(RemoteNoRecheckBackend(MarkdownBackend::new(bet_dir))),
            SqliteIndex::open(&dir.path().join("index.db")).unwrap(),
            None,
            "studio/bet".into(),
        )
        .with_foreign_reader(reader_unlinked);
        app_ok
            .check_deletion_dependencies(&[bet_task], false)
            .unwrap();
    }

    #[test]
    fn renamed_source_project_ignores_stale_unlisted_index_rows_for_local_dup_and_listed_prereq() {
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

        let bet_uid = TaskUid::generate();
        let old_only_uid = TaskUid::generate();
        let local_prereq = make_task(&TaskUid::generate(), "ALF", 1, "done", Vec::new());
        backend
            .put(local_prereq.clone(), None, Default::default())
            .unwrap();
        let main_task = make_task(
            &TaskUid::generate(),
            "ALF",
            2,
            "todo",
            vec![
                local_prereq.uid.as_str().to_string(),
                bet_uid.as_str().to_string(),
            ],
        );
        backend
            .put(main_task.clone(), None, Default::default())
            .unwrap();
        let fallback_task = make_task(
            &TaskUid::generate(),
            "ALF",
            3,
            "todo",
            vec![old_only_uid.as_str().to_string()],
        );
        backend
            .put(fallback_task.clone(), None, Default::default())
            .unwrap();

        // Stale unlisted project studio/oldbet holds local_prereq, bet_uid, and old_only_uid.
        index
            .cache_tasks(
                "studio/oldbet",
                &[
                    make_task(&local_prereq.uid, "OLD", 1, "todo", Vec::new()),
                    make_task(&bet_uid, "OLD", 2, "todo", Vec::new()),
                    make_task(&old_only_uid, "OLD", 3, "todo", Vec::new()),
                ],
            )
            .unwrap();
        // Listed renamed project studio/bet2 holds bet_uid as done.
        let bet_task = make_task(&bet_uid, "BET", 1, "done", Vec::new());
        index
            .cache_tasks("studio/bet2", std::slice::from_ref(&bet_task))
            .unwrap();

        let reader = Arc::new(CountingReader {
            source: Some("studio".into()),
            peers: vec![ForeignProjectInfo {
                id: "studio/bet2".into(),
                prefix: Some("BET".into()),
                prefix_aliases: Vec::new(),
                is_local: false,
                is_served: true,
            }],
            snaps: BTreeMap::from([(
                "studio/bet2".into(),
                ForeignProjectSnapshot {
                    prefix: "BET".into(),
                    prefix_aliases: Vec::new(),
                    complete: true,
                    incomplete_paths: Vec::new(),
                    states: vec!["todo".into(), "done".into()],
                    terminal: vec!["done".into()],
                    priorities: cadet_core::Priorities::default(),
                    tasks: vec![bet_task],
                    unsafe_uids: BTreeSet::new(),
                    unidentified: Vec::new(),
                    unidentified_parents: Vec::new(),
                    hidden_sub_task_uids: BTreeSet::new(),
                    sub_tasks_incomplete: false,
                    sub_task_projects: Vec::new(),
                    transfers: Vec::new(),
                },
            )]),
            other_calls: AtomicUsize::new(0),
            read_calls: AtomicUsize::new(0),
        });

        let app = App::new(Box::new(backend), index, None, "studio/alf".into())
            .with_foreign_reader(reader);
        app.reconcile(1000).unwrap();
        let tasks = app.list(true).unwrap();
        let listed = app.list_eligibility(&tasks).unwrap();
        let main_elig = &listed[main_task.uid.as_str()];
        assert!(
            main_elig.is_eligible,
            "stale unlisted studio/oldbet must not block local_prereq or listed studio/bet2: {:?}",
            main_elig.waits
        );
        let fallback_elig = &listed[fallback_task.uid.as_str()];
        assert!(!fallback_elig.is_eligible);
        assert_eq!(fallback_elig.waits[0].reason, Some("unreadable_project"));
        assert_eq!(
            fallback_elig.waits[0].project.as_deref(),
            Some("studio/oldbet")
        );
    }

    #[test]
    fn incomplete_foreign_snapshot_without_paths_omits_empty_brackets() {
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

        let reader = Arc::new(CountingReader {
            source: Some("studio".into()),
            peers: vec![ForeignProjectInfo {
                id: "studio/bet".into(),
                prefix: Some("BET".into()),
                prefix_aliases: Vec::new(),
                is_local: false,
                is_served: true,
            }],
            snaps: BTreeMap::from([(
                "studio/bet".into(),
                ForeignProjectSnapshot {
                    prefix: "BET".into(),
                    prefix_aliases: Vec::new(),
                    complete: false,
                    incomplete_paths: Vec::new(),
                    states: vec!["todo".into(), "done".into()],
                    terminal: vec!["done".into()],
                    priorities: cadet_core::Priorities::default(),
                    tasks: Vec::new(),
                    unsafe_uids: BTreeSet::new(),
                    unidentified: Vec::new(),
                    unidentified_parents: Vec::new(),
                    hidden_sub_task_uids: BTreeSet::new(),
                    sub_tasks_incomplete: false,
                    sub_task_projects: Vec::new(),
                    transfers: Vec::new(),
                },
            )]),
            other_calls: AtomicUsize::new(0),
            read_calls: AtomicUsize::new(0),
        });

        let app = App::new(Box::new(backend), index, None, "studio/alf".into())
            .with_foreign_reader(reader);
        let err = app
            .dependency_target(&TaskKey {
                prefix: "BET".into(),
                number: 1,
            })
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("has incomplete files") && !msg.contains("()"),
            "{msg}"
        );
    }

    struct RemoteAuthorityReader {
        allow_remote: bool,
        authorities: BTreeMap<DependencyAuthority, Result<Vec<ForeignProjectInfo>, String>>,
        snaps: BTreeMap<String, Result<ForeignProjectSnapshot, String>>,
        read_calls: AtomicUsize,
    }

    impl ForeignProjectReader for RemoteAuthorityReader {
        fn other_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
            Ok(Vec::new())
        }

        fn supports_remote_dependencies(&self) -> bool {
            self.allow_remote
        }

        fn remote_authority_projects(
            &self,
            authority: &DependencyAuthority,
        ) -> Result<Vec<ForeignProjectInfo>, AppError> {
            match self.authorities.get(authority) {
                Some(Ok(list)) => Ok(list.clone()),
                Some(Err(err)) => Err(BackendError::Unavailable(err.clone()).into()),
                None => Err(BackendError::Io("unknown authority".into()).into()),
            }
        }

        fn is_allowed_in_authority(
            &self,
            authority: &DependencyAuthority,
            project_id: &str,
        ) -> bool {
            match authority {
                DependencyAuthority::Source(src) => project_id.starts_with(&format!("{src}/")),
                DependencyAuthority::RemoteProject(proj) => project_id == proj,
                DependencyAuthority::Local => true,
            }
        }

        fn read_project_fresh(&self, project_id: &str) -> Result<ForeignProjectSnapshot, AppError> {
            self.read_calls.fetch_add(1, Ordering::SeqCst);
            match self.snaps.get(project_id) {
                Some(Ok(snap)) => Ok(snap.clone()),
                Some(Err(err)) => Err(BackendError::Unavailable(err.clone()).into()),
                None => Err(BackendError::Unavailable(format!("unreachable {project_id}")).into()),
            }
        }
    }

    #[test]
    fn remote_link_in_cached_mode_or_without_remote_support_blocks_even_with_cached_done_task() {
        let dir = tempfile::TempDir::new().unwrap();
        let own_dir = dir.path().join("own");
        std::fs::create_dir_all(&own_dir).unwrap();
        std::fs::write(
            own_dir.join("project.toml"),
            "[project]\nid = \"own\"\nname = \"Own\"\nprefix = \"OWN\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
        )
        .unwrap();
        let index = SqliteIndex::open(&dir.path().join("index.db")).unwrap();
        let remote_uid = TaskUid::generate();
        let remote_task = make_task(&remote_uid, "WRK", 1, "done", Vec::new());
        index
            .cache_tasks("studio/work", std::slice::from_ref(&remote_task))
            .unwrap();
        index.record_sync("studio/work", 1000).unwrap();
        index
            .cache_project_config(
                "studio/work",
                "[project]\nid = \"work\"\nprefix = \"WRK\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
            )
            .unwrap();

        let local_task = make_task(
            &TaskUid::generate(),
            "OWN",
            1,
            "todo",
            vec![DependencyLink::source("studio", remote_uid.clone()).canonical()],
        );
        let backend = MarkdownBackend::new(own_dir.clone());
        backend
            .put(local_task.clone(), None, Default::default())
            .unwrap();
        index
            .cache_tasks("own", std::slice::from_ref(&local_task))
            .unwrap();
        index
            .cache_project_config(
                "own",
                "[project]\nid = \"own\"\nprefix = \"OWN\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
            )
            .unwrap();

        let reader_disabled = Arc::new(RemoteAuthorityReader {
            allow_remote: false,
            authorities: BTreeMap::new(),
            snaps: BTreeMap::new(),
            read_calls: AtomicUsize::new(0),
        });
        let cached_app = App::only_cached(
            SqliteIndex::open(&dir.path().join("index.db")).unwrap(),
            "own".into(),
        )
        .with_foreign_reader(reader_disabled.clone());
        let cached = cached_app.cached_list().unwrap();
        let cached_elig = &cached.eligibility[local_task.uid.as_str()];
        assert!(!cached_elig.is_eligible);
        assert_eq!(cached_elig.waits[0].reason, Some("not_loaded_yet"));

        let live_app_disabled = App::new(
            Box::new(MarkdownBackend::new(own_dir.clone())),
            SqliteIndex::open(&dir.path().join("index.db")).unwrap(),
            None,
            "own".into(),
        )
        .with_foreign_reader(reader_disabled.clone());
        live_app_disabled.reconcile(1000).unwrap();
        let elig = live_app_disabled
            .list_eligibility(&live_app_disabled.list(true).unwrap())
            .unwrap();
        assert!(!elig[local_task.uid.as_str()].is_eligible);
        assert_eq!(
            elig[local_task.uid.as_str()].waits[0].reason,
            Some("unreadable_project")
        );
        assert_eq!(reader_disabled.read_calls.load(Ordering::SeqCst), 0);

        let reader_live = Arc::new(RemoteAuthorityReader {
            allow_remote: true,
            authorities: BTreeMap::from([(
                DependencyAuthority::Source("studio".into()),
                Ok(vec![ForeignProjectInfo {
                    id: "studio/work".into(),
                    prefix: Some("WRK".into()),
                    prefix_aliases: Vec::new(),
                    is_local: false,
                    is_served: true,
                }]),
            )]),
            snaps: BTreeMap::from([(
                "studio/work".into(),
                Ok(ForeignProjectSnapshot {
                    prefix: "WRK".into(),
                    prefix_aliases: Vec::new(),
                    complete: true,
                    incomplete_paths: Vec::new(),
                    states: vec!["todo".into(), "done".into()],
                    terminal: vec!["done".into()],
                    priorities: cadet_core::Priorities::default(),
                    tasks: vec![remote_task],
                    unsafe_uids: BTreeSet::new(),
                    unidentified: Vec::new(),
                    unidentified_parents: Vec::new(),
                    hidden_sub_task_uids: BTreeSet::new(),
                    sub_tasks_incomplete: false,
                    sub_task_projects: Vec::new(),
                    transfers: Vec::new(),
                }),
            )]),
            read_calls: AtomicUsize::new(0),
        });
        let live_app = App::new(
            Box::new(MarkdownBackend::new(own_dir)),
            index,
            None,
            "own".into(),
        )
        .with_foreign_reader(reader_live.clone());
        live_app.reconcile(1000).unwrap();
        let elig = live_app
            .list_eligibility(&live_app.list(true).unwrap())
            .unwrap();
        assert!(elig[local_task.uid.as_str()].is_eligible);
        assert_eq!(reader_live.read_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn load_detail_by_uid_distinguishes_unreadable_file_from_genuine_absence() {
        let dir = tempfile::tempdir().unwrap();
        let proj_dir = dir.path().join("own");
        std::fs::create_dir_all(&proj_dir).unwrap();
        std::fs::write(
            proj_dir.join("project.toml"),
            "[project]\nid = \"own\"\nname = \"Own\"\nprefix = \"OWN\"\n\n[tasks]\nmatch = \"frontmatter\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
        )
        .unwrap();
        let uid = TaskUid::generate();
        let task = make_task(&uid, "OWN", 1, "todo", Vec::new());
        let backend = MarkdownBackend::new(proj_dir.clone());
        backend.put(task, None, Default::default()).unwrap();

        let index = SqliteIndex::open(&dir.path().join("index.db")).unwrap();
        let git = crate::git::GitNet::new(dir.path().join("repos/own"), proj_dir.clone());
        let app = App::new(Box::new(backend), index, Some(git), "own".into());
        let task_file = std::fs::read_dir(&proj_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "md"))
            .unwrap();
        let valid_bytes = std::fs::read(&task_file).unwrap();

        let file_name = task_file
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap();
        let mut corrupt = valid_bytes.clone();
        corrupt.extend_from_slice(&[0xff, 0xfe]);
        std::fs::write(&task_file, &corrupt).unwrap();
        let err = app.load_detail_by_uid(&uid).unwrap_err();
        assert!(
            matches!(err, AppError::Incomplete(ref detail) if detail.contains(file_name)),
            "expected AppError::Incomplete naming {file_name}, got: {err:?}"
        );

        std::fs::write(&task_file, &valid_bytes).unwrap();
        let (loaded, _, _) = app.load_detail_by_uid(&uid).unwrap();
        assert_eq!(loaded.uid, uid);

        std::fs::remove_file(&task_file).unwrap();
        let err = app.load_detail_by_uid(&uid).unwrap_err();
        assert!(
            matches!(err, AppError::Backend(BackendError::NotFound)),
            "expected BackendError::NotFound after removal, got: {err:?}"
        );
    }

    struct SequencePeerReader {
        peers: Vec<ForeignProjectInfo>,
        responses: std::sync::Mutex<VecDeque<Result<ForeignProjectSnapshot, AppError>>>,
    }

    impl ForeignProjectReader for SequencePeerReader {
        fn other_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
            Ok(self.peers.clone())
        }

        fn read_project_fresh(
            &self,
            _project_id: &str,
        ) -> Result<ForeignProjectSnapshot, AppError> {
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected extra peer read")
        }
    }

    fn empty_peer_snapshot() -> ForeignProjectSnapshot {
        ForeignProjectSnapshot {
            prefix: String::new(),
            prefix_aliases: Vec::new(),
            complete: true,
            incomplete_paths: Vec::new(),
            states: vec!["todo".into(), "done".into()],
            terminal: vec!["done".into()],
            priorities: cadet_core::Priorities::default(),
            tasks: Vec::new(),
            unsafe_uids: BTreeSet::new(),
            unidentified: Vec::new(),
            unidentified_parents: Vec::new(),
            hidden_sub_task_uids: BTreeSet::new(),
            sub_tasks_incomplete: false,
            sub_task_projects: Vec::new(),
            transfers: Vec::new(),
        }
    }

    struct DeleteCheckFixture {
        _dir: tempfile::TempDir,
        work_dir: std::path::PathBuf,
        app: App,
        task: Task,
    }

    impl DeleteCheckFixture {
        fn new(
            peer: ForeignProjectInfo,
            responses_for: impl FnOnce(&TaskUid) -> Vec<Result<ForeignProjectSnapshot, AppError>>,
        ) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let work_dir = dir.path().join("work");
            std::fs::create_dir_all(&work_dir).unwrap();
            std::fs::write(
                work_dir.join("project.toml"),
                "[project]\nid = \"work\"\nname = \"Work\"\nprefix = \"WRK\"\n\n[tasks]\nmatch = \"frontmatter\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
            )
            .unwrap();
            let task = make_task(&TaskUid::generate(), "WRK", 1, "done", Vec::new());
            let backend = MarkdownBackend::new(work_dir.clone());
            backend.put(task.clone(), None, Default::default()).unwrap();
            let index = SqliteIndex::open(&dir.path().join("index.db")).unwrap();
            let responses = responses_for(&task.uid);
            let reader = Arc::new(SequencePeerReader {
                peers: vec![peer],
                responses: std::sync::Mutex::new(VecDeque::from(responses)),
            });
            let app = App::new(Box::new(backend), index, None, "work".into());
            app.reconcile(1000).unwrap();
            let app = app.with_foreign_reader(reader);
            Self {
                _dir: dir,
                work_dir,
                app,
                task,
            }
        }

        fn delete_client(&self) -> Result<(), AppError> {
            self.app.delete_for_client(crate::ClientDelete {
                uid: &self.task.uid,
                expected: Some(cadet_core::revision(&self.task)),
                expected_key: Some(self.task.key.clone()),
                strict_revision: true,
                parent_aware: true,
                command: None,
                actor: None,
            })
        }

        fn delete_local_err(&self) -> AppError {
            match self
                .app
                .delete_tasks(std::slice::from_ref(&self.task), None)
            {
                Err(err) => err,
                Ok(_) => panic!("expected local delete to fail"),
            }
        }

        fn task_exists_on_disk(&self) -> bool {
            MarkdownBackend::new(self.work_dir.clone())
                .get(self.task.uid.clone())
                .unwrap()
                .is_some()
        }
    }

    fn served_peer(id: &str, prefix: &str) -> ForeignProjectInfo {
        ForeignProjectInfo {
            id: id.into(),
            prefix: Some(prefix.into()),
            prefix_aliases: Vec::new(),
            is_local: true,
            is_served: true,
        }
    }

    fn unserved_peer(id: &str, prefix: &str) -> ForeignProjectInfo {
        ForeignProjectInfo {
            id: id.into(),
            prefix: Some(prefix.into()),
            prefix_aliases: Vec::new(),
            is_local: true,
            is_served: false,
        }
    }

    #[test]
    fn transient_peer_busy_classifies_busy_and_unavailable_variants() {
        assert!(is_transient_peer_busy(&AppError::Busy));
        assert!(is_transient_peer_busy(&BackendError::ProjectBusy.into()));
        assert!(is_transient_peer_busy(
            &BackendError::Unavailable("database file changed during inspection".into()).into()
        ));
    }

    #[test]
    fn transient_peer_busy_rejects_permanent_peer_errors() {
        let permanent = [
            BackendError::Io("cannot open database".into()).into(),
            BackendError::MalformedProjectConfig {
                path: "project.toml".into(),
                reason: "invalid toml".into(),
            }
            .into(),
            BackendError::MalformedHighWater {
                path: "base.db".into(),
                reason: "bad integer".into(),
            }
            .into(),
            BackendError::Malformed {
                path: "bad.md".into(),
                reason: "invalid frontmatter".into(),
            }
            .into(),
            BackendError::Refused("refused".into()).into(),
            AppError::Dependency("blocked".into()),
            AppError::Refused("refused".into()),
        ];
        for err in permanent {
            assert!(!is_transient_peer_busy(&err), "unexpected busy: {err:?}");
        }
    }

    #[test]
    fn server_delete_defers_peer_transient_unavailable_until_clear() {
        let fx = DeleteCheckFixture::new(served_peer("base", "BAS"), |_| {
            vec![
                Err(BackendError::Unavailable(
                    "database file /srv/secret/base.db changed during inspection, retry the command"
                        .into(),
                )
                .into()),
                Ok(empty_peer_snapshot()),
            ]
        });

        let err = fx.delete_client().unwrap_err();
        assert!(matches!(err, AppError::Busy), "expected Busy, got: {err:?}");
        assert!(fx.task_exists_on_disk());

        fx.delete_client().unwrap();
        assert!(!fx.task_exists_on_disk());
    }

    #[test]
    fn server_delete_unserved_peer_transient_unavailable_returns_busy() {
        let fx = DeleteCheckFixture::new(unserved_peer("hidden", "HID"), |_| {
            vec![Err(BackendError::Unavailable(
                "database file /srv/secret/hidden.db changed during inspection, retry the command"
                    .into(),
            )
            .into())]
        });

        let err = fx.delete_client().unwrap_err();
        assert!(matches!(err, AppError::Busy), "expected Busy, got: {err:?}");
        assert!(fx.task_exists_on_disk());
    }

    #[test]
    fn server_delete_peer_dependency_refuses_after_transient_busy() {
        let fx = DeleteCheckFixture::new(served_peer("base", "BAS"), |target_uid| {
            let dependent = make_task(
                &TaskUid::generate(),
                "BAS",
                1,
                "todo",
                vec![target_uid.as_str().to_string()],
            );
            vec![
                Err(BackendError::Unavailable(
                    "database file /srv/secret/base.db changed during inspection, retry the command"
                        .into(),
                )
                .into()),
                Ok(ForeignProjectSnapshot {
                    tasks: vec![dependent],
                    ..empty_peer_snapshot()
                }),
            ]
        });

        let first = fx.delete_client().unwrap_err();
        assert!(
            matches!(first, AppError::Busy),
            "expected Busy, got: {first:?}"
        );
        assert!(fx.task_exists_on_disk());

        let second = fx.delete_client().unwrap_err();
        assert!(
            matches!(
                second,
                AppError::Dependency(ref msg)
                    if msg == "cannot delete WRK-1: BAS-1 (in base) depends on it; remove the prerequisite first"
            ),
            "unexpected error: {second:?}"
        );
        assert!(fx.task_exists_on_disk());
    }

    #[test]
    fn server_delete_unreadable_served_peer_refuses_without_leaking_path() {
        let fx = DeleteCheckFixture::new(served_peer("base", "BAS"), |_| {
            vec![Err(BackendError::Io(
                "cannot open /srv/secret/base.db".into(),
            )
            .into())]
        });

        let err = fx.delete_client().unwrap_err();
        assert!(
            matches!(err, AppError::Dependency(ref msg) if msg == "cannot check references from project `base`"),
            "unexpected error: {err:?}"
        );
        assert!(fx.task_exists_on_disk());
    }

    #[test]
    fn server_delete_unreadable_unserved_peer_refuses_neutrally() {
        let fx = DeleteCheckFixture::new(unserved_peer("hidden", "HID"), |_| {
            vec![Err(BackendError::Io(
                "cannot open /srv/secret/hidden.db".into(),
            )
            .into())]
        });

        let err = fx.delete_client().unwrap_err();
        assert!(
            matches!(err, AppError::Dependency(ref msg) if msg == "cannot check references from another project"),
            "unexpected error: {err:?}"
        );
        assert!(fx.task_exists_on_disk());
    }

    #[test]
    fn server_delete_incomplete_served_peer_refuses_without_leaking_paths() {
        let fx = DeleteCheckFixture::new(served_peer("base", "BAS"), |_| {
            vec![Ok(ForeignProjectSnapshot {
                complete: false,
                incomplete_paths: vec!["/srv/secret/bad.md".into()],
                ..empty_peer_snapshot()
            })]
        });

        let err = fx.delete_client().unwrap_err();
        assert!(
            matches!(err, AppError::Dependency(ref msg) if msg == "cannot check references from project `base`"),
            "unexpected error: {err:?}"
        );
        assert!(fx.task_exists_on_disk());
    }

    #[test]
    fn local_delete_peer_unavailable_preserves_local_diagnostic() {
        let fx = DeleteCheckFixture::new(served_peer("base", "BAS"), |_| {
            vec![Err(BackendError::Unavailable(
                "database file /local/base.db changed during inspection, retry the command".into(),
            )
            .into())]
        });

        let err = fx.delete_local_err();
        assert!(
            matches!(
                err,
                AppError::Dependency(ref msg)
                    if msg == "cannot check references from project `base`: backend unavailable: database file /local/base.db changed during inspection, retry the command"
            ),
            "unexpected error: {err:?}"
        );
        assert!(fx.task_exists_on_disk());
    }
}
