use crate::remote::{ProblemKind, RemoteProblem};
use crate::service::{
    CadetService, ServiceError, UndoAnswer, WorkerCommand, WorkerEvent, WorkspaceSnapshot,
    execute_command,
};
use crate::state::OwnChange;
use cadet_core::State;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const REMOVAL_WAIT: Duration = Duration::from_secs(45);
const CLOSING_WAITS: ClosingWaits = ClosingWaits {
    source: Duration::from_secs(2),
    local: Duration::from_secs(15),
};

// How long closing holds on for changes that are on their way.
struct ClosingWaits {
    source: Duration,
    local: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerEnqueue {
    Enqueued,
    Coalesced,
    Shutdown,
}

// Local projects share one thread. Every source has its own, so one that does not answer keeps
// nothing else waiting. Settings are checked apart from the source they are meant to repair.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Lane {
    Local,
    Settings,
    // Asks a source what it serves, while a request about one project may still hang.
    Listing(String),
    Source(String),
    Project(String),
}

impl WorkerCommand {
    pub(crate) fn project_id(&self) -> Option<&str> {
        match self {
            Self::RefreshProject { project_id, .. }
            | Self::RefreshCachedEligibility { project_id }
            | Self::LoadDetail { project_id, .. }
            | Self::CreateTask { project_id, .. }
            | Self::UpdateTask { project_id, .. }
            | Self::ChangeTask { project_id, .. }
            | Self::MoveTask { project_id, .. }
            | Self::CompleteTask { project_id, .. }
            | Self::DeleteTask { project_id, .. }
            | Self::AddDependency { project_id, .. }
            | Self::RemoveDependency { project_id, .. }
            | Self::UndoProject { project_id, .. }
            | Self::AdoptPending { project_id, .. }
            | Self::PrepareExternalEdit { project_id, .. }
            | Self::MergeExternalEdit { project_id, .. } => Some(project_id),
            Self::RefreshWorkspace { .. }
            | Self::RefreshSource { .. }
            | Self::SaveSource { .. }
            | Self::RemoveSource(_) => None,
        }
    }

    pub(crate) fn is_write(&self) -> bool {
        matches!(
            self,
            Self::CreateTask { .. }
                | Self::UpdateTask { .. }
                | Self::ChangeTask { .. }
                | Self::MoveTask { .. }
                | Self::CompleteTask { .. }
                | Self::DeleteTask { .. }
                | Self::AddDependency { .. }
                | Self::RemoveDependency { .. }
                | Self::UndoProject { .. }
                | Self::AdoptPending { .. }
                | Self::MergeExternalEdit { .. }
                | Self::SaveSource { .. }
                | Self::RemoveSource(_)
        )
    }

    // The task whose stored copy will differ after this. A save of the open page is not listed: the
    // window follows those one by one.
    pub(crate) fn changed_task(&self) -> Option<(String, String)> {
        match self {
            Self::ChangeTask {
                project_id, uid, ..
            }
            | Self::MoveTask {
                project_id, uid, ..
            }
            | Self::CompleteTask {
                project_id, uid, ..
            }
            | Self::DeleteTask {
                project_id, uid, ..
            }
            | Self::AddDependency {
                project_id, uid, ..
            }
            | Self::RemoveDependency {
                project_id, uid, ..
            } => Some((project_id.clone(), uid.clone())),
            _ => None,
        }
    }

    // The answer to a command that is not going to be tried.
    fn refused(self, problem: &RemoteProblem) -> Option<WorkerEvent> {
        let err = || ServiceError::Remote {
            problem: problem.clone(),
            may_be_saved: false,
        };
        Some(match self {
            Self::RefreshProject {
                project_id,
                generation,
                ..
            } => WorkerEvent::ProjectLoaded {
                project_id,
                generation,
                result: Err(err()),
            },
            Self::RefreshCachedEligibility { project_id } => WorkerEvent::EligibilityRefreshed {
                project_id,
                result: Err(err()),
            },
            Self::LoadDetail {
                project_id,
                uid,
                generation,
                cached,
            } => WorkerEvent::DetailLoaded {
                project_id,
                uid,
                generation,
                cached,
                result: Err(err()),
            },
            Self::CreateTask {
                project_id,
                generation,
                ..
            } => WorkerEvent::TaskCreated {
                project_id,
                generation,
                result: Err(err()),
            },
            Self::UpdateTask {
                project_id,
                uid,
                detail_generation,
                project_generation,
                ..
            } => WorkerEvent::TaskUpdated {
                project_id,
                uid,
                detail_generation,
                project_generation,
                result: Err(err()),
            },
            Self::ChangeTask {
                project_id,
                uid,
                project_generation,
                ..
            } => WorkerEvent::TaskUpdated {
                project_id,
                uid,
                detail_generation: None,
                project_generation,
                result: Err(err()),
            },
            Self::MoveTask {
                project_id,
                uid,
                generation,
                ..
            }
            | Self::CompleteTask {
                project_id,
                uid,
                generation,
                ..
            } => WorkerEvent::TaskMoved {
                project_id,
                uid,
                generation,
                result: Err(err()),
            },
            Self::DeleteTask {
                project_id,
                uid,
                generation,
                ..
            } => WorkerEvent::TaskDeleted {
                project_id,
                uid,
                generation,
                result: Err(err()),
            },
            Self::AddDependency {
                project_id,
                uid,
                detail_generation,
                project_generation,
                ..
            }
            | Self::RemoveDependency {
                project_id,
                uid,
                detail_generation,
                project_generation,
                ..
            } => WorkerEvent::DependencyChanged {
                project_id,
                uid,
                detail_generation,
                project_generation,
                result: Err(err()),
            },
            Self::RefreshSource { name, .. } => WorkerEvent::SourceRefreshed {
                name,
                requested: true,
                result: Err(problem.clone()),
            },
            Self::UndoProject {
                project_id,
                generation,
                ..
            } => WorkerEvent::ProjectUndone {
                project_id,
                generation,
                result: Err(err()),
            },
            Self::AdoptPending {
                project_id,
                generation,
                ..
            } => WorkerEvent::PendingAdopted {
                project_id,
                generation,
                result: Err(err()),
            },
            Self::PrepareExternalEdit {
                project_id, uid, ..
            } => WorkerEvent::ExternalEditPrepared {
                project_id,
                uid,
                result: Err(err()),
            },
            Self::MergeExternalEdit {
                draft_path,
                project_id,
                uid,
                generation,
                draft,
                ..
            } => WorkerEvent::ExternalEditMerged {
                draft_path,
                project_id,
                uid,
                generation,
                result: Err(crate::service::ExternalMergeError::Other {
                    message: format!(
                        "{}; your edit is kept in {}.",
                        err(),
                        draft.path().display()
                    ),
                }),
            },
            Self::RefreshWorkspace { .. } | Self::SaveSource { .. } | Self::RemoveSource(_) => {
                return None;
            }
        })
    }
}

impl WorkerEvent {
    // The tasks that this answer says the window has changed itself.
    pub(crate) fn own_changes(&self) -> Vec<OwnChange> {
        let own = |project_id: &String, uid: &String, kept_state: Option<&State>| OwnChange {
            project_id: project_id.clone(),
            uid: uid.clone(),
            kept_state: kept_state.cloned(),
        };
        match self {
            Self::TaskUpdated {
                project_id,
                uid,
                result: Ok(outcome),
                ..
            }
            | Self::DependencyChanged {
                project_id,
                uid,
                result: Ok(outcome),
                ..
            } => vec![own(project_id, uid, Some(&outcome.detail.task.state))],
            Self::ExternalEditMerged {
                project_id,
                uid,
                result: Ok(outcome),
                ..
            } => {
                let state = outcome.detail.as_ref().map(|d| &d.task.state);
                vec![own(project_id, uid, state)]
            }
            Self::TaskMoved {
                project_id,
                uid,
                result: Ok(_),
                ..
            }
            | Self::TaskDeleted {
                project_id,
                uid,
                result: Ok(_),
                ..
            } => vec![own(project_id, uid, None)],
            Self::ProjectUndone {
                project_id,
                result: Ok(UndoAnswer::Done(outcome)),
                ..
            } => {
                let changed = outcome.changed.iter();
                changed.map(|uid| own(project_id, uid, None)).collect()
            }
            Self::TaskUpdated { .. }
            | Self::DependencyChanged { .. }
            | Self::TaskMoved { .. }
            | Self::TaskDeleted { .. }
            | Self::ProjectUndone { .. }
            | Self::WorkspaceLoaded { .. }
            | Self::ProjectLoaded { .. }
            | Self::EligibilityRefreshed { .. }
            | Self::DetailLoaded { .. }
            | Self::SourceWarning { .. }
            | Self::SourceRefreshed { .. }
            | Self::SourceSaved { .. }
            | Self::SourceRemoved { .. }
            | Self::SourceSaveCancelled { .. }
            | Self::TaskCreated { .. }
            | Self::PendingAdopted { .. }
            | Self::ExternalEditPrepared { .. }
            | Self::ExternalEditMerged { .. } => Vec::new(),
        }
    }

    // What came of a change: `None` for the answer to anything else.
    pub(crate) fn write_result(&self) -> Option<Result<(), String>> {
        let result = match self {
            Self::SourceSaved { name, result } => {
                return Some(result.as_ref().map(drop).map_err(|problem| {
                    format!("The source {name} was not saved: {}", problem.detail)
                }));
            }
            Self::SourceRemoved { name, result } => {
                return Some(result.as_ref().map(drop).map_err(|problem| {
                    format!("The source {name} was not removed: {}", problem.detail)
                }));
            }
            Self::SourceSaveCancelled { .. } => return Some(Ok(())),
            Self::TaskCreated { result, .. } => result.as_ref().map(drop),
            Self::TaskUpdated { result, .. } | Self::DependencyChanged { result, .. } => {
                result.as_ref().map(drop)
            }
            Self::TaskMoved { result, .. } => result.as_ref().map(drop),
            Self::TaskDeleted { result, .. } => result.as_ref().map(drop),
            Self::ProjectUndone { result, .. } => result.as_ref().map(drop),
            Self::PendingAdopted { result, .. } => result.as_ref().map(drop),
            Self::ExternalEditMerged { result, .. } => {
                return Some(result.as_ref().map(drop).map_err(ToString::to_string));
            }
            _ => return None,
        };
        Some(result.map_err(ToString::to_string))
    }

    // The project of a change: `None` for a change to a source.
    pub(crate) fn written_project(&self) -> Option<&str> {
        match self {
            Self::TaskCreated { project_id, .. }
            | Self::TaskUpdated { project_id, .. }
            | Self::DependencyChanged { project_id, .. }
            | Self::TaskMoved { project_id, .. }
            | Self::TaskDeleted { project_id, .. }
            | Self::ProjectUndone { project_id, .. }
            | Self::PendingAdopted { project_id, .. }
            | Self::ExternalEditMerged { project_id, .. } => Some(project_id),
            _ => None,
        }
    }

    // The answer to a command with the same `changed_task`.
    pub(crate) fn changed_task(&self) -> Option<(String, String)> {
        match self {
            Self::TaskUpdated {
                project_id,
                uid,
                detail_generation: None,
                ..
            }
            | Self::TaskMoved {
                project_id, uid, ..
            }
            | Self::TaskDeleted {
                project_id, uid, ..
            }
            | Self::DependencyChanged {
                project_id, uid, ..
            } => Some((project_id.clone(), uid.clone())),
            _ => None,
        }
    }

    fn problem_mut(&mut self) -> Option<&mut RemoteProblem> {
        let err = match self {
            Self::ProjectLoaded { result, .. } => match result {
                Ok(snapshot) => return snapshot.remote.as_mut()?.problem.as_mut(),
                Err(err) => err,
            },
            Self::DetailLoaded { result, .. } => result.as_mut().err()?,
            Self::TaskCreated { result, .. } => result.as_mut().err()?,
            Self::TaskUpdated { result, .. } | Self::DependencyChanged { result, .. } => {
                result.as_mut().err()?
            }
            Self::TaskMoved { result, .. } => result.as_mut().err()?,
            Self::TaskDeleted { result, .. } => result.as_mut().err()?,
            _ => return None,
        };
        match err {
            ServiceError::Remote { problem, .. } => Some(problem),
            _ => None,
        }
    }
}

#[derive(Default)]
struct WorkerQueue {
    priority: VecDeque<WorkerCommand>,
    refresh_projects: VecDeque<WorkerCommand>,
    refresh_whole: Option<WorkerCommand>,
    running: bool,
    writing: bool,
    closing: bool,
}

impl WorkerQueue {
    fn push(&mut self, cmd: WorkerCommand) -> WorkerEnqueue {
        let replaced = match &cmd {
            WorkerCommand::RefreshWorkspace { .. } | WorkerCommand::RefreshSource { .. } => {
                self.refresh_whole.replace(cmd).is_some()
            }
            WorkerCommand::RefreshProject { project_id, .. } => {
                match self
                    .refresh_projects
                    .iter_mut()
                    .find(|queued| queued.project_id() == Some(project_id.as_str()))
                {
                    Some(queued) => {
                        *queued = cmd;
                        true
                    }
                    None => {
                        self.refresh_projects.push_back(cmd);
                        false
                    }
                }
            }
            _ => {
                self.priority.push_back(cmd);
                false
            }
        };
        if replaced {
            WorkerEnqueue::Coalesced
        } else {
            WorkerEnqueue::Enqueued
        }
    }

    fn pop(&mut self) -> Option<WorkerCommand> {
        self.priority
            .pop_front()
            .or_else(|| self.refresh_projects.pop_front())
            .or_else(|| self.refresh_whole.take())
    }

    fn take_all(&mut self) -> Vec<WorkerCommand> {
        std::iter::from_fn(|| self.pop()).collect()
    }

    fn waiting_writes(&self) -> usize {
        self.priority.iter().filter(|cmd| cmd.is_write()).count()
    }

    fn has_writes(&self) -> bool {
        self.writing || self.waiting_writes() > 0
    }
}

#[derive(Default)]
struct Queue {
    state: Mutex<WorkerQueue>,
    changed: Condvar,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, WorkerQueue> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn next(&self) -> Option<WorkerCommand> {
        let mut state = self.lock();
        state.running = false;
        state.writing = false;
        self.changed.notify_all();
        loop {
            if let Some(cmd) = state.pop() {
                state.running = true;
                state.writing = cmd.is_write();
                return Some(cmd);
            }
            if state.closing {
                return None;
            }
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    // Writes already asked for are still made. Everything else is dropped.
    fn close(&self) -> Vec<WorkerCommand> {
        let mut state = self.lock();
        state.closing = true;
        let (writes, dropped): (Vec<_>, Vec<_>) = state
            .take_all()
            .into_iter()
            .partition(WorkerCommand::is_write);
        state.priority = writes.into();
        self.changed.notify_all();
        dropped
    }

    fn take_all(&self) -> Vec<WorkerCommand> {
        let waiting = self.lock().take_all();
        self.changed.notify_all();
        waiting
    }

    fn wait_while(&self, limit: Duration, mut busy: impl FnMut(&WorkerQueue) -> bool) {
        let _ = self
            .changed
            .wait_timeout_while(self.lock(), limit, |state| busy(state))
            .map(drop);
    }
}

struct Shared {
    service: CadetService,
    events: async_channel::Sender<WorkerEvent>,
    routes: Mutex<HashMap<String, Lane>>,
    lanes: Mutex<HashMap<Lane, Arc<Queue>>>,
}

impl Shared {
    fn send(&self, event: WorkerEvent) {
        let _ = self.events.send_blocking(event);
    }

    fn route(&self, cmd: &WorkerCommand) -> Lane {
        match cmd {
            WorkerCommand::RefreshWorkspace { .. }
            | WorkerCommand::RefreshCachedEligibility { .. }
            | WorkerCommand::LoadDetail { cached: true, .. } => Lane::Local,
            WorkerCommand::SaveSource { .. } | WorkerCommand::RemoveSource(_) => Lane::Settings,
            WorkerCommand::RefreshSource { name, .. } => Lane::Listing(name.clone()),
            cmd => cmd
                .project_id()
                .and_then(|id| {
                    let routes = self.routes.lock().unwrap_or_else(|e| e.into_inner());
                    routes.get(id).cloned()
                })
                .unwrap_or(Lane::Local),
        }
    }

    fn lanes(&self) -> MutexGuard<'_, HashMap<Lane, Arc<Queue>>> {
        self.lanes.lock().unwrap_or_else(|e| e.into_inner())
    }

    // Before the window hears of these projects, so it cannot ask for one that has no route.
    fn close_removed(&self, queue: &Queue) {
        let removed = RemoteProblem::new(ProblemKind::Config, "it was removed");
        self.refuse(queue.close(), &removed);
    }

    fn refuse(&self, cmds: Vec<WorkerCommand>, problem: &RemoteProblem) {
        for event in cmds.into_iter().filter_map(|cmd| cmd.refused(problem)) {
            self.send(event);
        }
    }

    fn set_routes(&self, snapshot: &WorkspaceSnapshot) {
        if snapshot.registry_error.is_some() {
            return;
        }
        let routes: HashMap<String, Lane> = snapshot
            .projects
            .iter()
            .filter(|project| project.remote.is_some())
            .map(|project| lane_of(&project.project))
            .collect();
        let used: HashSet<Lane> = snapshot
            .sources
            .iter()
            .flat_map(|source| lanes_of_source(&source.name))
            .chain(routes.values().cloned())
            .collect();
        {
            let mut current = self.routes.lock().unwrap_or_else(|e| e.into_inner());
            // The snapshot may be older than the last listing of a source.
            current.retain(|_, lane| matches!(lane, Lane::Source(_)) && used.contains(lane));
            current.extend(routes);
        }
        self.lanes().retain(|lane, queue| {
            let keep = matches!(lane, Lane::Settings) || used.contains(lane);
            if !keep {
                self.close_removed(queue);
            }
            keep
        });
    }

    fn add_routes(&self, projects: &[crate::service::ProjectSnapshot]) {
        self.routes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(projects.iter().map(|project| lane_of(&project.project)));
    }

    fn execute(&self, cmd: WorkerCommand) -> WorkerEvent {
        execute_command(&self.service, cmd, &|name, message| {
            self.send(WorkerEvent::SourceWarning {
                name: name.to_string(),
                message: message.to_string(),
            });
        })
    }

    fn run_local(&self, queue: &Queue) {
        while let Some(cmd) = queue.next() {
            let event = self.execute(cmd);
            if let WorkerEvent::WorkspaceLoaded { snapshot, .. } = &event {
                self.set_routes(snapshot);
            }
            self.send(event);
        }
    }

    fn run_settings(&self, queue: &Queue) {
        while let Some(cmd) = queue.next() {
            if let WorkerCommand::RemoveSource(name) = &cmd {
                self.finish_lanes(&lanes_of_source(name));
            }
            let event = self.execute(cmd);
            self.send(event);
        }
    }

    // A request on its way holds the lock of its project, which removing the source needs.
    fn finish_lanes(&self, lanes: &[Lane]) {
        let deadline = Instant::now() + REMOVAL_WAIT;
        let queues: Vec<_> = {
            let mut open = self.lanes();
            lanes.iter().filter_map(|lane| open.remove(lane)).collect()
        };
        for queue in &queues {
            self.close_removed(queue);
        }
        for queue in &queues {
            let left = deadline.saturating_duration_since(Instant::now());
            queue.wait_while(left, |state| state.running || state.has_writes());
        }
    }

    fn run_remote(&self, lane: &Lane, queue: &Queue) {
        while let Some(cmd) = queue.next() {
            let mut event = self.execute(cmd);
            let failed = match &mut event {
                WorkerEvent::SourceRefreshed { result, .. } => match result {
                    Ok(load) => {
                        self.add_routes(&load.projects);
                        None
                    }
                    Err(problem) => Some(problem.clone()),
                },
                event => match event.problem_mut() {
                    Some(problem) if problem.concerns_source() => self.explain(lane, problem),
                    _ => None,
                },
            };
            self.send(event);
            if let Some(problem) = failed {
                self.refuse(queue.take_all(), &problem);
                if let Lane::Listing(name) = lane {
                    let source = self.lanes().get(&Lane::Source(name.clone())).cloned();
                    if let Some(source) = source {
                        self.refuse(source.take_all(), &problem);
                    }
                }
            }
        }
    }

    // One project that got no answer does not say whether its source is gone, so ask that.
    fn explain(&self, lane: &Lane, problem: &mut RemoteProblem) -> Option<RemoteProblem> {
        let Lane::Source(name) = lane else {
            return Some(problem.clone());
        };
        let today = crate::service::today_local();
        let result = self.service.refresh_source(name, today, &|_| {});
        let failed = match &result {
            Ok(_) => {
                if problem.kind == ProblemKind::Unreachable {
                    problem.kind = ProblemKind::ProjectUnavailable;
                }
                None
            }
            Err(source_problem) => {
                *problem = source_problem.clone();
                Some(source_problem.clone())
            }
        };
        if failed.is_some() {
            self.send(WorkerEvent::SourceRefreshed {
                name: name.clone(),
                requested: false,
                result,
            });
        }
        failed
    }
}

fn lanes_of_source(name: &str) -> [Lane; 2] {
    [Lane::Listing(name.into()), Lane::Source(name.into())]
}

fn lane_of(project: &cadet_registry::Project) -> (String, Lane) {
    let lane = match &project.source {
        Some(source) => Lane::Source(source.clone()),
        None => Lane::Project(project.id.clone()),
    };
    (project.id.clone(), lane)
}

pub struct CadetWorker {
    shared: Arc<Shared>,
    local: Arc<Queue>,
    events_rx: async_channel::Receiver<WorkerEvent>,
    handle: Option<JoinHandle<()>>,
    // Disconnects when the local thread ends, also after a panic.
    ended: mpsc::Receiver<()>,
    abandoned: bool,
    finished: bool,
    waits: ClosingWaits,
}

fn spawn(
    name: &str,
    run: impl FnOnce() + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name(name.into()).spawn(run)
}

impl CadetWorker {
    pub fn new(cadet_home: PathBuf) -> Self {
        Self::with_local_thread(cadet_home, Shared::run_local)
    }

    fn with_local_thread(
        cadet_home: PathBuf,
        run: impl FnOnce(&Shared, &Queue) + Send + 'static,
    ) -> Self {
        let (events, events_rx) = async_channel::unbounded();
        let shared = Arc::new(Shared {
            service: CadetService::new(cadet_home),
            events,
            routes: Mutex::default(),
            lanes: Mutex::default(),
        });
        let local = Arc::new(Queue::default());
        let (alive, ended) = mpsc::channel();
        let handle = spawn("cadet-worker", {
            let (shared, local) = (Arc::clone(&shared), Arc::clone(&local));
            move || {
                let _alive = alive;
                run(&shared, &local);
            }
        })
        .expect("failed to spawn cadet-worker thread");
        Self {
            shared,
            local,
            events_rx,
            handle: Some(handle),
            ended,
            abandoned: false,
            finished: false,
            waits: CLOSING_WAITS,
        }
    }

    pub fn last_changed_project(&self) -> Option<String> {
        self.shared.service.last_changed_project()
    }

    pub fn events(&self) -> async_channel::Receiver<WorkerEvent> {
        self.events_rx.clone()
    }

    pub fn send(&self, cmd: WorkerCommand) -> bool {
        self.send_command(cmd) != WorkerEnqueue::Shutdown
    }

    pub fn send_command(&self, cmd: WorkerCommand) -> WorkerEnqueue {
        let lane = self.shared.route(&cmd);
        let queue = match lane {
            Lane::Local => Arc::clone(&self.local),
            lane => self.lane(lane),
        };
        let mut state = queue.lock();
        if state.closing {
            return WorkerEnqueue::Shutdown;
        }
        let status = state.push(cmd);
        queue.changed.notify_all();
        status
    }

    fn lane(&self, lane: Lane) -> Arc<Queue> {
        let mut lanes = self.shared.lanes();
        if let Some(queue) = lanes.get(&lane) {
            return Arc::clone(queue);
        }
        let queue = Arc::new(Queue::default());
        spawn("cadet-source", {
            let (shared, queue, lane) =
                (Arc::clone(&self.shared), Arc::clone(&queue), lane.clone());
            move || match lane {
                Lane::Settings => shared.run_settings(&queue),
                lane => shared.run_remote(&lane, &queue),
            }
        })
        .expect("failed to spawn cadet-source thread");
        lanes.insert(lane, Arc::clone(&queue));
        queue
    }

    fn queues(&self) -> Vec<Arc<Queue>> {
        let lanes = self.shared.lanes();
        lanes.values().chain([&self.local]).cloned().collect()
    }

    // Changes that no thread has started on. Any other unanswered one may already be saved.
    pub fn waiting_writes(&self) -> usize {
        let queues = self.queues();
        queues.iter().map(|q| q.lock().waiting_writes()).sum()
    }

    // Drops the changes that are still waiting, and lets the worker end without the rest.
    pub fn abandon_writes(&mut self) {
        self.abandoned = true;
        for queue in self.queues() {
            queue.close();
            queue.take_all();
        }
    }

    // Changes on their way get a moment to arrive. Nothing here waits without a limit.
    pub fn finish(&mut self) {
        if std::mem::replace(&mut self.finished, true) {
            return;
        }
        for queue in self.queues() {
            queue.close();
        }
        let (remote_wait, local_wait) = if self.abandoned {
            (Duration::ZERO, Duration::ZERO)
        } else {
            (self.waits.source, self.waits.local)
        };
        let deadline = Instant::now() + remote_wait;
        let lanes: Vec<_> = self.shared.lanes().values().cloned().collect();
        for queue in lanes {
            let left = deadline.saturating_duration_since(Instant::now());
            queue.wait_while(left, WorkerQueue::has_writes);
        }
        self.local.wait_while(local_wait, WorkerQueue::has_writes);
        let still_runs = Err(mpsc::RecvTimeoutError::Timeout);
        if self.ended.recv_timeout(self.waits.source) != still_runs
            && let Some(handle) = self.handle.take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for CadetWorker {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::SourceSnapshot;
    use crate::service::{CreateDraft, ProjectSnapshot};

    fn today() -> jiff::civil::Date {
        jiff::civil::date(2026, 8, 10)
    }

    #[test]
    fn closing_waits_for_a_local_change_even_when_it_waits_for_no_source() {
        let dir = tempfile::tempdir().unwrap();
        let (release, held) = mpsc::channel();
        let (saved_tx, saved) = mpsc::channel();
        let mut worker = CadetWorker::with_local_thread(dir.path().into(), move |_, queue| {
            while queue.next().is_some() {
                held.recv().unwrap();
                saved_tx.send(()).unwrap();
            }
        });
        worker.waits = ClosingWaits {
            source: Duration::ZERO,
            local: Duration::from_secs(600),
        };
        assert!(worker.send(WorkerCommand::UndoProject {
            project_id: "own".into(),
            agreed: None,
            today: today(),
            generation: 1,
        }));
        let local = Arc::clone(&worker.local);
        let releasing = std::thread::spawn(move || {
            local.wait_while(Duration::from_secs(600), |state| !state.closing);
            release.send(()).unwrap();
        });

        worker.finish();

        assert_eq!(saved.try_recv(), Ok(()));
        releasing.join().unwrap();
    }

    #[test]
    fn an_older_workspace_keeps_the_route_of_a_project_listed_since() {
        let dir = tempfile::tempdir().unwrap();
        let worker = CadetWorker::new(dir.path().into());
        let source = |name: &str| SourceSnapshot {
            name: name.into(),
            config: Err(String::new()),
            synced_ms: None,
            hidden: vec![],
            warnings: vec![],
        };
        let project = ProjectSnapshot {
            project: cadet_registry::Project {
                id: "studio/new".into(),
                path: None,
                place: None,
                backend: cadet_registry::BackendKind::Remote,
                url: None,
                remote_project: Some("new".into()),
                token_env: None,
                source: Some("studio".into()),
                dirs: vec![],
            },
            config: None,
            tasks: vec![],
            warnings: vec![],
            error: None,
            pending_adoption: 0,
            earliest_pending_since_ms: None,
            can_undo: false,
            reconciled_clean: true,
            known_paths: HashSet::new(),
            remote: None,
        };
        let route = || {
            worker.shared.route(&WorkerCommand::RefreshProject {
                project_id: "studio/new".into(),
                generation: 1,
                today: today(),
            })
        };
        let workspace = |sources| WorkspaceSnapshot {
            sources,
            ..Default::default()
        };

        worker.shared.add_routes(&[project]);
        worker.shared.set_routes(&workspace(vec![source("studio")]));
        assert!(matches!(route(), Lane::Source(name) if name == "studio"));

        worker.shared.set_routes(&workspace(vec![source("other")]));
        assert!(matches!(route(), Lane::Local));
    }

    #[test]
    fn queue_puts_changes_first_and_coalesces_refreshes() {
        let mut queue = WorkerQueue::default();
        queue.push(WorkerCommand::RefreshWorkspace {
            generation: 1,
            today: today(),
        });
        queue.push(WorkerCommand::RefreshProject {
            project_id: "md".into(),
            generation: 1,
            today: today(),
        });
        queue.push(WorkerCommand::RefreshProject {
            project_id: "md".into(),
            generation: 2,
            today: today(),
        });
        queue.push(WorkerCommand::RefreshWorkspace {
            generation: 3,
            today: today(),
        });
        queue.push(WorkerCommand::CreateTask {
            project_id: "md".into(),
            draft: CreateDraft {
                title: "First".into(),
                ..Default::default()
            },
            today: today(),
            generation: 4,
        });

        assert!(matches!(
            queue.pop(),
            Some(WorkerCommand::CreateTask { generation: 4, .. })
        ));
        assert!(matches!(
            queue.pop(),
            Some(WorkerCommand::RefreshProject { generation: 2, .. })
        ));
        assert!(matches!(
            queue.pop(),
            Some(WorkerCommand::RefreshWorkspace { generation: 3, .. })
        ));
        assert!(queue.pop().is_none());
    }

    #[test]
    fn worker_drop_skips_queued_background_refreshes() {
        let home = tempfile::tempdir().unwrap();
        let (holding, held) = std::sync::mpsc::channel();
        let worker = CadetWorker::with_local_thread(home.path().into(), move |shared, queue| {
            let first = queue.next().expect("a refresh to hold");
            holding.send(()).unwrap();
            queue.wait_while(Duration::MAX, |state| !state.closing);
            shared.send(shared.execute(first));
            shared.run_local(queue);
        });
        let events = worker.events();
        for project_id in ["held", "queued"] {
            assert!(worker.send(WorkerCommand::RefreshProject {
                project_id: project_id.into(),
                generation: 1,
                today: today(),
            }));
        }
        held.recv().unwrap();

        drop(worker);

        let refreshed: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .map(|event| match event {
                WorkerEvent::ProjectLoaded { project_id, .. } => project_id,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(refreshed, ["held"]);
    }
}
