use crate::service::{
    ChooseTerminalQuestion, CloseQuestion, ProjectSnapshot, ServiceError, TaskDetailData,
    WorkerCommand, WorkerEvent, build_task_row, checked_changes, parse_qualified_target,
    prepare_task_draft, task_summary,
};
use crate::state::{AppModel, SourceState};
use cadet_app::outbox::{EditOptions, TaskChange};
use cadet_app::{CompletionTarget, resolve_completion_target};
use cadet_core::{
    DependencyLink, Task, TaskKey, TaskUid, check_transition, merge::apply_task_edit, validate_task,
};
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

    pub fn refresh(
        &mut self,
        bases: &[ProjectSnapshot],
        sources: &[SourceState],
        changed_project: Option<&str>,
    ) {
        let changed_origin = if let Some(id) = changed_project {
            let Some(project) = bases.iter().find(|base| base.project.id == id) else {
                return;
            };
            let origin = relationships::origin(project);
            let refresh_local = origin != relationships::Origin::Local
                && bases.iter().any(|base| {
                    relationships::origin(base) == relationships::Origin::Local
                        && self.staged.contains_key(&base.project.id)
                });
            self.shown.retain(|_, shown| {
                let shown_origin = relationships::origin(&shown.snapshot);
                shown_origin != origin
                    && (!refresh_local || shown_origin != relationships::Origin::Local)
            });
            Some((origin, refresh_local))
        } else {
            self.shown.clear();
            None
        };
        let changed_origins: std::collections::BTreeSet<_> = bases
            .iter()
            .filter(|base| {
                let base_origin = relationships::origin(base);
                changed_origin
                    .as_ref()
                    .is_none_or(|(origin, refresh_local)| {
                        *origin == base_origin
                            || (*refresh_local && base_origin == relationships::Origin::Local)
                    })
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
            let mut links = relationships::refresh(&mut shown, bases, sources);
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

    pub fn has_project(&self, project: &str) -> bool {
        self.staged.contains_key(project)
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
    let queued = project
        .remote
        .as_ref()
        .is_some_and(|remote| remote.queue.enabled());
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
            require_terminal,
            ..
        } => {
            if *require_terminal {
                if !config.workflow.states.iter().any(|s| s == target_state) {
                    if !queued {
                        return Ok(None);
                    }
                    return Err(cadet_core::CoreError::UnknownState(target_state.clone()).into());
                }
                if !config.workflow.terminal.iter().any(|s| s == target_state) {
                    if !queued {
                        return Ok(None);
                    }
                    return Err(ServiceError::Message(format!(
                        "state `{target_state}` is not a terminal state in project `{project_id}`"
                    )));
                }
            }
            after.state = target_state.clone();
            options.allow_open_sub_tasks = *force;
            options.require_terminal = *require_terminal;
        }
        WorkerCommand::CompleteTask { .. } => match resolve_completion_target(config) {
            CompletionTarget::Resolved(state) => {
                after.state = state.to_owned();
                options.require_terminal = true;
            }
            CompletionTarget::NoneConfigured => {
                if !queued {
                    return Ok(None);
                }
                return Err(ServiceError::Message(format!(
                    "project `{project_id}` has no terminal state configured, so completion is unavailable"
                )));
            }
            CompletionTarget::Choose(states) => {
                if !queued {
                    return Ok(None);
                }
                let key = project.remote.as_ref().map_or_else(
                    || base.key.clone(),
                    |remote| remote.names.client_key(&base.key).into_owned(),
                );
                return Err(ServiceError::ChooseTerminal(Box::new(
                    ChooseTerminalQuestion {
                        task: crate::service::TaskRef {
                            project_id: project.project.id.clone(),
                            uid: base.uid.as_str().into(),
                            key,
                        },
                        current_state: base.state.clone(),
                        states: states.into_iter().map(str::to_string).collect(),
                    },
                )));
            }
        },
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
            if relationships::origin(project) == relationships::Origin::Local {
                let Some(linked) = resolve_local_dependency_link(model, target, true) else {
                    return Ok(None);
                };
                let canonical = linked.canonical();
                if !after
                    .depends_on
                    .iter()
                    .any(|value| DependencyLink::matches_stored(value, &canonical))
                {
                    after.depends_on.push(canonical);
                }
            } else {
                let linked = resolve_link(model, project, target)?;
                if !after
                    .depends_on
                    .iter()
                    .any(|value| value == linked.as_str())
                {
                    after.depends_on.push(linked.as_str().to_owned());
                }
            }
        }
        WorkerCommand::RemoveDependency {
            target,
            exact_stored,
            ..
        } => {
            if relationships::origin(project) == relationships::Origin::Local {
                let raw = target.trim();
                if *exact_stored {
                    after.depends_on.retain(|value| {
                        value != target
                            && value != raw
                            && !DependencyLink::matches_stored(value, raw)
                    });
                } else if let Some(parsed) = DependencyLink::parse(raw)
                    && !parsed.authority.is_local()
                {
                    let canonical = parsed.canonical();
                    after
                        .depends_on
                        .retain(|value| !DependencyLink::matches_stored(value, &canonical));
                } else if let Some(uid) = TaskUid::parse(raw) {
                    let matching: Vec<String> = after
                        .depends_on
                        .iter()
                        .filter(|existing| {
                            existing.as_str() == raw
                                || DependencyLink::parse(existing)
                                    .is_some_and(|parsed| parsed.uid == uid)
                        })
                        .cloned()
                        .collect();
                    if matching.len() > 1 {
                        return Err(ServiceError::Message(format!(
                            "{raw} matches multiple prerequisites ({}) — pass the full reference to remove one",
                            matching.join(", ")
                        )));
                    }
                    after.depends_on.retain(|existing| {
                        existing.as_str() != raw
                            && !DependencyLink::parse(existing)
                                .is_some_and(|parsed| parsed.uid == uid)
                    });
                } else if let Some(linked) = resolve_local_dependency_link(model, raw, false) {
                    let canonical = linked.canonical();
                    after.depends_on.retain(|value| {
                        value != raw && !DependencyLink::matches_stored(value, &canonical)
                    });
                } else {
                    return Ok(None);
                }
            } else {
                let linked = resolve_link(model, project, target).ok();
                after.depends_on.retain(|value| {
                    value != target && linked.as_ref().is_none_or(|id| id.as_str() != value)
                });
            }
        }
        _ => return Ok(None),
    }
    if after.state != base.state {
        check_transition(&config.workflow, &base.state, &after.state)?;
        if !options.allow_open_sub_tasks
            && !config.workflow.terminal.contains(&base.state)
            && config.workflow.terminal.contains(&after.state)
        {
            ask_before_closing(
                model,
                project,
                &base,
                &after.state,
                options.require_terminal,
            )?;
        }
    }
    Ok(Some(TaskChange::edit(base, after, options)))
}

fn alias_key_for_candidate(candidate: &ProjectSnapshot, key: &TaskKey) -> Option<TaskKey> {
    candidate
        .remote
        .as_ref()
        .and_then(|r| r.names.prefix())
        .is_none()
        .then(|| {
            candidate
                .config
                .as_ref()
                .and_then(|c| c.resolve_alias_key(key))
        })
        .flatten()
}

fn link_for_candidate(candidate: &ProjectSnapshot, uid: TaskUid) -> DependencyLink {
    match relationships::origin(candidate) {
        relationships::Origin::Local => DependencyLink::local(uid),
        relationships::Origin::Source(src) => DependencyLink::source(src, uid),
        relationships::Origin::Standalone(id) => DependencyLink::remote_project(id, uid),
    }
}

fn resolve_local_dependency_link(
    model: &AppModel,
    raw: &str,
    require_verified_remote: bool,
) -> Option<DependencyLink> {
    let raw = raw.trim();
    if let Some(link) = DependencyLink::parse(raw)
        && !link.authority.is_local()
    {
        let matching = model.projects().any(|candidate| {
            let matches_auth = match (&link.authority, relationships::origin(candidate)) {
                (
                    cadet_core::DependencyAuthority::Source(src),
                    relationships::Origin::Source(c_src),
                ) => src == c_src,
                (
                    cadet_core::DependencyAuthority::RemoteProject(id),
                    relationships::Origin::Standalone(c_id),
                ) => id == c_id,
                _ => false,
            };
            matches_auth
                && (!require_verified_remote
                    || relationships::is_remote_project_verified(candidate, &model.sources))
                && candidate
                    .tasks
                    .iter()
                    .any(|row| row.summary.uid == link.uid.as_str())
        });
        return matching.then_some(link);
    }
    if let Some(uid) = TaskUid::parse(raw) {
        let matches: Vec<_> = model
            .projects()
            .filter(|candidate| relationships::origin(candidate) == relationships::Origin::Local)
            .flat_map(|candidate| &candidate.tasks)
            .filter(|row| row.summary.uid == uid.as_str())
            .collect();
        return (matches.len() == 1).then(|| DependencyLink::local(uid));
    }
    if let Some((target_project, key)) = parse_qualified_target(raw) {
        if key.number == 0 {
            return None;
        }
        let candidate = model
            .projects()
            .find(|candidate| candidate.project.id == target_project)?;
        if require_verified_remote
            && relationships::origin(candidate) != relationships::Origin::Local
            && !relationships::is_remote_project_verified(candidate, &model.sources)
        {
            return None;
        }
        let alias = alias_key_for_candidate(candidate, &key);
        let matches: Vec<_> = candidate
            .tasks
            .iter()
            .filter(|row| {
                key == row.summary.key
                    || alias.as_ref() == Some(&row.summary.key)
                    || TaskUid::parse(&row.summary.uid)
                        .and_then(|uid| candidate.remote.as_ref()?.queue.task(&uid))
                        .is_some_and(|task| key == task.key || alias.as_ref() == Some(&task.key))
            })
            .collect();
        if let [row] = matches.as_slice() {
            let uid = TaskUid::parse(&row.summary.uid)?;
            return Some(link_for_candidate(candidate, uid));
        }
        return None;
    }
    let key = TaskKey::parse(raw)?;
    if key.number == 0 {
        return None;
    }
    let prefix_owners: Vec<_> = model
        .projects()
        .filter(|candidate| {
            if let Some(display_prefix) = candidate.remote.as_ref().and_then(|r| r.names.prefix()) {
                display_prefix.eq_ignore_ascii_case(&key.prefix)
            } else {
                candidate
                    .config
                    .as_ref()
                    .is_some_and(|c| c.has_prefix_ignore_case(&key.prefix))
            }
        })
        .collect();
    if prefix_owners.len() > 1 {
        return None;
    }
    let key = &key;
    let matches: Vec<_> = model
        .projects()
        .flat_map(|candidate| {
            let alias = alias_key_for_candidate(candidate, key);
            candidate
                .tasks
                .iter()
                .filter(move |row| {
                    &row.summary.key == key || alias.as_ref() == Some(&row.summary.key)
                })
                .map(move |row| (candidate, row))
        })
        .collect();
    let [(candidate, row)] = matches.as_slice() else {
        return None;
    };
    if require_verified_remote
        && relationships::origin(candidate) != relationships::Origin::Local
        && !relationships::is_remote_project_verified(candidate, &model.sources)
    {
        return None;
    }
    let uid = TaskUid::parse(&row.summary.uid)?;
    Some(link_for_candidate(candidate, uid))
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
                    let alias = alias_key_for_candidate(candidate, key);
                    key.number != 0
                        && (key == &row.summary.key
                            || alias.as_ref() == Some(&row.summary.key)
                            || TaskUid::parse(&row.summary.uid)
                                .and_then(|uid| candidate.remote.as_ref()?.queue.task(&uid))
                                .is_some_and(|task| {
                                    key == &task.key || alias.as_ref() == Some(&task.key)
                                }))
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
    require_terminal: bool,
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
        require_terminal,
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
    for (idx, link) in dependencies.iter_mut().enumerate() {
        if link.key.is_none()
            && !matches!(
                link.reason,
                Some("unreadable_project" | "not_found_in_source")
            )
            && let Some(raw_link) = task.depends_on.get(idx)
            && let Some(cached) = detail
                .task
                .depends_on
                .iter()
                .zip(detail.dependencies.iter())
                .find(|(stored, dep)| {
                    DependencyLink::matches_stored(stored, raw_link)
                        && unavailable(dep.project.as_deref())
                })
                .map(|(_, dep)| dep)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs::ThemeMode;
    use crate::remote::{RemoteState, SourceSnapshot};
    use crate::service::{CadetService, TaskQueue};
    use cadet_app::TaskDraft;
    use cadet_core::{BackendError, ProjectConfig};
    use cadet_registry::{BackendKind, CadetSource, Project, ProjectRename, Registry};
    use cadet_sources::ProjectNames;
    use std::collections::HashSet;

    fn project_toml(id: &str, name: &str, prefix: &str, aliases: &[&str]) -> String {
        let aliases_line = if aliases.is_empty() {
            String::new()
        } else {
            let quoted: Vec<String> = aliases.iter().map(|a| format!("\"{a}\"")).collect();
            format!("prefix_aliases = [{}]\n", quoted.join(", "))
        };
        format!(
            "[project]\nid = \"{id}\"\nname = \"{name}\"\nprefix = \"{prefix}\"\n{aliases_line}\n[workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
        )
    }

    fn remote_snapshot(
        reg: &Registry,
        full_id: &str,
        server_prefix: &str,
        aliases: &[&str],
        today: Date,
    ) -> (ProjectSnapshot, Task) {
        let remote_id = full_id.split_once('/').unwrap().1;
        let names = ProjectNames::new(reg, full_id);
        let mut cfg =
            ProjectConfig::parse(&project_toml(remote_id, remote_id, server_prefix, aliases))
                .unwrap();
        names.display_config(&mut cfg);
        let project = Project {
            id: full_id.into(),
            path: None,
            place: None,
            backend: BackendKind::Remote,
            url: Some("http://127.0.0.1:9999".into()),
            remote_project: Some(remote_id.into()),
            token_env: None,
            source: Some("studio".into()),
            dirs: Vec::new(),
        };
        let uid = TaskUid::generate();
        let mut task = TaskDraft {
            title: format!("{remote_id} task"),
            ..Default::default()
        }
        .preview(&cfg, uid, Timestamp::now());
        task.key = TaskKey::new(server_prefix, 1);
        let shown_key = names.client_key(&task.key).into_owned();
        let row = build_task_row(
            &project,
            &cfg,
            remote_id,
            task_summary(&task, shown_key),
            &BTreeMap::new(),
            &today.to_string(),
        );
        let snapshot = ProjectSnapshot {
            project,
            config: Some(cfg),
            tasks: vec![row],
            warnings: Vec::new(),
            error: None,
            lock_busy: false,
            pending_adoption: 0,
            earliest_pending_since_ms: None,
            can_undo: false,
            reconciled_clean: true,
            known_paths: HashSet::new(),
            db_stamp: None,
            md_stamp: None,
            remote: Some(RemoteState {
                queue: TaskQueue::Unsupported,
                outbox_target: None,
                names,
                synced_ms: Some(1_000),
                listed: true,
                storage: None,
                access: cadet_sources::ProjectAccess::Listed,
                capabilities: cadet_core::SourceCapabilities::full(),
                binding: None,
                token_fingerprint: None,
                problem: None,
            }),
        };
        (snapshot, task)
    }

    #[test]
    fn prepare_dependency_and_parent_resolve_old_prefix_aliases_and_preserve_display_override() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let alpha_dir = root.join("alpha");
        let beta_dir = root.join("beta");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&alpha_dir).unwrap();
        std::fs::create_dir_all(&beta_dir).unwrap();

        let alpha_cfg_path = alpha_dir.join("project.toml");
        std::fs::write(&alpha_cfg_path, project_toml("alpha", "Alpha", "OLD", &[])).unwrap();
        std::fs::write(
            beta_dir.join("project.toml"),
            project_toml("beta", "Beta", "BET", &[]),
        )
        .unwrap();

        let mut studio_source = CadetSource::cadet("http://127.0.0.1:9999");
        studio_source.renames = BTreeMap::from([(
            "work".into(),
            ProjectRename {
                prefix: Some("SWORK".into()),
                name: None,
            },
        )]);
        let mut reg = Registry::load_from(home.clone()).unwrap();
        reg.upsert_project(Project {
            id: "alpha".into(),
            path: Some(alpha_dir.clone()),
            place: None,
            backend: BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: Vec::new(),
        });
        reg.upsert_project(Project {
            id: "beta".into(),
            path: Some(beta_dir.clone()),
            place: None,
            backend: BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: Vec::new(),
        });
        reg.put_source("studio", &studio_source, false).unwrap();
        reg.put_rename(
            "studio/work",
            &ProjectRename {
                prefix: Some("SWORK".into()),
                name: None,
            },
        )
        .unwrap();
        reg.save().unwrap();

        let reg = Registry::load_existing(home.clone()).unwrap();
        let alpha_uid = {
            let proj = reg.find("alpha").unwrap();
            let lock = reg.lock_tasks(proj, |_| {}).unwrap();
            let app = reg.open_local_app(proj, &lock).unwrap();
            let t1 = app.add("Alpha task").unwrap();
            app.rename_prefix(
                "NEW",
                Some(&alpha_cfg_path),
                || {
                    std::fs::read_to_string(&alpha_cfg_path)
                        .map_err(|e| BackendError::Io(e.to_string()).into())
                },
                |body| {
                    std::fs::write(&alpha_cfg_path, body)
                        .map_err(|e| BackendError::Io(e.to_string()).into())
                },
                1_000,
            )
            .unwrap();
            t1.uid
        };
        let beta_uid = {
            let proj = reg.find("beta").unwrap();
            let lock = reg.lock_tasks(proj, |_| {}).unwrap();
            let app = reg.open_local_app(proj, &lock).unwrap();
            app.add("Beta task").unwrap().uid
        };

        let today = Date::constant(2026, 12, 30);
        let now = Timestamp::now();
        let (plain_snap, plain_task) =
            remote_snapshot(&reg, "studio/plain", "SRV", &["SROLD"], today);
        let (work_snap, work_task) =
            remote_snapshot(&reg, "studio/work", "SRV2", &["OVOLD"], today);

        let svc = CadetService::new(home.clone());
        let mut ws = svc.load_workspace(today);
        ws.sources = vec![SourceSnapshot {
            name: "studio".into(),
            config: Ok(studio_source),
            provider_label: Some("Cadet server".into()),
            account_id: None,
            completeness: cadet_sources::ListingCompleteness::Complete,
            capabilities: cadet_core::SourceCapabilities::full(),
            synced_ms: Some(1_000),
            server_version: None,
            hidden: Vec::new(),
            warnings: Vec::new(),
        }];
        ws.projects.push(plain_snap);
        ws.projects.push(work_snap);

        let mut model = AppModel::new(home, ThemeMode::System);
        model.apply_workspace_snapshot(1, ws);

        for target in ["OLD-1", "alpha/OLD-1"] {
            let mut add_cmd = WorkerCommand::AddDependency {
                project_id: "beta".into(),
                uid: beta_uid.as_str().into(),
                target: target.into(),
                target_project: None,
                detail_generation: 1,
                project_generation: 1,
                today,
            };
            let change = prepare(&model, &mut add_cmd, None, today, now)
                .unwrap()
                .expect("alias dependency must prepare");
            assert_eq!(change.task().depends_on, vec![alpha_uid.as_str()]);

            let mut rm_cmd = WorkerCommand::RemoveDependency {
                project_id: "beta".into(),
                uid: beta_uid.as_str().into(),
                target: target.into(),
                exact_stored: false,
                target_project: None,
                detail_generation: 2,
                project_generation: 2,
                today,
            };
            let removed = prepare(&model, &mut rm_cmd, Some(change.task().clone()), today, now)
                .unwrap()
                .expect("alias dependency removal must prepare");
            assert!(removed.task().depends_on.is_empty());
        }

        for target in ["OLD-1", "alpha/OLD-1"] {
            let mut parent_cmd = WorkerCommand::SetParent {
                project_id: "beta".into(),
                uid: beta_uid.as_str().into(),
                expected_parent: None,
                target: Some(target.into()),
                target_project: None,
                detail_generation: 3,
                project_generation: 3,
                today,
            };
            let change = prepare(&model, &mut parent_cmd, None, today, now)
                .unwrap()
                .expect("alias parent must prepare");
            assert_eq!(change.task().parent, Some(alpha_uid.clone()));
        }

        let expected_plain_link = format!("source:studio/{}", plain_task.uid.as_str());
        for target in ["SROLD-1", "studio/plain/SROLD-1"] {
            let mut add_cmd = WorkerCommand::AddDependency {
                project_id: "beta".into(),
                uid: beta_uid.as_str().into(),
                target: target.into(),
                target_project: None,
                detail_generation: 4,
                project_generation: 4,
                today,
            };
            let change = prepare(&model, &mut add_cmd, None, today, now)
                .unwrap()
                .expect("remote alias dependency must prepare");
            assert_eq!(change.task().depends_on, vec![expected_plain_link.clone()]);
        }

        let expected_work_link = format!("source:studio/{}", work_task.uid.as_str());
        for target in ["SWORK-1", "studio/work/SWORK-1"] {
            let mut add_cmd = WorkerCommand::AddDependency {
                project_id: "beta".into(),
                uid: beta_uid.as_str().into(),
                target: target.into(),
                target_project: None,
                detail_generation: 5,
                project_generation: 5,
                today,
            };
            let change = prepare(&model, &mut add_cmd, None, today, now)
                .unwrap()
                .expect("client display override must prepare");
            assert_eq!(change.task().depends_on, vec![expected_work_link.clone()]);
        }
        for target in ["OVOLD-1", "studio/work/OVOLD-1"] {
            let mut add_cmd = WorkerCommand::AddDependency {
                project_id: "beta".into(),
                uid: beta_uid.as_str().into(),
                target: target.into(),
                target_project: None,
                detail_generation: 6,
                project_generation: 6,
                today,
            };
            assert!(
                prepare(&model, &mut add_cmd, None, today, now)
                    .unwrap()
                    .is_none(),
                "server alias `{target}` must not bypass client display override"
            );
        }

        for target in ["SROLD-1", "studio/plain/SROLD-1"] {
            let mut parent_cmd = WorkerCommand::SetParent {
                project_id: "studio/work".into(),
                uid: work_task.uid.as_str().into(),
                expected_parent: None,
                target: Some(target.into()),
                target_project: None,
                detail_generation: 7,
                project_generation: 7,
                today,
            };
            let change = prepare(&model, &mut parent_cmd, Some(work_task.clone()), today, now)
                .unwrap()
                .expect("remote sibling alias parent must prepare");
            assert_eq!(change.task().parent, Some(plain_task.uid.clone()));
        }
        let mut override_parent = WorkerCommand::SetParent {
            project_id: "studio/plain".into(),
            uid: plain_task.uid.as_str().into(),
            expected_parent: None,
            target: Some("SWORK-1".into()),
            target_project: None,
            detail_generation: 8,
            project_generation: 8,
            today,
        };
        let override_change = prepare(
            &model,
            &mut override_parent,
            Some(plain_task.clone()),
            today,
            now,
        )
        .unwrap()
        .expect("client display override parent must prepare");
        assert_eq!(override_change.task().parent, Some(work_task.uid.clone()));

        for target in ["OVOLD-1", "studio/work/OVOLD-1"] {
            let mut bypassed_parent = WorkerCommand::SetParent {
                project_id: "studio/plain".into(),
                uid: plain_task.uid.as_str().into(),
                expected_parent: None,
                target: Some(target.into()),
                target_project: None,
                detail_generation: 9,
                project_generation: 9,
                today,
            };
            assert!(
                prepare(
                    &model,
                    &mut bypassed_parent,
                    Some(plain_task.clone()),
                    today,
                    now,
                )
                .is_err(),
                "server alias `{target}` must not bypass client display override in resolve_link"
            );
        }
    }
}
