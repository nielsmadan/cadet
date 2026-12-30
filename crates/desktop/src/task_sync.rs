use cadet_app::outbox::{
    ChangeId, Outbox, OutboxError, OutboxProblem, OutboxProject, ProblemResolution, SyncStep,
    WaitingChange,
};
use cadet_core::Task;
use cadet_sources::AdapterRegistry;
use jiff::Timestamp;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

const CHECK_INTERVAL: Duration = Duration::from_secs(2);
const BUSY_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SyncStatus {
    pub waiting: Arc<[WaitingChange]>,
    pub problems: Arc<[OutboxProblem]>,
    pub server_values: Arc<BTreeMap<ChangeId, Result<Option<Task>, String>>>,
    pub blocked: BTreeMap<OutboxProject, String>,
    pub error: Option<String>,
}

pub(crate) enum SyncEvent {
    Status {
        status: SyncStatus,
        projects: BTreeSet<OutboxProject>,
    },
    Error(String),
    Warning(OutboxProject, String),
}

pub(crate) enum RetryTargets {
    All,
    Source(String),
    ClientProject(String),
    Project(OutboxProject),
}

enum Request {
    Wake,
    RefreshComparisons,
    TryNow(RetryTargets),
    Resolve(
        OutboxProject,
        ChangeId,
        ProblemResolution,
        Option<Box<Task>>,
    ),
    TakeBack(OutboxProject, ChangeId),
    Finished(OutboxProject, Result<SyncStep, OutboxError>, Vec<String>),
    Stop,
}

pub(crate) struct TaskSync {
    tx: Sender<Request>,
}

impl TaskSync {
    pub fn start(
        home: PathBuf,
        adapters: AdapterRegistry,
    ) -> (Self, async_channel::Receiver<SyncEvent>) {
        let (tx, rx) = mpsc::channel();
        let (events, receiver) = async_channel::unbounded();
        let scheduler = Scheduler {
            home,
            adapters,
            tx: tx.clone(),
            events,
            status: SyncStatus::default(),
            projects: BTreeMap::new(),
            reader: None,
            next_comparison: Instant::now(),
        };
        thread::Builder::new()
            .name("cadet-sync".into())
            .spawn(move || scheduler.run(rx))
            .expect("start task sync scheduler");
        (Self { tx }, receiver)
    }

    pub fn wake(&self) {
        let _ = self.tx.send(Request::Wake);
    }

    pub fn refresh_comparisons(&self) {
        let _ = self.tx.send(Request::RefreshComparisons);
    }

    pub fn try_now(&self, targets: RetryTargets) {
        let _ = self.tx.send(Request::TryNow(targets));
    }

    pub fn resolve(
        &self,
        project: OutboxProject,
        id: ChangeId,
        action: ProblemResolution,
        shown: Option<Box<Task>>,
    ) {
        let _ = self.tx.send(Request::Resolve(project, id, action, shown));
    }

    pub fn take_back(&self, project: OutboxProject, id: ChangeId) {
        let _ = self.tx.send(Request::TakeBack(project, id));
    }
}

impl Drop for TaskSync {
    fn drop(&mut self) {
        let _ = self.tx.send(Request::Stop);
    }
}

#[derive(Default)]
struct ProjectRun {
    due: Option<Instant>,
    running: bool,
    try_again: bool,
}

struct Scheduler {
    home: PathBuf,
    adapters: AdapterRegistry,
    tx: Sender<Request>,
    events: async_channel::Sender<SyncEvent>,
    status: SyncStatus,
    projects: BTreeMap<OutboxProject, ProjectRun>,
    reader: Option<(Outbox, Option<i64>)>,
    next_comparison: Instant,
}

impl Scheduler {
    fn run(mut self, inbox: Receiver<Request>) {
        let mut next_check = Instant::now();
        let mut published = SyncStatus::default();
        loop {
            let deadline = self
                .projects
                .values()
                .filter_map(|run| run.due)
                .min()
                .map_or(next_check, |due| due.min(next_check));
            let request =
                match inbox.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(Request::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                    Ok(request) => Some(request),
                    Err(RecvTimeoutError::Timeout) => None,
                };
            let mut changed = BTreeSet::new();
            if let Some(request) = request {
                self.handle(request, &mut changed);
                next_check = Instant::now();
            }
            if next_check <= Instant::now() {
                self.inspect(&mut changed);
                next_check = Instant::now() + CHECK_INTERVAL;
            }
            self.start_due();
            if self.status != published || !changed.is_empty() {
                published = self.status.clone();
                let _ = self.events.send_blocking(SyncEvent::Status {
                    status: published.clone(),
                    projects: changed,
                });
            }
        }
    }

    fn handle(&mut self, request: Request, changed: &mut BTreeSet<OutboxProject>) {
        let result = match request {
            Request::Stop | Request::Wake => Ok(()),
            Request::RefreshComparisons => {
                self.refresh_comparisons();
                self.next_comparison = Instant::now() + CHECK_INTERVAL;
                Ok(())
            }
            Request::TryNow(targets) => self.try_now(targets),
            Request::Resolve(project, id, action, shown) => {
                let result = Outbox::open(&self.home).and_then(|queue| match (action, shown) {
                    (ProblemResolution::UseMine, Some(shown)) => {
                        queue.use_mine_against(&id, &shown)
                    }
                    (ProblemResolution::UseMine, None) => Err(OutboxError::Change(
                        "The server value is not available for comparison.".into(),
                    )),
                    (action, _) => queue.resolve(&id, action),
                });
                changed.insert(project.clone());
                result.and_then(|_| self.try_now(RetryTargets::Project(project)))
            }
            Request::TakeBack(project, id) => {
                changed.insert(project);
                Outbox::open(&self.home).and_then(|queue| queue.take_back(&id))
            }
            Request::Finished(project, result, warnings) => {
                for warning in warnings {
                    let _ = self
                        .events
                        .send_blocking(SyncEvent::Warning(project.clone(), warning));
                }
                self.finished(project, result, changed)
            }
        };
        if let Err(error) = result {
            let _ = self
                .events
                .send_blocking(SyncEvent::Error(error.to_string()));
        }
    }

    fn try_now(&mut self, targets: RetryTargets) -> Result<(), OutboxError> {
        let Some(queue) = open_existing(&self.home)? else {
            return Ok(());
        };
        for project in queue
            .projects()?
            .into_iter()
            .filter(|project| match &targets {
                RetryTargets::All => true,
                RetryTargets::Source(source) => project.source() == source,
                RetryTargets::ClientProject(id) => {
                    cadet_sources::outbox::client_project_id(project) == *id
                }
                RetryTargets::Project(target) => project == target,
            })
        {
            queue.try_now(&project)?;
            let run = self.projects.entry(project).or_default();
            run.try_again = run.running;
            if !run.running {
                run.due = Some(Instant::now());
            }
        }
        Ok(())
    }

    fn finished(
        &mut self,
        project: OutboxProject,
        step: Result<SyncStep, OutboxError>,
        changed: &mut BTreeSet<OutboxProject>,
    ) -> Result<(), OutboxError> {
        let Some(run) = self.projects.get_mut(&project) else {
            return Ok(());
        };
        run.running = false;
        if std::mem::take(&mut run.try_again) {
            run.due = Some(Instant::now());
            if let Some(queue) = open_existing(&self.home)? {
                queue.try_now(&project)?;
            }
            changed.insert(project);
            return Ok(());
        }
        let delay = match step {
            Ok(SyncStep::Idle) => {
                // The reader can still be attached to a queue that has been removed or replaced.
                self.reader = None;
                self.status.blocked.remove(&project);
                CHECK_INTERVAL
            }
            Ok(SyncStep::Progress) => {
                self.status.blocked.remove(&project);
                changed.insert(project.clone());
                Duration::ZERO
            }
            Ok(SyncStep::Blocked { reason, retry_at }) => {
                self.status.blocked.insert(project, reason);
                until(retry_at)
            }
            Ok(SyncStep::RetryAt(retry_at)) => until(retry_at),
            Ok(SyncStep::Busy | SyncStep::WaitingForLink) => BUSY_INTERVAL,
            Err(error) => {
                self.status.blocked.insert(project, error.to_string());
                CHECK_INTERVAL
            }
        };
        run.due = Some(Instant::now() + delay);
        Ok(())
    }

    fn inspect(&mut self, changed: &mut BTreeSet<OutboxProject>) {
        let result = self.read_status();
        let mut problems_changed = false;
        match result {
            Ok(Some((waiting, problems))) => {
                let active: BTreeSet<_> = waiting
                    .iter()
                    .map(|change| change.project.clone())
                    .collect();
                self.projects
                    .retain(|project, run| run.running || active.contains(project));
                self.status
                    .blocked
                    .retain(|project, _| active.contains(project));
                for project in active {
                    self.projects.entry(project).or_insert_with(|| ProjectRun {
                        due: Some(Instant::now()),
                        ..Default::default()
                    });
                }
                changed.extend(changed_projects(&self.status.waiting, &waiting, |row| {
                    &row.project
                }));
                changed.extend(changed_projects(&self.status.problems, &problems, |row| {
                    &row.project
                }));
                problems_changed = self.status.problems.as_ref() != problems;
                self.status.waiting = waiting.into();
                self.status.problems = problems.into();
                self.status.error = None;
            }
            Ok(None) => {}
            Err(error) => self.status.error = Some(error.to_string()),
        }
        if problems_changed || self.next_comparison <= Instant::now() {
            self.refresh_comparisons();
            self.next_comparison = Instant::now() + CHECK_INTERVAL;
        }
    }

    fn refresh_comparisons(&mut self) {
        let mut issues = self
            .status
            .problems
            .iter()
            .filter(|issue| issue.retry_action == Some(ProblemResolution::UseMine))
            .peekable();
        if issues.peek().is_none() {
            self.status.server_values = Arc::default();
            return;
        }
        let tasks = cadet_sources::outbox::ServerTasks::open_with_adapters(
            &self.home,
            self.adapters.clone(),
        );
        self.status.server_values = Arc::new(
            issues
                .map(|issue| {
                    let value = match &tasks {
                        Ok(tasks) => tasks
                            .read(&issue.project, &issue.change.task().uid)
                            .map_err(|error| error.to_string()),
                        Err(error) => Err(error.to_string()),
                    };
                    (issue.id.clone(), value)
                })
                .collect(),
        );
    }

    fn read_status(&mut self) -> Result<Option<PersistedStatus>, OutboxError> {
        if self.reader.is_none() {
            self.reader = open_existing(&self.home)?.map(|queue| (queue, None));
        }
        let Some((queue, previous)) = &mut self.reader else {
            return Ok(Some((Vec::new(), Vec::new())));
        };
        let version = queue.data_version()?;
        if *previous == Some(version) {
            return Ok(None);
        }
        let waiting = queue.waiting_changes()?;
        let problems = queue.problems()?;
        *previous = Some(version);
        Ok(Some((waiting, problems)))
    }

    fn start_due(&mut self) {
        let now = Instant::now();
        for (project, run) in &mut self.projects {
            if run.running || run.due.is_none_or(|due| due > now) {
                continue;
            }
            run.due = None;
            run.running = true;
            let (home, adapters, tx, target) = (
                self.home.clone(),
                self.adapters.clone(),
                self.tx.clone(),
                project.clone(),
            );
            let spawn = thread::Builder::new()
                .name("cadet-sync-project".into())
                .spawn(move || {
                    let warnings = RefCell::new(Vec::new());
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        let Some(queue) = open_existing(&home)? else {
                            return Ok(SyncStep::Idle);
                        };
                        cadet_sources::outbox::sync_project_with_adapters(
                            &queue,
                            &target,
                            Timestamp::now(),
                            &adapters,
                            &|warning| warnings.borrow_mut().push(warning.to_owned()),
                        )
                    }))
                    .unwrap_or_else(|_| {
                        Err(OutboxError::Change(
                            "An internal error paused sending changes.".into(),
                        ))
                    });
                    let _ = tx.send(Request::Finished(target, result, warnings.into_inner()));
                });
            if let Err(error) = spawn {
                run.running = false;
                run.due = Some(now + CHECK_INTERVAL);
                self.status
                    .blocked
                    .insert(project.clone(), error.to_string());
            }
        }
    }
}

type PersistedStatus = (Vec<WaitingChange>, Vec<OutboxProblem>);

fn changed_projects<T: PartialEq>(
    before: &[T],
    after: &[T],
    project: impl Fn(&T) -> &OutboxProject,
) -> BTreeSet<OutboxProject> {
    fn groups<'a, T>(
        entries: &'a [T],
        project: &impl Fn(&T) -> &OutboxProject,
    ) -> BTreeMap<&'a OutboxProject, Vec<&'a T>> {
        let mut grouped: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for entry in entries {
            grouped.entry(project(entry)).or_default().push(entry);
        }
        grouped
    }
    let before = groups(before, &project);
    let after = groups(after, &project);
    before
        .keys()
        .chain(after.keys())
        .filter(|target| before.get(*target) != after.get(*target))
        .map(|target| (*target).clone())
        .collect()
}

fn until(retry_at: i64) -> Duration {
    let wait = retry_at.saturating_sub(Timestamp::now().as_millisecond());
    Duration::from_millis(wait.max(1) as u64)
}

fn open_existing(home: &Path) -> Result<Option<Outbox>, OutboxError> {
    if home.join("outbox/changes.sqlite3").try_exists()? {
        return Outbox::open(home).map(Some);
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cadet_app::outbox::TaskChange;
    use cadet_core::{Priority, TaskKey, TaskUid};

    #[test]
    fn an_idle_sender_releases_the_snapshot_of_a_removed_queue() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("client");
        let project = OutboxProject::new("studio", "https://example.test", "work").unwrap();
        let change = TaskChange::create(Task {
            uid: TaskUid::generate(),
            key: TaskKey::new("WRK", 0),
            title: "A saved draft".into(),
            state: "todo".into(),
            created: Timestamp::UNIX_EPOCH,
            updated: Timestamp::UNIX_EPOCH,
            due: None,
            priority: Priority::Normal,
            tags: Vec::new(),
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
            fields: BTreeMap::new(),
            body: String::new(),
        });
        let saved = Outbox::open(&home)
            .unwrap()
            .enqueue(&project, change)
            .unwrap();
        let (tx, requests) = mpsc::channel();
        let (events, _receiver) = async_channel::unbounded();
        let mut scheduler = Scheduler {
            home: home.clone(),
            adapters: AdapterRegistry::default(),
            tx,
            events,
            status: SyncStatus::default(),
            projects: BTreeMap::new(),
            reader: None,
            next_comparison: Instant::now(),
        };
        let mut changed = BTreeSet::new();
        scheduler.inspect(&mut changed);
        assert_eq!(scheduler.status.waiting[0].id, saved);
        std::fs::rename(&home, directory.path().join("removed")).unwrap();

        scheduler.start_due();
        let finished = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            matches!(&finished, Request::Finished(target, Ok(SyncStep::Idle), _) if target == &project)
        );
        changed.clear();
        scheduler.handle(finished, &mut changed);
        scheduler.inspect(&mut changed);

        assert_eq!(scheduler.status.waiting.as_ref(), &[]);
        assert_eq!(changed, BTreeSet::from([project]));
        assert!(scheduler.projects.is_empty());
        assert!(
            !home.exists(),
            "a sender must leave the removed home absent"
        );
    }
}
