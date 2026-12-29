use crate::git::Undo;
use crate::{App, AppError, ForeignProjectInfo};
use cadet_backend_markdown::{Frontmatter, parse_frontmatter};
use cadet_core::*;
use cadet_store_sqlite::TaskSummary;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskHierarchy {
    pub parent: Option<ParentLink>,
    pub sub_tasks: Vec<SubTaskItem>,
    pub counts: Option<SubTaskCounts>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListHierarchy {
    pub incomplete_only: BTreeSet<String>,
    pub counts: BTreeMap<String, SubTaskCounts>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeResult {
    pub roots: Vec<TreeNode>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedParent {
    pub uid: TaskUid,
    pub key: TaskKey,
    pub project: Option<String>,
    pub title: String,
    pub state: String,
}

#[derive(Debug, Clone)]
pub struct ParentChangeOutcome {
    pub task: Task,
    pub parent_terminal: Option<(String, String)>,
}

#[derive(Debug)]
pub struct MultiProjectInput {
    pub id: String,
    pub cfg: ProjectConfig,
    pub tasks: Vec<Task>,
    pub incomplete: bool,
    pub meta: ScanSubTaskMeta,
}

fn tree_contains_sub_tasks_or_hidden(
    roots: &[TreeNode],
    hidden_sub_task_uids: &HashSet<String>,
) -> bool {
    let mut stack: Vec<&TreeNode> = roots.iter().collect();
    while let Some(node) = stack.pop() {
        if node.counts.total > 0
            || !node.children.is_empty()
            || hidden_sub_task_uids.contains(&node.uid)
        {
            return true;
        }
        stack.extend(node.children.iter());
    }
    false
}

pub fn multi_project_counts(
    projects: &[MultiProjectInput],
    displayed_uids: &HashSet<&str>,
    extra_incomplete: bool,
) -> (BTreeMap<String, SubTaskCounts>, Vec<String>) {
    let any_parents = projects.iter().any(|p| {
        p.tasks.iter().any(|t| t.parent.is_some())
            || !p.meta.hidden_sub_task_uids.is_empty()
            || !p.meta.sub_task_projects.is_empty()
    });
    if !any_parents {
        return (BTreeMap::new(), Vec::new());
    }
    let (graph, has_unshared, hidden_uids) = build_multi_project_graph(projects, extra_incomplete);
    let counts: BTreeMap<String, SubTaskCounts> = graph
        .all_counts()
        .into_iter()
        .filter(|(_, c)| c.total > 0)
        .map(|(uid, c)| (uid.to_string(), c))
        .collect();
    let any_displayed_has_sub_tasks = counts.keys().any(|u| displayed_uids.contains(u.as_str()))
        || hidden_uids
            .iter()
            .any(|u| displayed_uids.contains(u.as_str()));
    let warnings = if has_unshared && any_displayed_has_sub_tasks {
        vec![
            "sub-task counts may be incomplete: another project on this server is not shared"
                .into(),
        ]
    } else {
        Vec::new()
    };
    (counts, warnings)
}

pub fn multi_project_tree(
    projects: &[MultiProjectInput],
    extra_incomplete: bool,
    all: bool,
) -> TreeResult {
    let (graph, has_unshared, hidden_uids) = build_multi_project_graph(projects, extra_incomplete);
    let roots = graph.forest(false, all);
    let any_sub_tasks = tree_contains_sub_tasks_or_hidden(&roots, &hidden_uids);
    let warnings = if has_unshared && any_sub_tasks {
        vec![
            "sub-task counts may be incomplete: another project on this server is not shared"
                .into(),
        ]
    } else {
        Vec::new()
    };
    TreeResult { roots, warnings }
}

fn build_multi_project_graph(
    projects: &[MultiProjectInput],
    extra_incomplete: bool,
) -> (HierarchyGraph<'_>, bool, HashSet<String>) {
    let mut hidden_sub_task_uids: HashSet<String> = HashSet::new();
    let mut global_incomplete = extra_incomplete;
    let mut has_unshared = false;
    for proj in projects {
        if proj.incomplete {
            global_incomplete = true;
        }
        if proj.meta.sub_tasks_incomplete {
            has_unshared = true;
        }
        for u in &proj.meta.hidden_sub_task_uids {
            hidden_sub_task_uids.insert(u.as_str().to_string());
        }
    }
    let inputs = projects.iter().flat_map(|proj| {
        proj.tasks.iter().map(|task| {
            let state_rank = proj
                .cfg
                .workflow
                .states
                .iter()
                .position(|s| s == &task.state)
                .unwrap_or(proj.cfg.workflow.states.len());
            HierarchyTaskInput {
                project: Some(proj.id.as_str()),
                task,
                is_terminal: proj.cfg.workflow.terminal.contains(&task.state),
                state_rank,
                priority_rank: proj.cfg.priorities.rank(&task.priority),
                is_unserved: false,
            }
        })
    });
    (
        HierarchyGraph::build(
            inputs,
            hidden_sub_task_uids.clone(),
            global_incomplete || has_unshared,
            "missing",
        ),
        has_unshared,
        hidden_sub_task_uids,
    )
}

type LocalParentScan = (Vec<Task>, Vec<(String, TaskUid)>, bool, String);

struct CloseSubTasksOptions {
    force: bool,
    on_server: bool,
    show_force_hint: bool,
    pre_scanned_local: Option<LocalParentScan>,
}

struct PeerProjectData {
    id: String,
    states: Vec<String>,
    terminal: Vec<String>,
    priorities: Priorities,
    tasks: Vec<Task>,
    unidentified_parents: Vec<(String, TaskUid)>,
    is_unserved: bool,
}

struct LoadedHierarchy {
    cfg: ProjectConfig,
    local_tasks: Vec<Task>,
    local_unidentified_parents: Vec<(String, TaskUid)>,
    peers: Vec<PeerProjectData>,
    hidden_sub_task_uids: HashSet<String>,
    global_incomplete: bool,
    warnings: Vec<String>,
    missing_reason: &'static str,
}

impl LoadedHierarchy {
    fn graph(&self) -> HierarchyGraph<'_> {
        let mut inputs = Vec::new();
        let state_rank = |states: &[String], state: &str| {
            states
                .iter()
                .position(|s| s == state)
                .unwrap_or(states.len())
        };
        for task in &self.local_tasks {
            inputs.push(HierarchyTaskInput {
                project: None,
                task,
                is_terminal: self.cfg.workflow.terminal.contains(&task.state),
                state_rank: state_rank(&self.cfg.workflow.states, &task.state),
                priority_rank: self.cfg.priorities.rank(&task.priority),
                is_unserved: false,
            });
        }
        for peer in &self.peers {
            for task in &peer.tasks {
                inputs.push(HierarchyTaskInput {
                    project: Some(peer.id.as_str()),
                    task,
                    is_terminal: peer.terminal.contains(&task.state),
                    state_rank: state_rank(&peer.states, &task.state),
                    priority_rank: peer.priorities.rank(&task.priority),
                    is_unserved: peer.is_unserved,
                });
            }
        }
        HierarchyGraph::build(
            inputs,
            self.hidden_sub_task_uids.clone(),
            self.global_incomplete,
            self.missing_reason,
        )
    }
}

fn format_task_label(app: &App, project: Option<&str>, key: &str) -> String {
    let key = TaskKey::parse(key)
        .map(|key| {
            app.display_key_in(project.unwrap_or(app.project()), &key)
                .to_string()
        })
        .unwrap_or_else(|| key.to_string());
    match project {
        Some(p) => format!("{p}/{key}"),
        None => key,
    }
}

fn close_force_command(app: &App, parent_key: &TaskKey, to_state: &str) -> String {
    let parent_key = match app.foreign_reader() {
        Some(reader) => reader.key_for_command(app.project(), parent_key),
        None => parent_key.to_string(),
    };
    if to_state == "done" {
        format!("cadet done {parent_key} --force")
    } else if to_state
        .chars()
        .any(|c| c.is_whitespace() || c == '"' || c == '\'')
    {
        format!("cadet mv {parent_key} {to_state:?} --force")
    } else {
        format!("cadet mv {parent_key} {to_state} --force")
    }
}

fn format_open_sub_tasks_error(
    parent_key: &TaskKey,
    force_cmd: Option<&str>,
    served_open: &[String],
    has_unserved_open: bool,
) -> String {
    let mut parts: Vec<String> = served_open.iter().take(10).cloned().collect();
    if served_open.len() > 10 {
        parts.push(format!("and {} more", served_open.len() - 10));
    }
    if has_unserved_open {
        parts.push("open sub-task(s) in another project not shared by this server".to_string());
    }
    let hint = force_cmd
        .map(|cmd| format!(" — run `{cmd}` to close anyway"))
        .unwrap_or_default();
    if served_open.is_empty() && has_unserved_open {
        format!("cannot close {parent_key}: {}{hint}", parts.join(", "))
    } else if has_unserved_open {
        format!(
            "cannot close {parent_key}: open sub-task(s): {}{hint}",
            parts.join(", ")
        )
    } else {
        format!(
            "cannot close {parent_key}: {} open sub-task(s): {}{hint}",
            served_open.len(),
            parts.join(", ")
        )
    }
}

impl App {
    pub(crate) fn acquire_parent_links_lock(&self) -> Result<Option<std::fs::File>, AppError> {
        if self.backend.is_remote() {
            return Ok(None);
        }
        match &self.foreign_reader {
            Some(reader) => reader.lock_parent_links(),
            None => Ok(None),
        }
    }

    pub fn last_scan_sub_task_meta(&self) -> ScanSubTaskMeta {
        self.backend.last_scan_sub_task_meta()
    }

    pub fn cached_parent_support(&self) -> Result<Option<bool>, AppError> {
        if !self.backend.is_remote() {
            return Ok(Some(true));
        }
        Ok(self
            .index
            .cached_hierarchy(&self.project)?
            .map(|cached| cached.supported))
    }

    fn display_meta(&self, cached_only: bool) -> Result<ScanSubTaskMeta, AppError> {
        if cached_only {
            return Ok(self
                .index
                .cached_hierarchy(&self.project)?
                .map(|cached| cached.meta)
                .unwrap_or_default());
        }
        Ok(self.backend.last_scan_sub_task_meta())
    }

    pub fn parent_target(&self, key: &TaskKey) -> Result<TaskUid, AppError> {
        self.dependency_target(key)
    }

    pub fn parent_target_in_project(
        &self,
        project_id: &str,
        key: &TaskKey,
    ) -> Result<TaskUid, AppError> {
        self.dependency_target_in_project(project_id, key)
    }

    fn parent_change_task(&self, key: &TaskKey) -> Result<Task, AppError> {
        self.require_capability(Capability::ChangeParent)?;
        if !self.backend.supports_parent()? {
            return Err(BackendError::Refused(UNSUPPORTED_PARENT_MESSAGE.into()).into());
        }
        let canonical = self.canonicalize_key(key)?;
        let task = self.get_to_change(&canonical)?;
        if task.key != canonical {
            return Err(AppError::Refused(format!(
                "{} is being renumbered; retry after reconciliation",
                self.display_key(key)
            )));
        }
        Ok(task)
    }

    pub fn change_parent_if(
        &self,
        key: &TaskKey,
        uid: &TaskUid,
        expected_parent: Option<&TaskUid>,
        target: Option<&TaskUid>,
    ) -> Result<(Task, Revision), AppError> {
        let task = self.parent_change_task(key)?;
        if task.uid != *uid || task.parent.as_ref() != expected_parent {
            return Err(AppError::Refused(format!(
                "The parent of {} has changed. Reload the task and try again.",
                self.display_key(key)
            )));
        }
        let before = revision(&task);
        let written = match target {
            Some(parent) => self.set_parent_of(task, parent)?.task,
            None => self.remove_parent_of(task)?,
        };
        Ok((written, before))
    }

    pub fn set_parent(
        &self,
        key: &TaskKey,
        parent_uid: &TaskUid,
    ) -> Result<ParentChangeOutcome, AppError> {
        self.set_parent_of(self.parent_change_task(key)?, parent_uid)
    }

    fn set_parent_of(
        &self,
        mut task: Task,
        parent_uid: &TaskUid,
    ) -> Result<ParentChangeOutcome, AppError> {
        if self.backend.has_unrecognized_parent(task.uid.clone())? {
            let shown = self.display_key(&task.key);
            return Err(AppError::Refused(format!(
                "{shown} already has a non-task `parent` line in frontmatter; rename or remove it with `cadet edit {shown}` first"
            )));
        }
        let cfg = self.backend.load_project()?;
        let _parent_lock = self.acquire_parent_links_lock()?;
        let parent_terminal =
            self.validate_parent_assignment(&task.uid, &task.key, parent_uid, &cfg, false)?;
        if task.parent.as_ref() == Some(parent_uid) {
            return Ok(ParentChangeOutcome {
                task,
                parent_terminal,
            });
        }
        let expected = revision(&task);
        let prev_parent = task.parent.clone();
        task.parent = Some(parent_uid.clone());
        task.updated = jiff::Timestamp::now();
        let message = format!("set parent of {}", task.key);
        let write = self.begin_write(&message, self.location(&task.uid));
        self.index
            .upsert_parent_link(&self.project, &task.uid, Some(parent_uid))?;
        if let Err(err) = self.backend.put(
            task.clone(),
            Some(expected),
            PutOptions {
                set: ["parent".to_string()].into(),
                ..Default::default()
            },
        ) {
            let _ = self
                .index
                .upsert_parent_link(&self.project, &task.uid, prev_parent.as_ref());
            return Err(err.into());
        }
        self.clear_cached_dependency_snapshot();
        drop(_parent_lock);
        write.record(&message, self.location(&task.uid), None);
        self.refresh_cache_or_warn();
        let task = self.authoritative_written_task(task);
        Ok(ParentChangeOutcome {
            task,
            parent_terminal,
        })
    }

    pub fn remove_parent(&self, key: &TaskKey) -> Result<Task, AppError> {
        self.remove_parent_of(self.parent_change_task(key)?)
    }

    fn remove_parent_of(&self, mut task: Task) -> Result<Task, AppError> {
        if task.parent.is_none() {
            if self.backend.has_unrecognized_parent(task.uid.clone())? {
                let shown = self.display_key(&task.key);
                return Err(AppError::Refused(format!(
                    "{shown} has a non-task `parent` line that Cadet does not manage — edit it with `cadet edit {shown}`"
                )));
            }
            return Ok(task);
        }
        let expected = revision(&task);
        task.parent = None;
        task.updated = jiff::Timestamp::now();
        let message = format!("remove parent of {}", task.key);
        let write = self.begin_write(&message, self.location(&task.uid));
        self.backend.put(
            task.clone(),
            Some(expected),
            PutOptions {
                set: ["parent".to_string()].into(),
                ..Default::default()
            },
        )?;
        write.record(&message, self.location(&task.uid), None);
        self.refresh_cache_or_warn();
        Ok(self.authoritative_written_task(task))
    }

    pub(crate) fn validate_parent_assignment(
        &self,
        child_uid: &TaskUid,
        child_key: &TaskKey,
        parent_uid: &TaskUid,
        cfg: &ProjectConfig,
        on_server: bool,
    ) -> Result<Option<(String, String)>, AppError> {
        let child_key = self.display_key(child_key);
        if child_uid == parent_uid {
            return Err(AppError::Refused(format!(
                "{child_key} cannot be its own parent"
            )));
        }
        let snapshot = self.dependency_snapshot()?;
        if !snapshot.complete {
            let suffix = if on_server {
                String::new()
            } else {
                snapshot.incomplete_suffix()
            };
            return Err(AppError::Refused(format!(
                "cannot change parent from an incomplete project snapshot{suffix}"
            )));
        }
        let mut local_by_uid: HashMap<String, &Task> = HashMap::new();
        for t in &snapshot.tasks {
            local_by_uid.insert(t.uid.as_str().to_string(), t);
        }

        struct PeerLookupState {
            loaded_peers: BTreeMap<String, crate::ForeignProjectSnapshot>,
            others: Option<Vec<ForeignProjectInfo>>,
            served_map: HashMap<String, bool>,
            hinted_uids: Option<BTreeMap<String, Vec<String>>>,
            scanned_served: bool,
            scanned_unserved: bool,
        }
        let mut peer_state = PeerLookupState {
            loaded_peers: BTreeMap::new(),
            others: None,
            served_map: HashMap::new(),
            hinted_uids: None,
            scanned_served: false,
            scanned_unserved: false,
        };

        let read_peer = |reader: &dyn crate::ForeignProjectReader,
                         proj_id: &str,
                         is_served: bool|
         -> Result<crate::ForeignProjectSnapshot, AppError> {
            let snap = reader.read_project_fresh(proj_id).map_err(|e| {
                if on_server && !is_served {
                    AppError::Refused(
                        "cannot verify parent link: another project on this server cannot be read"
                            .into(),
                    )
                } else if on_server {
                    AppError::Refused(format!(
                        "cannot verify parent link: project `{proj_id}` cannot be read"
                    ))
                } else {
                    AppError::Refused(format!(
                        "cannot verify parent link: project `{proj_id}` cannot be read: {e}"
                    ))
                }
            })?;
            if !snap.complete {
                if on_server && !is_served {
                    return Err(AppError::Refused(
                        "cannot verify parent link: another project on this server has incomplete files".into(),
                    ));
                }
                if on_server {
                    return Err(AppError::Refused(format!(
                        "cannot verify parent link: project `{proj_id}` has incomplete files"
                    )));
                }
                return Err(AppError::Refused(format!(
                    "cannot verify parent link: project `{proj_id}` has incomplete files{}",
                    snap.incomplete_suffix()
                )));
            }
            Ok(snap)
        };

        let find_task = |target: &TaskUid,
                         include_unserved: bool,
                         state: &mut PeerLookupState|
         -> Result<Option<(Option<String>, Task, bool)>, AppError> {
            if let Some(t) = local_by_uid.get(target.as_str()) {
                let is_term = cfg.workflow.terminal.contains(&t.state);
                return Ok(Some((None, (*t).clone(), is_term)));
            }
            let Some(reader) = &self.foreign_reader else {
                return Ok(None);
            };
            if state.others.is_none() {
                let is_source = reader.source_name().is_some();
                let list: Vec<ForeignProjectInfo> = reader
                    .other_project_ids()?
                    .into_iter()
                    .filter(|p| (is_source || p.is_local) && p.id != self.project)
                    .collect();
                state.served_map = list.iter().map(|p| (p.id.clone(), p.is_served)).collect();
                state.others = Some(list);
                state.hinted_uids = Some(self.index.other_project_uids(&self.project)?);
            }
            let others = state.others.as_deref().unwrap_or(&[]);
            let hinted_uids = state.hinted_uids.as_ref().unwrap();
            let source_prefix = reader.source_name().map(|s| format!("{s}/"));
            if let Some(hints) = hinted_uids.get(target.as_str()) {
                for hint in hints {
                    if let Some(sp) = &source_prefix
                        && !hint.starts_with(sp)
                    {
                        continue;
                    }
                    let Some(&is_served) = state.served_map.get(hint.as_str()) else {
                        continue;
                    };
                    if !include_unserved && !is_served {
                        continue;
                    }
                    if !state.loaded_peers.contains_key(hint) {
                        let snap = read_peer(reader.as_ref(), hint, is_served)?;
                        state.loaded_peers.insert(hint.clone(), snap);
                    }
                    if let Some(snap) = state.loaded_peers.get(hint)
                        && let Some(t) = snap.tasks.iter().find(|t| t.uid == *target)
                    {
                        let is_term = snap.terminal.contains(&t.state);
                        return Ok(Some((Some(hint.clone()), t.clone(), is_term)));
                    }
                }
            }
            for (proj_id, snap) in state.loaded_peers.iter() {
                let is_served = state
                    .served_map
                    .get(proj_id.as_str())
                    .copied()
                    .unwrap_or(true);
                if !include_unserved && !is_served {
                    continue;
                }
                if let Some(t) = snap.tasks.iter().find(|t| t.uid == *target) {
                    let is_term = snap.terminal.contains(&t.state);
                    return Ok(Some((Some(proj_id.clone()), t.clone(), is_term)));
                }
            }
            if !state.scanned_served {
                for info in others.iter().filter(|i| i.is_served) {
                    if state.loaded_peers.contains_key(&info.id) {
                        continue;
                    }
                    let snap = read_peer(reader.as_ref(), &info.id, true)?;
                    state.loaded_peers.insert(info.id.clone(), snap);
                    if let Some(snap) = state.loaded_peers.get(&info.id)
                        && let Some(t) = snap.tasks.iter().find(|t| t.uid == *target)
                    {
                        let is_term = snap.terminal.contains(&t.state);
                        return Ok(Some((Some(info.id.clone()), t.clone(), is_term)));
                    }
                }
                state.scanned_served = true;
            }
            if include_unserved && !state.scanned_unserved {
                for info in others.iter().filter(|i| !i.is_served) {
                    if state.loaded_peers.contains_key(&info.id) {
                        continue;
                    }
                    let snap = read_peer(reader.as_ref(), &info.id, false)?;
                    state.loaded_peers.insert(info.id.clone(), snap);
                    if let Some(snap) = state.loaded_peers.get(&info.id)
                        && let Some(t) = snap.tasks.iter().find(|t| t.uid == *target)
                    {
                        let is_term = snap.terminal.contains(&t.state);
                        return Ok(Some((Some(info.id.clone()), t.clone(), is_term)));
                    }
                }
                state.scanned_unserved = true;
            }
            Ok(None)
        };

        let Some((parent_proj, parent_task, parent_is_terminal)) =
            find_task(parent_uid, !on_server, &mut peer_state)?
        else {
            return Err(AppError::Refused(format!(
                "parent task {} does not exist",
                parent_uid.as_str()
            )));
        };

        let parent_label =
            format_task_label(self, parent_proj.as_deref(), &parent_task.key.to_string());

        let mut seen = HashSet::new();
        seen.insert(child_uid.clone());
        seen.insert(parent_task.uid.clone());
        let mut cur_parent = parent_task.parent.clone();
        while let Some(anc_uid) = cur_parent {
            if anc_uid == *child_uid {
                return Err(AppError::Refused(format!(
                    "setting parent of {child_key} to {parent_label} would create a parent cycle"
                )));
            }
            if !seen.insert(anc_uid.clone()) {
                break;
            }
            match find_task(&anc_uid, true, &mut peer_state)? {
                Some((_, anc_task, _)) => cur_parent = anc_task.parent,
                None => break,
            }
        }

        Ok(parent_is_terminal.then_some((parent_label, parent_task.state)))
    }

    pub fn list_hierarchy(&self, tasks: &[TaskSummary]) -> Result<ListHierarchy, AppError> {
        self.list_hierarchy_inner(tasks, false)
    }

    pub fn cached_list_hierarchy(&self, tasks: &[TaskSummary]) -> Result<ListHierarchy, AppError> {
        self.list_hierarchy_inner(tasks, true)
    }

    fn list_hierarchy_inner(
        &self,
        tasks: &[TaskSummary],
        cached_only: bool,
    ) -> Result<ListHierarchy, AppError> {
        let meta = self.display_meta(cached_only)?;
        let has_local_parent = tasks.iter().any(|t| t.parent.is_some());
        let any_cached = self.index.any_cached_parents()?;
        if !any_cached
            && !has_local_parent
            && meta.sub_task_projects.is_empty()
            && !meta.sub_tasks_incomplete
            && meta.hidden_sub_task_uids.is_empty()
        {
            return Ok(ListHierarchy::default());
        }
        let loaded = self.load_display_hierarchy(cached_only, false, None)?;
        let graph = loaded.graph();
        let all = graph.all_counts();
        let counts: BTreeMap<String, SubTaskCounts> = tasks
            .iter()
            .filter_map(|t| {
                let c = all.get(t.uid.as_str()).copied()?;
                (c.total > 0).then(|| (t.uid.clone(), c))
            })
            .collect();
        let incomplete_only: BTreeSet<_> = tasks
            .iter()
            .filter(|t| {
                loaded.hidden_sub_task_uids.contains(&t.uid) && !counts.contains_key(&t.uid)
            })
            .map(|t| t.uid.clone())
            .collect();
        let any_listed_has_sub_tasks = !counts.is_empty() || !incomplete_only.is_empty();
        let warnings = if any_listed_has_sub_tasks {
            loaded.warnings
        } else {
            Vec::new()
        };
        Ok(ListHierarchy {
            counts,
            warnings,
            incomplete_only,
        })
    }

    pub fn task_hierarchy(&self, task: &Task) -> Result<TaskHierarchy, AppError> {
        self.task_hierarchy_inner(task, false)
    }

    pub fn cached_task_hierarchy(&self, task: &Task) -> Result<TaskHierarchy, AppError> {
        self.task_hierarchy_inner(task, true)
    }

    fn task_hierarchy_inner(
        &self,
        task: &Task,
        cached_only: bool,
    ) -> Result<TaskHierarchy, AppError> {
        let meta = self.display_meta(cached_only)?;
        let any_cached = self.index.any_cached_parents()?;
        if !any_cached
            && task.parent.is_none()
            && meta.sub_task_projects.is_empty()
            && !meta.sub_tasks_incomplete
            && meta.hidden_sub_task_uids.is_empty()
        {
            return Ok(TaskHierarchy::default());
        }
        let loaded = self.load_display_hierarchy(cached_only, false, task.parent.as_ref())?;
        let graph = loaded.graph();
        let parent = task
            .parent
            .as_ref()
            .map(|p| graph.resolve_parent_link(task.uid.as_str(), p));
        let sub_tasks = graph.direct_children(task.uid.as_str());
        let raw_counts = graph.counts(task.uid.as_str());
        let counts = (raw_counts.total > 0).then_some(raw_counts);
        let warnings =
            if counts.is_some() || loaded.hidden_sub_task_uids.contains(task.uid.as_str()) {
                loaded.warnings
            } else {
                Vec::new()
            };
        Ok(TaskHierarchy {
            parent,
            sub_tasks,
            counts,
            warnings,
        })
    }

    pub fn build_tree(
        &self,
        root_key: Option<&TaskKey>,
        all: bool,
        all_projects: bool,
    ) -> Result<TreeResult, AppError> {
        self.build_tree_inner(root_key, all, all_projects, false)
    }

    pub fn build_cached_tree(
        &self,
        root_key: Option<&TaskKey>,
        all: bool,
        all_projects: bool,
    ) -> Result<TreeResult, AppError> {
        self.build_tree_inner(root_key, all, all_projects, true)
    }

    fn build_tree_inner(
        &self,
        root_key: Option<&TaskKey>,
        all: bool,
        all_projects: bool,
        cached_only: bool,
    ) -> Result<TreeResult, AppError> {
        let root_task = match root_key {
            Some(key) if cached_only => Some(self.get_cached_by_key(key)?),
            Some(key) => Some(self.get_by_key(key)?),
            None => None,
        };
        let loaded = self.load_display_hierarchy(
            cached_only,
            all_projects,
            root_task.as_ref().and_then(|t| t.parent.as_ref()),
        )?;
        let graph = loaded.graph();
        let roots = match root_task {
            Some(task) => graph
                .tree_from_root(task.uid.as_str(), all)
                .into_iter()
                .collect(),
            None => graph.forest(!all_projects, all),
        };
        let any_tree_sub_tasks =
            tree_contains_sub_tasks_or_hidden(&roots, &loaded.hidden_sub_task_uids);
        let warnings = if any_tree_sub_tasks {
            loaded.warnings
        } else {
            Vec::new()
        };
        Ok(TreeResult { roots, warnings })
    }

    fn load_display_hierarchy(
        &self,
        cached_only: bool,
        include_all_projects: bool,
        extra_parent_uid: Option<&TaskUid>,
    ) -> Result<LoadedHierarchy, AppError> {
        let cfg = if cached_only {
            self.load_cached_project()?
        } else {
            self.backend.load_project()?
        };
        let local_tasks = self.index.list_cached_tasks(&self.project)?;
        let meta = self.display_meta(cached_only)?;
        let mut hidden_sub_task_uids: HashSet<String> = meta
            .hidden_sub_task_uids
            .iter()
            .map(|u| u.as_str().to_string())
            .collect();
        let mut global_incomplete = !cached_only && self.scan_incomplete();
        let mut unknown_cache = false;
        if cached_only {
            match self.index.cached_hierarchy(&self.project)? {
                Some(cached) => global_incomplete = cached.incomplete,
                None if self.backend.is_remote() => unknown_cache = true,
                None => {}
            }
        }
        let mut has_unshared_incomplete = meta.sub_tasks_incomplete;
        let mut has_unshown_source_incomplete = false;
        let mut unreadable_projects: Vec<String> = Vec::new();
        let mut peers: Vec<PeerProjectData> = Vec::new();
        let mut loaded_ids: BTreeSet<String> = BTreeSet::new();
        loaded_ids.insert(self.project.clone());

        let mut wanted_parent_uids: BTreeSet<String> = local_tasks
            .iter()
            .filter_map(|t| t.parent.as_ref().map(|p| p.as_str().to_string()))
            .collect();
        if let Some(p) = extra_parent_uid {
            wanted_parent_uids.insert(p.as_str().to_string());
        }
        let local_uid_set: HashSet<&str> = local_tasks.iter().map(|t| t.uid.as_str()).collect();
        wanted_parent_uids.retain(|u| !local_uid_set.contains(u.as_str()));

        let mut missing_reason = "missing";

        if let Some(reader) = &self.foreign_reader {
            if let Some(src) = reader.source_name() {
                missing_reason = if cached_only {
                    "not_loaded_yet"
                } else {
                    "not_found_in_source"
                };
                if !cached_only && reader.has_unshown_projects() {
                    has_unshown_source_incomplete = true;
                }
                let other_uids = self.index.other_project_uids(&self.project)?;
                let mut queue: VecDeque<String> = VecDeque::new();
                let mut queued: BTreeSet<String> = BTreeSet::new();
                queued.insert(self.project.clone());

                let mut enqueue = |full_id: String| {
                    if !reader.is_allowed_in_source(&full_id) {
                        has_unshown_source_incomplete = true;
                        return;
                    }
                    if queued.insert(full_id.clone()) {
                        queue.push_back(full_id);
                    }
                };

                for remote_id in &meta.sub_task_projects {
                    enqueue(format!("{src}/{remote_id}"));
                }
                if cached_only || include_all_projects {
                    let list = if cached_only {
                        reader.cached_source_projects()?
                    } else {
                        reader.other_project_ids()?
                    };
                    for info in list {
                        if info.id != self.project {
                            enqueue(info.id);
                        }
                    }
                } else {
                    let src_prefix = format!("{src}/");
                    let cached_parent_peers: Vec<String> = self
                        .index
                        .projects_with_cached_parents()?
                        .into_iter()
                        .filter(|p| p.starts_with(&src_prefix) && p != &self.project)
                        .collect();
                    if !cached_parent_peers.is_empty() || !wanted_parent_uids.is_empty() {
                        let live_source_ids: Option<HashSet<String>> = reader
                            .other_project_ids()
                            .ok()
                            .map(|list| list.into_iter().map(|i| i.id).collect());
                        let is_live = |id: &str| {
                            live_source_ids
                                .as_ref()
                                .is_none_or(|live| live.contains(id))
                        };
                        for proj_id in cached_parent_peers {
                            if is_live(&proj_id) {
                                enqueue(proj_id);
                            }
                        }
                        for uid in &wanted_parent_uids {
                            if let Some(hints) = other_uids.get(uid) {
                                for hint in hints {
                                    if hint.starts_with(&src_prefix) && is_live(hint) {
                                        enqueue(hint.clone());
                                    }
                                }
                            }
                        }
                        if !wanted_parent_uids.is_empty() {
                            let any_unhinted = wanted_parent_uids.iter().any(|u| {
                                other_uids.get(u).is_none_or(|hs| {
                                    !hs.iter().any(|h| h.starts_with(&src_prefix) && is_live(h))
                                })
                            });
                            if any_unhinted && let Some(live) = live_source_ids {
                                for id in live {
                                    if id != self.project {
                                        enqueue(id);
                                    }
                                }
                            }
                        }
                    }
                }

                while let Some(full_id) = queue.pop_front() {
                    if !loaded_ids.insert(full_id.clone()) {
                        continue;
                    }
                    if cached_only {
                        if !self.index.has_synced_project(&full_id)? {
                            global_incomplete = true;
                            continue;
                        }
                        if let Some(toml_src) = self.index.cached_project_config(&full_id)?
                            && let Ok(pcfg) = ProjectConfig::parse(&toml_src)
                        {
                            let tasks = self.index.list_cached_tasks(&full_id)?;
                            match self.index.cached_hierarchy(&full_id)? {
                                Some(cached) => {
                                    global_incomplete |= cached.incomplete;
                                    has_unshared_incomplete |= cached.meta.sub_tasks_incomplete;
                                    hidden_sub_task_uids.extend(
                                        cached
                                            .meta
                                            .hidden_sub_task_uids
                                            .iter()
                                            .map(|uid| uid.as_str().to_string()),
                                    );
                                }
                                None => unknown_cache = true,
                            }
                            peers.push(PeerProjectData {
                                id: full_id,
                                states: pcfg.workflow.states,
                                terminal: pcfg.workflow.terminal,
                                priorities: pcfg.priorities,
                                tasks,
                                unidentified_parents: Vec::new(),
                                is_unserved: false,
                            });
                        } else {
                            unreadable_projects.push(full_id);
                            global_incomplete = true;
                        }
                    } else {
                        match reader.read_project_fresh(&full_id) {
                            Ok(snap) => {
                                if !snap.complete {
                                    unreadable_projects.push(full_id.clone());
                                    global_incomplete = true;
                                }
                                if snap.sub_tasks_incomplete {
                                    has_unshared_incomplete = true;
                                }
                                for u in &snap.hidden_sub_task_uids {
                                    hidden_sub_task_uids.insert(u.as_str().to_string());
                                }
                                for next_proj in &snap.sub_task_projects {
                                    let next_full = format!("{src}/{next_proj}");
                                    if !reader.is_allowed_in_source(&next_full) {
                                        has_unshown_source_incomplete = true;
                                    } else if queued.insert(next_full.clone()) {
                                        queue.push_back(next_full);
                                    }
                                }
                                peers.push(PeerProjectData {
                                    id: full_id,
                                    states: snap.states,
                                    terminal: snap.terminal,
                                    priorities: snap.priorities,
                                    tasks: snap.tasks,
                                    unidentified_parents: snap.unidentified_parents,
                                    is_unserved: false,
                                });
                            }
                            Err(_) => {
                                unreadable_projects.push(full_id);
                                global_incomplete = true;
                            }
                        }
                    }
                }
            } else {
                // Local projects: use index.db without reconciling other projects for counts.
                let parent_projects: BTreeSet<String> = self
                    .index
                    .projects_with_cached_parents()?
                    .into_iter()
                    .collect();
                let other_uids = if wanted_parent_uids.is_empty() {
                    BTreeMap::new()
                } else {
                    self.index.other_project_uids(&self.project)?
                };
                let mut needed_projects: BTreeSet<String> = parent_projects;
                for uid in &wanted_parent_uids {
                    if let Some(hints) = other_uids.get(uid) {
                        for h in hints {
                            needed_projects.insert(h.clone());
                        }
                    }
                }
                let any_unhinted_local = !cached_only
                    && wanted_parent_uids
                        .iter()
                        .any(|u| other_uids.get(u).is_none_or(Vec::is_empty));
                let indexed = self.index.indexed_projects()?;
                let others = if cached_only {
                    reader.cached_local_projects()?
                } else {
                    reader.other_projects()?
                };
                for info in others {
                    if !info.is_local || info.id == self.project {
                        continue;
                    }
                    if !info.is_served {
                        if needed_projects.contains(&info.id)
                            || info.prefix.is_none()
                            || !indexed.contains(&info.id)
                        {
                            has_unshared_incomplete = true;
                        }
                        continue;
                    }
                    if info.prefix.is_none() {
                        unreadable_projects.push(info.id.clone());
                        global_incomplete = true;
                        continue;
                    }
                    let should_load = include_all_projects
                        || any_unhinted_local
                        || needed_projects.contains(&info.id);
                    if !should_load {
                        continue;
                    }
                    if !loaded_ids.insert(info.id.clone()) {
                        continue;
                    }
                    if let Some(toml_src) = self.index.cached_project_config(&info.id)?
                        && let Ok(pcfg) = ProjectConfig::parse(&toml_src)
                    {
                        let tasks = self.index.list_cached_tasks(&info.id)?;
                        if cached_only
                            && self
                                .index
                                .cached_hierarchy(&info.id)?
                                .is_some_and(|cached| cached.incomplete)
                        {
                            unreadable_projects.push(info.id.clone());
                            global_incomplete = true;
                        }
                        peers.push(PeerProjectData {
                            id: info.id,
                            states: pcfg.workflow.states,
                            terminal: pcfg.workflow.terminal,
                            priorities: pcfg.priorities,
                            tasks,
                            unidentified_parents: Vec::new(),
                            is_unserved: false,
                        });
                    } else if !cached_only {
                        match reader.read_project_fresh(&info.id) {
                            Ok(snap) => {
                                if !snap.complete {
                                    unreadable_projects.push(info.id.clone());
                                    global_incomplete = true;
                                }
                                peers.push(PeerProjectData {
                                    id: info.id,
                                    states: snap.states,
                                    terminal: snap.terminal,
                                    priorities: snap.priorities,
                                    tasks: snap.tasks,
                                    unidentified_parents: snap.unidentified_parents,
                                    is_unserved: false,
                                });
                            }
                            Err(_) => {
                                unreadable_projects.push(info.id);
                                global_incomplete = true;
                            }
                        }
                    }
                }
            }
        }

        let mut warnings = Vec::new();
        if unknown_cache {
            global_incomplete = true;
            warnings.push(
                "sub-task counts may be incomplete: sync the project to check for sub-tasks".into(),
            );
        }
        if global_incomplete && unreadable_projects.is_empty() && !unknown_cache {
            warnings.push("sub-task counts may be incomplete: incomplete project snapshot".into());
        }
        if !hidden_sub_task_uids.is_empty() && !has_unshared_incomplete {
            warnings.push(
                "sub-task counts may be incomplete: another project on this server is not shared"
                    .into(),
            );
        }
        if global_incomplete && missing_reason == "missing" {
            missing_reason = "unreadable";
        }
        unreadable_projects.sort();
        unreadable_projects.dedup();
        if !unreadable_projects.is_empty() {
            warnings.push(format!(
                "sub-task counts may be incomplete: project(s) {} could not be read",
                unreadable_projects.join(", ")
            ));
        }
        if has_unshared_incomplete {
            warnings.push(
                "sub-task counts may be incomplete: another project on this server is not shared"
                    .into(),
            );
        } else if has_unshown_source_incomplete {
            warnings.push(
                "sub-task counts may be incomplete: some projects on this source are not shown"
                    .into(),
            );
        }

        Ok(LoadedHierarchy {
            cfg,
            local_tasks,
            local_unidentified_parents: Vec::new(),
            peers,
            hidden_sub_task_uids,
            global_incomplete: global_incomplete
                || has_unshared_incomplete
                || has_unshown_source_incomplete,
            warnings,
            missing_reason,
        })
    }

    pub fn server_scan_sub_task_info(
        &self,
        tasks: &[Task],
        served: &BTreeSet<String>,
    ) -> Result<(BTreeSet<TaskUid>, bool, Vec<String>), AppError> {
        let unserved = self
            .foreign_reader
            .as_ref()
            .map(|r| r.unserved_local_project_ids(served))
            .unwrap_or_default();
        let mut valid_local: HashSet<&str> = HashSet::new();
        valid_local.insert(self.project.as_str());
        for s in served {
            valid_local.insert(s.as_str());
        }
        for u in &unserved {
            valid_local.insert(u.as_str());
        }
        let indexed = self.index.indexed_projects()?;
        let has_unindexed_unserved = unserved.iter().any(|u_id| !indexed.contains(u_id));
        let links: Vec<(String, TaskUid, TaskUid)> = self
            .index
            .all_cached_parent_links()?
            .into_iter()
            .filter(|(proj, _, _)| valid_local.contains(proj.as_str()))
            .collect();
        if links.is_empty() {
            return Ok((BTreeSet::new(), has_unindexed_unserved, Vec::new()));
        }
        let mut sub_tasks_incomplete = has_unindexed_unserved;
        let linked_projects: HashSet<&str> = links.iter().map(|(p, _, _)| p.as_str()).collect();
        if let Some(reader) = &self.foreign_reader {
            for u_id in &unserved {
                if linked_projects.contains(u_id.as_str())
                    && !reader.is_project_config_readable(u_id)
                {
                    sub_tasks_incomplete = true;
                }
            }
        }

        let own_uids: HashSet<&TaskUid> = tasks.iter().map(|t| &t.uid).collect();
        let mut parent_of: HashMap<&TaskUid, &TaskUid> = HashMap::new();
        let mut children_of: HashMap<&TaskUid, Vec<(&str, &TaskUid)>> = HashMap::new();
        for t in tasks {
            if let Some(p) = &t.parent {
                parent_of.insert(&t.uid, p);
                children_of
                    .entry(p)
                    .or_default()
                    .push((self.project.as_str(), &t.uid));
            }
        }
        for (proj, u, p) in &links {
            if proj == &self.project {
                continue;
            }
            parent_of.insert(u, p);
            children_of.entry(p).or_default().push((proj.as_str(), u));
        }

        let mut hidden_sub_task_uids: BTreeSet<TaskUid> = BTreeSet::new();
        let mut sub_task_projects: BTreeSet<String> = BTreeSet::new();
        let mut upward_queue: VecDeque<&TaskUid> = VecDeque::new();

        let mut down_visited: HashSet<&TaskUid> = own_uids.clone();
        let mut down_queue: VecDeque<&TaskUid> = own_uids.iter().copied().collect();
        while let Some(cur) = down_queue.pop_front() {
            if let Some(children) = children_of.get(cur) {
                for &(proj, child_uid) in children {
                    if proj != self.project.as_str() {
                        if served.contains(proj) {
                            sub_task_projects.insert(proj.to_string());
                        } else {
                            upward_queue.push_back(cur);
                        }
                    }
                    if down_visited.insert(child_uid) {
                        down_queue.push_back(child_uid);
                    }
                }
            }
        }

        let mut up_visited: HashSet<&TaskUid> = HashSet::new();
        while let Some(cur) = upward_queue.pop_front() {
            if !up_visited.insert(cur) {
                continue;
            }
            if own_uids.contains(cur) {
                hidden_sub_task_uids.insert(cur.clone());
                sub_tasks_incomplete = true;
            }
            if let Some(&next) = parent_of.get(cur) {
                upward_queue.push_back(next);
            }
        }

        Ok((
            hidden_sub_task_uids,
            sub_tasks_incomplete,
            sub_task_projects.into_iter().collect(),
        ))
    }

    pub(crate) fn check_close_sub_tasks(
        &self,
        tasks: &[Task],
        to_state: &str,
        force: bool,
        cfg: &ProjectConfig,
        on_server: bool,
    ) -> Result<(), AppError> {
        self.check_close_sub_tasks_with_options(
            tasks,
            to_state,
            cfg,
            CloseSubTasksOptions {
                force,
                on_server,
                show_force_hint: true,
                pre_scanned_local: None,
            },
        )
    }

    fn check_close_sub_tasks_with_options(
        &self,
        tasks: &[Task],
        to_state: &str,
        cfg: &ProjectConfig,
        opts: CloseSubTasksOptions,
    ) -> Result<(), AppError> {
        let CloseSubTasksOptions {
            force,
            on_server,
            show_force_hint,
            pre_scanned_local,
        } = opts;
        let force_hint = |key: &TaskKey| {
            if show_force_hint {
                format!(
                    " — run `{}` to close anyway",
                    close_force_command(self, key, to_state)
                )
            } else {
                String::new()
            }
        };
        if force || !cfg.workflow.terminal.iter().any(|s| s == to_state) {
            return Ok(());
        }
        let closing: Vec<&Task> = tasks
            .iter()
            .filter(|t| t.state != to_state && !cfg.workflow.terminal.contains(&t.state))
            .collect();
        if closing.is_empty() {
            return Ok(());
        }

        let meta = self.backend.last_scan_sub_task_meta();
        let cached_links = self.index.all_cached_parent_links()?;
        let mut peer_projects_to_read: BTreeSet<String> = cached_links
            .iter()
            .filter(|(p, _, _)| p != &self.project)
            .map(|(p, _, _)| p.clone())
            .collect();
        let mut local_others_cache: Option<Vec<ForeignProjectInfo>> = None;
        if !self.backend.is_remote()
            && let Some(reader) = &self.foreign_reader
            && reader.source_name().is_none()
        {
            let indexed = self.index.indexed_projects()?;
            let others = reader.other_projects()?;
            for info in &others {
                if info.is_local && info.id != self.project && !indexed.contains(&info.id) {
                    peer_projects_to_read.insert(info.id.clone());
                }
            }
            local_others_cache = Some(others);
        }
        let has_any_parents = !cached_links.is_empty()
            || !peer_projects_to_read.is_empty()
            || !meta.sub_task_projects.is_empty()
            || !meta.hidden_sub_task_uids.is_empty();

        // Let a remote server do the authoritative check when local hints show no sub-tasks.
        if !has_any_parents && self.backend.is_remote() {
            return Ok(());
        }

        let (local_tasks, local_unidentified_parents, local_complete, local_incomplete_suffix) =
            match pre_scanned_local {
                Some(scan) => scan,
                None => self.fresh_local_parent_scan()?,
            };
        if !has_any_parents
            && local_unidentified_parents.is_empty()
            && !local_tasks.iter().any(|t| t.parent.is_some())
        {
            return Ok(());
        }

        let closing_uids: HashSet<&str> = closing.iter().map(|t| t.uid.as_str()).collect();

        let mut cached_children_of: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
        for t in &local_tasks {
            if let Some(p) = &t.parent {
                cached_children_of
                    .entry(p.as_str())
                    .or_default()
                    .push((self.project.as_str(), t.uid.as_str()));
            }
        }
        for (proj, uid, p) in &cached_links {
            if proj != &self.project {
                cached_children_of
                    .entry(p.as_str())
                    .or_default()
                    .push((proj.as_str(), uid.as_str()));
            }
        }
        let mut projects_with_closing_descendants: HashSet<String> = HashSet::new();
        let mut desc_visited: HashSet<&str> = closing_uids.clone();
        let mut desc_queue: VecDeque<&str> = closing_uids.iter().copied().collect();
        while let Some(cur) = desc_queue.pop_front() {
            if let Some(children) = cached_children_of.get(cur) {
                for &(proj, child_uid) in children {
                    if proj != self.project.as_str() {
                        projects_with_closing_descendants.insert(proj.to_string());
                    }
                    if desc_visited.insert(child_uid) {
                        desc_queue.push_back(child_uid);
                    }
                }
            }
        }

        let mut peers: Vec<PeerProjectData> = Vec::new();
        if let Some(reader) = &self.foreign_reader {
            if let Some(src) = reader.source_name() {
                for p in &meta.sub_task_projects {
                    let full = format!("{src}/{p}");
                    if reader.is_allowed_in_source(&full) {
                        peer_projects_to_read.insert(full);
                    }
                }
                let mut queue: VecDeque<String> = peer_projects_to_read.into_iter().collect();
                let mut seen: BTreeSet<String> = BTreeSet::new();
                seen.insert(self.project.clone());
                while let Some(full_id) = queue.pop_front() {
                    if !seen.insert(full_id.clone()) || !reader.is_allowed_in_source(&full_id) {
                        continue;
                    }
                    if let Ok(snap) = reader.read_project_fresh(&full_id) {
                        for next in &snap.sub_task_projects {
                            let nf = format!("{src}/{next}");
                            if !seen.contains(&nf) {
                                queue.push_back(nf);
                            }
                        }
                        peers.push(PeerProjectData {
                            id: full_id,
                            states: snap.states,
                            terminal: snap.terminal,
                            priorities: snap.priorities,
                            tasks: snap.tasks,
                            unidentified_parents: snap.unidentified_parents,
                            is_unserved: false,
                        });
                    }
                }
            } else if !peer_projects_to_read.is_empty() {
                let others = match local_others_cache {
                    Some(list) => list,
                    None => reader.other_projects()?,
                };
                let served_map: HashMap<&str, bool> = others
                    .iter()
                    .map(|p| (p.id.as_str(), p.is_served))
                    .collect();
                for proj_id in peer_projects_to_read {
                    let is_served = served_map.get(proj_id.as_str()).copied().unwrap_or(true);
                    let is_local = others.iter().any(|o| o.id == proj_id && o.is_local);
                    if !is_local {
                        continue;
                    }
                    let has_known_link = projects_with_closing_descendants.contains(&proj_id);
                    match reader.read_project_fresh(&proj_id) {
                        Ok(snap) => {
                            if !snap.complete {
                                if has_known_link {
                                    let key = self.display_key(&closing[0].key);
                                    let hint = force_hint(&closing[0].key);
                                    if on_server && !is_served {
                                        return Err(AppError::Refused(format!(
                                            "cannot close {key}: cannot check sub-tasks in another project not shared by this server{hint}"
                                        )));
                                    }
                                    let suffix = if on_server {
                                        String::new()
                                    } else {
                                        snap.incomplete_suffix()
                                    };
                                    return Err(AppError::Refused(format!(
                                        "cannot close {key}: project `{proj_id}` has incomplete files{suffix}{hint}"
                                    )));
                                } else if on_server && !is_served {
                                    self.warn(format!(
                                        "unserved project `{proj_id}` has incomplete files{}; skipped during close check",
                                        snap.incomplete_suffix()
                                    ));
                                }
                            }
                            peers.push(PeerProjectData {
                                id: proj_id,
                                states: snap.states,
                                terminal: snap.terminal,
                                priorities: snap.priorities,
                                tasks: snap.tasks,
                                unidentified_parents: snap.unidentified_parents,
                                is_unserved: on_server && !is_served,
                            });
                        }
                        Err(err) => {
                            if has_known_link {
                                if on_server
                                    && !self.backend.is_remote()
                                    && crate::dependency::is_transient_peer_busy(&err)
                                {
                                    return Err(AppError::Busy);
                                }
                                let key = self.display_key(&closing[0].key);
                                let hint = force_hint(&closing[0].key);
                                if on_server && !is_served {
                                    return Err(AppError::Refused(format!(
                                        "cannot close {key}: cannot check sub-tasks in another project not shared by this server{hint}"
                                    )));
                                }
                                if on_server {
                                    return Err(AppError::Refused(format!(
                                        "cannot close {key}: project `{proj_id}` cannot be read{hint}"
                                    )));
                                }
                                return Err(AppError::Refused(format!(
                                    "cannot close {key}: project `{proj_id}` cannot be read ({err}){hint}"
                                )));
                            } else if on_server && !is_served {
                                self.warn(format!(
                                    "unserved project `{proj_id}` could not be read during close check: {err}"
                                ));
                            }
                        }
                    }
                }
            }
        }

        let loaded = LoadedHierarchy {
            cfg: cfg.clone(),
            local_tasks,
            local_unidentified_parents,
            peers,
            hidden_sub_task_uids: HashSet::new(),
            global_incomplete: !local_complete,
            warnings: Vec::new(),
            missing_reason: "missing",
        };
        let graph = loaded.graph();

        for task in &closing {
            let (open_items, mut has_unserved_open) = graph.open_descendants(task.uid.as_str());
            let mut served_open: Vec<String> = open_items
                .into_iter()
                .filter(|item| !closing_uids.contains(item.uid.as_str()))
                .map(|item| {
                    format!(
                        "{} ({})",
                        format_task_label(self, item.project.as_deref(), &item.key),
                        item.state
                    )
                })
                .collect();

            let mut subtree_uids: HashSet<String> = graph.all_descendant_uids(task.uid.as_str());
            subtree_uids.insert(task.uid.as_str().to_string());
            for (path, parent_uid) in &loaded.local_unidentified_parents {
                if subtree_uids.contains(parent_uid.as_str()) {
                    if on_server {
                        served_open.push("unadopted task".to_string());
                    } else {
                        served_open.push(format!("{path} (unadopted)"));
                    }
                }
            }
            for peer in &loaded.peers {
                for (path, parent_uid) in &peer.unidentified_parents {
                    if subtree_uids.contains(parent_uid.as_str()) {
                        if peer.is_unserved {
                            has_unserved_open = true;
                        } else if on_server {
                            served_open.push(format!("{}: unadopted task", peer.id));
                        } else {
                            served_open.push(format!("{}/{path} (unadopted)", peer.id));
                        }
                    }
                }
            }

            if !served_open.is_empty() || has_unserved_open {
                let force_cmd =
                    show_force_hint.then(|| close_force_command(self, &task.key, to_state));
                return Err(AppError::Refused(format_open_sub_tasks_error(
                    &self.display_key(&task.key),
                    force_cmd.as_deref(),
                    &served_open,
                    has_unserved_open,
                )));
            }
            if !local_complete && graph.counts(task.uid.as_str()).total > 0 {
                let key = self.display_key(&task.key);
                let hint = force_hint(&task.key);
                let suffix = if on_server {
                    String::new()
                } else {
                    local_incomplete_suffix.clone()
                };
                return Err(AppError::Refused(format!(
                    "cannot close {key}: incomplete project snapshot{suffix}{hint}"
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn check_deletion_sub_tasks(
        &self,
        tasks: &[Task],
        on_server: bool,
        preloaded_peers: Option<&[(ForeignProjectInfo, crate::ForeignProjectSnapshot)]>,
    ) -> Result<(), AppError> {
        self.check_deletion_sub_tasks_inner(tasks, on_server, preloaded_peers, None)
    }

    fn check_deletion_sub_tasks_inner(
        &self,
        tasks: &[Task],
        on_server: bool,
        preloaded_peers: Option<&[(ForeignProjectInfo, crate::ForeignProjectSnapshot)]>,
        pre_scanned: Option<(&Snapshot, &BTreeMap<String, Task>)>,
    ) -> Result<(), AppError> {
        if tasks.is_empty() {
            return Ok(());
        }
        let deleting_uids: HashSet<&str> = tasks.iter().map(|t| t.uid.as_str()).collect();
        let (local_tasks, local_unidentified_parents, local_complete, local_incomplete_suffix) =
            match pre_scanned {
                Some((snap, tasks_map)) => {
                    self.local_parent_scan_from(snap.clone(), tasks_map.clone())?
                }
                None => self.fresh_local_parent_scan()?,
            };
        if !local_complete {
            let suffix = if on_server {
                String::new()
            } else {
                local_incomplete_suffix
            };
            return Err(AppError::Refused(format!(
                "cannot delete {}: incomplete project snapshot{suffix} — cannot verify sub-tasks",
                self.display_key(&tasks[0].key)
            )));
        }

        let mut children_by_parent: HashMap<String, (Vec<String>, usize)> = HashMap::new();
        for t in &local_tasks {
            if !deleting_uids.contains(t.uid.as_str())
                && let Some(p) = &t.parent
                && deleting_uids.contains(p.as_str())
            {
                children_by_parent
                    .entry(p.as_str().to_string())
                    .or_default()
                    .0
                    .push(self.display_key(&t.key).to_string());
            }
        }
        for (path, p) in &local_unidentified_parents {
            if deleting_uids.contains(p.as_str()) {
                let label = if on_server {
                    "unadopted task".to_string()
                } else {
                    format!("{path} (unadopted)")
                };
                children_by_parent
                    .entry(p.as_str().to_string())
                    .or_default()
                    .0
                    .push(label);
            }
        }

        let record_peer_children =
            |proj_id: &str,
             unserved: bool,
             snap: &crate::ForeignProjectSnapshot,
             children_by_parent: &mut HashMap<String, (Vec<String>, usize)>| {
                for t in &snap.tasks {
                    if let Some(p) = &t.parent
                        && deleting_uids.contains(p.as_str())
                    {
                        let entry = children_by_parent
                            .entry(p.as_str().to_string())
                            .or_default();
                        if unserved {
                            entry.1 += 1;
                        } else {
                            entry.0.push(format!(
                                "{proj_id}/{}",
                                self.display_key_in(proj_id, &t.key)
                            ));
                        }
                    }
                }
                for (path, p) in &snap.unidentified_parents {
                    if deleting_uids.contains(p.as_str()) {
                        let entry = children_by_parent
                            .entry(p.as_str().to_string())
                            .or_default();
                        if unserved {
                            entry.1 += 1;
                        } else if on_server {
                            entry.0.push(format!("{proj_id}: unadopted task"));
                        } else {
                            entry.0.push(format!("{proj_id}/{path} (unadopted)"));
                        }
                    }
                }
            };

        if let Some(preloaded) = preloaded_peers {
            for (info, snap) in preloaded {
                let unserved = on_server && !info.is_served;
                record_peer_children(&info.id, unserved, snap, &mut children_by_parent);
            }
        } else if !self.backend.is_remote()
            && let Some(reader) = &self.foreign_reader
            && reader.source_name().is_none()
        {
            for info in reader.other_projects()? {
                if !info.is_local || info.id == self.project {
                    continue;
                }
                let unserved = on_server && !info.is_served;
                let snap = match reader.read_project_fresh(&info.id) {
                    Ok(snap) => snap,
                    Err(err) => {
                        if on_server && crate::dependency::is_transient_peer_busy(&err) {
                            return Err(AppError::Busy);
                        }
                        let key = self.display_key(&tasks[0].key);
                        if unserved {
                            return Err(AppError::Refused(format!(
                                "cannot delete {key}: cannot verify sub-tasks in another project not shared by this server"
                            )));
                        }
                        if on_server {
                            return Err(AppError::Refused(format!(
                                "cannot delete {key}: project `{}` cannot be read — cannot verify sub-tasks",
                                info.id
                            )));
                        }
                        return Err(AppError::Refused(format!(
                            "cannot delete {key}: project `{}` cannot be read ({err}) — cannot verify sub-tasks",
                            info.id
                        )));
                    }
                };
                if !snap.complete {
                    let key = self.display_key(&tasks[0].key);
                    if unserved {
                        return Err(AppError::Refused(format!(
                            "cannot delete {key}: cannot verify sub-tasks in another project not shared by this server"
                        )));
                    }
                    let suffix = if on_server {
                        String::new()
                    } else {
                        snap.incomplete_suffix()
                    };
                    return Err(AppError::Refused(format!(
                        "cannot delete {key}: project `{}` has incomplete files{suffix} — cannot verify sub-tasks",
                        info.id
                    )));
                }
                record_peer_children(&info.id, unserved, &snap, &mut children_by_parent);
            }
        }

        for task in tasks {
            if let Some((served_children, unserved_count)) =
                children_by_parent.get(task.uid.as_str())
                && (!served_children.is_empty() || *unserved_count > 0)
            {
                if served_children.is_empty() {
                    return Err(AppError::Refused(format!(
                        "cannot delete {}: it has sub-task(s) in another project not shared by this server",
                        self.display_key(&task.key)
                    )));
                }
                let mut sorted = served_children.clone();
                sorted.sort();
                return Err(AppError::Refused(format!(
                    "cannot delete {}: it has sub-task(s): {} — remove or re-parent them first",
                    self.display_key(&task.key),
                    sorted.join(", ")
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn completed_parents_after_close(
        &self,
        completed: &[Task],
        cfg: &ProjectConfig,
    ) -> Vec<CompletedParent> {
        let with_parent: Vec<&Task> = completed.iter().filter(|t| t.parent.is_some()).collect();
        if with_parent.is_empty() {
            return Vec::new();
        }
        let Ok(loaded) = self.load_display_hierarchy(false, false, None) else {
            return Vec::new();
        };
        if loaded.global_incomplete {
            return Vec::new();
        }
        let graph = loaded.graph();
        let all_counts = graph.all_counts();
        let local_by_uid: HashMap<&str, &Task> = loaded
            .local_tasks
            .iter()
            .map(|t| (t.uid.as_str(), t))
            .collect();
        let mut peer_by_uid: HashMap<&str, (&PeerProjectData, &Task)> = HashMap::new();
        for peer in &loaded.peers {
            if !peer.is_unserved {
                for task in &peer.tasks {
                    peer_by_uid.insert(task.uid.as_str(), (peer, task));
                }
            }
        }

        let mut seen_parents: BTreeSet<String> = BTreeSet::new();
        let mut out = Vec::new();
        for task in with_parent {
            for anc_uid in graph.ancestors_of(task.uid.as_str()) {
                if !seen_parents.insert(anc_uid.to_string()) {
                    continue;
                }
                let Some(counts) = all_counts.get(anc_uid) else {
                    continue;
                };
                if counts.total > 0 && counts.done == counts.total && !counts.incomplete {
                    if let Some(&local_p) = local_by_uid.get(anc_uid) {
                        if !cfg.workflow.terminal.contains(&local_p.state) {
                            out.push(CompletedParent {
                                uid: local_p.uid.clone(),
                                key: local_p.key.clone(),
                                project: None,
                                title: local_p.title.clone(),
                                state: local_p.state.clone(),
                            });
                        }
                    } else if let Some(&(peer, peer_p)) = peer_by_uid.get(anc_uid)
                        && !peer.terminal.contains(&peer_p.state)
                    {
                        out.push(CompletedParent {
                            uid: peer_p.uid.clone(),
                            key: peer_p.key.clone(),
                            project: Some(peer.id.clone()),
                            title: peer_p.title.clone(),
                            state: peer_p.state.clone(),
                        });
                    }
                }
            }
        }
        out
    }

    pub(crate) fn undo_touches_hierarchy(&self, undo: &Undo) -> Result<bool, AppError> {
        self.undo_touches_hierarchy_files(undo.files())
    }

    pub(crate) fn undo_touches_hierarchy_files<'a>(
        &self,
        files: impl Iterator<Item = (Option<&'a [u8]>, Option<&'a [u8]>)>,
    ) -> Result<bool, AppError> {
        let cfg = self.backend.load_project()?;
        let (now_by_uid, next_by_uid) = collect_undo_frontmatter(files);
        if now_by_uid.keys().any(|uid| !next_by_uid.contains_key(uid)) {
            return Ok(true);
        }
        for (uid, next_fm) in &next_by_uid {
            let now_fm = now_by_uid.get(uid);
            let now_parent = now_fm.and_then(Frontmatter::parent_uid);
            if next_fm.parent_uid() != now_parent {
                return Ok(true);
            }
            if let Some(now_s) = now_fm.and_then(|fm| fm.get("state"))
                && let Some(next_s) = next_fm.get("state")
                && now_s != next_s
                && !cfg.workflow.terminal.iter().any(|s| s == now_s)
                && cfg.workflow.terminal.iter().any(|s| s == next_s)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn pre_write_undo_parent_links<'a>(
        &self,
        files: impl Iterator<Item = (Option<&'a [u8]>, Option<&'a [u8]>)>,
    ) -> Result<UndoParentLinks, cadet_store_sqlite::IndexError> {
        let (now_by_uid, next_by_uid) = collect_undo_frontmatter(files);
        let mut links = UndoParentLinks::default();
        for uid in now_by_uid.keys() {
            if !next_by_uid.contains_key(uid) {
                links.post_clear.push(uid.clone());
            }
        }
        for (uid, next_fm) in &next_by_uid {
            let next_parent = next_fm.parent_uid();
            let prev_parent = now_by_uid.get(uid).and_then(Frontmatter::parent_uid);
            if let Some(p) = &next_parent {
                if let Err(err) = self.index.upsert_parent_link(&self.project, uid, Some(p)) {
                    self.rollback_undo_parent_links(links);
                    return Err(err);
                }
                links.pre_written.push((uid.clone(), prev_parent));
            } else if prev_parent.is_some() {
                links.post_clear.push(uid.clone());
            }
        }
        Ok(links)
    }

    pub(crate) fn rollback_undo_parent_links(&self, links: UndoParentLinks) {
        for (uid, prev) in links.pre_written {
            let _ = self
                .index
                .upsert_parent_link(&self.project, &uid, prev.as_ref());
        }
    }

    pub(crate) fn clear_undo_parent_links(&self, links: UndoParentLinks) {
        for uid in links.post_clear {
            if let Err(err) = self.index.upsert_parent_link(&self.project, &uid, None) {
                self.warn(format!("parent index could not be updated: {err}"));
            }
        }
    }
}

fn collect_undo_frontmatter<'a>(
    files: impl Iterator<Item = (Option<&'a [u8]>, Option<&'a [u8]>)>,
) -> (
    BTreeMap<TaskUid, Frontmatter>,
    BTreeMap<TaskUid, Frontmatter>,
) {
    let mut now_by_uid = BTreeMap::new();
    let mut next_by_uid = BTreeMap::new();
    for (next_bytes, now_bytes) in files {
        if let Some(now_fm) = now_bytes
            .and_then(|b| std::str::from_utf8(b).ok())
            .and_then(parse_frontmatter)
            && let Some(uid) = now_fm.get("uid").and_then(TaskUid::parse)
        {
            now_by_uid.insert(uid, now_fm);
        }
        if let Some(next_fm) = next_bytes
            .and_then(|b| std::str::from_utf8(b).ok())
            .and_then(parse_frontmatter)
            && let Some(uid) = next_fm.get("uid").and_then(TaskUid::parse)
        {
            next_by_uid.insert(uid, next_fm);
        }
    }
    (now_by_uid, next_by_uid)
}

#[derive(Default)]
pub(crate) struct UndoParentLinks {
    pre_written: Vec<(TaskUid, Option<TaskUid>)>,
    post_clear: Vec<TaskUid>,
}

impl App {
    pub(crate) fn check_undo_hierarchy(&self, undo: &Undo) -> Result<(), AppError> {
        self.check_undo_hierarchy_files(undo.files(), false, None, None)
    }

    pub(crate) fn check_undo_hierarchy_files<'a>(
        &self,
        files: impl Iterator<Item = (Option<&'a [u8]>, Option<&'a [u8]>)>,
        on_server: bool,
        preloaded_peers: Option<&[(ForeignProjectInfo, crate::ForeignProjectSnapshot)]>,
        pre_scanned: Option<(&Snapshot, &BTreeMap<String, Task>)>,
    ) -> Result<(), AppError> {
        let cfg = self.backend.load_project()?;
        let (now_by_uid, next_by_uid) = collect_undo_frontmatter(files);
        let mut restored: BTreeMap<TaskUid, Option<TaskUid>> = BTreeMap::new();
        let mut restored_states: BTreeMap<TaskUid, String> = BTreeMap::new();
        let mut restored_from_absent: Vec<Task> = Vec::new();
        let mut changed_to_some: Vec<(TaskUid, TaskUid, String)> = Vec::new();
        let mut deleted_tasks: Vec<Task> = Vec::new();
        let mut deleted_uids: HashSet<TaskUid> = HashSet::new();
        let mut closing_tasks: Vec<(Task, String)> = Vec::new();

        for (uid, now) in &now_by_uid {
            if !next_by_uid.contains_key(uid) {
                let key = now
                    .get("key")
                    .and_then(TaskKey::parse)
                    .unwrap_or_else(|| TaskKey::new(cfg.prefix.clone(), 0));
                deleted_uids.insert(uid.clone());
                deleted_tasks.push(Task {
                    uid: uid.clone(),
                    key,
                    title: now.get("title").unwrap_or_default().to_string(),
                    state: now
                        .get("state")
                        .unwrap_or(&cfg.workflow.initial)
                        .to_string(),
                    created: jiff::Timestamp::UNIX_EPOCH,
                    updated: jiff::Timestamp::UNIX_EPOCH,
                    due: None,
                    priority: Priority::default(),
                    tags: Vec::new(),
                    renumbered_from: None,
                    possible_duplicate_of: None,
                    depends_on: Vec::new(),
                    parent: now.parent_uid(),
                    fields: BTreeMap::new(),
                    body: String::new(),
                });
            }
        }

        for (uid, fm) in &next_by_uid {
            let now_fm = now_by_uid.get(uid);
            let next_parent = fm.parent_uid();
            let now_parent = now_fm.and_then(Frontmatter::parent_uid);
            if let Some(p) = &next_parent
                && next_parent != now_parent
            {
                let key_label = fm
                    .get("key")
                    .map(str::to_string)
                    .unwrap_or_else(|| uid.as_str().to_string());
                changed_to_some.push((uid.clone(), p.clone(), key_label));
            }
            if let Some(next_s) = fm.get("state") {
                restored_states.insert(uid.clone(), next_s.to_string());
                if let Some(now) = now_fm
                    && let Some(now_s) = now.get("state")
                    && now_s != next_s
                    && !cfg.workflow.terminal.iter().any(|s| s == now_s)
                    && cfg.workflow.terminal.iter().any(|s| s == next_s)
                {
                    let key = now
                        .get("key")
                        .and_then(TaskKey::parse)
                        .or_else(|| fm.get("key").and_then(TaskKey::parse))
                        .unwrap_or_else(|| TaskKey::new(cfg.prefix.clone(), 0));
                    closing_tasks.push((
                        Task {
                            uid: uid.clone(),
                            key,
                            title: now.get("title").unwrap_or_default().to_string(),
                            state: now_s.to_string(),
                            created: jiff::Timestamp::UNIX_EPOCH,
                            updated: jiff::Timestamp::UNIX_EPOCH,
                            due: None,
                            priority: Priority::default(),
                            tags: Vec::new(),
                            renumbered_from: None,
                            possible_duplicate_of: None,
                            depends_on: Vec::new(),
                            parent: now_parent,
                            fields: BTreeMap::new(),
                            body: String::new(),
                        },
                        next_s.to_string(),
                    ));
                }
            }
            if now_fm.is_none() {
                let key = fm
                    .get("key")
                    .and_then(TaskKey::parse)
                    .unwrap_or_else(|| TaskKey::new(cfg.prefix.clone(), 0));
                restored_from_absent.push(Task {
                    uid: uid.clone(),
                    key,
                    title: fm.get("title").unwrap_or_default().to_string(),
                    state: fm.get("state").unwrap_or(&cfg.workflow.initial).to_string(),
                    created: jiff::Timestamp::UNIX_EPOCH,
                    updated: jiff::Timestamp::UNIX_EPOCH,
                    due: None,
                    priority: Priority::default(),
                    tags: Vec::new(),
                    renumbered_from: None,
                    possible_duplicate_of: None,
                    depends_on: Vec::new(),
                    parent: next_parent.clone(),
                    fields: BTreeMap::new(),
                    body: String::new(),
                });
            }
            restored.insert(uid.clone(), next_parent);
        }

        if !deleted_tasks.is_empty() {
            if on_server {
                self.check_deletion_sub_tasks_inner(
                    &deleted_tasks,
                    true,
                    preloaded_peers,
                    pre_scanned,
                )?;
            } else {
                self.check_undo_deletions(&deleted_tasks)?;
            }
        }
        if !closing_tasks.is_empty() {
            let target_state = closing_tasks[0].1.clone();
            let batch: Vec<Task> = closing_tasks.into_iter().map(|(t, _)| t).collect();
            let pre_scanned_local = if on_server {
                let (mut local_tasks, local_unidentified, local_complete, local_suffix) =
                    match pre_scanned {
                        Some((snap, tasks_map)) => {
                            self.local_parent_scan_from(snap.clone(), tasks_map.clone())?
                        }
                        None => self.fresh_local_parent_scan()?,
                    };
                local_tasks.retain(|t| !deleted_uids.contains(&t.uid));
                let mut present_uids: HashSet<TaskUid> = HashSet::new();
                for t in &mut local_tasks {
                    present_uids.insert(t.uid.clone());
                    if let Some(next_parent) = restored.get(&t.uid) {
                        t.parent = next_parent.clone();
                    }
                    if let Some(next_state) = restored_states.get(&t.uid) {
                        t.state = next_state.clone();
                    }
                }
                for task in &restored_from_absent {
                    if !present_uids.contains(&task.uid) {
                        local_tasks.push(task.clone());
                    }
                }
                Some((
                    local_tasks,
                    local_unidentified,
                    local_complete,
                    local_suffix,
                ))
            } else {
                None
            };
            self.check_close_sub_tasks_with_options(
                &batch,
                &target_state,
                &cfg,
                CloseSubTasksOptions {
                    force: false,
                    on_server,
                    show_force_hint: !on_server,
                    pre_scanned_local,
                },
            )?;
        }
        if changed_to_some.is_empty() {
            return Ok(());
        }

        let (local_tasks, _, local_complete, local_suffix) = match pre_scanned {
            Some((snap, tasks_map)) => {
                self.local_parent_scan_from(snap.clone(), tasks_map.clone())?
            }
            None => self.fresh_local_parent_scan()?,
        };
        if !local_complete {
            let suffix = if on_server {
                String::new()
            } else {
                local_suffix
            };
            return Err(AppError::Refused(format!(
                "cannot undo: project snapshot is incomplete{suffix} — cannot verify parent links"
            )));
        }

        let mut local_uids: HashSet<TaskUid> = HashSet::new();
        let mut parent_map: HashMap<TaskUid, TaskUid> = HashMap::new();
        for t in &local_tasks {
            if deleted_uids.contains(&t.uid) {
                continue;
            }
            local_uids.insert(t.uid.clone());
            if let Some(p) = &t.parent {
                parent_map.insert(t.uid.clone(), p.clone());
            }
        }
        for (uid, parent) in &restored {
            local_uids.insert(uid.clone());
            match parent {
                Some(p) => {
                    parent_map.insert(uid.clone(), p.clone());
                }
                None => {
                    parent_map.remove(uid);
                }
            }
        }

        let mut peers_loaded = false;
        let load_peers = |parent_map: &mut HashMap<TaskUid, TaskUid>,
                          peers_loaded: &mut bool|
         -> Result<(), AppError> {
            if *peers_loaded {
                return Ok(());
            }
            *peers_loaded = true;
            if let Some(preloaded) = preloaded_peers {
                for (_, snap) in preloaded {
                    for t in &snap.tasks {
                        if let Some(p) = &t.parent {
                            parent_map.entry(t.uid.clone()).or_insert_with(|| p.clone());
                        }
                    }
                }
                return Ok(());
            }
            if let Some(reader) = &self.foreign_reader
                && reader.source_name().is_none()
            {
                for info in reader.other_projects()? {
                    if !info.is_local || info.id == self.project {
                        continue;
                    }
                    let snap = reader.read_project_fresh(&info.id).map_err(|e| {
                        if on_server
                            && !self.backend.is_remote()
                            && crate::dependency::is_transient_peer_busy(&e)
                        {
                            AppError::Busy
                        } else if on_server && !info.is_served {
                            AppError::Refused(
                                "cannot undo: another project on this server cannot be read — cannot verify parent links"
                                    .into(),
                            )
                        } else if on_server {
                            AppError::Refused(format!(
                                "cannot undo: project `{}` cannot be read — cannot verify parent links",
                                info.id
                            ))
                        } else {
                            AppError::Refused(format!(
                                "cannot undo: project `{}` cannot be read ({e}) — cannot verify parent links",
                                info.id
                            ))
                        }
                    })?;
                    if !snap.complete {
                        if on_server && !info.is_served {
                            return Err(AppError::Refused(
                                "cannot undo: another project on this server has incomplete files — cannot verify parent links"
                                    .into(),
                            ));
                        }
                        let suffix = if on_server {
                            String::new()
                        } else {
                            snap.incomplete_suffix()
                        };
                        return Err(AppError::Refused(format!(
                            "cannot undo: project `{}` has incomplete files{suffix} — cannot verify parent links",
                            info.id
                        )));
                    }
                    for t in snap.tasks {
                        if let Some(p) = t.parent {
                            parent_map.entry(t.uid).or_insert(p);
                        }
                    }
                }
            }
            Ok(())
        };

        for (uid, start, key_label) in &changed_to_some {
            if start == uid {
                return Err(AppError::Refused(format!(
                    "cannot undo: restoring the parent of {key_label} would create a parent cycle — nothing was changed"
                )));
            }
            let mut seen = HashSet::new();
            seen.insert(uid.clone());
            let mut cur = start.clone();
            while seen.insert(cur.clone()) {
                if !local_uids.contains(&cur) && !peers_loaded {
                    load_peers(&mut parent_map, &mut peers_loaded)?;
                }
                let Some(next) = parent_map.get(&cur) else {
                    break;
                };
                if next == uid {
                    return Err(AppError::Refused(format!(
                        "cannot undo: restoring the parent of {key_label} would create a parent cycle — nothing was changed"
                    )));
                }
                cur = next.clone();
            }
        }

        Ok(())
    }

    pub fn same_project_sub_task_keys(
        &self,
        root_keys: &[TaskKey],
    ) -> Result<Vec<TaskKey>, AppError> {
        let mut root_uids = Vec::new();
        for key in root_keys {
            if let Some(summary) = self.index.find_by_key(&self.project, key)?
                && let Some(uid) = TaskUid::parse(&summary.uid)
            {
                root_uids.push(uid);
            }
        }
        if root_uids.is_empty() {
            return Ok(Vec::new());
        }
        let loaded = if self.index.any_cached_parents()? {
            self.load_display_hierarchy(false, false, None)?
        } else {
            let cfg = self.backend.load_project()?;
            let (local_tasks, _, _, _) = self.fresh_local_parent_scan()?;
            LoadedHierarchy {
                cfg,
                local_tasks,
                local_unidentified_parents: Vec::new(),
                peers: Vec::new(),
                hidden_sub_task_uids: HashSet::new(),
                global_incomplete: false,
                warnings: Vec::new(),
                missing_reason: "missing",
            }
        };
        let graph = loaded.graph();
        let root_strs: Vec<&str> = root_uids.iter().map(TaskUid::as_str).collect();
        let desc_uids = graph.same_project_descendants(&root_strs);
        let key_by_uid: HashMap<&TaskUid, &TaskKey> = loaded
            .local_tasks
            .iter()
            .map(|t| (&t.uid, &t.key))
            .collect();
        Ok(desc_uids
            .iter()
            .filter_map(|u| key_by_uid.get(u).copied().cloned())
            .collect())
    }

    pub(crate) fn order_tasks_children_before_parents(&self, tasks: Vec<Task>) -> Vec<Task> {
        if tasks.len() <= 1 || tasks.iter().all(|t| t.parent.is_none()) {
            return tasks;
        }
        let idx_by_uid: HashMap<&str, usize> = tasks
            .iter()
            .enumerate()
            .map(|(i, t)| (t.uid.as_str(), i))
            .collect();
        let n = tasks.len();
        let mut in_degree = vec![0usize; n];
        let mut parents_of: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (i, t) in tasks.iter().enumerate() {
            if let Some(p) = &t.parent
                && let Some(&pidx) = idx_by_uid.get(p.as_str())
                && pidx != i
            {
                parents_of[i].push(pidx);
                in_degree[pidx] += 1;
            }
        }
        let mut ready: BTreeSet<usize> = (0..n).filter(|&i| in_degree[i] == 0).collect();
        let mut order = Vec::with_capacity(n);
        while let Some(idx) = ready.pop_first() {
            order.push(idx);
            for &pidx in &parents_of[idx] {
                in_degree[pidx] -= 1;
                if in_degree[pidx] == 0 {
                    ready.insert(pidx);
                }
            }
        }
        if order.len() < n {
            let placed: HashSet<usize> = order.iter().copied().collect();
            for i in 0..n {
                if !placed.contains(&i) {
                    order.push(i);
                }
            }
        }
        let mut slots: Vec<Option<Task>> = tasks.into_iter().map(Some).collect();
        order.into_iter().filter_map(|i| slots[i].take()).collect()
    }

    fn check_undo_deletions(&self, tasks: &[Task]) -> Result<(), AppError> {
        let deleting_uids: HashSet<&str> = tasks.iter().map(|t| t.uid.as_str()).collect();
        let (local_tasks, local_unidentified_parents, local_complete, local_incomplete_suffix) =
            self.fresh_local_parent_scan()?;
        let cached_links = self.index.all_cached_parent_links()?;
        let mut children_by_parent: HashMap<String, Vec<String>> = HashMap::new();
        let mut seen_local_uids: HashSet<&str> = HashSet::new();
        for t in &local_tasks {
            seen_local_uids.insert(t.uid.as_str());
            if !deleting_uids.contains(t.uid.as_str())
                && let Some(p) = &t.parent
                && deleting_uids.contains(p.as_str())
            {
                children_by_parent
                    .entry(p.as_str().to_string())
                    .or_default()
                    .push(t.key.to_string());
            }
        }
        for (path, p) in &local_unidentified_parents {
            if deleting_uids.contains(p.as_str()) {
                children_by_parent
                    .entry(p.as_str().to_string())
                    .or_default()
                    .push(format!("{path} (unadopted)"));
            }
        }
        if !local_complete {
            let missing_known_local_child = cached_links.iter().any(|(proj, uid, parent)| {
                proj == &self.project
                    && deleting_uids.contains(parent.as_str())
                    && !deleting_uids.contains(uid.as_str())
                    && !seen_local_uids.contains(uid.as_str())
            });
            if missing_known_local_child {
                return Err(AppError::Refused(format!(
                    "cannot undo: project snapshot is incomplete{local_incomplete_suffix} — cannot verify sub-tasks of {}",
                    tasks[0].key
                )));
            }
        }

        if !self.backend.is_remote()
            && let Some(reader) = &self.foreign_reader
            && reader.source_name().is_none()
        {
            let indexed = self.index.indexed_projects()?;
            let others = reader.other_projects()?;
            let mut peer_projects: BTreeSet<String> = cached_links
                .iter()
                .filter(|(proj, _, _)| proj != &self.project)
                .map(|(proj, _, _)| proj.clone())
                .collect();
            for info in &others {
                if info.is_local && info.id != self.project && !indexed.contains(&info.id) {
                    peer_projects.insert(info.id.clone());
                }
            }
            for proj_id in peer_projects {
                if !others.iter().any(|o| o.id == proj_id && o.is_local) {
                    continue;
                }
                let has_known_link = cached_links
                    .iter()
                    .any(|(p, _, parent)| p == &proj_id && deleting_uids.contains(parent.as_str()));
                let snap = match reader.read_project_fresh(&proj_id) {
                    Ok(snap) => snap,
                    Err(err) => {
                        if has_known_link {
                            return Err(AppError::Refused(format!(
                                "cannot undo: project `{proj_id}` cannot be read ({err}) — cannot verify sub-tasks of {}",
                                tasks[0].key
                            )));
                        }
                        continue;
                    }
                };
                for t in &snap.tasks {
                    if let Some(p) = &t.parent
                        && deleting_uids.contains(p.as_str())
                    {
                        children_by_parent
                            .entry(p.as_str().to_string())
                            .or_default()
                            .push(format!("{proj_id}/{}", t.key));
                    }
                }
                for (path, p) in &snap.unidentified_parents {
                    if deleting_uids.contains(p.as_str()) {
                        children_by_parent
                            .entry(p.as_str().to_string())
                            .or_default()
                            .push(format!("{proj_id}/{path} (unadopted)"));
                    }
                }
                if !snap.complete && has_known_link {
                    return Err(AppError::Refused(format!(
                        "cannot undo: project `{proj_id}` has incomplete files{} — cannot verify sub-tasks of {}",
                        snap.incomplete_suffix(),
                        tasks[0].key
                    )));
                }
            }
        }

        for task in tasks {
            if let Some(children) = children_by_parent.get(task.uid.as_str())
                && !children.is_empty()
            {
                let mut sorted = children.clone();
                sorted.sort();
                return Err(AppError::Refused(format!(
                    "cannot delete {}: it has sub-task(s): {} — remove or re-parent them first",
                    task.key,
                    sorted.join(", ")
                )));
            }
        }
        Ok(())
    }

    fn fresh_local_parent_scan(&self) -> Result<LocalParentScan, AppError> {
        if self.backend.has_authoritative_snapshots()
            && self
                .cache_complete
                .load(std::sync::atomic::Ordering::Relaxed)
            && self.index.cursor(&self.project)?.is_some()
        {
            return Ok((
                self.index.list_cached_tasks(&self.project)?,
                Vec::new(),
                true,
                String::new(),
            ));
        }
        let (snapshot, tasks) = if let Some(cached) = self.peek_cached_dependency_snapshot() {
            cached
        } else {
            let ChangeSet::Snapshot {
                snapshot, tasks, ..
            } = self.backend.scan(None)?
            else {
                return Err(AppError::Refused(
                    "expected a complete project snapshot".into(),
                ));
            };
            (snapshot, tasks)
        };
        self.local_parent_scan_from(snapshot, tasks)
    }

    fn local_parent_scan_from(
        &self,
        snapshot: Snapshot,
        tasks: BTreeMap<String, Task>,
    ) -> Result<LocalParentScan, AppError> {
        let cached = self.index.list_tasks(&self.project, true, &[])?;
        let keys: BTreeMap<_, _> = cached.iter().map(|t| (t.uid.as_str(), &t.key)).collect();
        let tasks = tasks
            .into_values()
            .map(|mut t| {
                if let Some(k) = keys.get(t.uid.as_str()) {
                    t.key = (*k).clone();
                }
                t
            })
            .collect();
        let incomplete_paths: Vec<String> = snapshot
            .unreadable
            .into_iter()
            .chain(snapshot.unmaterialised)
            .collect();
        let suffix = if incomplete_paths.is_empty() {
            String::new()
        } else {
            format!(" ({})", crate::format_path_list(&incomplete_paths))
        };
        Ok((
            tasks,
            snapshot.unidentified_parents,
            snapshot.complete,
            suffix,
        ))
    }
}
