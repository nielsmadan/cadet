use cadet_app::{
    App, AppError, ReconcileReport, TaskChanges, TaskDraft, TaskEligibility, check_title,
    parse_message, resolve_default_terminal_state,
};
use cadet_core::{
    BackendError, Dependency, FieldValue, Priority, ProjectConfig, RejectReason, Revision, Task,
    TaskKey, TaskUid, canonical_due_date, resolve_due, resolve_due_for_new_task, revision,
};
use cadet_registry::{BackendKind, MissingStore, Project, Registry, load_project_config};
use cadet_store_sqlite::TaskSummary;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TaskRef {
    pub project_id: String,
    pub uid: String,
    pub key: TaskKey,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TaskRow {
    pub project_id: String,
    pub project_name: String,
    pub project_prefix: String,
    pub backend: BackendKind,
    pub summary: TaskSummary,
    pub waits: Vec<Dependency>,
    pub is_eligible: bool,
    pub eligibility_unknown: bool,
    pub is_terminal: bool,
    pub is_overdue: bool,
    pub is_due_today: bool,
}

#[derive(Debug, Clone)]
pub struct ProjectSnapshot {
    pub project: Project,
    pub config: Option<ProjectConfig>,
    pub tasks: Vec<TaskRow>,
    pub warnings: Vec<String>,
    pub error: Option<String>,
    pub pending_adoption: usize,
    pub earliest_pending_since_ms: Option<i64>,
    pub can_undo: bool,
    pub reconciled_clean: bool,
    pub known_paths: HashSet<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct WorkspaceSnapshot {
    pub cadet_home: PathBuf,
    pub default_project: Option<String>,
    pub global_due_default: Option<String>,
    pub projects: Vec<ProjectSnapshot>,
    pub registry_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TaskDetailData {
    pub project: Project,
    pub config: ProjectConfig,
    pub task: Task,
    pub dependencies: Vec<Dependency>,
    pub file_path: Option<String>,
    pub revision: Revision,
    pub can_undo: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceError {
    RevisionConflict { project_id: String, uid: String },
    Message(String),
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ServiceError::RevisionConflict { .. } => {
                write!(
                    f,
                    "task was modified externally; reload or keep your changes"
                )
            }
            ServiceError::Message(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ServiceError {}

impl From<AppError> for ServiceError {
    fn from(err: AppError) -> Self {
        Self::Message(err.to_string())
    }
}

impl From<cadet_core::CoreError> for ServiceError {
    fn from(err: cadet_core::CoreError) -> Self {
        Self::Message(err.to_string())
    }
}

impl From<std::io::Error> for ServiceError {
    fn from(err: std::io::Error) -> Self {
        Self::Message(err.to_string())
    }
}

#[derive(Debug, Clone, Default)]
pub struct CreateDraft {
    pub title: String,
    pub body: String,
    pub literal: bool,
    pub state: Option<String>,
    pub due: Option<String>,
    pub no_due: bool,
    pub priority: Option<Priority>,
    pub tags: Vec<String>,
    pub fields: BTreeMap<String, FieldValue>,
}

#[derive(Debug, Clone)]
pub struct CreateOutcome {
    pub snapshot: ProjectSnapshot,
    pub created: TaskRef,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct UpdateOutcome {
    pub snapshot: ProjectSnapshot,
    pub detail: TaskDetailData,
    pub pre_revision: Revision,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct MoveOutcome {
    pub snapshot: ProjectSnapshot,
    pub detail: Option<TaskDetailData>,
    pub pre_revision: Revision,
    pub unblocked: Vec<TaskKey>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct AdoptOutcome {
    pub snapshot: ProjectSnapshot,
    pub adopted: usize,
    pub held: usize,
    pub message: String,
    pub warnings: Vec<String>,
}

pub fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

pub fn today_from_ms(ms: i64) -> jiff::civil::Date {
    jiff::Timestamp::from_millisecond(ms)
        .unwrap_or_else(|_| jiff::Timestamp::now())
        .to_zoned(jiff::tz::TimeZone::system())
        .date()
}

pub fn today_local() -> jiff::civil::Date {
    today_from_ms(now_ms())
}

pub fn project_display_name(project: &Project, config: Option<&ProjectConfig>) -> String {
    config
        .map(|cfg| cfg.name.as_str())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(project.id.as_str())
        .to_string()
}

#[derive(Debug, Clone)]
pub struct CadetService {
    cadet_home: PathBuf,
}

impl CadetService {
    pub fn new(cadet_home: PathBuf) -> Self {
        Self { cadet_home }
    }

    pub fn cadet_home(&self) -> &Path {
        &self.cadet_home
    }

    pub fn load_workspace(&self, today: jiff::civil::Date) -> WorkspaceSnapshot {
        let reg = match Registry::load_from(self.cadet_home.clone()) {
            Ok(reg) => reg,
            Err(err) => {
                return WorkspaceSnapshot {
                    cadet_home: self.cadet_home.clone(),
                    default_project: None,
                    global_due_default: None,
                    projects: Vec::new(),
                    registry_error: Some(format!("failed to load registry: {err}")),
                };
            }
        };
        let ts = now_ms();
        let projects = reg
            .projects
            .iter()
            .map(|project| self.load_project_with_reg(&reg, project, today, ts))
            .collect();
        WorkspaceSnapshot {
            cadet_home: self.cadet_home.clone(),
            default_project: reg.default.clone(),
            global_due_default: reg.defaults.due.clone(),
            projects,
            registry_error: None,
        }
    }

    pub fn load_project(
        &self,
        project_id: &str,
        today: jiff::civil::Date,
    ) -> Result<ProjectSnapshot, ServiceError> {
        let (reg, project) = self.find_project(project_id)?;
        Ok(self.load_project_with_reg(&reg, &project, today, now_ms()))
    }

    pub fn load_task_detail(
        &self,
        project_id: &str,
        uid: &str,
    ) -> Result<TaskDetailData, ServiceError> {
        let task_uid = parse_uid(uid)?;
        let (reg, project) = self.find_project(project_id)?;
        let lock = reg.lock_tasks(&project, |_| {})?;
        let (cfg, _) = load_project_config(&project)?;
        let app = reg.open_local_app(&project, &lock, MissingStore::Create)?;
        let detail = build_detail(&project, cfg, &app, &task_uid)?;
        drop(app);
        drop(lock);
        Ok(detail)
    }

    pub fn create_task(
        &self,
        project_id: &str,
        draft: CreateDraft,
        today: jiff::civil::Date,
    ) -> Result<CreateOutcome, ServiceError> {
        let (reg, project) = self.find_project(project_id)?;
        let lock = reg.lock_tasks(&project, |_| {})?;
        let (cfg, _) = load_project_config(&project)?;
        let app = reg.open_local_app(&project, &lock, MissingStore::Create)?;
        let report = app.reconcile(now_ms())?;
        let mut extra_warnings = app.drain_warnings();

        let (title, description, title_tags, desc_tags) =
            parse_message(&draft.title, draft.literal).map_err(ServiceError::Message)?;
        check_title(&title).map_err(ServiceError::Message)?;
        let body = match (description.is_empty(), draft.body.is_empty()) {
            (true, _) => draft.body,
            (false, true) => description,
            (false, false) => format!("{description}\n\n{}", draft.body),
        };
        let mut tags = Vec::new();
        for tag in draft.tags.into_iter().chain(title_tags).chain(desc_tags) {
            if !tags.contains(&tag) {
                tags.push(tag);
            }
        }
        let explicit_due = draft
            .due
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let due = resolve_due_for_new_task(
            explicit_due,
            draft.no_due,
            cfg.defaults.due.as_deref(),
            reg.defaults.due.as_deref(),
            today,
        )?;
        let task_draft = TaskDraft {
            title,
            state: draft.state,
            due,
            priority: draft.priority,
            tags,
            fields: draft.fields,
            body,
        };
        let task = app.add_with(task_draft)?;
        extra_warnings.extend(app.drain_warnings());
        let created = TaskRef {
            project_id: project.id.clone(),
            uid: task.uid.as_str().to_string(),
            key: task.key,
        };
        let snapshot = snapshot_from_app(&project, cfg, &app, &report, today, extra_warnings);
        let warnings = snapshot.warnings.clone();
        drop(app);
        drop(lock);
        Ok(CreateOutcome {
            snapshot,
            created,
            warnings,
        })
    }

    pub fn update_task(
        &self,
        project_id: &str,
        uid: &str,
        expected_revision: &Revision,
        mut changes: TaskChanges,
        today: jiff::civil::Date,
    ) -> Result<UpdateOutcome, ServiceError> {
        let task_uid = parse_uid(uid)?;
        if let Some(ref title) = changes.title {
            check_title(title).map_err(ServiceError::Message)?;
        }
        if let Some(Some(ref spec)) = changes.due {
            changes.due = Some(Some(resolve_due(spec, today)?));
        }

        let (reg, project) = self.find_project(project_id)?;
        let lock = reg.lock_tasks(&project, |_| {})?;
        let (cfg, _) = load_project_config(&project)?;
        let app = reg.open_local_app(&project, &lock, MissingStore::Create)?;
        let update_res = app.update_with_expected_revision(&task_uid, expected_revision, changes);
        if let Err(AppError::Backend(BackendError::RevisionMismatch)) = update_res {
            drop(app);
            drop(lock);
            return Err(ServiceError::RevisionConflict {
                project_id: project_id.to_string(),
                uid: uid.to_string(),
            });
        }
        let updated_task = update_res?;
        let mut extra_warnings = app.drain_warnings();
        let (detail, snapshot) = match app.reconcile(now_ms()) {
            Ok(report) => {
                extra_warnings.extend(app.drain_warnings());
                let detail = match build_detail(&project, cfg.clone(), &app, &task_uid) {
                    Ok(detail) => detail,
                    Err(err) => {
                        extra_warnings
                            .push(format!("saved changes, but could not reload detail: {err}"));
                        fallback_detail(&project, cfg.clone(), &app, updated_task)
                    }
                };
                let snapshot =
                    snapshot_from_app(&project, cfg, &app, &report, today, extra_warnings);
                (detail, snapshot)
            }
            Err(err) => {
                extra_warnings.extend(app.drain_warnings());
                let detail = build_detail(&project, cfg.clone(), &app, &task_uid)
                    .unwrap_or_else(|_| fallback_detail(&project, cfg.clone(), &app, updated_task));
                let snapshot = ProjectSnapshot {
                    project: project.clone(),
                    config: Some(cfg),
                    tasks: Vec::new(),
                    warnings: dedup_warnings(extra_warnings),
                    error: Some(err.to_string()),
                    pending_adoption: 0,
                    earliest_pending_since_ms: None,
                    can_undo: app.can_undo(),
                    reconciled_clean: false,
                    known_paths: HashSet::new(),
                };
                (detail, snapshot)
            }
        };
        let warnings = snapshot.warnings.clone();
        drop(app);
        drop(lock);
        Ok(UpdateOutcome {
            snapshot,
            detail,
            pre_revision: expected_revision.clone(),
            warnings,
        })
    }

    pub fn move_task(
        &self,
        project_id: &str,
        uid: &str,
        target_state: &str,
        today: jiff::civil::Date,
    ) -> Result<MoveOutcome, ServiceError> {
        let task_uid = parse_uid(uid)?;
        let (reg, project) = self.find_project(project_id)?;
        let lock = reg.lock_tasks(&project, |_| {})?;
        let (cfg, _) = load_project_config(&project)?;
        let app = reg.open_local_app(&project, &lock, MissingStore::Create)?;
        let report = app.reconcile(now_ms())?;
        let mut extra_warnings = app.drain_warnings();
        let reconciled_clean = report.scan_rejected.is_none() && report.held_from_list == 0;
        let key = resolve_canonical_key(&app, &task_uid)?;
        let pre_revision = revision(&app.get_by_key(&key)?);
        let state_report = app.move_task(&key, target_state, reconciled_clean)?;
        extra_warnings.extend(app.drain_warnings());
        let unblocked = state_report
            .unblocked
            .unwrap_or_default()
            .into_iter()
            .map(|task| task.key)
            .collect();
        let detail = build_detail(&project, cfg.clone(), &app, &task_uid).ok();
        let snapshot = snapshot_from_app(&project, cfg, &app, &report, today, extra_warnings);
        let warnings = snapshot.warnings.clone();
        drop(app);
        drop(lock);
        Ok(MoveOutcome {
            snapshot,
            detail,
            pre_revision,
            unblocked,
            warnings,
        })
    }

    pub fn complete_task(
        &self,
        project_id: &str,
        uid: &str,
        today: jiff::civil::Date,
    ) -> Result<MoveOutcome, ServiceError> {
        let task_uid = parse_uid(uid)?;
        let (reg, project) = self.find_project(project_id)?;
        let lock = reg.lock_tasks(&project, |_| {})?;
        let (cfg, _) = load_project_config(&project)?;
        let target_state = resolve_default_terminal_state(&cfg)
            .ok_or_else(|| {
                ServiceError::Message(format!(
                    "project `{project_id}` has no terminal state configured"
                ))
            })?
            .to_string();
        let app = reg.open_local_app(&project, &lock, MissingStore::Create)?;
        let report = app.reconcile(now_ms())?;
        let mut extra_warnings = app.drain_warnings();
        let reconciled_clean = report.scan_rejected.is_none() && report.held_from_list == 0;
        let key = resolve_canonical_key(&app, &task_uid)?;
        let pre_revision = revision(&app.get_by_key(&key)?);
        let state_report = app.move_task(&key, &target_state, reconciled_clean)?;
        extra_warnings.extend(app.drain_warnings());
        let unblocked = state_report
            .unblocked
            .unwrap_or_default()
            .into_iter()
            .map(|task| task.key)
            .collect();
        let detail = build_detail(&project, cfg.clone(), &app, &task_uid).ok();
        let snapshot = snapshot_from_app(&project, cfg, &app, &report, today, extra_warnings);
        let warnings = snapshot.warnings.clone();
        drop(app);
        drop(lock);
        Ok(MoveOutcome {
            snapshot,
            detail,
            pre_revision,
            unblocked,
            warnings,
        })
    }

    pub fn delete_task(
        &self,
        project_id: &str,
        uid: &str,
        today: jiff::civil::Date,
    ) -> Result<ProjectSnapshot, ServiceError> {
        let task_uid = parse_uid(uid)?;
        let (reg, project) = self.find_project(project_id)?;
        let lock = reg.lock_tasks(&project, |_| {})?;
        let (cfg, _) = load_project_config(&project)?;
        let app = reg.open_local_app(&project, &lock, MissingStore::Create)?;
        let report = app.reconcile(now_ms())?;
        let mut extra_warnings = app.drain_warnings();
        if report.scan_rejected.is_some() {
            drop(app);
            drop(lock);
            return Err(ServiceError::Message(
                "cannot delete task while reconciliation scan is rejected".into(),
            ));
        }
        let key = resolve_canonical_key(&app, &task_uid)?;
        app.delete(&key)?;
        extra_warnings.extend(app.drain_warnings());
        let snapshot = snapshot_from_app(&project, cfg, &app, &report, today, extra_warnings);
        drop(app);
        drop(lock);
        Ok(snapshot)
    }

    pub fn add_dependency(
        &self,
        project_id: &str,
        uid: &str,
        target: &str,
        today: jiff::civil::Date,
    ) -> Result<UpdateOutcome, ServiceError> {
        self.change_dependency(project_id, uid, target, true, today)
    }

    pub fn remove_dependency(
        &self,
        project_id: &str,
        uid: &str,
        target: &str,
        today: jiff::civil::Date,
    ) -> Result<UpdateOutcome, ServiceError> {
        self.change_dependency(project_id, uid, target, false, today)
    }

    fn change_dependency(
        &self,
        project_id: &str,
        uid: &str,
        target: &str,
        add: bool,
        today: jiff::civil::Date,
    ) -> Result<UpdateOutcome, ServiceError> {
        let task_uid = parse_uid(uid)?;
        let (reg, project) = self.find_project(project_id)?;
        let lock = reg.lock_tasks(&project, |_| {})?;
        let (cfg, _) = load_project_config(&project)?;
        let app = reg.open_local_app(&project, &lock, MissingStore::Create)?;
        let report = app.reconcile(now_ms())?;
        let mut extra_warnings = app.drain_warnings();
        let reconciled_clean = report.scan_rejected.is_none() && report.held_from_list == 0;
        if !reconciled_clean {
            drop(app);
            drop(lock);
            return Err(ServiceError::Message(
                "cannot change prerequisites while reconciliation is incomplete".into(),
            ));
        }
        let key = resolve_canonical_key(&app, &task_uid)?;
        let pre_revision = revision(&app.get_by_key(&key)?);
        let resolved_target = if TaskUid::parse(target).is_some()
            || (!add
                && app
                    .get_by_key(&key)?
                    .depends_on
                    .iter()
                    .any(|link| link == target))
        {
            target.to_string()
        } else if let Some(target_key) = TaskKey::parse(target) {
            app.dependency_target(&target_key)?.as_str().to_string()
        } else {
            target.to_string()
        };
        app.change_dependency(&key, &resolved_target, add)?;
        extra_warnings.extend(app.drain_warnings());
        let detail = build_detail(&project, cfg.clone(), &app, &task_uid)?;
        let snapshot = snapshot_from_app(&project, cfg, &app, &report, today, extra_warnings);
        let warnings = snapshot.warnings.clone();
        drop(app);
        drop(lock);
        Ok(UpdateOutcome {
            snapshot,
            detail,
            pre_revision,
            warnings,
        })
    }

    pub fn undo_project(
        &self,
        project_id: &str,
        today: jiff::civil::Date,
    ) -> Result<ProjectSnapshot, ServiceError> {
        let (reg, project) = self.find_project(project_id)?;
        let lock = reg.lock_tasks(&project, |_| {})?;
        let (cfg, _) = load_project_config(&project)?;
        let app = reg.open_local_app(&project, &lock, MissingStore::Create)?;
        app.undo()?;
        let mut extra_warnings = app.drain_warnings();
        let report = app.reconcile_after_undo(now_ms())?;
        extra_warnings.extend(app.drain_warnings());
        let snapshot = snapshot_from_app(&project, cfg, &app, &report, today, extra_warnings);
        drop(app);
        drop(lock);
        Ok(snapshot)
    }

    pub fn adopt_pending(
        &self,
        project_id: &str,
        today: jiff::civil::Date,
    ) -> Result<AdoptOutcome, ServiceError> {
        let (reg, project) = self.find_project(project_id)?;
        if project.backend != BackendKind::Markdown {
            return Err(ServiceError::Message(
                "this backend does not support adopt — only Markdown projects have loose notes to adopt"
                    .into(),
            ));
        }
        let lock = reg.lock_tasks(&project, |_| {})?;
        let (cfg, _) = load_project_config(&project)?;
        let app = reg.open_local_app(&project, &lock, MissingStore::Create)?;
        let report = app.adopt_pending(now_ms())?;
        let extra_warnings = app.drain_warnings();
        let adopted = report.adopted + report.copies;
        if adopted == 0 && report.held_adoptions > 0 {
            let detail = dedup_warnings(extra_warnings).join("; ");
            drop(app);
            drop(lock);
            let msg = if detail.is_empty() {
                format!(
                    "no note could be adopted — {} note(s) are held back due to key-space exhaustion",
                    report.held_adoptions
                )
            } else {
                format!(
                    "no note could be adopted — {} note(s) are held back ({detail})",
                    report.held_adoptions
                )
            };
            return Err(ServiceError::Message(msg));
        }
        let snapshot = snapshot_from_app(&project, cfg, &app, &report, today, extra_warnings);
        let warnings = snapshot.warnings.clone();
        drop(app);
        drop(lock);
        Ok(AdoptOutcome {
            snapshot,
            adopted,
            held: report.held_adoptions,
            message: format!("adopted {adopted} note(s)"),
            warnings,
        })
    }

    fn find_project(&self, project_id: &str) -> Result<(Registry, Project), ServiceError> {
        let reg = Registry::load_from(self.cadet_home.clone())?;
        let project = reg
            .find(project_id)
            .cloned()
            .ok_or_else(|| ServiceError::Message(format!("unknown project `{project_id}`")))?;
        Ok((reg, project))
    }

    fn load_project_with_reg(
        &self,
        reg: &Registry,
        project: &Project,
        today: jiff::civil::Date,
        ts_ms: i64,
    ) -> ProjectSnapshot {
        if project.backend == BackendKind::Remote {
            return error_snapshot(
                project,
                None,
                "Remote projects are not yet supported in Cadet Desktop.".into(),
            );
        }
        let lock = match reg.lock_tasks(project, |_| {}) {
            Ok(lock) => lock,
            Err(err) => {
                return error_snapshot(project, None, format!("failed to lock project: {err}"));
            }
        };
        let cfg = match load_project_config(project) {
            Ok((cfg, _)) => cfg,
            Err(err) => return error_snapshot(project, None, err.to_string()),
        };
        let app = match reg.open_local_app(project, &lock, MissingStore::Create) {
            Ok(app) => app,
            Err(err) => return error_snapshot(project, Some(cfg), err.to_string()),
        };
        let report = match app.reconcile(ts_ms) {
            Ok(report) => report,
            Err(err) => {
                let warnings = dedup_warnings(app.drain_warnings());
                let can_undo = app.can_undo();
                drop(app);
                drop(lock);
                return ProjectSnapshot {
                    project: project.clone(),
                    config: Some(cfg),
                    tasks: Vec::new(),
                    warnings,
                    error: Some(err.to_string()),
                    pending_adoption: 0,
                    earliest_pending_since_ms: None,
                    can_undo,
                    reconciled_clean: false,
                    known_paths: HashSet::new(),
                };
            }
        };
        let snapshot = snapshot_from_app(project, cfg, &app, &report, today, Vec::new());
        drop(app);
        drop(lock);
        snapshot
    }
}

fn parse_uid(uid: &str) -> Result<TaskUid, ServiceError> {
    TaskUid::parse(uid).ok_or_else(|| ServiceError::Message(format!("invalid task UID `{uid}`")))
}

fn resolve_canonical_key(app: &App, uid: &TaskUid) -> Result<TaskKey, ServiceError> {
    if let Some(summary) = app.list(true)?.into_iter().find(|s| s.uid == uid.as_str()) {
        return Ok(summary.key);
    }
    match app.get_by_uid(uid) {
        Ok(Some(task)) => Err(ServiceError::Message(format!(
            "task {} ({}) is held back from the project index; resolve duplicate keys or scan errors first",
            task.key,
            uid.as_str()
        ))),
        Ok(None) => Err(AppError::Backend(BackendError::NotFound).into()),
        Err(err) => Err(err.into()),
    }
}

fn fallback_detail(
    project: &Project,
    config: ProjectConfig,
    app: &App,
    task: Task,
) -> TaskDetailData {
    let dependencies = app.task_dependencies(&task).unwrap_or_default();
    let rev = revision(&task);
    let can_undo = app.can_undo();
    TaskDetailData {
        project: project.clone(),
        config,
        task,
        dependencies,
        file_path: None,
        revision: rev,
        can_undo,
    }
}

fn build_detail(
    project: &Project,
    config: ProjectConfig,
    app: &App,
    task_uid: &TaskUid,
) -> Result<TaskDetailData, ServiceError> {
    let (task, dependencies, file_path) = app.load_detail_by_uid(task_uid)?;
    let rev = revision(&task);
    let can_undo = app.can_undo();
    Ok(TaskDetailData {
        project: project.clone(),
        config,
        task,
        dependencies,
        file_path,
        revision: rev,
        can_undo,
    })
}

fn error_snapshot(
    project: &Project,
    config: Option<ProjectConfig>,
    error: String,
) -> ProjectSnapshot {
    ProjectSnapshot {
        project: project.clone(),
        config,
        tasks: Vec::new(),
        warnings: Vec::new(),
        error: Some(error),
        pending_adoption: 0,
        earliest_pending_since_ms: None,
        can_undo: false,
        reconciled_clean: false,
        known_paths: HashSet::new(),
    }
}

fn snapshot_from_app(
    project: &Project,
    cfg: ProjectConfig,
    app: &App,
    report: &ReconcileReport,
    today: jiff::civil::Date,
    extra_warnings: Vec<String>,
) -> ProjectSnapshot {
    let mut raw_warnings = extra_warnings;
    raw_warnings.extend(reconcile_warnings(report));
    raw_warnings.extend(app.drain_warnings());

    let reconciled_clean = report.scan_rejected.is_none() && report.held_from_list == 0;
    let can_undo = app.can_undo();
    let earliest_pending_since_ms = match app.earliest_pending_since_ms() {
        Ok(value) => value,
        Err(err) => {
            raw_warnings.push(format!("could not check pending grace timers: {err}"));
            None
        }
    };
    let known_paths = if project.backend == BackendKind::Markdown {
        if let Some(root) = project.path.as_deref() {
            match app.indexed_paths() {
                Ok(paths) => paths.into_iter().map(|rel| root.join(rel)).collect(),
                Err(err) => {
                    raw_warnings.push(format!("could not read indexed task paths: {err}"));
                    HashSet::new()
                }
            }
        } else {
            HashSet::new()
        }
    } else {
        HashSet::new()
    };

    let summaries = match app.list(true) {
        Ok(summaries) => summaries,
        Err(err) => {
            return ProjectSnapshot {
                project: project.clone(),
                config: Some(cfg),
                tasks: Vec::new(),
                warnings: dedup_warnings(raw_warnings),
                error: Some(err.to_string()),
                pending_adoption: report.pending_adoption,
                earliest_pending_since_ms,
                can_undo,
                reconciled_clean: false,
                known_paths,
            };
        }
    };

    let eligibility = if report.scan_rejected.is_some() {
        BTreeMap::new()
    } else {
        match app.list_eligibility(&summaries) {
            Ok(map) => map,
            Err(err) => {
                return ProjectSnapshot {
                    project: project.clone(),
                    config: Some(cfg),
                    tasks: Vec::new(),
                    warnings: dedup_warnings(raw_warnings),
                    error: Some(err.to_string()),
                    pending_adoption: report.pending_adoption,
                    earliest_pending_since_ms,
                    can_undo,
                    reconciled_clean: false,
                    known_paths,
                };
            }
        }
    };

    let project_name = project_display_name(project, Some(&cfg));
    let today_str = today.to_string();
    let tasks = summaries
        .into_iter()
        .map(|summary| {
            build_task_row(
                project,
                &cfg,
                &project_name,
                summary,
                &eligibility,
                &today_str,
            )
        })
        .collect();

    ProjectSnapshot {
        project: project.clone(),
        config: Some(cfg),
        tasks,
        warnings: dedup_warnings(raw_warnings),
        error: None,
        pending_adoption: report.pending_adoption,
        earliest_pending_since_ms,
        can_undo,
        reconciled_clean,
        known_paths,
    }
}

fn build_task_row(
    project: &Project,
    cfg: &ProjectConfig,
    project_name: &str,
    summary: TaskSummary,
    eligibility: &BTreeMap<String, TaskEligibility>,
    today_str: &str,
) -> TaskRow {
    let (waits, is_eligible, eligibility_unknown) = match eligibility.get(&summary.uid) {
        Some(status) => (
            status.waits.clone(),
            status.is_eligible,
            status.eligibility_unknown,
        ),
        None => (Vec::new(), false, true),
    };
    let is_terminal = cfg.workflow.terminal.contains(&summary.state);
    let (is_overdue, is_due_today) = summary
        .due
        .as_deref()
        .and_then(|raw| canonical_due_date(raw).ok())
        .map(|due| (due.as_str() < today_str, due == today_str))
        .unwrap_or((false, false));

    TaskRow {
        project_id: project.id.clone(),
        project_name: project_name.to_string(),
        project_prefix: cfg.prefix.clone(),
        backend: project.backend,
        summary,
        waits,
        is_eligible,
        eligibility_unknown,
        is_terminal,
        is_overdue,
        is_due_today,
    }
}

fn reconcile_warnings(report: &ReconcileReport) -> Vec<String> {
    let mut warnings = Vec::new();
    match &report.scan_rejected {
        Some(RejectReason::SuspectedIncompleteScan) => warnings.push(
            "scan rejected: an unexpectedly large number of tasks disappeared; nothing was deleted"
                .into(),
        ),
        Some(RejectReason::Incomplete) => {
            warnings.push("scan rejected: some files could not be read; nothing was deleted".into())
        }
        None => {}
    }
    if report.pending_adoption > 0 {
        warnings.push(format!(
            "{} note(s) ready to adopt",
            report.pending_adoption
        ));
    }
    if report.held_from_list > 0 {
        warnings.push(format!(
            "{} task(s) held back from the list due to unresolved duplicate keys",
            report.held_from_list
        ));
    }
    warnings
}

fn dedup_warnings(warnings: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for msg in warnings {
        if !out.contains(&msg) {
            out.push(msg);
        }
    }
    out
}

pub enum WorkerCommand {
    RefreshWorkspace {
        generation: u64,
        today: jiff::civil::Date,
    },
    RefreshProject {
        project_id: String,
        generation: u64,
        today: jiff::civil::Date,
    },
    LoadDetail {
        project_id: String,
        uid: String,
        generation: u64,
    },
    LoadTriageDetail {
        project_id: String,
        uid: String,
        request_id: u64,
    },
    CreateTask {
        project_id: String,
        draft: CreateDraft,
        today: jiff::civil::Date,
        generation: u64,
    },
    UpdateTask {
        project_id: String,
        uid: String,
        expected_revision: Revision,
        changes: TaskChanges,
        today: jiff::civil::Date,
        detail_generation: Option<u64>,
        project_generation: u64,
    },
    MoveTask {
        project_id: String,
        uid: String,
        target_state: String,
        generation: u64,
        today: jiff::civil::Date,
    },
    CompleteTask {
        project_id: String,
        uid: String,
        generation: u64,
        today: jiff::civil::Date,
    },
    DeleteTask {
        project_id: String,
        uid: String,
        generation: u64,
        today: jiff::civil::Date,
    },
    AddDependency {
        project_id: String,
        uid: String,
        target: String,
        detail_generation: u64,
        project_generation: u64,
        today: jiff::civil::Date,
    },
    RemoveDependency {
        project_id: String,
        uid: String,
        target: String,
        detail_generation: u64,
        project_generation: u64,
        today: jiff::civil::Date,
    },
    UndoProject {
        project_id: String,
        generation: u64,
        today: jiff::civil::Date,
    },
    AdoptPending {
        project_id: String,
        generation: u64,
        today: jiff::civil::Date,
    },
    ResolveEditorPath {
        project_id: String,
        uid: String,
    },
}

#[derive(Debug, Clone)]
pub enum WorkerEvent {
    WorkspaceLoaded {
        generation: u64,
        snapshot: WorkspaceSnapshot,
    },
    ProjectLoaded {
        project_id: String,
        generation: u64,
        result: Result<ProjectSnapshot, ServiceError>,
    },
    DetailLoaded {
        project_id: String,
        uid: String,
        generation: u64,
        result: Result<TaskDetailData, ServiceError>,
    },
    TriageDetailLoaded {
        project_id: String,
        uid: String,
        request_id: u64,
        result: Result<TaskDetailData, ServiceError>,
    },
    TaskCreated {
        project_id: String,
        generation: u64,
        result: Result<CreateOutcome, ServiceError>,
    },
    TaskUpdated {
        project_id: String,
        uid: String,
        detail_generation: Option<u64>,
        project_generation: u64,
        result: Result<UpdateOutcome, ServiceError>,
    },
    TaskMoved {
        project_id: String,
        uid: String,
        generation: u64,
        result: Result<MoveOutcome, ServiceError>,
    },
    TaskDeleted {
        project_id: String,
        uid: String,
        generation: u64,
        result: Result<ProjectSnapshot, ServiceError>,
    },
    DependencyChanged {
        project_id: String,
        uid: String,
        detail_generation: u64,
        project_generation: u64,
        result: Result<UpdateOutcome, ServiceError>,
    },
    ProjectUndone {
        project_id: String,
        generation: u64,
        result: Result<ProjectSnapshot, ServiceError>,
    },
    PendingAdopted {
        project_id: String,
        generation: u64,
        result: Result<AdoptOutcome, ServiceError>,
    },
    EditorPathResolved {
        project_id: String,
        uid: String,
        result: Result<Option<String>, ServiceError>,
    },
}

#[derive(Default)]
struct WorkerQueue {
    priority: VecDeque<WorkerCommand>,
    refresh_projects: VecDeque<(String, u64, jiff::civil::Date)>,
    refresh_workspace: Option<(u64, jiff::civil::Date)>,
    shutdown: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerEnqueue {
    Enqueued,
    Coalesced,
    Shutdown,
}

impl WorkerQueue {
    fn push(&mut self, cmd: WorkerCommand) -> WorkerEnqueue {
        match cmd {
            WorkerCommand::RefreshWorkspace { generation, today } => {
                let status = if self.refresh_workspace.is_some() {
                    WorkerEnqueue::Coalesced
                } else {
                    WorkerEnqueue::Enqueued
                };
                self.refresh_workspace = Some((generation, today));
                status
            }
            WorkerCommand::RefreshProject {
                project_id,
                generation,
                today,
            } => {
                if let Some(entry) = self
                    .refresh_projects
                    .iter_mut()
                    .find(|(id, _, _)| id == &project_id)
                {
                    entry.1 = generation;
                    entry.2 = today;
                    WorkerEnqueue::Coalesced
                } else {
                    self.refresh_projects
                        .push_back((project_id, generation, today));
                    WorkerEnqueue::Enqueued
                }
            }
            priority_cmd => {
                self.priority.push_back(priority_cmd);
                WorkerEnqueue::Enqueued
            }
        }
    }

    fn pop(&mut self) -> Option<WorkerCommand> {
        if let Some(cmd) = self.priority.pop_front() {
            return Some(cmd);
        }
        if let Some((project_id, generation, today)) = self.refresh_projects.pop_front() {
            return Some(WorkerCommand::RefreshProject {
                project_id,
                generation,
                today,
            });
        }
        self.refresh_workspace
            .take()
            .map(|(generation, today)| WorkerCommand::RefreshWorkspace { generation, today })
    }
}

pub struct CadetWorker {
    queue: Arc<(Mutex<WorkerQueue>, Condvar)>,
    events_rx: async_channel::Receiver<WorkerEvent>,
    handle: Option<JoinHandle<()>>,
}

impl CadetWorker {
    pub fn new(cadet_home: PathBuf) -> Self {
        let queue = Arc::new((Mutex::new(WorkerQueue::default()), Condvar::new()));
        let (events_tx, events_rx) = async_channel::unbounded();
        let worker_queue = Arc::clone(&queue);
        let service = CadetService::new(cadet_home);
        let handle = std::thread::Builder::new()
            .name("cadet-worker".into())
            .spawn(move || run_worker(service, worker_queue, events_tx))
            .expect("failed to spawn cadet-worker thread");
        Self {
            queue,
            events_rx,
            handle: Some(handle),
        }
    }

    pub fn events(&self) -> async_channel::Receiver<WorkerEvent> {
        self.events_rx.clone()
    }

    pub fn send(&self, cmd: WorkerCommand) -> bool {
        self.send_command(cmd) != WorkerEnqueue::Shutdown
    }

    pub fn send_command(&self, cmd: WorkerCommand) -> WorkerEnqueue {
        let (lock, condvar) = &*self.queue;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        if q.shutdown {
            return WorkerEnqueue::Shutdown;
        }
        let status = q.push(cmd);
        condvar.notify_one();
        status
    }
}

impl Drop for CadetWorker {
    fn drop(&mut self) {
        let (lock, condvar) = &*self.queue;
        {
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            q.shutdown = true;
            q.refresh_projects.clear();
            q.refresh_workspace = None;
            condvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_worker(
    service: CadetService,
    queue: Arc<(Mutex<WorkerQueue>, Condvar)>,
    tx: async_channel::Sender<WorkerEvent>,
) {
    let (lock, condvar) = &*queue;
    loop {
        let cmd = {
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if q.shutdown {
                    break None;
                }
                if let Some(cmd) = q.pop() {
                    break Some(cmd);
                }
                q = condvar.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Some(cmd) = cmd else { break };
        let event = execute_command(&service, cmd);
        let _ = tx.send_blocking(event);
    }
}

fn execute_command(service: &CadetService, cmd: WorkerCommand) -> WorkerEvent {
    match cmd {
        WorkerCommand::RefreshWorkspace { generation, today } => WorkerEvent::WorkspaceLoaded {
            generation,
            snapshot: service.load_workspace(today),
        },
        WorkerCommand::RefreshProject {
            project_id,
            generation,
            today,
        } => WorkerEvent::ProjectLoaded {
            result: service.load_project(&project_id, today),
            project_id,
            generation,
        },
        WorkerCommand::LoadDetail {
            project_id,
            uid,
            generation,
        } => WorkerEvent::DetailLoaded {
            result: service.load_task_detail(&project_id, &uid),
            project_id,
            uid,
            generation,
        },
        WorkerCommand::LoadTriageDetail {
            project_id,
            uid,
            request_id,
        } => WorkerEvent::TriageDetailLoaded {
            result: service.load_task_detail(&project_id, &uid),
            project_id,
            uid,
            request_id,
        },
        WorkerCommand::CreateTask {
            project_id,
            draft,
            today,
            generation,
        } => WorkerEvent::TaskCreated {
            result: service.create_task(&project_id, draft, today),
            project_id,
            generation,
        },
        WorkerCommand::UpdateTask {
            project_id,
            uid,
            expected_revision,
            changes,
            today,
            detail_generation,
            project_generation,
        } => WorkerEvent::TaskUpdated {
            result: service.update_task(&project_id, &uid, &expected_revision, changes, today),
            project_id,
            uid,
            detail_generation,
            project_generation,
        },
        WorkerCommand::MoveTask {
            project_id,
            uid,
            target_state,
            generation,
            today,
        } => WorkerEvent::TaskMoved {
            result: service.move_task(&project_id, &uid, &target_state, today),
            project_id,
            uid,
            generation,
        },
        WorkerCommand::CompleteTask {
            project_id,
            uid,
            generation,
            today,
        } => WorkerEvent::TaskMoved {
            result: service.complete_task(&project_id, &uid, today),
            project_id,
            uid,
            generation,
        },
        WorkerCommand::DeleteTask {
            project_id,
            uid,
            generation,
            today,
        } => WorkerEvent::TaskDeleted {
            result: service.delete_task(&project_id, &uid, today),
            project_id,
            uid,
            generation,
        },
        WorkerCommand::AddDependency {
            project_id,
            uid,
            target,
            detail_generation,
            project_generation,
            today,
        } => WorkerEvent::DependencyChanged {
            result: service.add_dependency(&project_id, &uid, &target, today),
            project_id,
            uid,
            detail_generation,
            project_generation,
        },
        WorkerCommand::RemoveDependency {
            project_id,
            uid,
            target,
            detail_generation,
            project_generation,
            today,
        } => WorkerEvent::DependencyChanged {
            result: service.remove_dependency(&project_id, &uid, &target, today),
            project_id,
            uid,
            detail_generation,
            project_generation,
        },
        WorkerCommand::UndoProject {
            project_id,
            generation,
            today,
        } => WorkerEvent::ProjectUndone {
            result: service.undo_project(&project_id, today),
            project_id,
            generation,
        },
        WorkerCommand::AdoptPending {
            project_id,
            generation,
            today,
        } => WorkerEvent::PendingAdopted {
            result: service.adopt_pending(&project_id, today),
            project_id,
            generation,
        },
        WorkerCommand::ResolveEditorPath { project_id, uid } => WorkerEvent::EditorPathResolved {
            result: service
                .load_task_detail(&project_id, &uid)
                .map(|detail| detail.file_path),
            project_id,
            uid,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn today() -> jiff::civil::Date {
        jiff::civil::date(2026, 8, 10)
    }

    fn write_project_toml(
        path: &Path,
        id: &str,
        prefix: &str,
        workflow_extra: &str,
        defaults: &str,
    ) {
        let src = format!(
            "[project]\nid = \"{id}\"\nname = \"Project {id}\"\nprefix = \"{prefix}\"\n\n\
             [tasks]\nmatch = \"frontmatter\"\n\n\
             [workflow]\n{workflow_extra}\n\n\
             {defaults}\n"
        );
        std::fs::write(path, src).unwrap();
    }

    fn seed_workspace(
        md_workflow: &str,
        md_defaults: &str,
        global_due: Option<&str>,
    ) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let cadet_home = dir.path().join("cadet");
        let md_dir = dir.path().join("md");
        let db_path = dir.path().join("local.db");
        std::fs::create_dir_all(&md_dir).unwrap();
        write_project_toml(
            &md_dir.join("project.toml"),
            "md",
            "MD",
            md_workflow,
            md_defaults,
        );
        write_project_toml(
            &db_path.with_extension("toml"),
            "db",
            "DB",
            "states = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]",
            "",
        );

        let mut reg = Registry::load_from(cadet_home.clone()).unwrap();
        reg.upsert_project(Project {
            id: "md".into(),
            path: Some(md_dir.clone()),
            place: None,
            backend: BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.upsert_project(Project {
            id: "db".into(),
            path: Some(db_path.clone()),
            place: None,
            backend: BackendKind::LocalDb,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.set_default("md").unwrap();
        reg.defaults.due = global_due.map(str::to_string);
        reg.save().unwrap();
        (dir, cadet_home, md_dir, db_path)
    }

    fn std_workflow() -> &'static str {
        "states = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]"
    }

    #[test]
    fn service_covers_workspace_create_move_update_deps_delete_and_undo() {
        let (_dir, home, md_dir, _db_path) =
            seed_workspace(std_workflow(), "[defaults]\ndue = \"+2d\"", Some("+7d"));
        let svc = CadetService::new(home);

        let ws = svc.load_workspace(today());
        assert_eq!(ws.registry_error, None);
        assert_eq!(ws.projects.len(), 2);
        assert_eq!(ws.global_due_default.as_deref(), Some("+7d"));

        let created_a = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "[urgent] First task | Details here".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        assert_eq!(created_a.created.key, TaskKey::new("MD", 1));
        let task_a_row = created_a
            .snapshot
            .tasks
            .iter()
            .find(|t| t.summary.uid == created_a.created.uid)
            .unwrap();
        assert_eq!(task_a_row.summary.title, "First task");
        assert_eq!(task_a_row.summary.tags, vec!["urgent"]);
        assert_eq!(task_a_row.summary.due.as_deref(), Some("2026-08-12"));
        assert!(task_a_row.is_eligible);

        let detail_a = svc.load_task_detail("md", &created_a.created.uid).unwrap();
        assert_eq!(detail_a.task.body, "Details here");
        let task_file = PathBuf::from(detail_a.file_path.as_ref().unwrap());
        let raw_before = std::fs::read_to_string(&task_file).unwrap();
        let unpadded = raw_before.replace("due: 2026-08-12", "due: 2026-8-12");
        assert_ne!(unpadded, raw_before);
        std::fs::write(&task_file, &unpadded).unwrap();

        let reloaded_a = svc.load_task_detail("md", &created_a.created.uid).unwrap();
        let updated_a = svc
            .update_task(
                "md",
                &created_a.created.uid,
                &reloaded_a.revision,
                TaskChanges {
                    title: Some("First task renamed".into()),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        assert_eq!(updated_a.detail.task.title, "First task renamed");
        let raw_after = std::fs::read_to_string(&task_file).unwrap();
        assert!(raw_after.contains("due: 2026-8-12"), "raw:\n{raw_after}");

        let stale_err = svc
            .update_task(
                "md",
                &created_a.created.uid,
                &reloaded_a.revision,
                TaskChanges {
                    title: Some("Stale edit".into()),
                    ..Default::default()
                },
                today(),
            )
            .unwrap_err();
        assert!(matches!(stale_err, ServiceError::RevisionConflict { .. }));

        let created_b = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Second task".into(),
                    due: None,
                    no_due: true,
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let task_b_row = created_b
            .snapshot
            .tasks
            .iter()
            .find(|t| t.summary.uid == created_b.created.uid)
            .unwrap();
        assert_eq!(task_b_row.summary.due, None);

        let dep_added = svc
            .add_dependency(
                "md",
                &created_b.created.uid,
                &created_a.created.uid,
                today(),
            )
            .unwrap();
        let row_b = dep_added
            .snapshot
            .tasks
            .iter()
            .find(|t| t.summary.uid == created_b.created.uid)
            .unwrap();
        assert!(!row_b.is_eligible);
        assert_eq!(row_b.waits.len(), 1);
        assert_eq!(row_b.waits[0].reason, Some("unfinished"));

        let del_err = svc
            .delete_task("md", &created_a.created.uid, today())
            .unwrap_err();
        assert!(
            del_err.to_string().contains("depends on it"),
            "unexpected delete error: {del_err}"
        );

        let completed = svc
            .complete_task("md", &created_a.created.uid, today())
            .unwrap();
        assert_eq!(completed.unblocked, vec![TaskKey::new("MD", 2)]);
        let row_b_after = completed
            .snapshot
            .tasks
            .iter()
            .find(|t| t.summary.uid == created_b.created.uid)
            .unwrap();
        assert!(row_b_after.is_eligible);
        assert!(row_b_after.waits.is_empty());

        let dep_removed = svc
            .remove_dependency(
                "md",
                &created_b.created.uid,
                &created_a.created.uid,
                today(),
            )
            .unwrap();
        assert!(dep_removed.detail.dependencies.is_empty());

        let after_del = svc
            .delete_task("md", &created_b.created.uid, today())
            .unwrap();
        assert_eq!(after_del.tasks.len(), 1);

        let undone = svc.undo_project("md", today()).unwrap();
        assert_eq!(undone.tasks.len(), 2);
        assert!(
            undone
                .tasks
                .iter()
                .any(|t| t.summary.uid == created_b.created.uid)
        );

        let db_created = svc
            .create_task(
                "db",
                CreateDraft {
                    title: "DB task".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        assert_eq!(db_created.created.key, TaskKey::new("DB", 1));
        assert_eq!(
            db_created
                .snapshot
                .tasks
                .iter()
                .find(|t| t.summary.uid == db_created.created.uid)
                .unwrap()
                .summary
                .due
                .as_deref(),
            Some("2026-08-17")
        );
        let db_undo_err = svc.undo_project("db", today()).unwrap_err();
        assert!(db_undo_err.to_string().contains("undo"));
        assert!(md_dir.exists());
    }

    #[test]
    fn undo_immediately_removes_undone_markdown_add_without_grace_ghost() {
        let (_dir, home, _md_dir, _db_path) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home);

        let first = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Keep me".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let second = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Undo me".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        assert_eq!(second.snapshot.tasks.len(), 2);
        assert!(second.snapshot.can_undo);

        let after_undo = svc.undo_project("md", today()).unwrap();
        assert_eq!(after_undo.tasks.len(), 1);
        assert_eq!(after_undo.tasks[0].summary.uid, first.created.uid);
        assert_eq!(after_undo.earliest_pending_since_ms, None);
    }

    #[test]
    fn complete_task_respects_custom_empty_and_restricted_workflows() {
        let (_dir, home_custom, _, _) = seed_workspace(
            "states = [\"open\", \"closed\"]\ninitial = \"open\"\nterminal = [\"closed\"]",
            "",
            None,
        );
        let svc_custom = CadetService::new(home_custom);
        let t = svc_custom
            .create_task(
                "md",
                CreateDraft {
                    title: "Custom finish".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let done = svc_custom
            .complete_task("md", &t.created.uid, today())
            .unwrap();
        assert_eq!(done.snapshot.tasks[0].summary.state, "closed");
        assert!(done.snapshot.tasks[0].is_terminal);

        let (_dir2, home_empty, _, _) = seed_workspace(
            "states = [\"open\", \"active\"]\ninitial = \"open\"\nterminal = []",
            "",
            None,
        );
        let svc_empty = CadetService::new(home_empty);
        let t2 = svc_empty
            .create_task(
                "md",
                CreateDraft {
                    title: "No terminal".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let err = svc_empty
            .complete_task("md", &t2.created.uid, today())
            .unwrap_err();
        assert!(err.to_string().contains("no terminal state"));

        let (_dir3, home_restricted, _, _) = seed_workspace(
            "states = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n\
             [workflow.transitions]\ntodo = [\"doing\"]\ndoing = [\"done\"]\ndone = []",
            "",
            None,
        );
        let svc_restricted = CadetService::new(home_restricted);
        let t3 = svc_restricted
            .create_task(
                "md",
                CreateDraft {
                    title: "Step first".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let err = svc_restricted
            .complete_task("md", &t3.created.uid, today())
            .unwrap_err();
        assert!(
            err.to_string().contains("todo") && err.to_string().contains("done"),
            "err: {err}"
        );
        let moved = svc_restricted
            .move_task("md", &t3.created.uid, "doing", today())
            .unwrap();
        assert_eq!(moved.snapshot.tasks[0].summary.state, "doing");
        let finished = svc_restricted
            .complete_task("md", &t3.created.uid, today())
            .unwrap();
        assert_eq!(finished.snapshot.tasks[0].summary.state, "done");
    }

    #[test]
    fn worker_prioritizes_mutations_and_coalesces_refreshes() {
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

        let (_dir, home, _, _) = seed_workspace(std_workflow(), "", None);
        let worker = CadetWorker::new(home);
        let rx = worker.events();
        assert!(worker.send(WorkerCommand::RefreshWorkspace {
            generation: 1,
            today: today(),
        }));
        let ev = rx.recv_blocking().unwrap();
        assert!(matches!(
            ev,
            WorkerEvent::WorkspaceLoaded { generation: 1, .. }
        ));
        drop(worker);
        assert!(rx.is_closed());
    }

    #[test]
    fn adopt_pending_handles_markdown_localdb_and_key_space_exhaustion() {
        let (_dir, home, md_dir, _) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home.clone());

        let db_err = svc.adopt_pending("db", today()).unwrap_err();
        assert!(db_err.to_string().contains("does not support adopt"));

        std::fs::write(
            md_dir.join("loose.md"),
            "---\nstate: todo\ntitle: Loose note\n---\nBody\n",
        )
        .unwrap();
        let adopted = svc.adopt_pending("md", today()).unwrap();
        assert_eq!(adopted.adopted, 1);
        assert_eq!(adopted.held, 0);
        assert_eq!(adopted.snapshot.tasks.len(), 1);
        assert_eq!(adopted.snapshot.tasks[0].summary.title, "Loose note");

        let max_uid = TaskUid::generate();
        std::fs::write(
            md_dir.join("max-key.md"),
            format!(
                "---\nuid: {}\nkey: MD-{}\nstate: todo\ntitle: Max Key\ncreated: 2026-08-10T00:00:00Z\nupdated: 2026-08-10T00:00:00Z\n---\n",
                max_uid.as_str(),
                u32::MAX
            ),
        )
        .unwrap();
        let loaded = svc.load_project("md", today()).unwrap();
        assert_eq!(loaded.tasks.len(), 2);

        std::fs::write(
            md_dir.join("blocked-adopt.md"),
            "---\nstate: todo\ntitle: Blocked note\n---\n",
        )
        .unwrap();
        let held_err = svc.adopt_pending("md", today()).unwrap_err().to_string();
        assert!(
            held_err.contains("held back") && held_err.contains("no task key number is left"),
            "unexpected held_adoptions error: {held_err}"
        );
    }

    #[test]
    fn eligibility_marks_missing_and_cycle_prerequisites_as_ineligible() {
        let (_dir, home, md_dir, _) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home);

        let missing_uid = TaskUid::generate();
        let missing_dep = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
        std::fs::write(
            md_dir.join("missing-dep.md"),
            format!(
                "---\nuid: {}\nkey: MD-1\nstate: todo\ntitle: Missing Prereq\ndepends_on:\n  - {missing_dep}\ncreated: 2026-08-10T00:00:00Z\nupdated: 2026-08-10T00:00:00Z\n---\n",
                missing_uid.as_str()
            ),
        )
        .unwrap();

        let cyc_a = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Cycle A".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let cyc_b = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Cycle B".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let path_a = PathBuf::from(
            svc.load_task_detail("md", &cyc_a.created.uid)
                .unwrap()
                .file_path
                .unwrap(),
        );
        let path_b = PathBuf::from(
            svc.load_task_detail("md", &cyc_b.created.uid)
                .unwrap()
                .file_path
                .unwrap(),
        );
        let raw_a = std::fs::read_to_string(&path_a).unwrap().replace(
            "created:",
            &format!("depends_on:\n  - {}\ncreated:", cyc_b.created.uid),
        );
        let raw_b = std::fs::read_to_string(&path_b).unwrap().replace(
            "created:",
            &format!("depends_on:\n  - {}\ncreated:", cyc_a.created.uid),
        );
        std::fs::write(&path_a, raw_a).unwrap();
        std::fs::write(&path_b, raw_b).unwrap();

        let snap = svc.load_project("md", today()).unwrap();
        let missing_row = snap
            .tasks
            .iter()
            .find(|r| r.summary.uid == missing_uid.as_str())
            .unwrap();
        assert!(!missing_row.is_eligible);
        assert_eq!(missing_row.waits.len(), 1);
        assert_eq!(missing_row.waits[0].reason, Some("missing"));

        let row_a = snap
            .tasks
            .iter()
            .find(|r| r.summary.uid == cyc_a.created.uid)
            .unwrap();
        assert!(!row_a.is_eligible);
        assert_eq!(row_a.waits.len(), 1);
        assert_eq!(row_a.waits[0].reason, Some("cycle"));
    }

    #[test]
    fn delete_task_refuses_when_scan_rejected() {
        let (_dir, home, md_dir, _) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home);

        let mut uids = Vec::new();
        for i in 0..20 {
            let created = svc
                .create_task(
                    "md",
                    CreateDraft {
                        title: format!("Task {i}"),
                        ..Default::default()
                    },
                    today(),
                )
                .unwrap();
            uids.push(created.created.uid);
        }
        let keep_path = PathBuf::from(
            svc.load_task_detail("md", &uids[0])
                .unwrap()
                .file_path
                .unwrap(),
        );
        for entry in std::fs::read_dir(&md_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "md") && path != keep_path {
                std::fs::remove_file(path).unwrap();
            }
        }

        let err = svc.delete_task("md", &uids[0], today()).unwrap_err();
        assert!(err.to_string().contains("scan is rejected"), "err: {err}");
        let snap = svc.load_project("md", today()).unwrap();
        assert!(!snap.reconciled_clean);
        assert_eq!(snap.tasks.len(), 20);
        assert!(
            snap.tasks
                .iter()
                .all(|task| !task.is_eligible && task.eligibility_unknown)
        );
    }

    #[test]
    fn held_duplicate_key_cannot_mutate_or_delete_indexed_task() {
        let (_dir, home, md_dir, _) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home);

        let uid_one = TaskUid::generate();
        let uid_two = TaskUid::generate();
        std::fs::write(
            md_dir.join("aaa-first.md"),
            format!(
                "---\nuid: {}\nkey: MD-{}\nstate: todo\ntitle: Indexed Holder\ncreated: 2026-08-10T00:00:00Z\nupdated: 2026-08-10T00:00:00Z\n---\n",
                uid_one.as_str(),
                u32::MAX
            ),
        )
        .unwrap();
        std::fs::write(
            md_dir.join("zzz-second.md"),
            format!(
                "---\nuid: {}\nkey: MD-{}\nstate: todo\ntitle: Held Duplicate\ncreated: 2026-08-10T00:00:00Z\nupdated: 2026-08-10T00:00:00Z\n---\n",
                uid_two.as_str(),
                u32::MAX
            ),
        )
        .unwrap();

        let snap = svc.load_project("md", today()).unwrap();
        assert_eq!(snap.tasks.len(), 1);
        let indexed_uid = snap.tasks[0].summary.uid.clone();
        let held_uid = if indexed_uid == uid_one.as_str() {
            uid_two.as_str().to_string()
        } else {
            uid_one.as_str().to_string()
        };

        assert!(svc.move_task("md", &held_uid, "doing", today()).is_err());
        assert!(svc.complete_task("md", &held_uid, today()).is_err());
        assert!(svc.delete_task("md", &held_uid, today()).is_err());

        let after = svc.load_project("md", today()).unwrap();
        assert_eq!(after.tasks.len(), 1);
        assert_eq!(after.tasks[0].summary.uid, indexed_uid);
        assert_eq!(after.tasks[0].summary.state, "todo");
    }

    #[test]
    fn remove_dependency_resolves_task_key_and_update_reconciles_key_renumber() {
        let (_dir, home, md_dir, _) = seed_workspace(std_workflow(), "", None);
        let svc = CadetService::new(home.clone());

        let blocker = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Blocker".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let dependent = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Dependent".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();

        let added = svc
            .add_dependency(
                "md",
                &dependent.created.uid,
                &blocker.created.key.to_string(),
                today(),
            )
            .unwrap();
        assert_eq!(added.detail.dependencies.len(), 1);

        let removed = svc
            .remove_dependency(
                "md",
                &dependent.created.uid,
                &blocker.created.key.to_string(),
                today(),
            )
            .unwrap();
        assert!(removed.detail.dependencies.is_empty());
        let dep_row = removed
            .snapshot
            .tasks
            .iter()
            .find(|r| r.summary.uid == dependent.created.uid)
            .unwrap();
        assert!(dep_row.is_eligible);

        let detail = svc.load_task_detail("md", &dependent.created.uid).unwrap();
        let dep_path = PathBuf::from(detail.file_path.as_ref().unwrap());
        let dep_raw = std::fs::read_to_string(&dep_path)
            .unwrap()
            .replace("key: MD-2", "key: MD-1");
        std::fs::write(&dep_path, dep_raw).unwrap();
        let reloaded = svc.load_task_detail("md", &dependent.created.uid).unwrap();

        let reg = Registry::load_from(home).unwrap();
        let index = cadet_store_sqlite::SqliteIndex::open(&reg.index_path()).unwrap();
        let md_root = std::fs::canonicalize(&md_dir).unwrap_or(md_dir);
        let pending_rel = dep_path
            .strip_prefix(&md_root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        index
            .mark_pending_renumber("md", &pending_rel, &reloaded.revision, 1)
            .unwrap();

        let updated = svc
            .update_task(
                "md",
                &dependent.created.uid,
                &reloaded.revision,
                TaskChanges::default(),
                today(),
            )
            .unwrap();
        let row = updated
            .snapshot
            .tasks
            .iter()
            .find(|r| r.summary.uid == dependent.created.uid)
            .unwrap();
        assert_eq!(updated.detail.task.key, row.summary.key);
        assert_ne!(updated.detail.task.key, TaskKey::new("MD", 1));
    }

    #[test]
    fn worker_drop_skips_queued_background_refreshes() {
        let (_dir, home, _, _) = seed_workspace(std_workflow(), "", None);
        let reg = Registry::load_from(home.clone()).unwrap();
        let md = reg.find("md").unwrap().clone();
        let lock = reg.lock_tasks(&md, |_| {}).unwrap();

        let worker = CadetWorker::new(home);
        let rx = worker.events();
        assert!(worker.send(WorkerCommand::RefreshProject {
            project_id: "md".into(),
            generation: 1,
            today: today(),
        }));
        assert!(worker.send(WorkerCommand::RefreshProject {
            project_id: "db".into(),
            generation: 2,
            today: today(),
        }));

        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            drop(lock);
        });
        std::thread::sleep(std::time::Duration::from_millis(20));
        drop(worker);
        handle.join().unwrap();

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert!(
            events.len() <= 1,
            "queued refresh ran after drop: {events:?}"
        );
        assert!(!events.iter().any(
            |ev| matches!(ev, WorkerEvent::ProjectLoaded { project_id, .. } if project_id == "db")
        ));
    }
}
