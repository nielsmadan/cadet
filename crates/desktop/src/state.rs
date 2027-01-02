use crate::prefs::ThemeMode;
use crate::remote::{ProblemContext, ProblemKind, RemoteNotice, RemoteProblem, SourceSnapshot};
use crate::service::{
    ProjectSnapshot, SourceLoad, TaskDetailData, TaskRef, TaskRow, WorkspaceSnapshot,
    project_display_name,
};
use crate::task_changes::{PendingChanges, detail_task};
use crate::task_sync::SyncStatus;
use cadet_app::render_field_value;
use cadet_core::{
    Capability, Priorities, Priority, ProjectConfig, SourceCapabilities, State, Task, TaskKey,
    canonical_due_date,
};
use cadet_registry::BackendKind;
use cadet_sources::ProjectAccess;
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SmartView {
    Active,
    Eligible,
    Overdue,
    All,
}

impl SmartView {
    pub fn label(&self) -> &'static str {
        match self {
            SmartView::Active => "Active",
            SmartView::Eligible => "Eligible",
            SmartView::Overdue => "Overdue",
            SmartView::All => "All Tasks",
        }
    }

    pub fn key(&self) -> &'static str {
        match self {
            SmartView::Active => "active",
            SmartView::Eligible => "eligible",
            SmartView::Overdue => "overdue",
            SmartView::All => "all",
        }
    }

    fn matches(&self, row: &TaskRow) -> bool {
        match self {
            SmartView::Active => !row.is_terminal,
            SmartView::Eligible => !row.is_terminal && row.is_eligible,
            SmartView::Overdue => !row.is_terminal && (row.is_overdue || row.is_due_today),
            SmartView::All => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NavTarget {
    Smart(SmartView),
    Project(String),
}

impl Default for NavTarget {
    fn default() -> Self {
        NavTarget::Smart(SmartView::Active)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    List,
    Detail(TaskRef),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListFilter {
    pub query: String,
    pub priority: Option<Priority>,
    pub tag: Option<String>,
    pub eligible_only: bool,
    pub show_terminal: bool,
}

impl ListFilter {
    pub fn is_active(&self) -> bool {
        self.is_active_for(true)
    }

    pub fn is_active_for(&self, is_project_view: bool) -> bool {
        !self.query.trim().is_empty()
            || self.priority.is_some()
            || self.tag.is_some()
            || self.eligible_only
            || (is_project_view && self.show_terminal)
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

#[derive(Debug, Clone)]
pub struct TaskGroup {
    pub id: String,
    pub label: String,
    pub project_id: Option<String>,
    pub is_terminal: bool,
    pub tasks: Vec<TaskRow>,
}

#[derive(Debug, Clone)]
pub struct SourceState {
    pub source: SourceSnapshot,
    pub problem: Option<RemoteProblem>,
    pub warnings: Vec<String>,
    pub asking: bool,
    pub asked_at: Option<Instant>,
    // Its settings changed while a request was on its way.
    pub ask_again: bool,
}

impl SourceState {
    fn new(source: SourceSnapshot) -> Self {
        let problem = source
            .config
            .as_ref()
            .err()
            .map(|err| RemoteProblem::new(ProblemKind::Config, err.clone()));
        Self {
            warnings: source.warnings.clone(),
            source,
            problem,
            asking: false,
            asked_at: None,
            ask_again: false,
        }
    }

    fn updated(self, source: SourceSnapshot) -> Self {
        if source.config == self.source.config {
            return Self { source, ..self };
        }
        Self {
            asking: self.asking,
            ask_again: self.asking,
            ..Self::new(source)
        }
    }

    pub fn token_env(&self) -> Option<&str> {
        self.source.config.as_ref().ok()?.token_env.as_deref()
    }

    pub fn advice(&self) -> Option<String> {
        self.problem.as_ref().map(|problem| {
            problem.what_to_do(ProblemContext {
                name: &self.source.name,
                token_env: self.token_env(),
            })
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetailRights {
    pub title: bool,
    pub description: bool,
    pub priority: bool,
    pub tags: bool,
    pub edit: bool,
    pub state: bool,
    pub delete: bool,
    pub parent: bool,
    pub dependencies: bool,
    pub create: bool,
}

impl DetailRights {
    pub const NONE: DetailRights = DetailRights {
        title: false,
        description: false,
        priority: false,
        tags: false,
        edit: false,
        state: false,
        delete: false,
        parent: false,
        dependencies: false,
        create: false,
    };
}

#[derive(Debug, Clone)]
pub struct AppModel {
    pub snapshot: WorkspaceSnapshot,
    pub(crate) pending_changes: PendingChanges,
    // By project and uid: the priorities sent and not all answered, which the lists may not show yet.
    pub(crate) sent_priorities: HashMap<(String, String), Vec<Priority>>,
    pub(crate) sync_status: SyncStatus,
    pub sources: Vec<SourceState>,
    // Holds unsaved text, so it stays on screen even when it is no longer configured.
    pub pinned_project: Option<String>,
    pub removed_project: Option<String>,
    pub nav: NavTarget,
    pub route: Route,
    pub filter: ListFilter,
    pub collapsed_groups: HashSet<String>,
    selected_task: Option<TaskRef>,
    saved_list_selection: Option<TaskRef>,
    shown_tasks: Vec<TaskRef>,
    // The user's choice, gone from the list; kept until they choose a task or another list.
    departed: Option<Departed>,
    // Done by this window, and kept until a snapshot that has it is shown.
    own_changes: Vec<OwnChange>,
    pub active_detail: Option<TaskDetailData>,
    pub last_mutated_project: Option<String>,
    pub transient_toast: Option<String>,
    pub sidebar_collapsed: bool,
    pub theme_mode: ThemeMode,
    pub workspace_loaded: bool,
    pub workspace_gen: u64,
    pub project_gens: HashMap<String, u64>,
    pub applied_project_gens: HashMap<String, u64>,
    workspace_start_project_gens: HashMap<String, u64>,
    pub detail_gen: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnChange {
    pub project_id: String,
    pub uid: String,
    // The task's state, for a change that leaves the state alone.
    pub kept_state: Option<State>,
}

#[derive(Debug, Clone)]
struct Departed {
    task: TaskRef,
    by_user: bool,
    // Select the task again when it comes back.
    was_selected: bool,
}

fn find<'a>(tasks: &'a [TaskRef], task: &TaskRef) -> Option<&'a TaskRef> {
    tasks.iter().find(|other| other.is_same_task(task))
}

// The task now where `gone` was: the next one that is still there, or else the one before.
fn neighbour<'a>(shown: &[TaskRef], tasks: &'a [TaskRef], gone: &TaskRef) -> Option<&'a TaskRef> {
    let at = shown.iter().position(|task| task.is_same_task(gone))?;
    let (before, after) = shown.split_at(at);
    let left: HashMap<_, _> = tasks
        .iter()
        .map(|task| ((&task.project_id, &task.uid), task))
        .collect();
    after[1..]
        .iter()
        .chain(before.iter().rev())
        .find_map(|task| left.get(&(&task.project_id, &task.uid)).copied())
}

impl AppModel {
    pub fn new(cadet_home: PathBuf, theme_mode: ThemeMode) -> Self {
        Self {
            snapshot: WorkspaceSnapshot {
                cadet_home,
                ..Default::default()
            },
            pending_changes: PendingChanges::default(),
            sent_priorities: HashMap::new(),
            sync_status: SyncStatus::default(),
            sources: Vec::new(),
            pinned_project: None,
            removed_project: None,
            nav: NavTarget::default(),
            route: Route::List,
            filter: ListFilter::default(),
            collapsed_groups: HashSet::new(),
            selected_task: None,
            saved_list_selection: None,
            shown_tasks: Vec::new(),
            departed: None,
            own_changes: Vec::new(),
            active_detail: None,
            last_mutated_project: None,
            transient_toast: None,
            sidebar_collapsed: false,
            theme_mode,
            workspace_loaded: false,
            workspace_gen: 0,
            project_gens: HashMap::new(),
            applied_project_gens: HashMap::new(),
            workspace_start_project_gens: HashMap::new(),
            detail_gen: 0,
        }
    }

    pub fn task_ref(row: &TaskRow) -> TaskRef {
        TaskRef {
            project_id: row.project_id.clone(),
            uid: row.summary.uid.clone(),
            key: row.summary.key.clone(),
        }
    }

    pub fn next_workspace_gen(&mut self) -> u64 {
        self.workspace_gen += 1;
        self.workspace_start_project_gens = self.applied_project_gens.clone();
        self.workspace_gen
    }

    pub fn next_project_gen(&mut self, project_id: &str) -> u64 {
        let entry = self.project_gens.entry(project_id.to_string()).or_insert(0);
        *entry += 1;
        *entry
    }

    pub fn next_detail_gen(&mut self) -> u64 {
        self.detail_gen += 1;
        self.detail_gen
    }

    pub fn apply_workspace_snapshot(
        &mut self,
        generation: u64,
        mut snap: WorkspaceSnapshot,
    ) -> bool {
        if generation < self.workspace_gen {
            return false;
        }
        self.workspace_gen = generation;
        self.workspace_loaded = true;
        if snap.registry_error.is_some() && !self.snapshot.projects.is_empty() {
            self.snapshot.registry_error = snap.registry_error;
            return true;
        }
        let WorkspaceSnapshot {
            projects: incoming,
            sources,
            sources_error,
            ..
        } = &mut snap;
        let mut incoming = std::mem::take(incoming);
        let mut sources = std::mem::take(sources);
        if let Some(err) = sources_error
            && sources.is_empty()
        {
            sources = self
                .sources
                .iter()
                .map(|state| SourceSnapshot {
                    config: Err(err.clone()),
                    capabilities: SourceCapabilities::read_only(),
                    ..state.source.clone()
                })
                .collect();
        }
        let previous = std::mem::take(&mut self.snapshot.projects);
        let mut states = std::mem::take(&mut self.sources);
        let mut fresher_sources = HashSet::new();
        self.sources = sources
            .into_iter()
            .map(|source| {
                match states
                    .iter()
                    .position(|state| state.source.name == source.name)
                {
                    Some(at) => {
                        let prev = states.swap_remove(at);
                        if prev.source.config == source.config
                            && prev.source.synced_ms > source.synced_ms
                        {
                            fresher_sources.insert(source.name.clone());
                            prev
                        } else {
                            prev.updated(source)
                        }
                    }
                    None => SourceState::new(source),
                }
            })
            .collect();
        if !fresher_sources.is_empty() {
            incoming.retain(|project| {
                project
                    .project
                    .source
                    .as_ref()
                    .is_none_or(|name| !fresher_sources.contains(name))
            });
            incoming.extend(
                previous
                    .iter()
                    .filter(|project| {
                        project
                            .project
                            .source
                            .as_ref()
                            .is_some_and(|name| fresher_sources.contains(name))
                    })
                    .cloned(),
            );
        }
        // What it serves is unknown while its settings cannot be read, so what was known stays.
        incoming.extend(
            previous
                .iter()
                .filter(|project| {
                    self.sources.iter().any(|state| {
                        state.source.config.is_err()
                            && !fresher_sources.contains(&state.source.name)
                            && Some(&state.source.name) == project.project.source.as_ref()
                    })
                })
                .cloned(),
        );
        self.snapshot = snap;
        self.set_projects(previous, incoming, false);
        true
    }

    pub fn apply_source_load(&mut self, load: SourceLoad) {
        let SourceLoad { source, projects } = load;
        let Some(state) = self
            .sources
            .iter_mut()
            .find(|state| state.source.name == source.name)
        else {
            return;
        };
        if state.source.config != source.config {
            return;
        }
        state.problem = None;
        let name = source.name.clone();
        let authoritative_storage = !source.completeness.is_partial();
        state.source = source;
        let previous = std::mem::take(&mut self.snapshot.projects);
        // It answered, so what kept its projects from being read is over.
        let previous: Vec<ProjectSnapshot> = previous
            .into_iter()
            .map(|mut project| {
                if project.project.source.as_ref() == Some(&name)
                    && let Some(remote) = project.remote.as_mut()
                {
                    remote.problem = remote.problem.take().filter(|p| !p.concerns_source());
                }
                project
            })
            .collect();
        let others = previous
            .iter()
            .filter(|project| project.project.source.as_ref() != Some(&name))
            .cloned();
        let incoming = others.chain(projects).collect();
        self.set_projects(previous, incoming, authoritative_storage);
    }

    pub fn source_state(&self, name: &str) -> Option<&SourceState> {
        self.sources.iter().find(|state| state.source.name == name)
    }

    pub fn source_state_mut(&mut self, name: &str) -> Option<&mut SourceState> {
        self.sources
            .iter_mut()
            .find(|state| state.source.name == name)
    }

    fn project_source(&self, project: &ProjectSnapshot) -> Option<&SourceState> {
        self.source_state(project.project.source.as_deref()?)
    }

    pub fn project_is_cadet_remote(&self, project_id: &str) -> bool {
        let Some(project) = self.project_snapshot(project_id) else {
            return true;
        };
        let Some(source_name) = project.project.source.as_deref() else {
            return true;
        };
        self.source_state(source_name).is_some_and(|state| {
            state
                .source
                .config
                .as_ref()
                .is_ok_and(|config| config.kind == cadet_registry::CADET_SOURCE)
        })
    }

    // What is wrong with the source of a project, or with the project alone.
    pub fn remote_problem(&self, project_id: &str) -> Option<RemoteProblem> {
        let project = self.project_snapshot(project_id)?;
        let remote = project.remote.as_ref()?;
        self.project_source(project)
            .and_then(|state| state.problem.clone())
            .or_else(|| remote.problem.clone())
            .or_else(|| match remote.access {
                ProjectAccess::LostAccess => {
                    Some(RemoteProblem::new(ProblemKind::AccessLost, "access lost"))
                }
                ProjectAccess::Deleted => Some(RemoteProblem::new(
                    ProblemKind::ProjectDeleted,
                    "deleted on source",
                )),
                ProjectAccess::Unlisted => {
                    Some(RemoteProblem::new(ProblemKind::NotServed, "not listed"))
                }
                ProjectAccess::Listed => (!remote.listed)
                    .then(|| RemoteProblem::new(ProblemKind::NotServed, "not listed")),
            })
    }

    pub fn remote_advice(&self, project_id: &str) -> Option<String> {
        let problem = self.remote_problem(project_id)?;
        let project = self.project_snapshot(project_id)?;
        let own_name = project.display_name();
        let advice = problem.what_to_do(ProblemContext {
            name: project.project.source.as_deref().unwrap_or(&own_name),
            token_env: project.project.token_env.as_deref(),
        });
        Some(match project.project.source {
            None if problem.needs_settings() && problem.kind != ProblemKind::Config => {
                format!("{advice} Its settings are in config.toml and credentials.toml.")
            }
            _ => advice,
        })
    }

    pub fn project_notice(&self, project_id: &str) -> Option<RemoteNotice> {
        let project = self.project_snapshot(project_id)?;
        Some(RemoteNotice {
            problem: self.remote_problem(project_id)?,
            message: self.remote_advice(project_id)?,
            synced_ms: project.remote.as_ref()?.synced_ms,
            source: project.project.source.clone(),
            project_id: Some(project_id.to_string()),
        })
    }

    // A source that is gone is one notice, however many projects it has.
    pub fn remote_notices(&self) -> Vec<RemoteNotice> {
        let sources = self.sources.iter().filter_map(|state| {
            Some(RemoteNotice {
                problem: state.problem.clone()?,
                message: state.advice()?,
                synced_ms: state.source.synced_ms,
                source: Some(state.source.name.clone()),
                project_id: None,
            })
        });
        let projects = self
            .snapshot
            .projects
            .iter()
            .filter(|project| {
                self.project_source(project)
                    .is_none_or(|state| state.problem.is_none())
            })
            .filter_map(|project| {
                let notice = self.project_notice(&project.project.id)?;
                let name = project.display_name();
                Some(match notice.source {
                    Some(_) => RemoteNotice {
                        message: format!("{name}: {}", notice.message),
                        ..notice
                    },
                    None => notice,
                })
            });
        sources.chain(projects).collect()
    }

    pub fn project_capabilities(&self, project_id: &str) -> SourceCapabilities {
        let Some(project) = self.project_snapshot(project_id) else {
            return SourceCapabilities::read_only();
        };
        if project.project.backend != BackendKind::Remote {
            return SourceCapabilities::full();
        }
        project
            .remote
            .as_ref()
            .map(|remote| remote.capabilities)
            .unwrap_or_else(SourceCapabilities::read_only)
    }

    pub fn is_read_only(&self, project_id: &str) -> bool {
        self.project_capabilities(project_id).is_read_only()
    }

    pub fn capability_block(&self, project_id: &str, capability: Capability) -> Option<String> {
        self.edit_block(project_id).or_else(|| {
            (!self.project_capabilities(project_id).supports(capability))
                .then(|| format!("This source does not support {}.", capability.label()))
        })
    }

    pub fn detail_rights(&self, project_id: &str) -> DetailRights {
        let caps = self.project_capabilities(project_id);
        if self.edit_block(project_id).is_some() {
            return DetailRights::NONE;
        }
        DetailRights {
            title: caps.supports(Capability::EditTitle),
            description: caps.supports(Capability::EditDescription),
            priority: caps.supports(Capability::EditPriority),
            tags: caps.supports(Capability::EditTags),
            edit: caps.supports(Capability::Edit),
            state: caps.supports(Capability::ChangeState),
            delete: caps.supports(Capability::Delete),
            parent: caps.supports(Capability::ChangeParent),
            dependencies: caps.supports(Capability::ChangeDependencies),
            create: caps.supports(Capability::Create),
        }
    }

    // Why this project cannot be changed right now.
    pub fn edit_block(&self, project_id: &str) -> Option<String> {
        if self.removed_project.as_deref() == Some(project_id) {
            return Some(
                "This project was removed from Cadet. Copy any text you want to keep before leaving."
                    .into(),
            );
        }
        if let Some(problem) = self.remote_problem(project_id)
            && matches!(
                problem.kind,
                ProblemKind::AccessLost | ProblemKind::ProjectDeleted
            )
        {
            return self.remote_advice(project_id);
        }
        if self.is_read_only(project_id) {
            return Some("This source is read-only — editing is disabled.".into());
        }
        if let Some(project) = self.project_snapshot(project_id)
            && let Some(remote) = &project.remote
        {
            match &remote.queue {
                crate::service::TaskQueue::Ready(_)
                    if project.config.is_some()
                        && remote.capabilities.supports(Capability::Outbox) =>
                {
                    return None;
                }
                crate::service::TaskQueue::Unavailable(error) => return Some(error.clone()),
                _ => {}
            }
        }
        self.remote_advice(project_id)
    }

    pub fn undo_block(&self, project_id: &str) -> Option<String> {
        if self.removed_project.as_deref() == Some(project_id) {
            return Some(
                "This project was removed from Cadet. Copy any text you want to keep before leaving."
                    .into(),
            );
        }
        if let Some(project) = self.project_snapshot(project_id)
            && project.project.backend == BackendKind::Remote
        {
            if let Some(advice) = self.remote_advice(project_id) {
                return Some(advice);
            }
            if self.is_read_only(project_id) {
                return Some("This source is read-only — editing is disabled.".into());
            }
            if !cadet_sources::supports_remote_undo_capabilities(
                self.project_capabilities(project_id),
            ) {
                return Some("This source does not support remote undo.".into());
            }
            if let Some(remote) = &project.remote {
                match &remote.queue {
                    crate::service::TaskQueue::Ready(_)
                        if remote.queue.has_waiting()
                            || remote.queue.target().is_some_and(|target| {
                                self.sync_status
                                    .waiting
                                    .iter()
                                    .any(|change| change.project == *target)
                            }) =>
                    {
                        return Some(cadet_sources::outbox::WAITING_UNDO_REFUSAL.into());
                    }
                    crate::service::TaskQueue::Ready(_)
                        if remote.queue.target().is_some_and(|target| {
                            self.sync_status
                                .problems
                                .iter()
                                .any(|problem| problem.project == *target)
                        }) =>
                    {
                        return Some(cadet_sources::outbox::PROBLEMS_UNDO_REFUSAL.into());
                    }
                    crate::service::TaskQueue::Unavailable(error) => return Some(error.clone()),
                    _ => {}
                }
            }
        }
        if self.pending_changes.has_project(project_id) {
            return Some(
                "Your last change is still being saved. Undo it once that is done.".into(),
            );
        }
        None
    }

    fn set_projects(
        &mut self,
        previous: Vec<ProjectSnapshot>,
        incoming: Vec<ProjectSnapshot>,
        authoritative_storage: bool,
    ) {
        let previous: HashMap<String, ProjectSnapshot> = previous
            .into_iter()
            .map(|p| (p.project.id.clone(), p))
            .collect();
        let synced = |p: &ProjectSnapshot| p.remote.as_ref().map(|remote| remote.synced_ms);
        let is_newer = |p: &ProjectSnapshot| {
            p.error.is_none()
                && (p.remote.is_none() || previous.get(&p.project.id).and_then(synced) < synced(p))
        };
        let read_again: HashSet<String> = incoming
            .iter()
            .filter(|p| is_newer(p))
            .map(|p| p.project.id.clone())
            .collect();
        let mut projects: Vec<ProjectSnapshot> = incoming
            .into_iter()
            .map(|incoming| match previous.get(&incoming.project.id) {
                Some(prev) if incoming.remote.is_some() => {
                    merge_cached(prev, incoming, authoritative_storage)
                }
                Some(prev)
                    if self
                        .applied_project_gens
                        .get(&incoming.project.id)
                        .copied()
                        .unwrap_or(0)
                        > self
                            .workspace_start_project_gens
                            .get(&incoming.project.id)
                            .copied()
                            .unwrap_or(0) =>
                {
                    prev.clone()
                }
                Some(prev) if incoming.error.is_some() => {
                    merge_error_snapshot(prev.clone(), incoming)
                }
                _ => incoming,
            })
            .collect();
        self.removed_project = self
            .pinned_project
            .clone()
            .filter(|id| !projects.iter().any(|p| &p.project.id == id));
        projects.extend(
            self.removed_project
                .as_ref()
                .and_then(|id| previous.get(id).cloned()),
        );
        projects.sort_by_key(|project| {
            project.project.source.as_ref().map(|name| {
                self.sources
                    .iter()
                    .position(|state| &state.source.name == name)
                    .unwrap_or(self.sources.len())
            })
        });
        self.snapshot.projects = projects;
        self.pending_changes
            .refresh(&self.snapshot.projects, &self.sources, None);
        self.drop_missing_projects();
        self.follow_selection();
        self.own_changes
            .retain(|change| !read_again.contains(&change.project_id));
    }

    fn drop_missing_projects(&mut self) {
        if let Route::Detail(ref task_ref) = self.route
            && self.project_snapshot(&task_ref.project_id).is_none()
        {
            self.close_gone_page();
        }
        let has_project = |id: &str| self.snapshot.projects.iter().any(|p| p.project.id == id);
        if let NavTarget::Project(ref id) = self.nav
            && !has_project(id)
        {
            self.nav = NavTarget::Smart(SmartView::Active);
        }
        if self
            .active_detail
            .as_ref()
            .is_some_and(|d| !has_project(&d.project.id))
        {
            self.active_detail = None;
        }
        if self
            .saved_list_selection
            .as_ref()
            .is_some_and(|r| !has_project(&r.project_id))
        {
            self.saved_list_selection = None;
        }
        if self
            .last_mutated_project
            .as_ref()
            .is_some_and(|id| !has_project(id))
        {
            self.last_mutated_project = None;
        }
        self.project_gens.retain(|id, _| has_project(id));
        self.applied_project_gens.retain(|id, _| has_project(id));
        self.workspace_start_project_gens
            .retain(|id, _| has_project(id));
        self.own_changes
            .retain(|change| has_project(&change.project_id));
    }

    pub fn apply_project_snapshot(&mut self, generation: u64, snap: ProjectSnapshot) -> bool {
        self.apply_snapshot(generation, snap, false)
    }

    pub(crate) fn apply_queued_projection(&mut self, mut snap: ProjectSnapshot) -> bool {
        let id = snap.project.id.clone();
        let Some(previous) = self
            .snapshot
            .projects
            .iter_mut()
            .find(|p| p.project.id == snap.project.id)
        else {
            return false;
        };
        let (Some(shown), Some(cached)) = (&previous.remote, &mut snap.remote) else {
            return false;
        };
        if snap.error.is_some()
            || previous.project.location() != snap.project.location()
            || (shown.binding.is_some()
                && cached.binding.is_some()
                && shown.binding != cached.binding)
            || (shown.token_fingerprint.is_some()
                && cached.token_fingerprint.is_some()
                && shown.token_fingerprint != cached.token_fingerprint)
            || shown.synced_ms > cached.synced_ms
            || (shown.synced_ms == cached.synced_ms
                && shown.queue == cached.queue
                && shown.names == cached.names)
        {
            return false;
        }
        cached.listed = shown.listed;
        *previous = merge_cached(previous, snap, false);
        self.pending_changes
            .refresh(&self.snapshot.projects, &self.sources, Some(&id));
        self.follow_selection();
        true
    }

    pub(crate) fn apply_written_snapshot(
        &mut self,
        generation: u64,
        snap: ProjectSnapshot,
    ) -> bool {
        self.apply_snapshot(generation, snap, true)
    }

    fn apply_snapshot(&mut self, generation: u64, snap: ProjectSnapshot, written: bool) -> bool {
        let id = snap.project.id.clone();
        let Some(pos) = self
            .snapshot
            .projects
            .iter()
            .position(|p| p.project.id == id)
        else {
            return false;
        };
        if let Some(incoming_remote) = &snap.remote {
            let prev = &self.snapshot.projects[pos];
            let prev_binding = prev.remote.as_ref().and_then(|r| r.binding.as_deref());
            let next_binding = incoming_remote.binding.as_deref();
            let prev_fp = prev.remote.as_ref().and_then(|r| r.token_fingerprint);
            let next_fp = incoming_remote.token_fingerprint;
            if prev.project.location() != snap.project.location()
                || (prev_binding.is_some()
                    && next_binding.is_some()
                    && prev_binding != next_binding)
                || (prev_fp.is_some() && next_fp.is_some() && prev_fp != next_fp)
            {
                return false;
            }
        }
        let current = self.project_gens.get(&id).copied().unwrap_or(0);
        let last_read = self.applied_project_gens.get(&id).copied().unwrap_or(0);
        if generation < if written { last_read } else { current } {
            return false;
        }
        self.project_gens
            .insert(id.clone(), current.max(generation));
        if snap.error.is_none() {
            self.applied_project_gens.insert(id.clone(), generation);
        }
        let has_tasks = snap.error.is_none();

        if snap.remote.is_some() && snap.config.is_none() {
            let prev = self.snapshot.projects[pos].clone();
            self.snapshot.projects[pos] = ProjectSnapshot {
                remote: snap.remote,
                error: snap.error,
                warnings: snap.warnings,
                ..prev
            };
        } else if snap.error.is_some() {
            let prev = self.snapshot.projects[pos].clone();
            self.snapshot.projects[pos] = merge_error_snapshot(prev, snap);
        } else {
            self.snapshot.projects[pos] = snap;
        }
        self.pending_changes
            .refresh(&self.snapshot.projects, &self.sources, Some(&id));
        self.follow_selection();
        if has_tasks {
            self.own_changes.retain(|change| change.project_id != id);
        }
        true
    }

    pub fn apply_detail(&mut self, generation: u64, detail: TaskDetailData) -> bool {
        if generation < self.detail_gen {
            return false;
        }
        self.detail_gen = generation;
        if let Route::Detail(ref mut current_ref) = self.route
            && current_ref.project_id == detail.project.id
            && current_ref.uid == detail.task.uid.as_str()
        {
            current_ref.key = detail.task.key.clone();
            self.active_detail = Some(detail);
            return true;
        }
        false
    }

    pub fn visible_groups(&self) -> Vec<TaskGroup> {
        let query = self.filter.query.trim().to_lowercase();
        match &self.nav {
            NavTarget::Project(id) => {
                let Some(proj) = self.project_snapshot(id) else {
                    return Vec::new();
                };
                let matching: Vec<&TaskRow> = proj
                    .tasks
                    .iter()
                    .filter(|row| matches_filter(row, &self.filter, &query, true, None))
                    .collect();
                group_project_tasks(id, proj.config.as_ref(), &matching)
            }
            NavTarget::Smart(SmartView::Overdue) => {
                let mut tasks: Vec<TaskRow> = self
                    .projects()
                    .flat_map(|proj| proj.tasks.iter())
                    .filter(|row| {
                        matches_filter(row, &self.filter, &query, false, Some(SmartView::Overdue))
                    })
                    .cloned()
                    .collect();
                let priorities_by_project: HashMap<&str, &Priorities> = self
                    .snapshot
                    .projects
                    .iter()
                    .filter_map(|p| {
                        p.config
                            .as_ref()
                            .map(|c| (p.project.id.as_str(), &c.priorities))
                    })
                    .collect();
                let standard = Priorities::standard();
                let rank_of = |row: &TaskRow| {
                    priorities_by_project
                        .get(row.project_id.as_str())
                        .copied()
                        .unwrap_or(standard)
                        .rank(&row.summary.priority)
                };
                tasks.sort_by(|a, b| {
                    let da = a
                        .summary
                        .due
                        .as_deref()
                        .and_then(|d| canonical_due_date(d).ok())
                        .or_else(|| a.summary.due.clone());
                    let db = b
                        .summary
                        .due
                        .as_deref()
                        .and_then(|d| canonical_due_date(d).ok())
                        .or_else(|| b.summary.due.clone());
                    da.cmp(&db)
                        .then_with(|| rank_of(a).cmp(&rank_of(b)))
                        .then_with(|| a.summary.key.cmp(&b.summary.key))
                });
                if tasks.is_empty() {
                    Vec::new()
                } else {
                    vec![TaskGroup {
                        id: "smart:overdue".into(),
                        label: "Overdue & Due Today".into(),
                        project_id: None,
                        is_terminal: false,
                        tasks,
                    }]
                }
            }
            NavTarget::Smart(view) => self
                .projects()
                .filter_map(|proj| {
                    let tasks: Vec<TaskRow> = proj
                        .tasks
                        .iter()
                        .filter(|row| matches_filter(row, &self.filter, &query, false, Some(*view)))
                        .cloned()
                        .collect();
                    if tasks.is_empty() {
                        return None;
                    }
                    Some(TaskGroup {
                        id: format!("smart:{}:{}", view.key(), proj.project.id),
                        label: proj.display_name(),
                        project_id: Some(proj.project.id.clone()),
                        is_terminal: false,
                        tasks,
                    })
                })
                .collect(),
        }
    }

    pub fn flat_visible_tasks(&self) -> Vec<TaskRow> {
        self.visible_groups()
            .into_iter()
            .filter(|group| !self.collapsed_groups.contains(&group.id))
            .flat_map(|group| group.tasks)
            .collect()
    }

    pub fn project_priorities(&self, project_id: &str) -> Priorities {
        self.project_snapshot(project_id)
            .and_then(|p| p.config.as_ref())
            .map(|c| c.priorities.clone())
            .unwrap_or_default()
    }

    pub fn priority_rank(&self, project_id: &str, priority: &Priority) -> i64 {
        self.project_snapshot(project_id)
            .and_then(|p| p.config.as_ref())
            .map(|c| &c.priorities)
            .unwrap_or_else(|| Priorities::standard())
            .rank(priority)
    }

    pub fn available_priorities(&self) -> Vec<Priority> {
        match &self.nav {
            NavTarget::Project(id) => self
                .project_priorities(id)
                .values
                .into_iter()
                .map(Priority::from)
                .collect(),
            NavTarget::Smart(_) => {
                let mut entries: Vec<(i64, usize, Priority)> = Vec::new();
                let mut seen: HashMap<String, usize> = HashMap::new();
                let standard = Priorities::standard();
                for proj in &self.snapshot.projects {
                    let priorities = proj
                        .config
                        .as_ref()
                        .map(|c| &c.priorities)
                        .unwrap_or(standard);
                    for value in &priorities.values {
                        let p = Priority::from(value.clone());
                        let rank = priorities.rank(&p);
                        let key = value.to_lowercase();
                        if let Some(&idx) = seen.get(&key) {
                            if rank < entries[idx].0 {
                                entries[idx].0 = rank;
                            }
                        } else {
                            let idx = entries.len();
                            seen.insert(key, idx);
                            entries.push((rank, idx, p));
                        }
                    }
                }
                if entries.is_empty() {
                    return vec![Priority::High, Priority::Normal, Priority::Low];
                }
                entries.sort_by_key(|(rank, order, _)| (*rank, *order));
                entries.into_iter().map(|(_, _, p)| p).collect()
            }
        }
    }

    pub fn select_next(&mut self) -> Option<TaskRef> {
        let rows = self.flat_visible_tasks();
        if rows.is_empty() {
            self.selected_task = None;
            return None;
        }
        let next_idx = match &self.selected_task {
            Some(sel) => rows
                .iter()
                .position(|r| r.project_id == sel.project_id && r.summary.uid == sel.uid)
                .map(|i| (i + 1).min(rows.len() - 1))
                .unwrap_or(0),
            None => 0,
        };
        let next = Self::task_ref(&rows[next_idx]);
        self.select(next.clone());
        Some(next)
    }

    pub fn select_prev(&mut self) -> Option<TaskRef> {
        let rows = self.flat_visible_tasks();
        if rows.is_empty() {
            self.selected_task = None;
            return None;
        }
        let prev_idx = match &self.selected_task {
            Some(sel) => rows
                .iter()
                .position(|r| r.project_id == sel.project_id && r.summary.uid == sel.uid)
                .map(|i| i.saturating_sub(1))
                .unwrap_or(rows.len() - 1),
            None => rows.len() - 1,
        };
        let prev = Self::task_ref(&rows[prev_idx]);
        self.select(prev.clone());
        Some(prev)
    }

    pub fn selected_task(&self) -> Option<&TaskRef> {
        self.selected_task.as_ref()
    }

    pub fn select(&mut self, task: TaskRef) {
        self.departed = None;
        self.selected_task = Some(task);
    }

    pub fn show_nav(&mut self, nav: NavTarget) {
        self.nav = nav;
        self.departed = None;
        self.restart_selection();
    }

    // For a list that shows something else now: a selection it does not have starts at the top.
    pub fn restart_selection(&mut self) {
        self.shown_tasks.clear();
        self.follow_selection();
    }

    // For the same list after a change: a task that left it hands the selection to its neighbour.
    fn follow_selection(&mut self) {
        let tasks: Vec<_> = self
            .flat_visible_tasks()
            .iter()
            .map(Self::task_ref)
            .collect();
        let shown = std::mem::replace(&mut self.shown_tasks, tasks.clone());
        let place = |task: &TaskRef| {
            find(&tasks, task)
                .or_else(|| neighbour(&shown, &tasks, task))
                .cloned()
        };
        let selected = self.selected_task.take();
        let saved = self.saved_list_selection.take();
        let choice = saved.as_ref().or(selected.as_ref());

        if let Some(task) = choice
            && find(&shown, task).is_some()
            && find(&tasks, task).is_none()
        {
            self.note_departure(task.clone(), saved.is_some());
        }
        let back = self
            .departed
            .as_ref()
            .filter(|departed| departed.was_selected)
            .and_then(|departed| find(&tasks, &departed.task))
            .cloned();
        if back.is_some() {
            self.departed = None;
        }

        let next = back.or_else(|| choice.and_then(place));
        let top = || tasks.first().cloned();
        if let Some(saved) = saved {
            self.saved_list_selection = next.or_else(|| Some(self.renumbered(saved)));
            self.selected_task = selected.as_ref().and_then(place).or_else(top);
        } else {
            self.selected_task = next.or_else(top);
        }
    }

    fn note_departure(&mut self, task: TaskRef, on_page: bool) {
        let by_user = self.is_own_change(&task);
        let is_known = self
            .departed
            .as_ref()
            .is_some_and(|departed| by_user || !departed.by_user);
        if !is_known && (on_page || !by_user) {
            self.departed = Some(Departed {
                task,
                by_user,
                was_selected: true,
            });
        }
    }

    fn is_own_change(&self, task: &TaskRef) -> bool {
        self.pending_changes.contains(&task.project_id, &task.uid)
            || self
                .own_changes
                .iter()
                .any(|change| change.project_id == task.project_id && change.uid == task.uid)
    }

    fn renumbered(&self, task: TaskRef) -> TaskRef {
        self.detail_row(&task)
            .map_or(task, |row| Self::task_ref(&row))
    }

    // The task that left the list, while the selection is on one the user did not choose.
    pub fn unconfirmed_since(&self) -> Option<&TaskKey> {
        let departed = self
            .departed
            .as_ref()
            .filter(|departed| !departed.by_user)?;
        self.selected_task.is_some().then_some(&departed.task.key)
    }

    pub(crate) fn note_own_changes(&mut self, changes: Vec<OwnChange>) {
        for change in changes {
            let row = self.project_snapshot(&change.project_id).and_then(|p| {
                let mut rows = p.tasks.iter();
                rows.find(|row| row.summary.uid == change.uid)
            });
            // Someone else has changed the state, which may be why the task leaves.
            let is_mixed = change
                .kept_state
                .as_ref()
                .is_some_and(|state| row.is_none_or(|row| row.summary.state != *state));
            if is_mixed {
                continue;
            }
            if change.kept_state.is_none()
                && let Some(departed) = self.departed.as_mut()
                && departed.task.project_id == change.project_id
                && departed.task.uid == change.uid
            {
                departed.by_user = true;
            }
            self.own_changes.push(change);
        }
    }

    // Until now a task that the user took back on its page is selected again.
    pub(crate) fn forget_own_departure(&mut self) {
        self.departed.take_if(|departed| departed.by_user);
    }

    pub fn push_detail(&mut self, task_ref: TaskRef) {
        if self.route == Route::List {
            self.departed = None;
            self.saved_list_selection = self
                .selected_task
                .clone()
                .or_else(|| Some(task_ref.clone()));
        }
        let current_snapshot = self.project_snapshot(&task_ref.project_id);
        let keep_detail = self.active_detail.as_ref().is_some_and(|d| {
            d.project.id == task_ref.project_id
                && d.task.uid.as_str() == task_ref.uid
                && current_snapshot.is_none_or(|snap| d.matches_snapshot(snap))
        });
        if !keep_detail {
            self.active_detail = None;
        }
        self.selected_task = Some(task_ref.clone());
        self.route = Route::Detail(task_ref);
    }

    pub fn pop_detail(&mut self) {
        self.show_list();
        self.follow_selection();
    }

    // For a page that closes without the user's doing.
    pub fn pop_gone_detail(&mut self) {
        self.close_gone_page();
        self.follow_selection();
    }

    fn close_gone_page(&mut self) {
        let was_blocked = self.unconfirmed_since().is_some();
        if let Route::Detail(task) = self.route.clone()
            && !was_blocked
        {
            let saved = self.saved_list_selection.as_ref();
            self.departed = Some(Departed {
                was_selected: saved.is_none_or(|saved| saved.is_same_task(&task)),
                task,
                by_user: false,
            });
        }
        self.show_list();
    }

    fn show_list(&mut self) {
        self.route = Route::List;
        self.active_detail = None;
        if let Some(saved) = self.saved_list_selection.take() {
            self.selected_task = Some(saved);
        }
    }

    pub fn toggle_group(&mut self, group_id: &str) {
        if !self.collapsed_groups.remove(group_id) {
            self.collapsed_groups.insert(group_id.to_string());
        }
        self.restart_selection();
    }

    pub fn smart_view_count(&self, view: SmartView) -> usize {
        self.projects()
            .flat_map(|p| p.tasks.iter())
            .filter(|row| view.matches(row))
            .count()
    }

    pub fn project_active_count(&self, project_id: &str) -> usize {
        self.project_snapshot(project_id)
            .map(|p| p.tasks.iter().filter(|r| !r.is_terminal).count())
            .unwrap_or(0)
    }

    pub fn project_snapshot(&self, project_id: &str) -> Option<&ProjectSnapshot> {
        self.projects().find(|p| p.project.id == project_id)
    }

    pub(crate) fn projects(&self) -> impl Iterator<Item = &ProjectSnapshot> {
        self.snapshot
            .projects
            .iter()
            .map(|base| self.pending_changes.shown(&base.project.id).unwrap_or(base))
    }

    pub(crate) fn refresh_pending_changes(&mut self, project_id: &str) {
        self.pending_changes
            .refresh(&self.snapshot.projects, &self.sources, Some(project_id));
        self.follow_selection();
    }

    pub(crate) fn refresh_all_pending_changes(&mut self) {
        self.pending_changes
            .refresh(&self.snapshot.projects, &self.sources, None);
        self.follow_selection();
    }

    pub fn selected_row(&self) -> Option<TaskRow> {
        let sel = self.selected_task.as_ref()?;
        self.detail_row(sel)
    }

    pub fn detail_row(&self, task_ref: &TaskRef) -> Option<TaskRow> {
        self.project_snapshot(&task_ref.project_id)
            .and_then(|p| p.tasks.iter().find(|r| r.summary.uid == task_ref.uid))
            .cloned()
    }

    pub fn target_row(&self, today: jiff::civil::Date) -> Option<TaskRow> {
        match &self.route {
            Route::Detail(task_ref) => self.detail_row(task_ref).or_else(|| {
                self.active_detail
                    .as_ref()
                    .filter(|d| {
                        d.project.id == task_ref.project_id && d.task.uid.as_str() == task_ref.uid
                    })
                    .map(|d| task_row_from_detail(d, today))
            }),
            Route::List => self.selected_row(),
        }
    }

    // An open page can be newer than the list behind it.
    fn page_task(&self, row: &TaskRow) -> Option<Cow<'_, Task>> {
        match (&self.route, &self.active_detail) {
            (Route::Detail(_), Some(detail))
                if detail.project.id == row.project_id
                    && detail.task.uid.as_str() == row.summary.uid =>
            {
                Some(detail_task(self, detail))
            }
            _ => None,
        }
    }

    pub(crate) fn shown_priority(&self, row: &TaskRow) -> Priority {
        self.page_task(row).map_or_else(
            || row.summary.priority.clone(),
            |task| task.priority.clone(),
        )
    }

    pub(crate) fn shown_tags(&self, row: &TaskRow) -> Vec<String> {
        self.page_task(row)
            .map_or_else(|| row.summary.tags.clone(), |task| task.tags.clone())
    }

    pub(crate) fn seen_priorities(&self, task: &TaskRef, shown: &Priority) -> Vec<Priority> {
        let sent = self
            .sent_priorities
            .get(&(task.project_id.clone(), task.uid.clone()));
        std::iter::once(shown)
            .chain(sent.into_iter().flatten())
            .cloned()
            .collect()
    }

    pub fn active_project_id(&self) -> Option<&str> {
        match &self.nav {
            NavTarget::Project(id) => Some(id.as_str()),
            NavTarget::Smart(_) => None,
        }
    }

    pub fn is_filter_active(&self) -> bool {
        self.filter
            .is_active_for(matches!(self.nav, NavTarget::Project(_)))
    }

    pub fn undo_target_project(&self) -> Option<String> {
        match &self.route {
            Route::Detail(task_ref) => Some(task_ref.project_id.clone()),
            Route::List => match &self.nav {
                NavTarget::Project(id) => Some(id.clone()),
                NavTarget::Smart(_) => self.last_mutated_project.clone(),
            },
        }
    }

    pub fn project_tags(&self, project_id: &str) -> Vec<String> {
        let mut tags = BTreeSet::new();
        if let Some(proj) = self.project_snapshot(project_id) {
            for row in &proj.tasks {
                for tag in &row.summary.tags {
                    tags.insert(tag.clone());
                }
            }
        }
        tags.into_iter().collect()
    }
}

pub fn allowed_transitions(cfg: &ProjectConfig, current_state: &str) -> Vec<String> {
    if cfg.workflow.transitions.is_empty() {
        cfg.workflow.states.clone()
    } else {
        cfg.workflow
            .transitions
            .get(current_state)
            .cloned()
            .unwrap_or_default()
    }
}

// Rows read from the cache fill a gap. They never replace rows that are as new.
fn merge_cached(
    prev: &ProjectSnapshot,
    incoming: ProjectSnapshot,
    authoritative_storage: bool,
) -> ProjectSnapshot {
    let (Some(shown), Some(cached)) = (&prev.remote, &incoming.remote) else {
        return incoming;
    };
    if prev.project.location() != incoming.project.location()
        || (shown.binding.is_some() && cached.binding.is_some() && shown.binding != cached.binding)
        || (shown.token_fingerprint.is_some()
            && cached.token_fingerprint.is_some()
            && shown.token_fingerprint != cached.token_fingerprint)
    {
        return incoming;
    }
    let storage = if authoritative_storage {
        cached.storage
    } else {
        cached.storage.or(shown.storage)
    };
    let remote = |synced_ms, queue: crate::service::TaskQueue| {
        let queue = if !cached.capabilities.supports(Capability::Outbox) {
            crate::service::TaskQueue::Unsupported
        } else {
            queue
        };
        let outbox_target = queue.target().cloned();
        Some(crate::remote::RemoteState {
            queue,
            outbox_target,
            names: cached.names.clone(),
            synced_ms,
            listed: cached.listed,
            storage,
            access: cached.access,
            capabilities: cached.capabilities,
            binding: cached.binding.clone().or_else(|| shown.binding.clone()),
            token_fingerprint: cached.token_fingerprint.or(shown.token_fingerprint),
            problem: shown.problem.clone(),
        })
    };
    let can_keep_undo = cadet_sources::supports_remote_undo_capabilities(cached.capabilities);
    if prev.config.is_some()
        && shown.names == cached.names
        && (shown.synced_ms > cached.synced_ms
            || shown.synced_ms == cached.synced_ms && shown.queue == cached.queue)
    {
        return ProjectSnapshot {
            project: incoming.project.clone(),
            can_undo: prev.can_undo && can_keep_undo,
            remote: remote(shown.synced_ms, shown.queue.clone()),
            ..prev.clone()
        };
    }
    let keep_can_undo = can_keep_undo
        && shown.queue.target().is_some()
        && shown.queue.target() == cached.queue.target();
    ProjectSnapshot {
        can_undo: if keep_can_undo {
            prev.can_undo
        } else {
            incoming.can_undo && can_keep_undo
        },
        remote: remote(cached.synced_ms, cached.queue.clone()),
        ..incoming
    }
}

fn merge_error_snapshot(mut prev: ProjectSnapshot, incoming: ProjectSnapshot) -> ProjectSnapshot {
    prev.error = incoming.error;
    prev.lock_busy = incoming.lock_busy;
    prev.warnings = incoming.warnings;
    prev.db_stamp = incoming.db_stamp;
    prev.md_stamp = incoming.md_stamp;
    prev.reconciled_clean = false;
    prev
}

fn task_row_from_detail(detail: &TaskDetailData, today: jiff::civil::Date) -> TaskRow {
    let is_terminal = detail.config.workflow.terminal.contains(&detail.task.state);
    let waits: Vec<_> = detail
        .dependencies
        .iter()
        .filter(|dep| dep.reason.is_some())
        .cloned()
        .collect();
    let is_eligible = !is_terminal && waits.is_empty();
    let today_str = today.to_string();
    let (is_overdue, is_due_today) = detail
        .task
        .due
        .as_deref()
        .and_then(|raw| canonical_due_date(raw).ok())
        .map(|due| (due.as_str() < today_str.as_str(), due == today_str))
        .unwrap_or((false, false));
    TaskRow {
        progress: None,
        project_id: detail.project.id.clone(),
        project_name: project_display_name(&detail.project, Some(&detail.config)),
        project_prefix: detail.config.prefix.clone(),
        backend: detail.project.backend,
        summary: cadet_store_sqlite::TaskSummary {
            uid: detail.task.uid.as_str().to_string(),
            key: detail.task.key.clone(),
            title: detail.task.title.clone(),
            state: detail.task.state.clone(),
            updated: Some(detail.task.updated.to_string()),
            due: detail.task.due.clone(),
            priority: detail.task.priority.clone(),
            tags: detail.task.tags.clone(),
            depends_on: detail.task.depends_on.clone(),
            parent: detail.task.parent.clone(),
            fields: detail.task.fields.clone(),
        },
        waits,
        is_eligible,
        eligibility_unknown: false,
        is_terminal,
        is_overdue,
        is_due_today,
    }
}

fn group_project_tasks(
    project_id: &str,
    config: Option<&ProjectConfig>,
    matching: &[&TaskRow],
) -> Vec<TaskGroup> {
    let Some(cfg) = config else {
        return if matching.is_empty() {
            Vec::new()
        } else {
            vec![TaskGroup {
                id: format!("project:{project_id}:other"),
                label: "Other".into(),
                project_id: Some(project_id.to_string()),
                is_terminal: false,
                tasks: matching.iter().copied().cloned().collect(),
            }]
        };
    };

    let mut groups = Vec::new();
    for state in &cfg.workflow.states {
        let tasks: Vec<TaskRow> = matching
            .iter()
            .filter(|row| &row.summary.state == state)
            .copied()
            .cloned()
            .collect();
        if !tasks.is_empty() {
            groups.push(TaskGroup {
                id: format!("project:{project_id}:{state}"),
                label: state.clone(),
                project_id: Some(project_id.to_string()),
                is_terminal: cfg.workflow.terminal.contains(state),
                tasks,
            });
        }
    }

    let other: Vec<TaskRow> = matching
        .iter()
        .filter(|row| !cfg.workflow.states.contains(&row.summary.state))
        .copied()
        .cloned()
        .collect();
    if !other.is_empty() {
        groups.push(TaskGroup {
            id: format!("project:{project_id}:other"),
            label: "Other".into(),
            project_id: Some(project_id.to_string()),
            is_terminal: false,
            tasks: other,
        });
    }
    groups
}

fn matches_filter(
    row: &TaskRow,
    filter: &ListFilter,
    query_lower: &str,
    is_project_view: bool,
    smart_view: Option<SmartView>,
) -> bool {
    if let Some(view) = smart_view
        && !view.matches(row)
    {
        return false;
    }
    if is_project_view && !filter.show_terminal && row.is_terminal {
        return false;
    }
    if filter.eligible_only && !row.is_eligible {
        return false;
    }
    if let Some(ref priority) = filter.priority
        && !Priorities::eq_name(row.summary.priority.as_str(), priority.as_str())
    {
        return false;
    }
    if let Some(ref tag) = filter.tag
        && !row.summary.tags.iter().any(|t| t == tag)
    {
        return false;
    }
    query_lower.is_empty() || matches_query(row, query_lower)
}

fn matches_query(row: &TaskRow, query_lower: &str) -> bool {
    row.summary
        .key
        .to_string()
        .to_lowercase()
        .contains(query_lower)
        || row.summary.title.to_lowercase().contains(query_lower)
        || row.summary.state.to_lowercase().contains(query_lower)
        || row
            .summary
            .tags
            .iter()
            .any(|tag| tag.to_lowercase().contains(query_lower))
        || row
            .summary
            .fields
            .values()
            .any(|v| render_field_value(v).to_lowercase().contains(query_lower))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cadet_core::{Dependency, FieldValue, TaskKey};
    use cadet_registry::{BackendKind, Project};
    use cadet_store_sqlite::TaskSummary;
    use std::collections::BTreeMap;

    fn cfg(transitions: &str) -> ProjectConfig {
        ProjectConfig::parse(&format!(
            "[project]\nid = \"p\"\nname = \"Proj\"\nprefix = \"PRJ\"\n\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\n\
             initial = \"todo\"\nterminal = [\"done\"]\n{transitions}"
        ))
        .unwrap()
    }

    fn row(project_id: &str, uid: &str, num: u32, title: &str, state: &str) -> TaskRow {
        let mut fields = BTreeMap::new();
        fields.insert("area".into(), FieldValue::Str(format!("zone-{num}")));
        TaskRow {
            progress: None,
            project_id: project_id.into(),
            project_name: format!("Name {project_id}"),
            project_prefix: project_id.to_ascii_uppercase(),
            backend: BackendKind::Markdown,
            summary: TaskSummary {
                uid: uid.into(),
                key: TaskKey::new(project_id.to_ascii_uppercase(), num),
                title: title.into(),
                state: state.into(),
                updated: None,
                due: None,
                priority: Priority::Normal,
                tags: Vec::new(),
                depends_on: Vec::new(),
                parent: None,
                fields,
            },
            waits: Vec::new(),
            is_eligible: true,
            eligibility_unknown: false,
            is_terminal: false,
            is_overdue: false,
            is_due_today: false,
        }
    }

    fn with_meta(
        mut row: TaskRow,
        priority: Priority,
        due: Option<&str>,
        tags: &[&str],
    ) -> TaskRow {
        row.summary.priority = priority;
        row.summary.due = due.map(str::to_string);
        row.summary.tags = tags.iter().map(|s| s.to_string()).collect();
        row
    }

    fn blocked(mut row: TaskRow) -> TaskRow {
        row.is_eligible = false;
        row.waits = vec![Dependency {
            uid: "dep".into(),
            project: None,
            key: Some("DEP-1".into()),
            title: Some("Blocker".into()),
            state: Some("todo".into()),
            reason: Some("unfinished"),
        }];
        row
    }

    fn terminal(mut row: TaskRow) -> TaskRow {
        row.is_terminal = true;
        row
    }

    fn overdue(mut row: TaskRow) -> TaskRow {
        row.is_overdue = true;
        row
    }

    fn due_today(mut row: TaskRow) -> TaskRow {
        row.is_due_today = true;
        row
    }

    fn project_snap(
        id: &str,
        tasks: Vec<TaskRow>,
        earliest_pending: Option<i64>,
    ) -> ProjectSnapshot {
        ProjectSnapshot {
            project: Project {
                id: id.into(),
                path: Some(PathBuf::from(format!("/tmp/{id}"))),
                place: None,
                backend: BackendKind::Markdown,
                url: None,
                remote_project: None,
                token_env: None,
                source: None,
                dirs: vec![],
            },
            config: Some(cfg("")),
            tasks,
            warnings: Vec::new(),
            error: None,
            lock_busy: false,
            pending_adoption: 0,
            earliest_pending_since_ms: earliest_pending,
            can_undo: false,
            reconciled_clean: true,
            known_paths: HashSet::new(),
            db_stamp: None,
            md_stamp: None,
            remote: None,
        }
    }

    fn seeded_model() -> AppModel {
        let mut model = AppModel::new(PathBuf::from("/tmp/cadet"), ThemeMode::Dark);
        let p1 = project_snap(
            "a",
            vec![
                with_meta(
                    row("a", "u1", 1, "Alpha", "todo"),
                    Priority::Normal,
                    Some("2026-08-15"),
                    &["ui"],
                ),
                overdue(blocked(with_meta(
                    row("a", "u2", 2, "Beta", "doing"),
                    Priority::High,
                    Some("2026-08-08"),
                    &["core"],
                ))),
                terminal(with_meta(
                    row("a", "u3", 3, "Gamma", "done"),
                    Priority::Low,
                    None,
                    &[],
                )),
                due_today(with_meta(
                    row("a", "u4", 4, "Delta", "archived"),
                    Priority::Normal,
                    Some("2026-08-10"),
                    &[],
                )),
            ],
            Some(10_000),
        );
        let p2 = project_snap(
            "b",
            vec![overdue(with_meta(
                row("b", "u5", 1, "Epsilon", "todo"),
                Priority::High,
                Some("2026-08-09"),
                &["ui"],
            ))],
            Some(5_000),
        );
        model.apply_workspace_snapshot(
            1,
            WorkspaceSnapshot {
                cadet_home: PathBuf::from("/tmp/cadet"),
                default_project: Some("a".into()),
                global_due_default: None,
                projects: vec![p1, p2],
                ..Default::default()
            },
        );
        model
    }

    #[test]
    fn smart_views_filter_and_sort_correctly() {
        let mut model = seeded_model();
        assert_eq!(model.smart_view_count(SmartView::Active), 4);
        assert_eq!(model.smart_view_count(SmartView::Eligible), 3);
        assert_eq!(model.smart_view_count(SmartView::Overdue), 3);
        assert_eq!(model.smart_view_count(SmartView::All), 5);

        model.nav = NavTarget::Smart(SmartView::Overdue);
        let groups = model.visible_groups();
        assert_eq!(groups.len(), 1);
        let keys: Vec<_> = groups[0]
            .tasks
            .iter()
            .map(|t| t.summary.key.to_string())
            .collect();
        assert_eq!(keys, vec!["A-2", "B-1", "A-4"]);

        model.nav = NavTarget::Smart(SmartView::Eligible);
        let eligible_uids: Vec<_> = model
            .flat_visible_tasks()
            .into_iter()
            .map(|r| r.summary.uid)
            .collect();
        assert_eq!(eligible_uids, vec!["u1", "u4", "u5"]);

        model.nav = NavTarget::Smart(SmartView::All);
        assert_eq!(model.flat_visible_tasks().len(), 5);
    }

    #[test]
    fn project_view_groups_by_workflow_order_and_respects_filters() {
        let mut model = seeded_model();
        model.nav = NavTarget::Project("a".into());
        let labels: Vec<_> = model
            .visible_groups()
            .into_iter()
            .map(|g| g.label)
            .collect();
        assert_eq!(labels, vec!["todo", "doing", "Other"]);

        model.filter.show_terminal = true;
        let labels: Vec<_> = model
            .visible_groups()
            .into_iter()
            .map(|g| g.label)
            .collect();
        assert_eq!(labels, vec!["todo", "doing", "done", "Other"]);

        model.filter.show_terminal = false;
        assert_eq!(model.flat_visible_tasks().len(), 3);
        assert!(
            model
                .flat_visible_tasks()
                .iter()
                .all(|row| !row.is_terminal)
        );

        model.filter.clear();
        model.filter.query = "zone-2".into();
        assert_eq!(model.flat_visible_tasks().len(), 1);
        assert_eq!(model.flat_visible_tasks()[0].summary.uid, "u2");

        model.filter.clear();
        model.filter.tag = Some("ui".into());
        assert_eq!(model.flat_visible_tasks()[0].summary.uid, "u1");
    }

    #[test]
    fn selection_skips_collapsed_groups_survives_renumbers_and_detail_round_trip() {
        let mut model = seeded_model();
        model.nav = NavTarget::Project("a".into());
        model.restart_selection();
        assert_eq!(model.selected_task.as_ref().unwrap().uid, "u1");

        model.toggle_group("project:a:doing");
        let next = model.select_next().unwrap();
        assert_eq!(next.uid, "u4");
        let prev = model.select_prev().unwrap();
        assert_eq!(prev.uid, "u1");

        model.push_detail(TaskRef {
            project_id: "a".into(),
            uid: "u1".into(),
            key: TaskKey::new("A", 1),
        });
        assert!(matches!(model.route, Route::Detail(_)));

        let mut renamed = model.project_snapshot("a").unwrap().clone();
        renamed.tasks[0].summary.key = TaskKey::new("A", 99);
        assert!(model.apply_project_snapshot(2, renamed));

        model.pop_detail();
        assert_eq!(model.route, Route::List);
        assert_eq!(model.selected_task.as_ref().unwrap().uid, "u1");
        assert_eq!(
            model.selected_task.as_ref().unwrap().key,
            TaskKey::new("A", 99)
        );
    }

    #[test]
    fn stale_generation_rejected_and_error_preserves_previous_tasks() {
        let mut model = seeded_model();
        let fresh = project_snap("a", vec![], None);
        assert!(model.apply_project_snapshot(5, fresh));
        assert!(model.project_snapshot("a").unwrap().tasks.is_empty());

        let stale = project_snap("a", vec![row("a", "old", 1, "Old", "todo")], None);
        assert!(!model.apply_project_snapshot(3, stale));
        assert!(model.project_snapshot("a").unwrap().tasks.is_empty());

        let restored = project_snap("a", vec![row("a", "u1", 1, "Keep", "todo")], Some(2_000));
        assert!(model.apply_project_snapshot(6, restored));

        let mut errored = project_snap("a", vec![], None);
        errored.error = Some("transient io error".into());
        errored.warnings = vec!["disk busy".into()];
        assert!(model.apply_project_snapshot(7, errored));

        let current = model.project_snapshot("a").unwrap();
        assert_eq!(current.tasks.len(), 1);
        assert_eq!(current.tasks[0].summary.title, "Keep");
        assert_eq!(current.error.as_deref(), Some("transient io error"));
        assert!(!current.reconciled_clean);
        assert_eq!(current.earliest_pending_since_ms, Some(2_000));
    }

    #[test]
    fn allowed_transitions_respect_workflow_config() {
        let open_cfg = cfg("");
        assert_eq!(
            allowed_transitions(&open_cfg, "todo"),
            vec!["todo", "doing", "done"]
        );

        let restricted_cfg =
            cfg("[workflow.transitions]\ntodo = [\"doing\"]\ndoing = [\"done\"]\ndone = []");
        assert_eq!(allowed_transitions(&restricted_cfg, "todo"), vec!["doing"]);
        assert!(allowed_transitions(&restricted_cfg, "done").is_empty());
    }

    #[test]
    fn workspace_snapshot_clears_removed_project_detail_and_search_folds_unicode() {
        let mut model = seeded_model();
        model.nav = NavTarget::Project("b".into());
        model.next_project_gen("b");
        model.push_detail(TaskRef {
            project_id: "b".into(),
            uid: "u5".into(),
            key: TaskKey::new("B", 1),
        });
        model.active_detail = Some(TaskDetailData {
            hierarchy: Default::default(),
            parent_support: Some(true),
            project: model.project_snapshot("b").unwrap().project.clone(),
            binding: None,
            token_fingerprint: None,
            outbox_target: None,
            config: cfg(""),
            task: cadet_core::Task {
                uid: cadet_core::TaskUid::generate(),
                key: TaskKey::new("B", 1),
                title: "Epsilon".into(),
                state: "todo".into(),
                created: jiff::Timestamp::UNIX_EPOCH,
                updated: jiff::Timestamp::UNIX_EPOCH,
                due: None,
                priority: Priority::Normal,
                tags: Vec::new(),
                renumbered_from: None,
                possible_duplicate_of: None,
                depends_on: Vec::new(),
                parent: None,
                fields: BTreeMap::new(),
                body: String::new(),
            },
            dependencies: Vec::new(),
            file_path: None,
            revision: cadet_core::Revision::from_raw("rev"),
            can_undo: false,
        });

        let only_a = project_snap("a", vec![row("a", "u1", 1, "Café Übung", "todo")], None);
        assert!(model.apply_workspace_snapshot(
            2,
            WorkspaceSnapshot {
                cadet_home: PathBuf::from("/tmp/cadet"),
                default_project: Some("a".into()),
                global_due_default: None,
                projects: vec![only_a],
                ..Default::default()
            },
        ));
        assert_eq!(model.nav, NavTarget::Smart(SmartView::Active));
        assert_eq!(model.route, Route::List);
        assert!(model.active_detail.is_none());
        assert!(!model.project_gens.contains_key("b"));

        model.filter.query = "café".into();
        assert_eq!(model.flat_visible_tasks().len(), 1);
        model.filter.query = "übung".into();
        assert_eq!(model.flat_visible_tasks().len(), 1);

        model.filter.clear();
        model.filter.show_terminal = true;
        model.nav = NavTarget::Smart(SmartView::Active);
        assert!(!model.is_filter_active());
        model.filter.priority = Some(Priority::High);
        assert!(model.is_filter_active());
        model.filter.clear();
        model.filter.show_terminal = true;
        model.nav = NavTarget::Project("a".into());
        assert!(model.is_filter_active());
    }

    #[test]
    fn cross_project_overdue_orders_by_distance_from_each_projects_default() {
        let mut model = AppModel::new(PathBuf::from("/tmp/cadet"), ThemeMode::Dark);
        let cfg_four = cfg(
            "[priorities]\nvalues = [\"Höchste\", \"high\", \"normal\", \"low\"]\ndefault = \"normal\"\n",
        );
        let cfg_three = cfg("");

        let mut p_zeta = project_snap(
            "zeta",
            vec![
                {
                    let mut r = row("zeta", "z1", 1, "Zeta high", "todo");
                    r.summary.due = Some("2026-08-01".into());
                    r.summary.priority = Priority::High;
                    r.is_overdue = true;
                    r
                },
                {
                    let mut r = row("zeta", "z2", 2, "Zeta top", "todo");
                    r.summary.due = Some("2026-08-01".into());
                    r.summary.priority = Priority::from("Höchste");
                    r.is_overdue = true;
                    r
                },
            ],
            None,
        );
        p_zeta.config = Some(cfg_four);

        let mut p_alpha = project_snap(
            "alpha",
            vec![{
                let mut r = row("alpha", "a1", 1, "Alpha high", "todo");
                r.summary.due = Some("2026-08-01".into());
                r.summary.priority = Priority::High;
                r.is_overdue = true;
                r
            }],
            None,
        );
        p_alpha.config = Some(cfg_three);

        assert!(model.apply_workspace_snapshot(
            1,
            WorkspaceSnapshot {
                cadet_home: PathBuf::from("/tmp/cadet"),
                default_project: Some("zeta".into()),
                global_due_default: None,
                projects: vec![p_zeta, p_alpha],
                ..Default::default()
            },
        ));

        model.nav = NavTarget::Smart(SmartView::Overdue);
        // ZETA-2 (rank -2) must sort before ALPHA-1 and ZETA-1 (both rank -1), which tie-break by key (ALPHA-1 < ZETA-1).
        let keys: Vec<String> = model
            .flat_visible_tasks()
            .into_iter()
            .map(|r| r.summary.key.to_string())
            .collect();
        assert_eq!(keys, vec!["ZETA-2", "ALPHA-1", "ZETA-1"]);

        let avail_smart: Vec<String> = model
            .available_priorities()
            .into_iter()
            .map(|p| p.as_str().to_string())
            .collect();
        assert_eq!(avail_smart, vec!["Höchste", "high", "normal", "low"]);

        // Unicode case-insensitive priority filter matches `Höchste` when filtering for `HÖCHSTE`.
        model.filter.priority = Some(Priority::from("HÖCHSTE"));
        let filtered_keys: Vec<String> = model
            .flat_visible_tasks()
            .into_iter()
            .map(|r| r.summary.key.to_string())
            .collect();
        assert_eq!(filtered_keys, vec!["ZETA-2"]);

        model.filter.priority = None;
        model.nav = NavTarget::Project("alpha".into());
        let avail_alpha: Vec<String> = model
            .available_priorities()
            .into_iter()
            .map(|p| p.as_str().to_string())
            .collect();
        assert_eq!(avail_alpha, vec!["high", "normal", "low"]);
    }

    #[test]
    fn merge_error_snapshot_takes_incoming_db_stamp_including_none() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("p.db");
        let cfg_path = dir.path().join("p.toml");
        std::fs::write(&db, b"one").unwrap();
        std::fs::write(&cfg_path, "v = 1\n").unwrap();
        let stamp_one = crate::db_stamp::DbStamp::read(&db, &cfg_path);

        std::fs::write(&cfg_path, "v = 2 (broken\n").unwrap();
        let stamp_two = crate::db_stamp::DbStamp::read(&db, &cfg_path);
        assert_ne!(stamp_one, stamp_two);

        let mut prev = project_snap("a", vec![row("a", "u1", 1, "Keep", "todo")], None);
        prev.db_stamp = Some(stamp_one);

        let mut incoming_some = project_snap("a", vec![], None);
        incoming_some.error = Some("bad toml".into());
        incoming_some.db_stamp = Some(stamp_two.clone());
        let merged = merge_error_snapshot(prev, incoming_some);
        assert_eq!(merged.db_stamp, Some(stamp_two));
        assert_eq!(merged.tasks.len(), 1);

        let mut incoming_none = project_snap("a", vec![], None);
        incoming_none.error = Some("locked".into());
        incoming_none.lock_busy = true;
        incoming_none.db_stamp = None;
        let merged_none = merge_error_snapshot(merged, incoming_none);
        assert_eq!(merged_none.db_stamp, None);
        assert!(merged_none.lock_busy);
    }

    #[test]
    fn merge_error_snapshot_takes_incoming_md_stamp_including_none() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let cfg_path = root.join("project.toml");
        std::fs::write(&cfg_path, "[project]\nid = \"a\"\n").unwrap();
        let stamp_one = std::sync::Arc::new(crate::markdown_stamp::MarkdownStamp::read(root));

        std::fs::write(&cfg_path, "[project\nbroken = true\n").unwrap();
        let stamp_two = std::sync::Arc::new(crate::markdown_stamp::MarkdownStamp::read(root));
        assert_ne!(stamp_one, stamp_two);

        let mut prev = project_snap("a", vec![row("a", "u1", 1, "Keep", "todo")], None);
        prev.md_stamp = Some(stamp_one);

        let mut incoming_some = project_snap("a", vec![], None);
        incoming_some.error = Some("bad toml".into());
        incoming_some.md_stamp = Some(std::sync::Arc::clone(&stamp_two));
        let merged = merge_error_snapshot(prev, incoming_some);
        assert_eq!(merged.md_stamp, Some(stamp_two));
        assert_eq!(merged.tasks.len(), 1);

        let mut incoming_none = project_snap("a", vec![], None);
        incoming_none.error = Some("locked".into());
        incoming_none.lock_busy = true;
        incoming_none.md_stamp = None;
        let merged_none = merge_error_snapshot(merged, incoming_none);
        assert_eq!(merged_none.md_stamp, None);
        assert!(merged_none.lock_busy);
    }

    #[test]
    fn apply_project_snapshot_does_not_resurrect_removed_project() {
        let mut model = seeded_model();
        assert!(model.project_snapshot("a").is_some());

        assert!(model.apply_workspace_snapshot(
            2,
            WorkspaceSnapshot {
                cadet_home: PathBuf::from("/tmp/cadet"),
                projects: vec![],
                ..Default::default()
            },
        ));
        assert!(model.project_snapshot("a").is_none());

        let late = project_snap("a", vec![row("a", "u9", 9, "Ghost", "todo")], None);
        assert!(!model.apply_project_snapshot(99, late));
        assert!(model.project_snapshot("a").is_none());
        assert!(!model.project_gens.contains_key("a"));
    }

    #[test]
    fn apply_queued_projection_rejects_stale_account_at_same_url_and_accepts_matching_fresh_result()
    {
        let remote_source_snap = |binding: &str,
                                  synced_ms: i64,
                                  storage: Option<cadet_sources::StorageKind>,
                                  capabilities: SourceCapabilities,
                                  title: &str| {
            let mut snap = project_snap(
                "ext/work",
                vec![row("ext/work", "u1", 1, title, "todo")],
                None,
            );
            snap.project = Project {
                id: "ext/work".into(),
                path: None,
                place: None,
                backend: BackendKind::Remote,
                url: Some("https://shared.example".into()),
                remote_project: Some("work".into()),
                token_env: None,
                source: Some("ext".into()),
                dirs: Vec::new(),
            };
            snap.remote = Some(crate::remote::RemoteState {
                queue: crate::service::TaskQueue::default(),
                outbox_target: None,
                names: cadet_sources::ProjectNames::default(),
                synced_ms: Some(synced_ms),
                listed: true,
                storage,
                access: ProjectAccess::Listed,
                capabilities,
                binding: Some(binding.into()),
                token_fingerprint: None,
                problem: None,
            });
            snap
        };

        let binding_a = "v1:account:multi:https://shared.example:acct-a";
        let binding_b = "v1:account:multi:https://shared.example:acct-b";
        let acct_a = remote_source_snap(
            binding_a,
            100,
            Some(cadet_sources::StorageKind::Markdown),
            SourceCapabilities::full(),
            "Alice task",
        );
        let acct_b = remote_source_snap(
            binding_b,
            150,
            Some(cadet_sources::StorageKind::Sqlite),
            SourceCapabilities::read_only(),
            "Bob task",
        );
        assert_eq!(acct_a.project.location(), acct_b.project.location());

        let mut model = AppModel::new(PathBuf::from("/tmp/cadet"), ThemeMode::Dark);
        assert!(model.apply_workspace_snapshot(
            1,
            WorkspaceSnapshot {
                cadet_home: PathBuf::from("/tmp/cadet"),
                projects: vec![acct_a],
                ..Default::default()
            },
        ));
        assert!(model.apply_workspace_snapshot(
            2,
            WorkspaceSnapshot {
                cadet_home: PathBuf::from("/tmp/cadet"),
                projects: vec![acct_b],
                ..Default::default()
            },
        ));

        let stale_acct_a = remote_source_snap(
            binding_a,
            200,
            Some(cadet_sources::StorageKind::Markdown),
            SourceCapabilities::full(),
            "Alice stale queued task",
        );
        assert!(!model.apply_queued_projection(stale_acct_a));
        let after_reject = model.project_snapshot("ext/work").unwrap();
        assert_eq!(after_reject.tasks[0].summary.title, "Bob task");
        let after_reject_remote = after_reject.remote.as_ref().unwrap();
        assert_eq!(after_reject_remote.binding.as_deref(), Some(binding_b));
        assert_eq!(after_reject_remote.synced_ms, Some(150));
        assert_eq!(
            after_reject_remote.storage,
            Some(cadet_sources::StorageKind::Sqlite)
        );
        assert_eq!(
            after_reject_remote.capabilities,
            SourceCapabilities::read_only()
        );

        let fresh_acct_b = remote_source_snap(
            binding_b,
            250,
            None,
            SourceCapabilities::read_only(),
            "Bob fresh queued task",
        );
        assert!(model.apply_queued_projection(fresh_acct_b));
        let after_accept = model.project_snapshot("ext/work").unwrap();
        assert_eq!(after_accept.tasks[0].summary.title, "Bob fresh queued task");
        let after_accept_remote = after_accept.remote.as_ref().unwrap();
        assert_eq!(after_accept_remote.binding.as_deref(), Some(binding_b));
        assert_eq!(after_accept_remote.synced_ms, Some(250));
        assert_eq!(
            after_accept_remote.storage,
            Some(cadet_sources::StorageKind::Sqlite)
        );
        assert_eq!(
            after_accept_remote.capabilities,
            SourceCapabilities::read_only()
        );
    }

    #[test]
    fn merge_cached_preserves_newer_snapshot_queue_and_adopts_changed_queue_at_same_sync_time() {
        let dir = tempfile::tempdir().unwrap();
        let reg = cadet_registry::Registry::load_from(dir.path().to_path_buf()).unwrap();
        let project = Project {
            id: "team/work".into(),
            backend: BackendKind::Remote,
            url: Some("http://127.0.0.1:18080".into()),
            remote_project: Some("work".into()),
            path: None,
            place: None,
            token_env: None,
            source: Some("team".into()),
            dirs: vec![],
        };
        let alice = cadet_sources::outbox::target_for_identity(&project, Some("alice")).unwrap();
        let bob = cadet_sources::outbox::target_for_identity(&project, Some("bob")).unwrap();
        let names = cadet_sources::ProjectNames::new(&reg, &project.id);

        let snap = |title: &str, synced_ms: Option<i64>, queue: crate::service::TaskQueue| {
            let outbox_target = queue.target().cloned();
            ProjectSnapshot {
                project: project.clone(),
                config: Some(cfg("")),
                tasks: vec![row("team/work", "u1", 1, title, "todo")],
                warnings: vec![],
                error: None,
                lock_busy: false,
                pending_adoption: 0,
                earliest_pending_since_ms: None,
                can_undo: false,
                reconciled_clean: true,
                known_paths: Default::default(),
                db_stamp: None,
                md_stamp: None,
                remote: Some(crate::remote::RemoteState {
                    queue,
                    outbox_target,
                    names: names.clone(),
                    synced_ms,
                    listed: true,
                    storage: None,
                    access: ProjectAccess::Listed,
                    capabilities: SourceCapabilities::full(),
                    binding: None,
                    token_fingerprint: None,
                    problem: None,
                }),
            }
        };

        let newer_bob = snap(
            "Bob task",
            Some(200),
            crate::service::TaskQueue::test_ready(bob.clone()),
        );
        let stale_alice = snap(
            "Alice task",
            Some(100),
            crate::service::TaskQueue::test_ready(alice.clone()),
        );
        let merged = merge_cached(&newer_bob, stale_alice, false);
        assert_eq!(merged.tasks[0].summary.title, "Bob task");
        assert_eq!(
            merged.remote.as_ref().and_then(|r| r.queue.target()),
            Some(&bob)
        );
        assert_eq!(merged.outbox_target().as_ref(), Some(&bob));

        let stale_unknown = snap("Alice task", Some(100), crate::service::TaskQueue::Unknown);
        let merged_unknown = merge_cached(&newer_bob, stale_unknown, false);
        assert_eq!(merged_unknown.tasks[0].summary.title, "Bob task");
        assert_eq!(
            merged_unknown
                .remote
                .as_ref()
                .and_then(|r| r.queue.target()),
            Some(&bob)
        );
        assert_eq!(merged_unknown.outbox_target().as_ref(), Some(&bob));

        let prev_alice = snap(
            "Alice task",
            Some(200),
            crate::service::TaskQueue::test_ready(alice.clone()),
        );
        let cleared_same_ts = snap("Alice task", Some(200), crate::service::TaskQueue::Unknown);
        let merged_cleared = merge_cached(&prev_alice, cleared_same_ts, false);
        assert_eq!(merged_cleared.outbox_target(), None);
        assert_eq!(
            merged_cleared.remote.unwrap().queue,
            crate::service::TaskQueue::Unknown
        );
        assert!(!merged_cleared.can_undo);

        let mut prev_undoable = snap(
            "Alice task",
            Some(100),
            crate::service::TaskQueue::test_ready(alice.clone()),
        );
        prev_undoable.can_undo = true;
        let newer_same_target = snap(
            "Alice synced",
            Some(200),
            crate::service::TaskQueue::test_ready(alice),
        );
        let merged_keep = merge_cached(&prev_undoable, newer_same_target, false);
        assert!(merged_keep.can_undo);
        let newer_other_target = snap(
            "Bob synced",
            Some(200),
            crate::service::TaskQueue::test_ready(bob),
        );
        let merged_reset = merge_cached(&prev_undoable, newer_other_target, false);
        assert!(!merged_reset.can_undo);
    }

    #[test]
    fn undo_block_requires_online_and_no_waiting_queue_even_when_edit_block_allows_queuing() {
        let dir = tempfile::tempdir().unwrap();
        let reg = cadet_registry::Registry::load_from(dir.path().to_path_buf()).unwrap();
        let project = Project {
            id: "team/work".into(),
            backend: BackendKind::Remote,
            url: Some("http://127.0.0.1:18080".into()),
            remote_project: Some("work".into()),
            path: None,
            place: None,
            token_env: None,
            source: Some("team".into()),
            dirs: vec![],
        };
        let alice = cadet_sources::outbox::target_for_identity(&project, Some("alice")).unwrap();
        let mut model = AppModel::new(dir.path().to_path_buf(), ThemeMode::Dark);
        model.snapshot.projects.push(ProjectSnapshot {
            project: project.clone(),
            config: Some(cfg("")),
            tasks: vec![],
            warnings: vec![],
            error: None,
            lock_busy: false,
            pending_adoption: 0,
            earliest_pending_since_ms: None,
            can_undo: true,
            reconciled_clean: true,
            known_paths: Default::default(),
            db_stamp: None,
            md_stamp: None,
            remote: Some(crate::remote::RemoteState {
                queue: crate::service::TaskQueue::test_ready(alice.clone()),
                outbox_target: Some(alice.clone()),
                names: cadet_sources::ProjectNames::new(&reg, &project.id),
                synced_ms: Some(100),
                listed: true,
                storage: None,
                access: ProjectAccess::Listed,
                capabilities: SourceCapabilities::full(),
                binding: None,
                token_fingerprint: None,
                problem: None,
            }),
        });

        assert_eq!(model.edit_block("team/work"), None);
        assert_eq!(model.undo_block("team/work"), None);
        assert_eq!(model.undo_block("unloaded-local"), None);

        model.snapshot.projects[0].remote.as_mut().unwrap().problem = Some(
            crate::remote::RemoteProblem::new(crate::remote::ProblemKind::Unreachable, "offline"),
        );
        assert_eq!(model.edit_block("team/work"), None);
        assert!(model.undo_block("team/work").is_some());

        model.snapshot.projects[0].remote.as_mut().unwrap().problem = None;
        let queue = cadet_app::outbox::Outbox::open(dir.path()).unwrap();
        queue
            .enqueue(
                &alice,
                cadet_app::outbox::TaskChange::create(cadet_core::Task {
                    uid: cadet_core::TaskUid::generate(),
                    key: cadet_core::TaskKey::new("WRK", 0),
                    title: "Queued".into(),
                    state: "todo".into(),
                    created: jiff::Timestamp::UNIX_EPOCH,
                    updated: jiff::Timestamp::UNIX_EPOCH,
                    due: None,
                    priority: Priority::Normal,
                    tags: vec![],
                    renumbered_from: None,
                    possible_duplicate_of: None,
                    depends_on: vec![],
                    parent: None,
                    fields: Default::default(),
                    body: String::new(),
                }),
            )
            .unwrap();
        let waiting = queue.waiting_changes().unwrap();
        model.sync_status.waiting = std::sync::Arc::from(waiting.clone());
        assert_eq!(model.edit_block("team/work"), None);
        assert!(
            model
                .undo_block("team/work")
                .is_some_and(|msg| msg.contains("queued changes"))
        );

        model.sync_status.waiting = std::sync::Arc::from([]);
        model.sync_status.problems = std::sync::Arc::from([cadet_app::outbox::OutboxProblem {
            id: waiting[0].id.clone(),
            project: alice,
            change: waiting[0].change.clone(),
            reason: "conflict".into(),
            retry_action: None,
        }]);
        assert_eq!(model.edit_block("team/work"), None);
        assert!(
            model
                .undo_block("team/work")
                .is_some_and(|msg| msg.contains("Task sync"))
        );
    }

    #[test]
    fn merge_cached_disables_ready_queue_when_older_incoming_drops_outbox_capability() {
        let dir = tempfile::tempdir().unwrap();
        let reg = cadet_registry::Registry::load_from(dir.path().to_path_buf()).unwrap();
        let project = Project {
            id: "team/work".into(),
            backend: BackendKind::Remote,
            url: Some("http://127.0.0.1:18080".into()),
            remote_project: Some("work".into()),
            path: None,
            place: None,
            token_env: None,
            source: Some("team".into()),
            dirs: vec![],
        };
        let alice = cadet_sources::outbox::target_for_identity(&project, Some("alice")).unwrap();
        let bob = cadet_sources::outbox::target_for_identity(&project, Some("bob")).unwrap();
        let names = cadet_sources::ProjectNames::new(&reg, &project.id);
        let binding = Some("v1:account:cadet:http://127.0.0.1:18080".to_string());
        let direct_only = SourceCapabilities {
            outbox: false,
            ..SourceCapabilities::full()
        };

        let make_snap = |title: &str,
                         synced_ms: Option<i64>,
                         queue: crate::service::TaskQueue,
                         capabilities: SourceCapabilities| {
            let outbox_target = capabilities
                .supports(Capability::Outbox)
                .then(|| queue.target().cloned())
                .flatten();
            ProjectSnapshot {
                project: project.clone(),
                config: Some(cfg("")),
                tasks: vec![row("team/work", "u1", 1, title, "todo")],
                warnings: vec![],
                error: None,
                lock_busy: false,
                pending_adoption: 0,
                earliest_pending_since_ms: None,
                can_undo: false,
                reconciled_clean: true,
                known_paths: Default::default(),
                db_stamp: None,
                md_stamp: None,
                remote: Some(crate::remote::RemoteState {
                    queue,
                    outbox_target,
                    names: names.clone(),
                    synced_ms,
                    listed: true,
                    storage: None,
                    access: ProjectAccess::Listed,
                    capabilities,
                    binding: binding.clone(),
                    token_fingerprint: None,
                    problem: None,
                }),
            }
        };

        let mut newer_bob = make_snap(
            "Bob newer task",
            Some(200),
            crate::service::TaskQueue::test_ready(bob.clone()),
            SourceCapabilities::full(),
        );
        newer_bob.can_undo = true;
        let older_no_outbox = make_snap(
            "Older cached task",
            Some(100),
            crate::service::TaskQueue::Unsupported,
            direct_only,
        );

        let merged = merge_cached(&newer_bob, older_no_outbox, false);
        assert_eq!(merged.tasks[0].summary.title, "Bob newer task");
        assert!(merged.can_undo);
        let merged_remote = merged.remote.as_ref().unwrap();
        assert_eq!(merged_remote.synced_ms, Some(200));
        assert_eq!(merged_remote.capabilities, direct_only);
        assert_eq!(merged_remote.queue, crate::service::TaskQueue::Unsupported);
        assert!(!merged_remote.queue.enabled());
        assert_eq!(merged_remote.queue.target(), None);
        assert_eq!(merged_remote.outbox_target, None);
        assert_eq!(merged.outbox_target(), None);

        let state_only = SourceCapabilities {
            change_state: true,
            ..SourceCapabilities::read_only()
        };
        let older_state_only = make_snap(
            "Older restricted task",
            Some(100),
            crate::service::TaskQueue::Unsupported,
            state_only,
        );
        let merged_restricted = merge_cached(&newer_bob, older_state_only, false);
        assert_eq!(merged_restricted.tasks[0].summary.title, "Bob newer task");
        assert!(!merged_restricted.can_undo);
        assert_eq!(
            merged_restricted.remote.as_ref().unwrap().queue,
            crate::service::TaskQueue::Unsupported
        );

        let queue = cadet_app::outbox::Outbox::open(dir.path()).unwrap();
        queue
            .enqueue(
                &bob,
                cadet_app::outbox::TaskChange::create(cadet_core::Task {
                    uid: cadet_core::TaskUid::generate(),
                    key: cadet_core::TaskKey::new("WRK", 0),
                    title: "Bob waiting change".into(),
                    state: "todo".into(),
                    created: jiff::Timestamp::UNIX_EPOCH,
                    updated: jiff::Timestamp::UNIX_EPOCH,
                    due: None,
                    priority: Priority::Normal,
                    tags: vec![],
                    renumbered_from: None,
                    possible_duplicate_of: None,
                    depends_on: vec![],
                    parent: None,
                    fields: Default::default(),
                    body: String::new(),
                }),
            )
            .unwrap();
        let mut model = AppModel::new(dir.path().to_path_buf(), ThemeMode::Dark);
        model.sync_status.waiting = std::sync::Arc::from(queue.waiting_changes().unwrap());
        model.snapshot.projects.push(merged.clone());
        assert_eq!(model.edit_block("team/work"), None);
        assert_eq!(
            crate::views::sync::project_waiting_summary(&model, &merged),
            None
        );

        let older_alice_with_outbox = make_snap(
            "Older alice task",
            Some(100),
            crate::service::TaskQueue::test_ready(alice),
            SourceCapabilities::full(),
        );
        let preserved = merge_cached(&newer_bob, older_alice_with_outbox, false);
        assert_eq!(preserved.tasks[0].summary.title, "Bob newer task");
        let preserved_remote = preserved.remote.as_ref().unwrap();
        assert_eq!(preserved_remote.synced_ms, Some(200));
        assert!(preserved_remote.queue.enabled());
        assert_eq!(preserved_remote.queue.target(), Some(&bob));
        assert_eq!(preserved_remote.outbox_target.as_ref(), Some(&bob));
        assert_eq!(preserved.outbox_target().as_ref(), Some(&bob));
    }

    fn remote_snap(id: &str, capabilities: SourceCapabilities) -> ProjectSnapshot {
        ProjectSnapshot {
            project: Project {
                id: id.into(),
                path: None,
                place: None,
                backend: BackendKind::Remote,
                url: Some("http://127.0.0.1:18080".into()),
                remote_project: Some("work".into()),
                token_env: None,
                source: Some("team".into()),
                dirs: vec![],
            },
            config: Some(cfg("")),
            tasks: vec![row(id, "u1", 1, "Remote task", "todo")],
            warnings: vec![],
            error: None,
            lock_busy: false,
            pending_adoption: 0,
            earliest_pending_since_ms: None,
            can_undo: false,
            reconciled_clean: true,
            known_paths: Default::default(),
            db_stamp: None,
            md_stamp: None,
            remote: Some(crate::remote::RemoteState {
                queue: crate::service::TaskQueue::Unsupported,
                outbox_target: None,
                names: cadet_sources::ProjectNames::default(),
                synced_ms: Some(100),
                listed: true,
                storage: None,
                access: ProjectAccess::Listed,
                capabilities,
                binding: None,
                token_fingerprint: None,
                problem: None,
            }),
        }
    }

    fn rights_model(projects: Vec<ProjectSnapshot>) -> AppModel {
        let mut model = AppModel::new(PathBuf::from("/tmp/cadet"), ThemeMode::Dark);
        model.apply_workspace_snapshot(
            1,
            WorkspaceSnapshot {
                cadet_home: PathBuf::from("/tmp/cadet"),
                projects,
                ..Default::default()
            },
        );
        model
    }

    #[test]
    fn detail_rights_follow_each_capability_and_the_edit_block() {
        let title_only = SourceCapabilities {
            edit_title: true,
            ..SourceCapabilities::read_only()
        };
        let desc_only = SourceCapabilities {
            edit_description: true,
            ..SourceCapabilities::read_only()
        };
        let title_and_desc = SourceCapabilities {
            edit_title: true,
            edit_description: true,
            ..SourceCapabilities::read_only()
        };
        let priority_only = SourceCapabilities {
            edit_priority: true,
            ..SourceCapabilities::read_only()
        };
        let tags_only = SourceCapabilities {
            edit_tags: true,
            ..SourceCapabilities::read_only()
        };
        let create_only = SourceCapabilities {
            create: true,
            ..SourceCapabilities::read_only()
        };
        let parent_only = SourceCapabilities {
            change_parent: true,
            ..SourceCapabilities::read_only()
        };

        let mut model = rights_model(vec![
            project_snap("own", vec![], None),
            remote_snap("title/work", title_only),
            remote_snap("desc/work", desc_only),
            remote_snap("both/work", title_and_desc),
            remote_snap("priority/work", priority_only),
            remote_snap("tags/work", tags_only),
            remote_snap("ro/work", SourceCapabilities::read_only()),
            remote_snap("create/work", create_only),
            remote_snap("parent/work", parent_only),
        ]);

        assert_eq!(
            model.detail_rights("own"),
            DetailRights {
                title: true,
                description: true,
                priority: true,
                tags: true,
                edit: true,
                state: true,
                delete: true,
                parent: true,
                dependencies: true,
                create: true,
            }
        );
        assert_eq!(
            model.detail_rights("title/work"),
            DetailRights {
                title: true,
                ..DetailRights::NONE
            }
        );
        assert_eq!(
            model.detail_rights("desc/work"),
            DetailRights {
                description: true,
                ..DetailRights::NONE
            }
        );
        assert_eq!(
            model.detail_rights("both/work"),
            DetailRights {
                title: true,
                description: true,
                ..DetailRights::NONE
            }
        );
        assert_eq!(
            model.detail_rights("priority/work"),
            DetailRights {
                priority: true,
                ..DetailRights::NONE
            }
        );
        assert_eq!(
            model.detail_rights("tags/work"),
            DetailRights {
                tags: true,
                ..DetailRights::NONE
            }
        );
        assert_eq!(model.detail_rights("ro/work"), DetailRights::NONE);
        assert_eq!(
            model.detail_rights("create/work"),
            DetailRights {
                create: true,
                ..DetailRights::NONE
            }
        );
        assert_eq!(
            model.detail_rights("parent/work"),
            DetailRights {
                parent: true,
                ..DetailRights::NONE
            }
        );

        let queue_down = crate::service::TaskQueue::Unavailable("queue is down".into());
        let mut unavailable = remote_snap("down/work", SourceCapabilities::full());
        unavailable.remote.as_mut().unwrap().queue = queue_down;
        model.snapshot.projects.push(unavailable);
        assert_eq!(model.detail_rights("down/work"), DetailRights::NONE);
    }
}
