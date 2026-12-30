use crate::json::{KeyOutput, SCHEMA_VERSION};
use crate::{
    SilentFailure, collect_reconcile_warnings, collect_warnings, find_project, format_write_key,
    jiff_now_ms, known_projects, lock_project, lookup::remote_source_transfer_error,
    open_app_with_remote, open_remote, output, terminal_safe,
};
use cadet_app::{
    AlreadyMoved, App, AppError, CancelResult, OpenTransfer, OpenTransferBatch, TaskPlan,
    TransferDestination, TransferExecutionReport, TransferOptions, TransferPlan, TransferRunner,
    TransferStage, TransferredItem, cancel_open_transfer_with_options,
    check_task_compatibility_with_priority, execute_transfer_plan, format_malformed_batch_error,
    load_all_open_transfers, load_open_transfer_batches, malformed_batch_concerns_project,
    remove_open_transfer_batch, topological_order,
};
use cadet_core::{
    Backend, BackendError, Capability, ProjectConfig, Revision, Task, TaskKey, TaskUid,
    TransferExtra, TransferRecord,
};
use cadet_registry::{BackendKind, Project, Registry};
use cadet_sources::{ProjectNames, SourceBackend};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

pub(crate) struct TransferArgs {
    pub keys: Vec<String>,
    pub to: Option<String>,
    pub dry_run: bool,
    pub state: Option<String>,
    pub priority: Option<String>,
    pub drop_fields: bool,
    pub with_sub_tasks: bool,
    pub cancel: bool,
    pub leave_copy: bool,
    pub json: bool,
    pub foreign_write: bool,
}

struct CliTransferRunner<'a> {
    reg: &'a Registry,
    source: &'a Project,
    target: Option<&'a Project>,
    target_remote: Option<Box<dyn SourceBackend>>,
    target_config: Option<ProjectConfig>,
    transfers_dir: PathBuf,
}

impl TransferRunner for CliTransferRunner<'_> {
    fn transfers_dir(&self) -> &Path {
        &self.transfers_dir
    }

    fn target_config(&self) -> Option<&ProjectConfig> {
        self.target_config.as_ref()
    }

    fn display_target_key<'a>(&self, key: &'a TaskKey) -> std::borrow::Cow<'a, TaskKey> {
        match self.target {
            Some(project) => ProjectNames::new(self.reg, &project.id).client_key(key),
            None => std::borrow::Cow::Borrowed(key),
        }
    }

    fn with_source<T>(&self, f: impl FnOnce(&App) -> Result<T, AppError>) -> Result<T, AppError> {
        run_locked(self.reg, self.source, None, f)
    }

    fn with_target<T>(&self, f: impl FnOnce(&App) -> Result<T, AppError>) -> Result<T, AppError> {
        let target = self
            .target
            .ok_or_else(|| AppError::Refused("target project is not available".into()))?;
        run_locked(
            self.reg,
            target,
            self.target_remote
                .as_deref()
                .and_then(SourceBackend::clone_backend),
            f,
        )
    }

    fn lock_transfer(&self) -> Result<Box<dyn std::any::Any>, AppError> {
        let file = cadet_registry::lock_transfer(&self.reg.root, |limit| {
            output::write_stderr_line(&format!(
                "waiting up to {}s for the transfer lock",
                limit.as_secs()
            ));
        })
        .map_err(|e| BackendError::Io(e.to_string()))?;
        Ok(Box::new(file))
    }
}

fn run_locked<T>(
    reg: &Registry,
    project: &Project,
    remote: Option<Box<dyn SourceBackend>>,
    f: impl FnOnce(&App) -> Result<T, AppError>,
) -> Result<T, AppError> {
    let lock = lock_project(reg, project).map_err(|e| BackendError::Io(e.to_string()))?;
    let mut stderr = Vec::new();
    let app = open_app_with_remote(reg, project, &lock, remote, &mut stderr)
        .map_err(|e| AppError::Refused(e.to_string()))?;
    let res = f(&app);
    collect_warnings(&app, &mut stderr);
    drop(app);
    drop(lock);
    output::write_stderr_lines(&stderr);
    res
}

#[derive(Serialize)]
struct TransferPreviewOutput {
    schema_version: u8,
    dry_run: bool,
    ready: bool,
    from_project: String,
    to_project: String,
    tasks: Vec<PreviewTaskOutput>,
}

#[derive(Serialize)]
struct PreviewTaskOutput {
    uid: String,
    from_key: String,
    title: String,
    state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    state_from: Option<String>,
    priority: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    priority_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    dropped_fields: Vec<FieldMismatchOutput>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    incompatible_fields: Vec<FieldMismatchOutput>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    frontmatter_errors: Vec<FieldMismatchOutput>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    missing_required_fields: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    priority_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    due_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    validation_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    already_moved_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_key: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    resuming: bool,
}

#[derive(Serialize)]
struct FieldMismatchOutput {
    name: String,
    value: String,
    reason: String,
}

#[derive(Serialize)]
struct TransferRunOutput {
    schema_version: u8,
    dry_run: bool,
    from_project: String,
    to_project: String,
    moved: Vec<MovedItemOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failed: Option<FailedItemOutput>,
}

#[derive(Serialize)]
struct MovedItemOutput {
    uid: String,
    from_key: String,
    to_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_key: Option<String>,
    title: String,
    state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    state_from: Option<String>,
    priority: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    priority_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    dropped_fields: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    already_moved: bool,
}

#[derive(Serialize)]
struct FailedItemOutput {
    uid: String,
    from_key: String,
    error: String,
}

#[derive(Serialize)]
struct CancelOutput {
    schema_version: u8,
    cancelled: Vec<CancelledItemOutput>,
}

#[derive(Serialize)]
struct CancelledItemOutput {
    uid: String,
    source_key: String,
    target_project: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_key: Option<String>,
    removed_target_copy: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    left_target_copy: bool,
}

fn canonicalize_or_ancestor(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut cur = abs.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canon) = std::fs::canonicalize(cur) {
            let mut out = canon;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (cur.file_name(), cur.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return abs,
        }
    }
}

fn check_non_overlapping_projects(source: &Project, target: &Project) -> Result<(), String> {
    let (Some(src_place), Some(dst_place)) = (source.place(), target.place()) else {
        return Ok(());
    };
    let src_store = canonicalize_or_ancestor(&src_place.store);
    let dst_store = canonicalize_or_ancestor(&dst_place.store);
    let src_config = canonicalize_or_ancestor(&src_place.config);
    let dst_config = canonicalize_or_ancestor(&dst_place.config);
    if src_config == dst_config {
        return Err(format!(
            "cannot transfer between `{}` and `{}`: both projects share config `{}`",
            source.id,
            target.id,
            src_config.display()
        ));
    }
    match (source.backend, target.backend) {
        (BackendKind::Markdown, BackendKind::Markdown)
            if src_store == dst_store
                || src_store.starts_with(&dst_store)
                || dst_store.starts_with(&src_store) =>
        {
            return Err(format!(
                "cannot transfer between `{}` ({}) and `{}` ({}): their folders overlap",
                source.id,
                src_store.display(),
                target.id,
                dst_store.display()
            ));
        }
        (BackendKind::LocalDb, BackendKind::LocalDb) if src_store == dst_store => {
            return Err(format!(
                "cannot transfer between `{}` and `{}`: both projects use database `{}`",
                source.id,
                target.id,
                src_store.display()
            ));
        }
        _ => {}
    }
    Ok(())
}

fn leave_copy_hint_for_target(
    transfers_dir: &Path,
    source_id: &str,
    target_id: &str,
) -> Option<String> {
    let (open, _) = load_all_open_transfers(transfers_dir).ok()?;
    let intent = open.into_iter().find(|i| {
        i.source_project == source_id
            && i.target_project == target_id
            && i.stage != TransferStage::SourceRemoved
    })?;
    Some(format!(
        " — if `{target_id}` is gone, close the open transfer and keep the source with `{}`",
        intent.cancel_leave_copy_command()
    ))
}

pub(crate) fn run(
    reg: &Registry,
    source: &Project,
    args: TransferArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    if source.backend == BackendKind::Remote {
        if let Some(src_name) = source.source.as_deref() {
            return Err(remote_source_transfer_error(reg, &source.id, src_name).into());
        }
        return Err(format!(
            "cannot transfer from remote project `{}` — run `cadet transfer` on the machine that stores this project",
            source.id
        )
        .into());
    }

    if args.cancel {
        return run_cancel(
            reg,
            source,
            &args.keys,
            args.with_sub_tasks,
            args.leave_copy,
            args.json,
            args.foreign_write,
        );
    }

    let transfers_dir = reg.root.join("transfers");
    let to_id = args
        .to
        .as_deref()
        .ok_or("missing `--to <project>`")?
        .trim()
        .to_string();
    let target = match find_project(reg, &to_id) {
        Ok(Some(project)) => project,
        Ok(None) => {
            let hint =
                leave_copy_hint_for_target(&transfers_dir, &source.id, &to_id).unwrap_or_default();
            return Err(format!(
                "unknown project `{to_id}` (known: {}){hint}",
                known_projects(reg)
            )
            .into());
        }
        Err(err) => {
            let hint =
                leave_copy_hint_for_target(&transfers_dir, &source.id, &to_id).unwrap_or_default();
            return Err(format!("{err}{hint}").into());
        }
    };
    if target.id == source.id {
        return Err(format!("cannot transfer tasks to the same project `{}`", source.id).into());
    }
    check_non_overlapping_projects(source, &target)?;

    if !args.dry_run {
        let adapters = crate::adapters();
        cadet_sources::require_project_capability_with_adapters(
            reg,
            source,
            Capability::TransferOut,
            &adapters,
        )?;
        cadet_sources::require_project_capability_with_adapters(
            reg,
            &target,
            Capability::TransferIn,
            &adapters,
        )?;
    }

    let now = jiff_now_ms();
    let target_remote = if target.backend == BackendKind::Remote {
        match open_remote(reg, &target) {
            Ok(remote) => Some(remote),
            Err(err) => {
                let hint = leave_copy_hint_for_target(&transfers_dir, &source.id, &target.id)
                    .unwrap_or_default();
                return Err(format!("{err}{hint}").into());
            }
        }
    } else {
        None
    };

    let source_data = match read_source_for_transfer(
        reg,
        source,
        &target,
        &args.keys,
        args.with_sub_tasks,
        &transfers_dir,
        now,
    ) {
        Ok(data) => data,
        Err(err) => {
            let hint = leave_copy_hint_for_target(&transfers_dir, &source.id, &target.id)
                .unwrap_or_default();
            return Err(format!("{err}{hint}").into());
        }
    };

    let external_dep_uids: BTreeSet<TaskUid> = if target.backend == BackendKind::Remote {
        let mut moving_and_done: BTreeSet<TaskUid> = BTreeSet::new();
        for item in &source_data.resolved {
            match item {
                SourceItem::Live { task, .. } => {
                    moving_and_done.insert(task.uid.clone());
                }
                SourceItem::ResumeSourceRemoved { intent } => {
                    if let Some(uid) = TaskUid::parse(&intent.uid) {
                        moving_and_done.insert(uid);
                    }
                }
                SourceItem::AlreadyMoved { .. } => {}
            }
        }
        let mut external = BTreeSet::new();
        for item in &source_data.resolved {
            if let SourceItem::Live { task, .. } = item {
                for dep in &task.depends_on {
                    if let Some(uid) = TaskUid::parse(dep)
                        && !moving_and_done.contains(&uid)
                    {
                        external.insert(uid);
                    }
                }
                if let Some(parent_uid) = &task.parent
                    && !moving_and_done.contains(parent_uid)
                {
                    external.insert(parent_uid.clone());
                }
            }
        }
        external
    } else {
        BTreeSet::new()
    };

    let any_with_parent = source_data.resolved.iter().any(|item| match item {
        SourceItem::Live { task, .. } => task.parent.is_some(),
        SourceItem::ResumeSourceRemoved { intent } => intent
            .target_task
            .as_ref()
            .is_some_and(|t| t.parent.is_some()),
        SourceItem::AlreadyMoved { .. } => false,
    });
    if target.backend == BackendKind::Remote && any_with_parent {
        let rb = match target_remote
            .as_deref()
            .and_then(SourceBackend::clone_backend)
        {
            Some(r) => r,
            None => open_remote(reg, &target)?,
        };
        if !Backend::supports_parent(rb.as_ref())? {
            return Err(cadet_core::UNSUPPORTED_PARENT_MESSAGE.into());
        }
    }

    let target_preflight = match read_target_config(
        reg,
        &target,
        target_remote
            .as_deref()
            .and_then(SourceBackend::clone_backend),
        &external_dep_uids,
        now,
    ) {
        Ok(res) => res,
        Err(err) => {
            let hint = leave_copy_hint_for_target(&transfers_dir, &source.id, &target.id)
                .unwrap_or_default();
            return Err(format!("{err}{hint}").into());
        }
    };
    let dst_cfg = target_preflight.cfg;
    let target_supports_raw = target_preflight.supports_raw;

    if target.backend == BackendKind::Remote {
        for item in &source_data.resolved {
            if let SourceItem::Live {
                task,
                resuming: None,
                ..
            } = item
                && target_preflight.live_uids.contains(&task.uid)
            {
                return Err(format!(
                    "cannot transfer {}: task UID `{}` already exists in `{}`",
                    task.key,
                    task.uid.as_str(),
                    target.id
                )
                .into());
            }
        }
        let live_tasks: Vec<&Task> = source_data
            .resolved
            .iter()
            .filter_map(|item| match item {
                SourceItem::Live { task, .. } => Some(task.as_ref()),
                _ => None,
            })
            .collect();
        let extra_allowed: BTreeSet<TaskUid> = source_data
            .resolved
            .iter()
            .filter_map(|item| match item {
                SourceItem::ResumeSourceRemoved { intent } => TaskUid::parse(&intent.uid),
                SourceItem::AlreadyMoved { .. } | SourceItem::Live { .. } => None,
            })
            .collect();
        if !live_tasks.is_empty() {
            run_locked(reg, source, None, |source_app| {
                source_app.check_cross_machine_links(
                    &live_tasks,
                    &target.id,
                    &extra_allowed,
                    Some(&target_preflight.known_remote_uids),
                )
            })?;
        }
    }
    if let Some(state) = &args.state
        && !dst_cfg.workflow.states.iter().any(|s| s == state)
    {
        return Err(format!(
            "state `{state}` is not declared in target project `{}` (declared: {})",
            target.id,
            dst_cfg.workflow.states.join(", ")
        )
        .into());
    }
    let target_priority_override = match &args.priority {
        Some(raw) => match dst_cfg.priorities.resolve(raw) {
            Some(resolved) => Some(resolved.to_string()),
            None => {
                return Err(format!(
                    "priority `{raw}` is not declared in target project `{}` (declared: {})",
                    target.id,
                    dst_cfg.priorities.values.join(", ")
                )
                .into());
            }
        },
        None => None,
    };

    if let Some(batch) = &source_data.resuming_batch {
        if let Some(req_state) = args.state.as_deref()
            && batch.state_override.as_deref() != Some(req_state)
        {
            let note_state = match batch.state_override.as_deref() {
                Some(saved) => format!("`--state {saved}`"),
                None => "no `--state`".to_string(),
            };
            return Err(format!(
                "{} has an unfinished transfer started with {note_state}, not `--state {req_state}` — finish it with `{}` or cancel with `{}`",
                batch.primary_key(),
                batch.resume_command(),
                batch.cancel_command()
            )
            .into());
        }
        if let Some(req_prio) = target_priority_override.as_deref()
            && !batch
                .priority_override
                .as_deref()
                .is_some_and(|saved| cadet_core::Priorities::eq_name(saved, req_prio))
        {
            let note_prio = match batch.priority_override.as_deref() {
                Some(saved) => format!("`--priority {saved}`"),
                None => "no `--priority`".to_string(),
            };
            return Err(format!(
                "{} has an unfinished transfer started with {note_prio}, not `--priority {req_prio}` — finish it with `{}` or cancel with `{}`",
                batch.primary_key(),
                batch.resume_command(),
                batch.cancel_command()
            )
            .into());
        }
    }

    let mut items = Vec::new();
    for resolved in source_data.resolved {
        match resolved {
            SourceItem::Live {
                task,
                source_text,
                source_extras,
                source_path,
                resuming,
            } => {
                if let Some(intent) = resuming.as_deref() {
                    cadet_app::check_resume_state_option(intent, args.state.as_deref())?;
                    cadet_app::check_resume_priority_option(
                        intent,
                        target_priority_override.as_deref(),
                    )?;
                    cadet_app::check_resume_with_sub_tasks_option(intent, args.with_sub_tasks)?;
                }
                let effective_state = args
                    .state
                    .as_deref()
                    .or_else(|| {
                        resuming
                            .as_deref()
                            .and_then(|i| i.state_override.as_deref())
                    })
                    .or_else(|| {
                        source_data
                            .resuming_batch
                            .as_ref()
                            .and_then(|b| b.state_override.as_deref())
                    });
                let effective_priority = target_priority_override
                    .as_deref()
                    .or_else(|| {
                        resuming
                            .as_deref()
                            .and_then(|i| i.priority_override.as_deref())
                    })
                    .or_else(|| {
                        source_data
                            .resuming_batch
                            .as_ref()
                            .and_then(|b| b.priority_override.as_deref())
                    });
                let effective_drop = args.drop_fields
                    || resuming.as_deref().is_some_and(|i| i.drop_fields)
                    || source_data
                        .resuming_batch
                        .as_ref()
                        .is_some_and(|b| b.drop_fields);
                let mut plan = check_task_compatibility_with_priority(
                    &task,
                    &source_data.src_cfg,
                    &dst_cfg,
                    effective_state,
                    effective_priority,
                    effective_drop,
                    &source_extras,
                    target_supports_raw,
                    source_text,
                );
                plan.source_path = source_path;
                plan.resuming = resuming.map(|i| *i);
                items.push(plan);
            }
            SourceItem::ResumeSourceRemoved { intent } => {
                let intent = *intent;
                cadet_app::check_resume_state_option(&intent, args.state.as_deref())?;
                cadet_app::check_resume_priority_option(
                    &intent,
                    target_priority_override.as_deref(),
                )?;
                cadet_app::check_resume_with_sub_tasks_option(&intent, args.with_sub_tasks)?;
                let target_task = match intent.target_task.as_ref() {
                    Some(saved) => saved.to_task()?,
                    None => {
                        return Err(format!(
                            "{} is no longer in `{}` and has not been written to `{}` yet — cancel with `{}`",
                            intent.source_key,
                            intent.source_project,
                            intent.target_project,
                            intent.cancel_command()
                        )
                        .into());
                    }
                };
                let from_key = TaskKey::parse(&intent.source_key)
                    .ok_or_else(|| format!("invalid source_key `{}`", intent.source_key))?;
                let uid = target_task.uid.clone();
                let owner = match target_task.fields.get("owner") {
                    Some(cadet_core::FieldValue::Str(s)) if !s.trim().is_empty() => Some(s.clone()),
                    _ => None,
                };
                items.push(TaskPlan {
                    uid,
                    from_key,
                    source_revision: Revision::from_raw(intent.source_revision.clone()),
                    source_text: intent.source_text.clone(),
                    source_text_hash: intent.source_text_hash.clone(),
                    source_path: intent.source_path.clone(),
                    dropped_frontmatter_keys: intent.dropped_frontmatter_keys.clone(),
                    title: target_task.title.clone(),
                    source_state: intent
                        .state_mapped_from
                        .clone()
                        .unwrap_or_else(|| target_task.state.clone()),
                    target_state: target_task.state.clone(),
                    state_mapped: intent.state_mapped_from.is_some(),
                    state_error: None,
                    source_priority: intent
                        .priority_mapped_from
                        .clone()
                        .map(cadet_core::Priority::from)
                        .unwrap_or_else(|| target_task.priority.clone()),
                    target_priority: target_task.priority.clone(),
                    priority_mapped: intent.priority_mapped_from.is_some(),
                    priority_error: None,
                    owner,
                    compatible_fields: target_task.fields.clone(),
                    dropped_fields: Vec::new(),
                    field_errors: Vec::new(),
                    frontmatter_errors: Vec::new(),
                    missing_required_fields: Vec::new(),
                    due_error: None,
                    validation_error: None,
                    source_task: target_task,
                    resuming: Some(intent),
                    already_moved: None,
                });
            }
            SourceItem::AlreadyMoved { record } => {
                let placeholder = Task {
                    uid: record.uid.clone(),
                    key: record.from_key.clone(),
                    title: String::new(),
                    state: String::new(),
                    created: record.transferred_at,
                    updated: record.transferred_at,
                    due: None,
                    priority: cadet_core::Priority::Normal,
                    tags: Vec::new(),
                    renumbered_from: None,
                    possible_duplicate_of: None,
                    depends_on: Vec::new(),
                    parent: None,
                    fields: BTreeMap::new(),
                    body: String::new(),
                };
                items.push(TaskPlan {
                    uid: record.uid,
                    from_key: record.from_key,
                    source_revision: Revision::from_raw(String::new()),
                    source_task: placeholder,
                    source_text: None,
                    source_text_hash: None,
                    source_path: None,
                    dropped_frontmatter_keys: Vec::new(),
                    title: String::new(),
                    source_state: String::new(),
                    target_state: String::new(),
                    state_mapped: false,
                    state_error: None,
                    source_priority: cadet_core::Priority::Normal,
                    target_priority: cadet_core::Priority::Normal,
                    priority_mapped: false,
                    priority_error: None,
                    owner: None,
                    compatible_fields: BTreeMap::new(),
                    dropped_fields: Vec::new(),
                    field_errors: Vec::new(),
                    frontmatter_errors: Vec::new(),
                    missing_required_fields: Vec::new(),
                    due_error: None,
                    validation_error: None,
                    resuming: None,
                    already_moved: Some(AlreadyMoved {
                        to_project: record.to_project,
                        to_key: record.to_key,
                    }),
                });
            }
        }
    }

    if target_supports_raw
        && items.iter().any(|item| {
            !item.has_blockers()
                && item.source_text.is_some()
                && item.resuming.is_none()
                && item.already_moved.is_none()
        })
    {
        run_locked(
            reg,
            &target,
            target_remote
                .as_deref()
                .and_then(SourceBackend::clone_backend),
            |target_app| {
                for item in &mut items {
                    if !item.has_blockers()
                        && item.source_text.is_some()
                        && item.resuming.is_none()
                        && item.already_moved.is_none()
                        && let Err(reason) =
                            target_app.verify_markdown_transfer_plan(item, &dst_cfg)
                    {
                        item.frontmatter_errors.push(cadet_app::FieldMismatch {
                            name: "frontmatter".to_string(),
                            value: String::new(),
                            reason,
                        });
                    }
                }
                Ok(())
            },
        )?;
    }

    let order = topological_order(&items);
    let ordered_items: Vec<TaskPlan> = order.into_iter().map(|i| items[i].clone()).collect();
    let plan = TransferPlan {
        from_project: source.id.clone(),
        to_project: target.id.clone(),
        target_is_remote: target.backend == BackendKind::Remote,
        items: ordered_items,
    };

    let from = ProjectNames::new(reg, &source.id);
    let to = ProjectNames::new(reg, &target.id);
    if args.dry_run || plan.has_blockers() {
        print_preview(
            &from,
            &to,
            &plan,
            args.dry_run,
            args.json,
            args.foreign_write,
        )?;
        if plan.has_blockers() {
            if args.json {
                return Err(SilentFailure.into());
            }
            return Err(
                "cannot transfer: one or more tasks do not fit the target project (see details above)"
                    .into(),
            );
        }
        return Ok(());
    }

    if plan.items.is_empty()
        && let Some(batch) = &source_data.resuming_batch
    {
        let _lock = cadet_registry::lock_transfer(&reg.root, |_| {})?;
        remove_open_transfer_batch(&transfers_dir, &batch.id)?;
        if args.json {
            let empty_report = TransferExecutionReport {
                from_project: source.id.clone(),
                to_project: target.id.clone(),
                moved: Vec::new(),
                failed: None,
            };
            print_run_json(&to, &empty_report)?;
        }
        return Ok(());
    }

    let runner = CliTransferRunner {
        reg,
        source,
        target: Some(&target),
        target_remote,
        target_config: Some(dst_cfg),
        transfers_dir,
    };
    let options = TransferOptions {
        state_override: args.state.or_else(|| {
            source_data
                .resuming_batch
                .as_ref()
                .and_then(|b| b.state_override.clone())
        }),
        priority_override: target_priority_override.or_else(|| {
            source_data
                .resuming_batch
                .as_ref()
                .and_then(|b| b.priority_override.clone())
        }),
        drop_fields: args.drop_fields
            || source_data
                .resuming_batch
                .as_ref()
                .is_some_and(|b| b.drop_fields),
        with_sub_tasks: args.with_sub_tasks
            || source_data
                .resuming_batch
                .as_ref()
                .is_some_and(|b| b.with_sub_tasks),
        stop_after: None,
    };

    let json = args.json;
    let foreign_write = args.foreign_write;
    let is_remote_target = target.backend == BackendKind::Remote;
    let total_items = plan.items.len();
    let mut completed = 0usize;
    let mut last_progress = std::time::Instant::now();
    let mut stdout_err: Option<std::io::Error> = None;
    let mut report = execute_transfer_plan(&runner, &plan, &options, |done| {
        completed += 1;
        if !json {
            if stdout_err.is_none()
                && let Err(e) = output::write_stdout_line(&format_transferred_line(
                    &from,
                    &to,
                    done,
                    foreign_write,
                ))
            {
                stdout_err = Some(e);
            }
            if is_remote_target
                && total_items > 1
                && (completed.is_multiple_of(20)
                    || completed == total_items
                    || last_progress.elapsed() >= std::time::Duration::from_secs(3))
            {
                output::write_stderr_line(&format!("moved {completed} of {total_items}"));
                last_progress = std::time::Instant::now();
            }
        }
    });

    if let Some(failed) = &mut report.failed
        && let Ok(Some(intent)) = cadet_app::load_open_transfer(runner.transfers_dir(), &failed.uid)
    {
        let resume_cmd = intent.resume_command();
        if !failed.error.contains(&resume_cmd) {
            if intent.stage == TransferStage::SourceRemoved {
                failed.error.push_str(&format!(
                    " — task stays locked while transfer is open; finish with `{resume_cmd}`"
                ));
            } else {
                failed.error.push_str(&format!(
                    " — task stays locked while transfer is open; finish with `{resume_cmd}`, cancel with `{}`, or if `{}` is gone use `{}`",
                    intent.cancel_command(),
                    intent.target_project,
                    intent.cancel_leave_copy_command()
                ));
            }
        }
    }

    if let Some(err) = stdout_err {
        let wrapped = output::stdout_write_error(err, Some("some tasks may have been transferred"));
        if report.failed.is_some() {
            output::write_stderr_line(&format!("error: {wrapped}"));
        } else {
            return Err(wrapped);
        }
    }

    if args.json {
        print_run_json(&to, &report)?;
        if report.failed.is_some() {
            return Err(SilentFailure.into());
        }
    } else if let Some(failed) = report.failed {
        return Err(format!("transfer of {} failed: {}", failed.from_key, failed.error).into());
    }
    Ok(())
}

enum SourceItem {
    Live {
        task: Box<Task>,
        source_text: Option<String>,
        source_extras: Vec<TransferExtra>,
        source_path: Option<String>,
        resuming: Option<Box<OpenTransfer>>,
    },
    ResumeSourceRemoved {
        intent: Box<OpenTransfer>,
    },
    AlreadyMoved {
        record: TransferRecord,
    },
}

enum LockedSourceItem {
    Ready(SourceItem),
    PendingTransferRecord(TransferRecord),
}

struct SourcePreflight {
    src_cfg: ProjectConfig,
    resolved: Vec<SourceItem>,
    resuming_batch: Option<OpenTransferBatch>,
}

fn malformed_intent_for_uid<'a>(
    malformed: &'a [(String, String)],
    uid: &TaskUid,
) -> Option<&'a (String, String)> {
    malformed.iter().find(|(path, _)| {
        Path::new(path)
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|stem| stem == uid.as_str())
    })
}

fn read_source_for_transfer(
    reg: &Registry,
    source: &Project,
    target: &Project,
    raw_keys: &[String],
    with_sub_tasks: bool,
    transfers_dir: &Path,
    now: i64,
) -> Result<SourcePreflight, Box<dyn std::error::Error>> {
    struct LockedSourcePreflight {
        app: App,
        src_cfg: ProjectConfig,
        items: Vec<LockedSourceItem>,
        moving_uids: BTreeSet<TaskUid>,
        resuming_uids: BTreeSet<TaskUid>,
        resuming_batch: Option<OpenTransferBatch>,
    }

    let lock = lock_project(reg, source)?;
    let mut stderr = Vec::new();
    let res = (|| -> Result<LockedSourcePreflight, Box<dyn std::error::Error>> {
        let app = open_app_with_remote(reg, source, &lock, None, &mut stderr)?;
        app.check_no_open_prefix_migration()?;
        let report = app.reconcile(now)?;
        collect_reconcile_warnings(&report, &mut stderr);
        collect_warnings(&app, &mut stderr);
        if report.scan_rejected.is_some() || report.incomplete_scan || report.held_from_list > 0 {
            return Err(format!(
                "cannot transfer from `{}` while reconciliation is incomplete or tasks are held back",
                source.id
            )
            .into());
        }
        let src_cfg = app.load_project()?;
        let (open_all, malformed_intents) = load_all_open_transfers(transfers_dir)?;
        let (open_batches, malformed_batches) = load_open_transfer_batches(transfers_dir)?;
        if let Some((path, reason)) = malformed_batches.iter().find(|(path, _)| {
            malformed_batch_concerns_project(path, &source.id)
                || malformed_batch_concerns_project(path, &target.id)
        }) {
            return Err(format_malformed_batch_error("transfer", path, reason).into());
        }
        let transfers = app.list_transfers()?;
        let summaries = app.cached_task_summaries()?;

        let summary_by_key: HashMap<&TaskKey, &cadet_store_sqlite::TaskSummary> =
            summaries.iter().map(|s| (&s.key, s)).collect();
        let open_by_uid: HashMap<&str, &OpenTransfer> =
            open_all.iter().map(|i| (i.uid.as_str(), i)).collect();
        let open_by_source_key: HashMap<&str, &OpenTransfer> = open_all
            .iter()
            .filter(|i| i.source_project == source.id)
            .map(|i| (i.source_key.as_str(), i))
            .collect();
        let transfer_by_key: HashMap<&TaskKey, &TransferRecord> =
            transfers.records.iter().map(|r| (&r.from_key, r)).collect();

        let mut parsed_keys: Vec<TaskKey> = Vec::with_capacity(raw_keys.len());
        let mut candidate_live_keys: Vec<TaskKey> = Vec::new();
        for raw in raw_keys {
            let candidate_key = crate::lookup::parse_key_refusing_titles(
                raw,
                &src_cfg.prefix,
                &src_cfg.prefix_aliases,
                &summaries,
            )?;
            if summary_by_key.contains_key(&candidate_key) {
                candidate_live_keys.push(candidate_key.clone());
            }
            parsed_keys.push(candidate_key);
        }
        let mut parsed_set: BTreeSet<TaskKey> = parsed_keys.iter().cloned().collect();
        let mut expected_batch_uids: HashMap<TaskKey, TaskUid> = HashMap::new();
        let mut resuming_batch: Option<OpenTransferBatch> = None;
        for batch in &open_batches {
            if batch.source_project != source.id {
                continue;
            }
            let hits = parsed_keys
                .iter()
                .any(|k| batch.matches_key(&source.id, &k.to_string()));
            if !hits {
                continue;
            }
            if resuming_batch.is_some() {
                return Err(
                    "these tasks match multiple unfinished transfer batches — resume or cancel each batch separately".into(),
                );
            }
            if batch.target_project != target.id {
                return Err(format!(
                    "{} has an unfinished transfer to `{}` — finish it with `{}` (or cancel with `{}`)",
                    batch.primary_key(),
                    batch.target_project,
                    batch.resume_command(),
                    batch.cancel_command(),
                )
                .into());
            }
            if batch.with_sub_tasks && !with_sub_tasks {
                return Err(format!(
                    "{} has an unfinished transfer with `--with-sub-tasks` — finish it with `{}` or cancel with `{}`",
                    batch.primary_key(),
                    batch.resume_command(),
                    batch.cancel_command(),
                )
                .into());
            }
            for item in &batch.items {
                if let Some(k) = TaskKey::parse(&item.source_key) {
                    if let Some(uid) = TaskUid::parse(&item.uid) {
                        expected_batch_uids.insert(k.clone(), uid);
                    }
                    if parsed_set.insert(k.clone()) {
                        if summary_by_key.contains_key(&k) {
                            candidate_live_keys.push(k.clone());
                        }
                        parsed_keys.push(k);
                    }
                }
            }
            resuming_batch = Some(batch.clone());
        }
        if with_sub_tasks {
            let sub_keys = app.same_project_sub_task_keys(&parsed_keys)?;
            for sk in sub_keys {
                if parsed_set.insert(sk.clone()) {
                    if summary_by_key.contains_key(&sk) {
                        candidate_live_keys.push(sk.clone());
                    }
                    parsed_keys.push(sk);
                }
            }
            // Also pick up any open sub-task transfers from an interrupted `--with-sub-tasks` batch.
            let initial_key_strs: BTreeSet<String> =
                parsed_keys.iter().map(TaskKey::to_string).collect();
            let mut extra_batch_uids: BTreeSet<String> = BTreeSet::new();
            for intent in &open_all {
                if intent.source_project == source.id
                    && intent.target_project == target.id
                    && intent.with_sub_tasks
                    && initial_key_strs.contains(&intent.source_key)
                {
                    extra_batch_uids.extend(intent.batch_uids.iter().cloned());
                }
            }
            for intent in &open_all {
                if intent.source_project == source.id
                    && intent.target_project == target.id
                    && extra_batch_uids.contains(&intent.uid)
                    && let Some(k) = TaskKey::parse(&intent.source_key)
                    && parsed_set.insert(k.clone())
                {
                    if summary_by_key.contains_key(&k) {
                        candidate_live_keys.push(k.clone());
                    }
                    parsed_keys.push(k);
                }
            }
        }
        let mut live_by_key = app.read_tasks_for_transfer_allowing_missing(&candidate_live_keys)?;

        let mut seen_keys: BTreeSet<TaskKey> = BTreeSet::new();
        let mut seen_uids: BTreeSet<TaskUid> = BTreeSet::new();
        let mut items: Vec<LockedSourceItem> = Vec::new();
        let mut moving_uids: BTreeSet<TaskUid> = BTreeSet::new();
        let mut resuming_uids: BTreeSet<TaskUid> = BTreeSet::new();
        let resuming_batch_id = resuming_batch.as_ref().map(|b| b.id.as_str());

        for candidate_key in parsed_keys {
            if !seen_keys.insert(candidate_key.clone()) {
                continue;
            }
            let expected_uid = expected_batch_uids.get(&candidate_key).cloned();
            let matched_live = match live_by_key.remove(&candidate_key) {
                Some(task) if expected_uid.as_ref().is_none_or(|exp| exp == &task.uid) => {
                    Some(task)
                }
                _ => match expected_uid.as_ref() {
                    Some(exp) => app.get_by_uid(exp)?,
                    None => None,
                },
            };
            if let Some(task) = matched_live {
                let uid = task.uid.clone();
                if !seen_uids.insert(uid.clone()) {
                    continue;
                }
                if let Some(other_batch) = open_batches.iter().find(|b| {
                    resuming_batch_id != Some(b.id.as_str())
                        && b.matches_uid(&source.id, uid.as_str())
                }) {
                    return Err(format!(
                        "{} is part of an unfinished transfer to `{}` — finish it with `{}` (or cancel with `{}`)",
                        other_batch.primary_key(),
                        other_batch.target_project,
                        other_batch.resume_command(),
                        other_batch.cancel_command(),
                    )
                    .into());
                }
                if let Some((path, reason)) = malformed_intent_for_uid(&malformed_intents, &uid) {
                    return Err(format!("malformed transfer intent `{path}`: {reason}").into());
                }
                let open = open_by_uid.get(uid.as_str()).copied().cloned();
                if let Some(ref intent) = open {
                    if intent.source_project != source.id || intent.target_project != target.id {
                        return Err(format!(
                            "{} has an unfinished transfer to `{}` — finish it with `{}` (or cancel with `{}`)",
                            intent.source_key,
                            intent.target_project,
                            intent.resume_command(),
                            intent.cancel_command(),
                        )
                        .into());
                    }
                    resuming_uids.insert(uid.clone());
                }
                let source_text = app.read_task_text(&uid)?;
                let source_extras = app.transfer_extras(&uid)?;
                let source_path = app.task_location_path(&uid)?;
                moving_uids.insert(uid);
                items.push(LockedSourceItem::Ready(SourceItem::Live {
                    task: Box::new(task),
                    source_text,
                    source_extras,
                    source_path,
                    resuming: open.map(Box::new),
                }));
                continue;
            }

            let candidate_str = candidate_key.to_string();
            if let Some(&intent) = open_by_source_key.get(candidate_str.as_str()) {
                if intent.target_project != target.id {
                    return Err(format!(
                        "{} has an unfinished transfer to `{}` — finish it with `{}`",
                        intent.source_key,
                        intent.target_project,
                        intent.resume_command(),
                    )
                    .into());
                }
                let uid = TaskUid::parse(&intent.uid)
                    .ok_or_else(|| format!("invalid uid `{}` in open transfer", intent.uid))?;
                if seen_uids.insert(uid.clone()) {
                    resuming_uids.insert(uid.clone());
                    moving_uids.insert(uid);
                    items.push(LockedSourceItem::Ready(SourceItem::ResumeSourceRemoved {
                        intent: Box::new(intent.clone()),
                    }));
                }
                continue;
            }

            let transfer_rec = transfer_by_key.get(&candidate_key).copied().or_else(|| {
                src_cfg
                    .resolve_alias_key(&candidate_key)
                    .and_then(|canonical| transfer_by_key.get(&canonical).copied())
            });
            if let Some(rec) = transfer_rec {
                if seen_uids.insert(rec.uid.clone()) {
                    items.push(LockedSourceItem::PendingTransferRecord(rec.clone()));
                }
                continue;
            }

            if let Some(exp_uid) = expected_batch_uids.get(&candidate_key) {
                if let Some((path, reason)) = malformed_intent_for_uid(&malformed_intents, exp_uid)
                {
                    return Err(format!("malformed transfer intent `{path}`: {reason}").into());
                }
                stderr.push(format!(
                    "note: skipping {candidate_key} from unfinished transfer batch (task no longer exists in `{}`)",
                    source.id
                ));
                continue;
            }

            return Err(AppError::NoSuchKey(candidate_key.to_string()).into());
        }

        Ok(LockedSourcePreflight {
            app,
            src_cfg,
            items,
            moving_uids,
            resuming_uids,
            resuming_batch,
        })
    })();
    drop(lock);
    output::write_stderr_lines(&stderr);
    let LockedSourcePreflight {
        app,
        src_cfg,
        items,
        moving_uids,
        resuming_uids,
        resuming_batch,
    } = res?;

    let mut resolved = Vec::with_capacity(items.len());
    for item in items {
        match item {
            LockedSourceItem::Ready(ready) => resolved.push(ready),
            LockedSourceItem::PendingTransferRecord(rec) => {
                let followed = app.resolve_transferred_key(&rec.from_key)?;
                let Some(followed) = followed else {
                    return Err(AppError::NoSuchKey(rec.from_key.to_string()).into());
                };
                match followed.destination {
                    TransferDestination::Live { project, key, .. }
                    | TransferDestination::Remote { project, key }
                        if project == target.id =>
                    {
                        resolved.push(SourceItem::AlreadyMoved {
                            record: TransferRecord {
                                from_key: rec.from_key,
                                uid: rec.uid,
                                to_project: project,
                                to_key: key,
                                transferred_at: rec.transferred_at,
                            },
                        });
                    }
                    TransferDestination::Live { project, key, .. }
                    | TransferDestination::Remote { project, key } => {
                        return Err(format!(
                            "{} was already transferred out and is now {project}/{key}",
                            rec.from_key,
                            key = ProjectNames::new(reg, &project).client_key(&key)
                        )
                        .into());
                    }
                    TransferDestination::DeletedAt { project, key } => {
                        return Err(format!(
                            "{} was transferred to {project}/{key} and later deleted",
                            rec.from_key,
                            key = ProjectNames::new(reg, &project).client_key(&key)
                        )
                        .into());
                    }
                    TransferDestination::Unreadable {
                        project,
                        key,
                        reason,
                    } => {
                        return Err(format!(
                            "{} was transferred toward {project}/{key}, which could not be read: {reason}",
                            rec.from_key,
                            key = ProjectNames::new(reg, &project).client_key(&key)
                        )
                        .into());
                    }
                    TransferDestination::Hidden => {
                        return Err(format!(
                            "{} moved to a project this server does not show",
                            rec.from_key
                        )
                        .into());
                    }
                    TransferDestination::RecordedOnly { project, key } => {
                        return Err(format!(
                            "{} was already transferred to {project}/{key}",
                            rec.from_key,
                            key = ProjectNames::new(reg, &project).client_key(&key)
                        )
                        .into());
                    }
                }
            }
        }
    }

    app.check_all_other_local_projects_readable(&moving_uids, &target.id, &resuming_uids)?;
    Ok(SourcePreflight {
        src_cfg,
        resolved,
        resuming_batch,
    })
}

struct TargetPreflight {
    cfg: ProjectConfig,
    supports_raw: bool,
    live_uids: BTreeSet<TaskUid>,
    known_remote_uids: BTreeSet<TaskUid>,
}

fn read_target_config(
    reg: &Registry,
    target: &Project,
    remote: Option<Box<dyn SourceBackend>>,
    external_dep_uids: &BTreeSet<TaskUid>,
    now: i64,
) -> Result<TargetPreflight, Box<dyn std::error::Error>> {
    if target.backend == BackendKind::Remote {
        let remote_backend = match remote {
            Some(r) => r,
            None => open_remote(reg, target)?,
        };
        let (cfg, supports_transfer) = remote_backend.load_project_fresh_for_transfer()?;
        if !supports_transfer {
            if let Some(src_name) = target.source.as_deref() {
                return Err(format!(
                    "server for source `{src_name}` does not support `cadet transfer` — update `cadet-server` on the server"
                )
                .into());
            }
            return Err(format!(
                "server for remote project `{}` does not support `cadet transfer` — update `cadet-server` on the server",
                target.id
            )
            .into());
        }
        let lock = lock_project(reg, target)?;
        let mut stderr = Vec::new();
        let res = (|| -> Result<TargetPreflight, Box<dyn std::error::Error>> {
            let app = open_app_with_remote(reg, target, &lock, Some(remote_backend), &mut stderr)?;
            let report = app.reconcile_with_config(now, Some(&cfg))?;
            collect_reconcile_warnings(&report, &mut stderr);
            collect_warnings(&app, &mut stderr);
            if report.scan_rejected.is_some() || report.incomplete_scan || report.held_from_list > 0
            {
                return Err(format!(
                    "cannot transfer to `{}` while reconciliation is incomplete or tasks are held back",
                    target.id
                )
                .into());
            }
            let live_uids: BTreeSet<TaskUid> = app
                .cached_task_summaries()?
                .into_iter()
                .filter_map(|s| TaskUid::parse(&s.uid))
                .collect();
            let known_remote_uids = if external_dep_uids.is_empty() {
                live_uids.clone()
            } else {
                app.collect_remote_target_uids(external_dep_uids)?
            };
            Ok(TargetPreflight {
                cfg,
                supports_raw: false,
                live_uids,
                known_remote_uids,
            })
        })();
        drop(lock);
        output::write_stderr_lines(&stderr);
        return res;
    }
    let lock = lock_project(reg, target)?;
    let mut stderr = Vec::new();
    let res = (|| -> Result<TargetPreflight, Box<dyn std::error::Error>> {
        let app = open_app_with_remote(reg, target, &lock, remote, &mut stderr)?;
        app.check_no_open_prefix_migration()?;
        let report = app.reconcile(now)?;
        collect_reconcile_warnings(&report, &mut stderr);
        collect_warnings(&app, &mut stderr);
        if report.scan_rejected.is_some() || report.incomplete_scan || report.held_from_list > 0 {
            return Err(format!(
                "cannot transfer to `{}` while reconciliation is incomplete or tasks are held back",
                target.id
            )
            .into());
        }
        Ok(TargetPreflight {
            cfg: app.load_project()?,
            supports_raw: app.supports_raw_markdown(),
            live_uids: BTreeSet::new(),
            known_remote_uids: BTreeSet::new(),
        })
    })();
    drop(lock);
    output::write_stderr_lines(&stderr);
    res
}

fn run_cancel(
    reg: &Registry,
    source: &Project,
    raw_keys: &[String],
    with_sub_tasks: bool,
    leave_copy: bool,
    json: bool,
    foreign_write: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let transfers_dir = reg.root.join("transfers");
    let (open_all, malformed, open_batches) = {
        let _lock = cadet_registry::lock_transfer(&reg.root, |_| {})?;
        let (open_all, malformed) = load_all_open_transfers(&transfers_dir)?;
        let (open_batches, malformed_batches) = load_open_transfer_batches(&transfers_dir)?;
        if let Some((path, reason)) = malformed_batches
            .iter()
            .find(|(path, _)| malformed_batch_concerns_project(path, &source.id))
        {
            return Err(format_malformed_batch_error("cancel transfer", path, reason).into());
        }
        (open_all, malformed, open_batches)
    };

    struct CancelSourceState {
        prefix: String,
        prefix_aliases: Vec<String>,
        summaries: Vec<cadet_store_sqlite::TaskSummary>,
        records: Vec<TransferRecord>,
    }

    let source_state_res: Result<CancelSourceState, Box<dyn std::error::Error>> = (|| {
        let lock = lock_project(reg, source)?;
        let mut stderr = Vec::new();
        let res = (|| -> Result<CancelSourceState, Box<dyn std::error::Error>> {
            let app = open_app_with_remote(reg, source, &lock, None, &mut stderr)?;
            let cfg = app.load_project()?;
            let summaries = app.cached_task_summaries().unwrap_or_default();
            let records = app.list_transfers()?.records;
            Ok(CancelSourceState {
                prefix: cfg.prefix,
                prefix_aliases: cfg.prefix_aliases,
                summaries,
                records,
            })
        })();
        drop(lock);
        output::write_stderr_lines(&stderr);
        res
    })();

    let source_missing = source.path.as_deref().is_some_and(|p| !p.exists());
    let (src_prefix, src_aliases, summaries, finished_transfers, source_open_err) =
        match source_state_res {
            Ok(state) => (
                Some(state.prefix),
                state.prefix_aliases,
                state.summaries,
                state.records,
                None,
            ),
            Err(err) if source_missing => (None, Vec::new(), Vec::new(), Vec::new(), Some(err)),
            Err(err) => return Err(err),
        };

    let mut matched: Vec<OpenTransfer> = Vec::new();
    let mut matched_batches: Vec<OpenTransferBatch> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut seen_batch_ids = BTreeSet::new();
    for raw in raw_keys {
        let key_str = match src_prefix.as_deref() {
            Some(prefix) => {
                crate::lookup::parse_key_refusing_titles(raw, prefix, &src_aliases, &summaries)?
                    .to_string()
            }
            None => TaskKey::parse(raw.trim())
                .map(|k| k.to_string())
                .unwrap_or_else(|| raw.trim().to_string()),
        };
        let parsed_key = TaskKey::parse(&key_str);
        let mut hit = false;
        if let Some(intent) = open_all
            .iter()
            .find(|i| i.source_project == source.id && i.source_key == key_str)
        {
            hit = true;
            if seen.insert(intent.uid.clone()) {
                matched.push(intent.clone());
            }
            if (with_sub_tasks || intent.with_sub_tasks) && !intent.batch_uids.is_empty() {
                let batch_set: BTreeSet<&str> =
                    intent.batch_uids.iter().map(String::as_str).collect();
                for other in &open_all {
                    if other.source_project == source.id
                        && other.target_project == intent.target_project
                        && batch_set.contains(other.uid.as_str())
                        && seen.insert(other.uid.clone())
                    {
                        matched.push(other.clone());
                    }
                }
            }
        }
        for batch in &open_batches {
            if batch.matches_key(&source.id, &key_str) {
                hit = true;
                if seen_batch_ids.insert(batch.id.clone()) {
                    matched_batches.push(batch.clone());
                }
                let batch_uids: BTreeSet<&str> =
                    batch.items.iter().map(|i| i.uid.as_str()).collect();
                for other in &open_all {
                    if other.source_project == source.id
                        && other.target_project == batch.target_project
                        && batch_uids.contains(other.uid.as_str())
                        && seen.insert(other.uid.clone())
                    {
                        matched.push(other.clone());
                    }
                }
            }
        }
        if hit {
            continue;
        }
        if let Some(err) = source_open_err {
            return Err(err);
        }
        if let Some(ref key) = parsed_key {
            if let Some(summary) = summaries.iter().find(|s| s.key == *key)
                && let Some(uid) = TaskUid::parse(&summary.uid)
                && let Some((path, reason)) = malformed_intent_for_uid(&malformed, &uid)
            {
                return Err(format!("malformed transfer intent `{path}`: {reason}").into());
            }
            if let Some(rec) = finished_transfers.iter().find(|r| r.from_key == *key) {
                return Err(format!(
                    "cannot cancel {key}: transfer to {}/{} already finished",
                    rec.to_project,
                    ProjectNames::new(reg, &rec.to_project).client_key(&rec.to_key)
                )
                .into());
            }
        }
        return Err(format!("no unfinished transfer for {key_str} in `{}`", source.id).into());
    }
    if !matched.is_empty()
        && let Some(err) = source_open_err
    {
        return Err(err);
    }

    let mut results: Vec<CancelResult> = Vec::new();
    let mut remote_cache: std::collections::BTreeMap<String, Box<dyn SourceBackend>> =
        std::collections::BTreeMap::new();
    for intent in matched {
        let (target, target_remote) = if leave_copy
            || matches!(
                intent.stage,
                cadet_app::TransferStage::Started | cadet_app::TransferStage::SourceRemoved
            ) {
            (None, None)
        } else {
            let found = if let Some((src_name, remote_id)) =
                reg.split_source_id(&intent.target_project)
            {
                match reg.source_project(src_name, remote_id) {
                    Ok(proj) => proj,
                    Err(err) => {
                        return Err(format!(
                                "cannot cancel {}: {err} — if `{}` is gone or unreachable, run `{}` to close the transfer and keep the source",
                                intent.source_key,
                                intent.target_project,
                                intent.cancel_leave_copy_command()
                            )
                            .into());
                    }
                }
            } else {
                match find_project(reg, &intent.target_project) {
                    Ok(Some(found)) => found,
                    Ok(None) => {
                        return Err(format!(
                                "cannot cancel {}: target project `{}` is not registered — run `{}` to close the transfer and keep the source",
                                intent.source_key,
                                intent.target_project,
                                intent.cancel_leave_copy_command()
                            )
                            .into());
                    }
                    Err(err) => {
                        return Err(format!(
                                "cannot cancel {}: {err} — if `{}` is gone or unreachable, run `{}` to close the transfer and keep the source",
                                intent.source_key,
                                intent.target_project,
                                intent.cancel_leave_copy_command()
                            )
                            .into());
                    }
                }
            };
            let remote = if found.backend == BackendKind::Remote {
                if let Some(cached) = remote_cache.get(&found.id).and_then(|b| b.clone_backend()) {
                    Some(cached)
                } else {
                    match open_remote(reg, &found) {
                        Ok(remote) => {
                            if let Some(cloned) = remote.clone_backend() {
                                remote_cache.insert(found.id.clone(), cloned);
                            }
                            Some(remote)
                        }
                        Err(err) => {
                            return Err(format!(
                                    "cannot cancel {}: {err} — if `{}` is gone or unreachable, run `{}` to close the transfer and keep the source",
                                    intent.source_key,
                                    intent.target_project,
                                    intent.cancel_leave_copy_command()
                                )
                                .into());
                        }
                    }
                }
            } else {
                None
            };
            (Some(found), remote)
        };
        let runner = CliTransferRunner {
            reg,
            source,
            target: target.as_ref(),
            target_remote,
            target_config: None,
            transfers_dir: transfers_dir.clone(),
        };
        let done = cancel_open_transfer_with_options(&runner, &intent, leave_copy)?;
        if !json {
            let to = ProjectNames::new(reg, &done.target_project);
            let detail = if done.left_target_copy {
                match &done.target_key {
                    Some(k) => format!(
                        " (a copy may remain in {}/{})",
                        terminal_safe(&done.target_project),
                        terminal_safe(&to.client_key(k).to_string()),
                    ),
                    None => format!(
                        " (a copy may remain in {})",
                        terminal_safe(&done.target_project),
                    ),
                }
            } else {
                match (&done.target_key, done.removed_target_copy) {
                    (Some(k), true) => format!(
                        " (removed {}/{})",
                        terminal_safe(&done.target_project),
                        terminal_safe(&to.client_key(k).to_string()),
                    ),
                    _ => String::new(),
                }
            };
            output::write_stdout_line(&format!(
                "cancelled transfer of {}{detail}",
                format_write_key(
                    &ProjectNames::new(reg, &source.id),
                    &done.source_key,
                    foreign_write
                )
            ))
            .map_err(|e| output::stdout_write_error(e, None))?;
        }
        results.push(done);
    }

    let mut finished_uids: std::collections::HashSet<String> = finished_transfers
        .iter()
        .map(|r| r.uid.as_str().to_string())
        .collect();
    if source_missing
        && json
        && let Ok(Some(index)) = reg.open_index_if_present()
    {
        for batch in &matched_batches {
            if let Ok(target_tasks) = index.list_cached_tasks(&batch.target_project) {
                for t in target_tasks {
                    finished_uids.insert(t.uid.as_str().to_string());
                }
            }
        }
    }
    let mut batch_only_cancelled: Vec<CancelledItemOutput> = Vec::new();
    if !matched_batches.is_empty() {
        let _lock = cadet_registry::lock_transfer(&reg.root, |_| {})?;
        for batch in &matched_batches {
            remove_open_transfer_batch(&transfers_dir, &batch.id)?;
            if results.is_empty() {
                if !json {
                    output::write_stdout_line(&format!(
                        "cancelled unfinished transfer batch of {} to {} (remaining tasks stay in `{}`)",
                        terminal_safe(batch.primary_key()),
                        terminal_safe(&batch.target_project),
                        terminal_safe(&source.id),
                    ))
                    .map_err(|e| output::stdout_write_error(e, None))?;
                } else {
                    for item in &batch.items {
                        if finished_uids.contains(&item.uid) {
                            continue;
                        }
                        batch_only_cancelled.push(CancelledItemOutput {
                            uid: item.uid.clone(),
                            source_key: item.source_key.clone(),
                            target_project: batch.target_project.clone(),
                            target_key: None,
                            server_key: None,
                            removed_target_copy: false,
                            left_target_copy: false,
                        });
                    }
                }
            }
        }
    }

    if json {
        let mut cancelled: Vec<CancelledItemOutput> = results
            .into_iter()
            .map(|r| {
                let names = ProjectNames::new(reg, &r.target_project);
                let target = r.target_key.as_ref().map(|key| KeyOutput::new(&names, key));
                CancelledItemOutput {
                    uid: r.uid.as_str().to_string(),
                    source_key: r.source_key.to_string(),
                    target_project: r.target_project,
                    target_key: target.as_ref().map(|key| key.key.clone()),
                    server_key: target.and_then(|key| key.server_key),
                    removed_target_copy: r.removed_target_copy,
                    left_target_copy: r.left_target_copy,
                }
            })
            .collect();
        cancelled.extend(batch_only_cancelled);
        let payload = CancelOutput {
            schema_version: SCHEMA_VERSION,
            cancelled,
        };
        output::write_stdout_line(&serde_json::to_string(&payload)?)
            .map_err(|e| output::stdout_write_error(e, None))?;
    }
    Ok(())
}

fn print_preview(
    from: &ProjectNames,
    to: &ProjectNames,
    plan: &TransferPlan,
    dry_run: bool,
    json: bool,
    foreign_write: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if json {
        let payload = TransferPreviewOutput {
            schema_version: SCHEMA_VERSION,
            dry_run,
            ready: !plan.has_blockers(),
            from_project: plan.from_project.clone(),
            to_project: plan.to_project.clone(),
            tasks: plan
                .items
                .iter()
                .map(|item| {
                    let moved = item
                        .already_moved
                        .as_ref()
                        .map(|m| KeyOutput::new(to, &m.to_key));
                    PreviewTaskOutput {
                        uid: item.uid.as_str().to_string(),
                        from_key: item.from_key.to_string(),
                        title: item.title.clone(),
                        state: item.target_state.clone(),
                        state_from: item.state_mapped.then(|| item.source_state.clone()),
                        priority: item.target_priority.as_str().to_string(),
                        priority_from: item
                            .priority_mapped
                            .then(|| item.source_priority.as_str().to_string()),
                        owner: item.owner.clone(),
                        dropped_fields: item
                            .dropped_fields
                            .iter()
                            .map(|m| FieldMismatchOutput {
                                name: m.name.clone(),
                                value: m.value.clone(),
                                reason: m.reason.clone(),
                            })
                            .collect(),
                        incompatible_fields: item
                            .field_errors
                            .iter()
                            .map(|m| FieldMismatchOutput {
                                name: m.name.clone(),
                                value: m.value.clone(),
                                reason: m.reason.clone(),
                            })
                            .collect(),
                        frontmatter_errors: item
                            .frontmatter_errors
                            .iter()
                            .map(|m| FieldMismatchOutput {
                                name: m.name.clone(),
                                value: m.value.clone(),
                                reason: m.reason.clone(),
                            })
                            .collect(),
                        missing_required_fields: item.missing_required_fields.clone(),
                        state_error: item.state_error.clone(),
                        priority_error: item.priority_error.clone(),
                        due_error: item.due_error.clone(),
                        validation_error: item.validation_error.clone(),
                        already_moved_to: item
                            .already_moved
                            .as_ref()
                            .zip(moved.as_ref())
                            .map(|(m, key)| format!("{}/{}", m.to_project, key.key)),
                        server_key: moved.and_then(|key| key.server_key),
                        resuming: item.resuming.is_some(),
                    }
                })
                .collect(),
        };
        output::write_stdout_line(&serde_json::to_string(&payload)?)
            .map_err(|e| output::stdout_write_error(e, None))?;
        return Ok(());
    }

    let mut out = String::new();
    for item in &plan.items {
        let from_key = format_write_key(from, &item.from_key, foreign_write);
        if let Some(moved) = &item.already_moved {
            output::push_line(
                &mut out,
                format_args!(
                    "{from_key} -> {}/{}  (already moved)",
                    terminal_safe(&moved.to_project),
                    terminal_safe(&to.client_key(&moved.to_key).to_string()),
                ),
            );
            continue;
        }
        let mut notes = Vec::new();
        if item.resuming.is_some() {
            notes.push("resuming".to_string());
        }
        if item.state_mapped && item.state_error.is_none() {
            notes.push(format!(
                "state: {} -> {}",
                terminal_safe(&item.source_state),
                terminal_safe(&item.target_state),
            ));
        }
        if item.priority_mapped && item.priority_error.is_none() {
            notes.push(format!(
                "priority: {} -> {}",
                terminal_safe(item.source_priority.as_str()),
                terminal_safe(item.target_priority.as_str()),
            ));
        }
        if let Some(owner) = &item.owner {
            notes.push(format!("claimed by {}", terminal_safe(owner)));
        }
        if !item.dropped_fields.is_empty() {
            let names: Vec<String> = item
                .dropped_fields
                .iter()
                .map(|m| terminal_safe(&m.name))
                .collect();
            notes.push(format!("drop fields: {}", names.join(", ")));
        }
        let suffix = if notes.is_empty() {
            String::new()
        } else {
            format!("  [{}]", notes.join("; "))
        };
        output::push_line(
            &mut out,
            format_args!(
                "{from_key} -> {}  {}{suffix}",
                terminal_safe(&plan.to_project),
                terminal_safe(&item.title)
            ),
        );
        if let Some(err) = &item.state_error {
            output::push_line(&mut out, format_args!("  state: {}", terminal_safe(err)));
        }
        if let Some(err) = &item.priority_error {
            output::push_line(&mut out, format_args!("  priority: {}", terminal_safe(err)));
        }
        if let Some(err) = &item.due_error {
            output::push_line(&mut out, format_args!("  due: {}", terminal_safe(err)));
        }
        if let Some(err) = &item.validation_error {
            output::push_line(&mut out, format_args!("  invalid: {}", terminal_safe(err)));
        }
        for m in &item.field_errors {
            output::push_line(
                &mut out,
                format_args!(
                    "  field `{}` = `{}`: {} (pass `--drop-fields` to drop)",
                    terminal_safe(&m.name),
                    terminal_safe(&m.value),
                    terminal_safe(&m.reason),
                ),
            );
        }
        for m in &item.frontmatter_errors {
            output::push_line(
                &mut out,
                format_args!(
                    "  frontmatter `{}`: {}",
                    terminal_safe(&m.name),
                    terminal_safe(&m.reason),
                ),
            );
        }
        for req in &item.missing_required_fields {
            output::push_line(
                &mut out,
                format_args!(
                    "  missing required field `{}` in target project",
                    terminal_safe(req)
                ),
            );
        }
    }
    output::write_stdout(&out).map_err(|e| output::stdout_write_error(e, None))
}

fn format_transferred_line(
    from: &ProjectNames,
    to: &ProjectNames,
    item: &TransferredItem,
    foreign_write: bool,
) -> String {
    let mut notes = Vec::new();
    if item.already_moved {
        notes.push("already moved".to_string());
    }
    if let Some(from) = &item.state_from {
        notes.push(format!(
            "state: {} -> {}",
            terminal_safe(from),
            terminal_safe(&item.state)
        ));
    }
    if let Some(from) = &item.priority_from {
        notes.push(format!(
            "priority: {} -> {}",
            terminal_safe(from),
            terminal_safe(item.priority.as_str())
        ));
    }
    if let Some(owner) = &item.owner {
        notes.push(format!("claimed by {}", terminal_safe(owner)));
    }
    if !item.dropped_fields.is_empty() {
        let names: Vec<String> = item
            .dropped_fields
            .iter()
            .map(|f| terminal_safe(f))
            .collect();
        notes.push(format!("dropped: {}", names.join(", ")));
    }
    let suffix = if notes.is_empty() {
        String::new()
    } else {
        format!("  [{}]", notes.join("; "))
    };
    let from_key = format_write_key(from, &item.from_key, foreign_write);
    let target = terminal_safe(&to.id);
    let to_key = terminal_safe(&to.client_key(&item.to_key).to_string());
    if item.title.is_empty() {
        format!("{from_key} -> {target}/{to_key}{suffix}")
    } else {
        format!(
            "{from_key} -> {target}/{to_key}  {}{suffix}",
            terminal_safe(&item.title)
        )
    }
}

fn print_run_json(
    to: &ProjectNames,
    report: &TransferExecutionReport,
) -> Result<(), Box<dyn std::error::Error>> {
    let payload = TransferRunOutput {
        schema_version: SCHEMA_VERSION,
        dry_run: false,
        from_project: report.from_project.clone(),
        to_project: report.to_project.clone(),
        moved: report
            .moved
            .iter()
            .map(|item| {
                let target = KeyOutput::new(to, &item.to_key);
                MovedItemOutput {
                    uid: item.uid.as_str().to_string(),
                    from_key: item.from_key.to_string(),
                    to_key: target.key,
                    server_key: target.server_key,
                    title: item.title.clone(),
                    state: item.state.clone(),
                    state_from: item.state_from.clone(),
                    priority: item.priority.as_str().to_string(),
                    priority_from: item.priority_from.clone(),
                    owner: item.owner.clone(),
                    dropped_fields: item.dropped_fields.clone(),
                    already_moved: item.already_moved,
                }
            })
            .collect(),
        failed: report.failed.as_ref().map(|f| FailedItemOutput {
            uid: f.uid.as_str().to_string(),
            from_key: f.from_key.to_string(),
            error: f.error.clone(),
        }),
    };
    output::write_stdout_line(&serde_json::to_string(&payload)?)
        .map_err(|e| output::stdout_write_error(e, Some("some tasks may have been transferred")))
}

pub(crate) fn stage_label(stage: TransferStage) -> &'static str {
    match stage {
        TransferStage::Started => "started",
        TransferStage::Reserved => "key reserved",
        TransferStage::Written => "written to target",
        TransferStage::SourceRemoved => "source removed",
    }
}
