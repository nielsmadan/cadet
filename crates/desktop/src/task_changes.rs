use crate::service::{
    CloseQuestion, ProjectSnapshot, ServiceError, TaskDetailData, WorkerCommand, WorkerEvent,
    build_task_row, checked_changes, parse_qualified_target, prepare_task_draft, task_summary,
};
use crate::state::AppModel;
use cadet_app::outbox::{EditOptions, TaskChange};
use cadet_app::resolve_default_terminal_state;
use cadet_core::{Task, TaskKey, TaskUid, check_transition, merge::apply_task_edit, validate_task};
use jiff::{Timestamp, civil::Date};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

mod relationships;

#[derive(Debug, Clone)]
struct Staged {
    generation: u64,
    change: TaskChange,
    today: Date,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PendingChanges {
    staged: HashMap<String, Vec<Staged>>,
    shown: HashMap<String, ShownProject>,
}

#[derive(Debug, Clone)]
struct ShownProject {
    snapshot: Arc<ProjectSnapshot>,
    links: HashMap<String, relationships::Links>,
}

impl PendingChanges {
    pub fn shown(&self, project: &str) -> Option<&ProjectSnapshot> {
        self.shown.get(project).map(|p| p.snapshot.as_ref())
    }

    pub fn preview(&self, project: &str) -> Option<Arc<ProjectSnapshot>> {
        self.shown.get(project).map(|p| p.snapshot.clone())
    }

    pub fn stage(&mut self, project: &str, generation: u64, change: TaskChange, today: Date) {
        self.staged
            .entry(project.to_owned())
            .or_default()
            .push(Staged {
                generation,
                change,
                today,
            });
    }

    pub fn finish(&mut self, project: &str, generation: u64) -> bool {
        let Some(staged) = self.staged.get_mut(project) else {
            return false;
        };
        let Some(index) = staged.iter().position(|edit| edit.generation == generation) else {
            return false;
        };
        staged.remove(index);
        if staged.is_empty() {
            self.staged.remove(project);
            self.shown.remove(project);
        }
        true
    }

    pub fn refresh(&mut self, bases: &[ProjectSnapshot], changed_project: Option<&str>) {
        let changed_origin = if let Some(id) = changed_project {
            let Some(project) = bases.iter().find(|base| base.project.id == id) else {
                return;
            };
            let origin = relationships::origin(project);
            self.shown
                .retain(|_, shown| relationships::origin(&shown.snapshot) != origin);
            Some(origin)
        } else {
            self.shown.clear();
            None
        };
        let changed_origins: std::collections::BTreeSet<_> = bases
            .iter()
            .filter(|base| {
                changed_origin
                    .as_ref()
                    .is_none_or(|origin| *origin == relationships::origin(base))
            })
            .filter(|base| {
                self.staged.contains_key(&base.project.id)
                    || base.remote.as_ref().is_some_and(|remote| {
                        remote.queue.has_waiting()
                            || (remote.queue.enabled()
                                && base.tasks.iter().any(|row| row.summary.parent.is_some()))
                    })
            })
            .map(relationships::origin)
            .collect();
        for origin in changed_origins {
            let mut shown: Vec<_> = bases
                .iter()
                .filter(|base| relationships::origin(base) == origin)
                .cloned()
                .collect();
            for project in &mut shown {
                if let Some(staged) = self.staged.get(&project.project.id) {
                    for entry in staged {
                        apply_to_snapshot(project, &entry.change, entry.today);
                    }
                }
            }
            let mut links = relationships::refresh(&mut shown);
            self.shown.extend(shown.into_iter().map(|project| {
                let id = project.project.id.clone();
                let links = links.remove(&id).unwrap_or_default();
                (
                    id,
                    ShownProject {
                        snapshot: Arc::new(project),
                        links,
                    },
                )
            }));
        }
    }

    pub fn task(&self, project: &str, uid: &TaskUid, base: Option<Task>) -> Option<Task> {
        self.staged
            .get(project)
            .into_iter()
            .flatten()
            .filter(|entry| &entry.change.task().uid == uid)
            .fold(base, |task, entry| apply(&entry.change, task.as_ref()))
    }

    pub fn contains(&self, project: &str, uid: &str) -> bool {
        self.staged.get(project).is_some_and(|staged| {
            staged
                .iter()
                .any(|entry| entry.change.task().uid.as_str() == uid)
        })
    }
}

pub(crate) fn apply(change: &TaskChange, base: Option<&Task>) -> Option<Task> {
    match (change.before(), change.after()) {
        (Some(before), Some(after)) => {
            let mut task = apply_task_edit(before, after, base.unwrap_or(before)).task;
            task.updated = after.updated;
            Some(task)
        }
        (None, after) => after.cloned(),
        (_, None) => None,
    }
}

fn apply_to_snapshot(snapshot: &mut ProjectSnapshot, change: &TaskChange, today: Date) {
    let uid = change.task().uid.as_str();
    let position = snapshot.tasks.iter().position(|row| row.summary.uid == uid);
    let Some(after) = change.after() else {
        if let Some(position) = position {
            snapshot.tasks.remove(position);
        }
        return;
    };
    let Some(config) = snapshot.config.as_ref() else {
        return;
    };
    let old = position.map(|pos| &snapshot.tasks[pos]);
    let base = old.map(|row| task_from_row(row, after.uid.clone()));
    let task = apply(change, base.as_ref()).unwrap_or_else(|| after.clone());
    let key = snapshot.remote.as_ref().map_or_else(
        || task.key.clone(),
        |remote| remote.names.client_key(&task.key).into_owned(),
    );
    let mut row = build_task_row(
        &snapshot.project,
        config,
        &snapshot.display_name(),
        task_summary(&task, key),
        &BTreeMap::new(),
        &today.to_string(),
    );
    if let Some(old) = old {
        row.progress = old.progress.clone();
        row.waits = old.waits.clone();
        row.is_eligible = old.is_eligible && !row.is_terminal;
        row.eligibility_unknown = old.eligibility_unknown;
    }
    if task.depends_on.is_empty() {
        row.waits.clear();
        row.is_eligible = !row.is_terminal;
        row.eligibility_unknown = false;
    }
    if let Some(position) = position {
        snapshot.tasks[position] = row;
    } else {
        snapshot.tasks.push(row);
    }
}

fn task_from_row(row: &crate::service::TaskRow, uid: TaskUid) -> Task {
    let data = &row.summary;
    let updated = data
        .updated
        .as_deref()
        .and_then(|value| value.parse().ok())
        .unwrap_or(Timestamp::UNIX_EPOCH);
    Task {
        uid,
        key: data.key.clone(),
        title: data.title.clone(),
        state: data.state.clone(),
        created: updated,
        updated,
        due: data.due.clone(),
        priority: data.priority.clone(),
        tags: data.tags.clone(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: data.depends_on.clone(),
        parent: data.parent.clone(),
        fields: data.fields.clone(),
        body: String::new(),
    }
}

pub(crate) fn prepare(
    model: &AppModel,
    cmd: &mut WorkerCommand,
    editor_base: Option<Task>,
    today: Date,
    now: Timestamp,
) -> Result<Option<TaskChange>, ServiceError> {
    let Some(project_id) = cmd.project_id().map(str::to_owned) else {
        return Ok(None);
    };
    let Some(project) = model.project_snapshot(&project_id) else {
        return Ok(None);
    };
    let Some(config) = project.config.as_ref() else {
        return Ok(None);
    };

    if let WorkerCommand::CreateTask { draft, .. } = cmd {
        let uid = draft.uid.get_or_insert_with(TaskUid::generate).clone();
        let preview = prepare_task_draft(
            draft.clone(),
            config,
            model.snapshot.global_due_default.as_deref(),
            today,
        )?
        .preview(config, uid, now);
        validate_task(&preview, config)?;
        return Ok(Some(TaskChange::create(preview)));
    }
    let uid = match cmd {
        WorkerCommand::UpdateTask { uid, .. }
        | WorkerCommand::ChangeTask { uid, .. }
        | WorkerCommand::MoveTask { uid, .. }
        | WorkerCommand::CompleteTask { uid, .. }
        | WorkerCommand::DeleteTask { uid, .. }
        | WorkerCommand::SetParent { uid, .. }
        | WorkerCommand::AddDependency { uid, .. }
        | WorkerCommand::RemoveDependency { uid, .. } => uid,
        _ => return Ok(None),
    };
    let Some(uid) = TaskUid::parse(uid) else {
        return Ok(None);
    };
    let base = if let Some(remote) = &project.remote {
        remote.queue.task(&uid).cloned()
    } else {
        model
            .active_detail
            .as_ref()
            .filter(|detail| detail.project.id == project_id && detail.task.uid == uid)
            .map(|detail| detail.task.clone())
            .or_else(|| {
                project
                    .tasks
                    .iter()
                    .find(|row| row.summary.uid == uid.as_str())
                    .map(|row| task_from_row(row, uid.clone()))
            })
    };
    let base = match (editor_base, base) {
        (Some(mut editor), Some(current)) => {
            editor.key = current.key;
            editor.renumbered_from = current.renumbered_from;
            Some(editor)
        }
        (editor, current) => editor.or(current),
    };
    let Some(base) = model.pending_changes.task(&project_id, &uid, base) else {
        return Ok(None);
    };
    let mut after = base.clone();
    let mut options = EditOptions::default();
    match cmd {
        WorkerCommand::UpdateTask { changes, .. } | WorkerCommand::ChangeTask { changes, .. } => {
            let changes = checked_changes(changes.clone(), today)?;
            changes.validate_fields(config)?;
            changes.apply_to(&mut after);
            if let WorkerCommand::ChangeTask { tags, .. } = cmd {
                after.tags = tags.apply(&base.tags);
            }
        }
        WorkerCommand::MoveTask {
            target_state,
            force,
            ..
        } => {
            after.state = target_state.clone();
            options.allow_open_sub_tasks = *force;
        }
        WorkerCommand::CompleteTask { .. } => {
            after.state = resolve_default_terminal_state(config)
                .ok_or_else(|| ServiceError::Message("This project has no terminal state.".into()))?
                .to_owned();
        }
        WorkerCommand::DeleteTask { .. } => return Ok(Some(TaskChange::delete(base))),
        WorkerCommand::SetParent {
            expected_parent,
            target,
            ..
        } => {
            if &base.parent != expected_parent {
                return Err(ServiceError::Message(
                    "The parent has changed. Choose it again.".into(),
                ));
            }
            after.parent = target
                .as_deref()
                .map(|value| resolve_link(model, project, value))
                .transpose()?;
        }
        WorkerCommand::AddDependency { target, .. } => {
            let linked = resolve_link(model, project, target)?;
            if !after
                .depends_on
                .iter()
                .any(|value| value == linked.as_str())
            {
                after.depends_on.push(linked.as_str().to_owned());
            }
        }
        WorkerCommand::RemoveDependency { target, .. } => {
            let linked = resolve_link(model, project, target).ok();
            after.depends_on.retain(|value| {
                value != target && linked.as_ref().is_none_or(|id| id.as_str() != value)
            });
        }
        _ => return Ok(None),
    }
    if after.state != base.state {
        check_transition(&config.workflow, &base.state, &after.state)?;
        if !options.allow_open_sub_tasks
            && !config.workflow.terminal.contains(&base.state)
            && config.workflow.terminal.contains(&after.state)
        {
            ask_before_closing(model, project, &base, &after.state)?;
        }
    }
    Ok(Some(TaskChange::edit(base, after, options)))
}

fn resolve_link(
    model: &AppModel,
    project: &ProjectSnapshot,
    raw: &str,
) -> Result<TaskUid, ServiceError> {
    let raw = raw.trim();
    let qualified = parse_qualified_target(raw);
    let target_project = qualified.as_ref().map(|(project, _)| *project);
    let uid = TaskUid::parse(raw);
    let key = qualified
        .map(|(_, key)| key)
        .or_else(|| TaskKey::parse(raw));
    let matches: Vec<_> = model
        .projects()
        .filter(|candidate| {
            target_project.is_none_or(|target| {
                target == candidate.project.id || target == candidate.project.remote_id()
            }) && relationships::origin(candidate) == relationships::origin(project)
        })
        .flat_map(|candidate| candidate.tasks.iter().map(move |row| (candidate, row)))
        .filter(|(candidate, row)| {
            uid.as_ref()
                .is_some_and(|uid| uid.as_str() == row.summary.uid)
                || key.as_ref().is_some_and(|key| {
                    key.number != 0
                        && (key == &row.summary.key
                            || TaskUid::parse(&row.summary.uid)
                                .and_then(|uid| candidate.remote.as_ref()?.queue.task(&uid))
                                .is_some_and(|task| key == &task.key))
                })
        })
        .collect();
    match matches.as_slice() {
        [(_, row)] => TaskUid::parse(&row.summary.uid)
            .ok_or_else(|| ServiceError::Message("Invalid task identity.".into())),
        [] => Err(ServiceError::Message(format!("Could not find task {raw}."))),
        _ => Err(ServiceError::Message(format!(
            "Several tasks match {raw}. Choose a project."
        ))),
    }
}

fn ask_before_closing(
    model: &AppModel,
    project: &ProjectSnapshot,
    task: &Task,
    state: &str,
) -> Result<(), ServiceError> {
    let open: Vec<_> = model
        .projects()
        .filter(|candidate| relationships::origin(candidate) == relationships::origin(project))
        .flat_map(|candidate| &candidate.tasks)
        .filter(|row| row.summary.parent.as_ref() == Some(&task.uid) && !row.is_terminal)
        .map(|row| {
            let key = task_number_label(&row.summary.key);
            if row.project_id == project.project.id {
                format!("{key} ({})", row.summary.state)
            } else {
                format!("{}/{key} ({})", row.project_id, row.summary.state)
            }
        })
        .collect();
    if open.is_empty() {
        return Ok(());
    }
    let key = project.remote.as_ref().map_or_else(
        || task.key.clone(),
        |remote| remote.names.client_key(&task.key).into_owned(),
    );
    Err(ServiceError::ConfirmClose(Box::new(CloseQuestion {
        task: crate::service::TaskRef {
            project_id: project.project.id.clone(),
            uid: task.uid.as_str().into(),
            key,
        },
        state: state.into(),
        reason: format!("Open sub-tasks: {}", open.join(", ")),
    })))
}

pub(crate) fn generation(cmd: &WorkerCommand) -> Option<u64> {
    match cmd {
        WorkerCommand::CreateTask { generation, .. }
        | WorkerCommand::MoveTask { generation, .. }
        | WorkerCommand::CompleteTask { generation, .. }
        | WorkerCommand::DeleteTask { generation, .. } => Some(*generation),
        WorkerCommand::UpdateTask {
            project_generation, ..
        }
        | WorkerCommand::ChangeTask {
            project_generation, ..
        }
        | WorkerCommand::SetParent {
            project_generation, ..
        }
        | WorkerCommand::AddDependency {
            project_generation, ..
        }
        | WorkerCommand::RemoveDependency {
            project_generation, ..
        } => Some(*project_generation),
        _ => None,
    }
}

pub(crate) fn answered(event: &WorkerEvent) -> Option<(&str, u64)> {
    match event {
        WorkerEvent::TaskCreated {
            project_id,
            generation,
            ..
        }
        | WorkerEvent::TaskMoved {
            project_id,
            generation,
            ..
        }
        | WorkerEvent::TaskDeleted {
            project_id,
            generation,
            ..
        } => Some((project_id, *generation)),
        WorkerEvent::TaskUpdated {
            project_id,
            project_generation,
            ..
        }
        | WorkerEvent::DependencyChanged {
            project_id,
            project_generation,
            ..
        } => Some((project_id, *project_generation)),
        _ => None,
    }
}

pub(crate) fn task_number_label(key: &TaskKey) -> String {
    if key.number == 0 {
        "◇".into()
    } else {
        key.to_string()
    }
}

pub(crate) fn detail_task<'a>(model: &AppModel, detail: &'a TaskDetailData) -> Cow<'a, Task> {
    if !model
        .pending_changes
        .contains(&detail.project.id, detail.task.uid.as_str())
    {
        return Cow::Borrowed(&detail.task);
    }
    model
        .pending_changes
        .task(
            &detail.project.id,
            &detail.task.uid,
            Some(detail.task.clone()),
        )
        .map_or(Cow::Borrowed(&detail.task), Cow::Owned)
}

pub(crate) fn has_projected_links(model: &AppModel, detail: &TaskDetailData, task: &Task) -> bool {
    let Some(shown) = model.pending_changes.shown(&detail.project.id) else {
        return false;
    };
    task.parent.is_some()
        || !task.depends_on.is_empty()
        || detail.hierarchy.parent.is_some()
        || !detail.dependencies.is_empty()
        || !detail.hierarchy.sub_tasks.is_empty()
        || shown
            .tasks
            .iter()
            .any(|row| row.summary.uid == task.uid.as_str() && row.progress.is_some())
}

pub(crate) fn detail_links(
    model: &AppModel,
    detail: &TaskDetailData,
    task: &Task,
) -> (Vec<cadet_core::Dependency>, cadet_app::TaskHierarchy) {
    let projected = model
        .pending_changes
        .shown
        .get(&detail.project.id)
        .and_then(|project| project.links.get(task.uid.as_str()));
    let unavailable = |project: Option<&str>| {
        project.is_some_and(|id| {
            model
                .project_snapshot(id)
                .is_none_or(|p| p.config.is_none() || p.error.is_some())
        })
    };
    let mut dependencies = projected.map_or_else(Vec::new, |links| links.dependencies.clone());
    for link in &mut dependencies {
        if link.key.is_none()
            && let Some(cached) = detail
                .dependencies
                .iter()
                .find(|dep| dep.uid == link.uid && unavailable(dep.project.as_deref()))
        {
            *link = cached.clone();
        }
    }
    let mut hierarchy = projected.map_or_else(cadet_app::TaskHierarchy::default, |links| {
        links.hierarchy.clone()
    });
    hierarchy.warnings.clone_from(&detail.hierarchy.warnings);
    if let Some(parent) = hierarchy.parent.as_mut()
        && parent.key.is_none()
        && let Some(cached) = detail.hierarchy.parent.as_ref().filter(|cached| {
            cached.uid == parent.uid
                && (cached.reason == Some("not_loaded_yet")
                    || unavailable(cached.project.as_deref()))
        })
    {
        *parent = cached.clone();
    }
    hierarchy.sub_tasks.extend(
        detail
            .hierarchy
            .sub_tasks
            .iter()
            .filter(|child| unavailable(child.project.as_deref()))
            .cloned(),
    );
    (dependencies, hierarchy)
}
