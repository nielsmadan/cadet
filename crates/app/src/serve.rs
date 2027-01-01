use crate::git::WriteActor;
use crate::reconcile::{App, AppError};
use crate::write::{OpenWrite, validate_blocked_entry, validate_due};
use cadet_core::*;
use std::collections::BTreeSet;

const MALFORMED_LINKS: &str = "<malformed depends_on>";

pub struct ClientWrite {
    pub task: Task,
    pub expected: Option<Revision>,
    // `None` comes from a client too old to name its operation.
    pub operation: Option<WriteOperation>,
    pub command: Option<TaskUid>,
    pub actor: Option<WriteActor>,
    pub normalize_due_spelling: bool,
    pub set: BTreeSet<String>,
    pub transfer_from: Option<String>,
    pub priority_from_client_name: bool,
    pub parent_aware: bool,
    pub allow_open_sub_tasks: bool,
}

pub struct ClientDelete<'a> {
    pub uid: &'a TaskUid,
    pub expected: Option<Revision>,
    pub expected_key: Option<TaskKey>,
    pub strict_revision: bool,
    pub parent_aware: bool,
    pub command: Option<TaskUid>,
    pub actor: Option<WriteActor>,
}

fn has_link(links: &[String], wanted: &str) -> bool {
    let uid = TaskUid::parse(wanted);
    links
        .iter()
        .any(|link| link == wanted || (uid.is_some() && TaskUid::parse(link) == uid))
}

fn owner_of(task: &Task) -> Option<&FieldValue> {
    task.fields.get("owner")
}

fn refused<T>(message: impl Into<String>) -> Result<T, AppError> {
    Err(AppError::Refused(message.into()))
}

pub(crate) fn same_transferred_task_ignoring_key(existing: &Task, candidate: &Task) -> bool {
    if existing.key.prefix != candidate.key.prefix {
        return false;
    }
    let mut probe = candidate.clone();
    probe.key = existing.key.clone();
    probe.renumbered_from = existing.renumbered_from.clone();
    probe.possible_duplicate_of = existing.possible_duplicate_of.clone();
    revision(&probe) == revision(existing)
}

pub(crate) fn check_owner_change(
    cfg: &ProjectConfig,
    current: &Task,
    next: &Task,
    operation: WriteOperation,
) -> Result<(), AppError> {
    if !cfg
        .fields
        .iter()
        .any(|field| field.name == "owner" && field.ty == FieldType::Str && !field.required)
    {
        return refused("claim and release require an optional string owner field");
    }
    let holds_owner = |task: &Task| {
        matches!(owner_of(task), Some(FieldValue::Str(owner))
            if !owner.is_empty() && owner.trim() == owner && !owner.contains(['\n', '\r']))
    };
    let owner_moves = match operation {
        WriteOperation::Claim => owner_of(current).is_none() && holds_owner(next),
        _ => owner_of(current).is_some() && owner_of(next).is_none(),
    };
    if !owner_moves
        || current.state == next.state
        || current.depends_on != next.depends_on
        || current.parent != next.parent
    {
        return Err(AppError::ClaimConflict);
    }
    Ok(())
}

impl App {
    // Mass disappearances and held-back rows stay errors; unreadable files are logged and kept.
    pub fn reconcile_completely(&self, now_ms: i64) -> Result<(), AppError> {
        let empty = std::collections::BTreeSet::new();
        let report = self.reconcile_with_options(now_ms, false, false, false, &empty)?;
        if report.held_from_list > 0 {
            return Err(AppError::Incomplete(
                "tasks with conflicting keys or identities are held back".into(),
            ));
        }
        if matches!(
            report.scan_rejected,
            Some(RejectReason::SuspectedIncompleteScan)
        ) {
            return Err(AppError::Incomplete(
                crate::reconcile::format_mass_missing_message(
                    &report.missing_tasks,
                    &report.damaged_tasks,
                    report.known_tasks,
                    true,
                ),
            ));
        }
        *self
            .incomplete_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = (
            report.unreadable_paths.clone(),
            report.unmaterialised_paths.clone(),
        );
        Ok(())
    }

    pub fn reconciled_tasks(&self) -> Result<Vec<Task>, AppError> {
        Ok(self.index.list_cached_tasks(&self.project)?)
    }

    pub fn record_snapshot(&self, hash: &str) -> Result<i64, AppError> {
        Ok(self.index.record_snapshot(&self.project, hash)?)
    }

    pub fn change_seq(&self) -> Result<i64, AppError> {
        Ok(self.index.change_seq(&self.project)?)
    }

    pub fn get_by_uid(&self, uid: &TaskUid) -> Result<Option<Task>, AppError> {
        self.read_listed(uid)
    }

    pub fn reserve_key(&self, prefix: &str) -> Result<u32, AppError> {
        let caps = self.backend.capabilities();
        if !caps.supports(Capability::Create) && !caps.supports(Capability::TransferIn) {
            return Err(BackendError::Unsupported {
                capability: Capability::Create.label().to_string(),
            }
            .into());
        }
        self.check_no_open_prefix_migration()?;
        let cfg = self.backend.load_project()?;
        if prefix != cfg.prefix {
            return refused(format!(
                "this project's keys start with `{}`, not `{prefix}`",
                cfg.prefix
            ));
        }
        let floor = self.last_key_number_with_cfg(&cfg)?;
        match self.backend.allocate_key_number(prefix.to_string()) {
            Ok(Some(n)) => {
                self.index.reserve_key(&self.project, n)?;
                return Ok(n);
            }
            Ok(None) => {}
            Err(BackendError::KeySpaceExhausted) => {
                return Err(AppError::KeySpaceExhausted {
                    project: self.project.clone(),
                    exhausted: u32::MAX,
                });
            }
            Err(err) => return Err(err.into()),
        }
        self.index.reserve_key_with(&self.project, |index_hw| {
            self.reserve_local_key_number(floor, index_hw)
        })
    }

    pub fn apply_client_write(&self, mut write: ClientWrite) -> Result<Revision, AppError> {
        if write.actor.is_some() && write.command.is_none() {
            write.command = Some(TaskUid::generate());
        }
        let Some(current) = self.read_to_change(&write.task.uid)? else {
            return match write.expected {
                Some(_) => Err(BackendError::RevisionMismatch.into()),
                None => self.create_for_client(
                    write.task,
                    write.operation,
                    write.command.as_ref(),
                    write.actor,
                    write.transfer_from.as_deref(),
                ),
            };
        };
        match write.expected.as_ref() {
            Some(expected)
                if matches_client_revision(
                    &current,
                    expected,
                    &self.backend.load_project()?.priorities,
                    write.priority_from_client_name,
                    write.parent_aware,
                ) =>
            {
                self.edit_for_client(current, write)
            }
            None if write.transfer_from.is_some()
                && same_transferred_task_ignoring_key(&current, &write.task) =>
            {
                Ok(revision(&current))
            }
            None if write.transfer_from.is_none()
                && self.is_repeated_create(&write.task, &current)? =>
            {
                Ok(revision(&current))
            }
            _ => Err(BackendError::RevisionMismatch.into()),
        }
    }

    pub fn check_transfer_readiness_on_server(&self) -> Result<(), AppError> {
        self.check_server_projects_for_transfer(None)
    }

    fn check_no_duplicate_uid_on_server(&self, uid: &TaskUid) -> Result<(), AppError> {
        self.check_server_projects_for_transfer(Some(uid))
    }

    fn check_server_projects_for_transfer(&self, uid: Option<&TaskUid>) -> Result<(), AppError> {
        const NEUTRAL_UNSERVED_MSG: &str =
            "the server cannot check for duplicate tasks right now — see the server log";
        let Some(reader) = &self.foreign_reader else {
            return Ok(());
        };
        for info in reader.other_projects()? {
            if !info.is_local || info.id == self.project {
                continue;
            }
            let snap = match reader.read_project_fresh(&info.id) {
                Ok(snap) => snap,
                Err(err) => {
                    if info.is_served {
                        return Err(AppError::TransferCheckFailed {
                            client_message: format!(
                                "cannot transfer while project `{}` cannot be read",
                                info.id
                            ),
                            log_detail: format!("project `{}` cannot be read: {err}", info.id),
                        });
                    }
                    return Err(AppError::TransferCheckFailed {
                        client_message: NEUTRAL_UNSERVED_MSG.into(),
                        log_detail: format!("unserved project `{}` cannot be read: {err}", info.id),
                    });
                }
            };
            if !snap.complete {
                if info.is_served {
                    return Err(AppError::TransferCheckFailed {
                        client_message: format!(
                            "cannot transfer while project `{}` has incomplete files",
                            info.id
                        ),
                        log_detail: format!(
                            "project `{}` has incomplete files{}",
                            info.id,
                            snap.incomplete_suffix()
                        ),
                    });
                }
                return Err(AppError::TransferCheckFailed {
                    client_message: NEUTRAL_UNSERVED_MSG.into(),
                    log_detail: format!(
                        "unserved project `{}` has incomplete files{}",
                        info.id,
                        snap.incomplete_suffix()
                    ),
                });
            }
            if let Some(uid) = uid
                && let Some(dup) = snap.tasks.iter().find(|t| t.uid == *uid)
            {
                if info.is_served {
                    return refused(format!(
                        "cannot transfer {}: task UID already exists in `{}` as {}",
                        uid.as_str(),
                        info.id,
                        dup.key
                    ));
                }
                return refused(format!(
                    "cannot transfer {}: task UID already exists in another project on this server",
                    uid.as_str()
                ));
            }
        }
        Ok(())
    }

    fn key_taken_by_transfer_record(&self, key: &TaskKey) -> Result<bool, AppError> {
        let transfers = self.backend.list_transfers()?;
        if transfers.records.iter().any(|r| r.from_key == *key) {
            return Ok(true);
        }
        Ok(transfers.malformed.iter().any(|(path, _)| {
            std::path::Path::new(path)
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(TaskKey::parse)
                .as_ref()
                == Some(key)
        }))
    }

    fn is_repeated_create(&self, sent: &Task, stored: &Task) -> Result<bool, AppError> {
        let stored = revision(stored);
        if revision(sent) == stored {
            return Ok(true);
        }
        let mut filled = sent.clone();
        filled.fields = self
            .backend
            .load_project()?
            .with_field_defaults(filled.fields);
        Ok(revision(&filled) == stored)
    }

    fn create_for_client(
        &self,
        mut task: Task,
        operation: Option<WriteOperation>,
        command: Option<&TaskUid>,
        actor: Option<WriteActor>,
        transfer_from: Option<&str>,
    ) -> Result<Revision, AppError> {
        if transfer_from.is_some() {
            self.require_capability(Capability::TransferIn)?;
        } else {
            self.require_capability(Capability::Create)?;
        }
        if task.parent.is_some() {
            self.require_capability(Capability::ChangeParent)?;
        }
        if !task.depends_on.is_empty() {
            self.require_capability(Capability::ChangeDependencies)?;
        }
        if !matches!(operation, None | Some(WriteOperation::Edit)) {
            return Err(AppError::ClaimConflict);
        }
        let cfg = self.backend.load_project()?;
        task.renumbered_from = None;
        task.possible_duplicate_of = None;
        if transfer_from.is_none() {
            task.fields = cfg.with_field_defaults(task.fields);
        }
        validate_due(&task.due)?;
        validate_task(&task, &cfg)?;
        validate_blocked_entry(&cfg, None, &task.state, &task.fields)?;
        if let Some(from) = transfer_from {
            if !is_valid_transfer_from(from) {
                return refused("invalid transfer source label");
            }
            if task.key.prefix != cfg.prefix {
                return refused(format!(
                    "this project's keys start with `{}`, not `{}`",
                    cfg.prefix, task.key.prefix
                ));
            }
            self.check_no_duplicate_uid_on_server(&task.uid)?;
            let original_number = task.key.number;
            let mut number = original_number;
            let key_free = self.index.is_key_reserved(&self.project, number)?
                && self.index.find_by_key(&self.project, &task.key)?.is_none()
                && !self.key_taken_by_transfer_record(&task.key)?;
            if !key_free {
                let mut from_num = self.last_key_number_with_cfg(&cfg)?;
                loop {
                    let next = self.reserve_next_key(&cfg.prefix, from_num)?;
                    from_num = next;
                    let candidate = TaskKey::new(cfg.prefix.clone(), next);
                    if self.index.find_by_key(&self.project, &candidate)?.is_none()
                        && !self.key_taken_by_transfer_record(&candidate)?
                    {
                        number = next;
                        task.key = candidate;
                        break;
                    }
                }
            }
            self.record_high_water(number)?;
            self.check_links_for_client(None, &task, &cfg)?;
            let _parent_lock = if task.parent.is_some() {
                self.acquire_parent_links_lock()?
            } else {
                None
            };
            if let Some(parent_uid) = &task.parent {
                self.validate_parent_assignment(&task.uid, &task.key, parent_uid, &cfg, true)?;
            }
            let message = format!("transfer in {} from {from}: {}", task.key, task.title);
            let notice = format!(
                "the last change received task(s) transferred from `{from}` and cannot be undone here — remove or move {} manually if needed",
                task.key
            );
            let write = self.begin_create_with_origin(&message, &task.uid, actor, command);
            if let Some(p) = &task.parent {
                self.index
                    .upsert_parent_link(&self.project, &task.uid, Some(p))?;
            }
            if let Err(err) = self.backend.put(
                task.clone(),
                None,
                PutOptions {
                    normalize_due_spelling: true,
                    create_new: true,
                    ..Default::default()
                },
            ) {
                if task.parent.is_some() {
                    let _ = self
                        .index
                        .upsert_parent_link(&self.project, &task.uid, None);
                }
                return Err(err.into());
            }
            self.clear_cached_dependency_snapshot();
            drop(_parent_lock);
            let _ = self.index.release_key(&self.project, number);
            if number != original_number {
                let _ = self.index.release_key(&self.project, original_number);
            }
            write.record_transfer(&message, self.location(&task.uid), command, &notice);
            self.refresh_cache_or_warn();
            return Ok(self
                .backend
                .get(task.uid.clone())
                .ok()
                .flatten()
                .map_or_else(|| revision(&task), |stored| revision(&stored)));
        }
        let number = task.key.number;
        if !self.index.is_key_reserved(&self.project, number)?
            || self.index.find_by_key(&self.project, &task.key)?.is_some()
        {
            return refused(format!(
                "{} is not reserved for a new task — add the task again",
                task.key
            ));
        }
        self.check_links_for_client(None, &task, &cfg)?;
        let _parent_lock = if task.parent.is_some() {
            self.acquire_parent_links_lock()?
        } else {
            None
        };
        if let Some(parent_uid) = &task.parent {
            self.validate_parent_assignment(&task.uid, &task.key, parent_uid, &cfg, true)?;
        }
        let message = format!("add {}: {}", task.key, task.title);
        let write = self.begin_create_with_origin(&message, &task.uid, actor, command);
        if let Some(p) = &task.parent {
            self.index
                .upsert_parent_link(&self.project, &task.uid, Some(p))?;
        }
        if let Err(err) = self.backend.put(
            task.clone(),
            None,
            PutOptions {
                normalize_due_spelling: true,
                ..Default::default()
            },
        ) {
            if task.parent.is_some() {
                let _ = self
                    .index
                    .upsert_parent_link(&self.project, &task.uid, None);
            }
            return Err(err.into());
        }
        self.clear_cached_dependency_snapshot();
        drop(_parent_lock);
        if let Err(e) = self.index.release_key(&self.project, number) {
            self.warn(format!(
                "{} was added, but its key reservation remains: {e}",
                task.key
            ));
        }
        self.finish_client_write(write, &task, &message, command)
    }

    fn edit_for_client(&self, current: Task, write: ClientWrite) -> Result<Revision, AppError> {
        let operation = match write.operation {
            None => {
                return refused(
                    "this server needs a newer cadet client to change tasks — upgrade cadet and \
                     run the command again",
                );
            }
            Some(WriteOperation::MoveUnchecked) => {
                return refused(
                    "moving tasks past the workflow's checks must be done on the machine that \
                     stores this project",
                );
            }
            Some(operation) => operation,
        };
        if write.transfer_from.is_some() && operation != WriteOperation::Edit {
            return Err(AppError::ClaimConflict);
        }
        let ownership = matches!(operation, WriteOperation::Claim | WriteOperation::Release);
        if write.transfer_from.is_some() {
            self.require_capability(Capability::TransferIn)?;
        } else if ownership {
            self.require_capability(Capability::Claim)?;
        } else if !self.backend.capabilities().any_write() {
            self.require_capability(Capability::Edit)?;
        }
        if ownership {
            let listed = self.index.find_by_key(&self.project, &write.task.key)?;
            if write.task.key != current.key
                || listed.is_none_or(|row| row.uid != current.uid.as_str())
            {
                return Err(AppError::ClaimConflict);
            }
        }
        let cfg = self.backend.load_project()?;
        let mut next = Task {
            uid: current.uid.clone(),
            key: current.key.clone(),
            created: current.created,
            renumbered_from: current.renumbered_from.clone(),
            possible_duplicate_of: current.possible_duplicate_of.clone(),
            ..write.task
        };
        if !write.parent_aware {
            next.parent = current.parent.clone();
        }
        if !write.priority_from_client_name
            && !write.set.contains("priority")
            && next.priority == cfg.priorities.legacy_priority(&current.priority)
        {
            next.priority = current.priority.clone();
        }
        let state_changed = next.state != current.state;
        let parent_changed = next.parent != current.parent;
        let deps_changed = next.depends_on != current.depends_on;
        if write.transfer_from.is_none() && (state_changed || ownership) {
            self.require_capability(Capability::ChangeState)?;
        }
        if parent_changed {
            self.require_capability(Capability::ChangeParent)?;
        }
        if deps_changed {
            self.require_capability(Capability::ChangeDependencies)?;
        }
        if write.transfer_from.is_none() {
            let ownership_with_state = ownership && state_changed;
            let other_changed = next.title != current.title
                || next.due != current.due
                || next.priority != current.priority
                || next.tags != current.tags
                || next.body != current.body
                || next.fields.iter().any(|(k, v)| {
                    !(ownership_with_state && k == "owner") && current.fields.get(k) != Some(v)
                })
                || current.fields.keys().any(|k| {
                    !(ownership_with_state && k == "owner") && !next.fields.contains_key(k)
                });
            if other_changed || (!ownership && !state_changed && !parent_changed && !deps_changed) {
                self.require_capability(Capability::Edit)?;
            }
        }
        if ownership {
            self.backend.check_ownership(current.uid.clone())?;
            check_owner_change(&cfg, &current, &next, operation)?;
        }
        if operation == WriteOperation::Claim {
            self.check_prerequisites_on_server(&current)?;
        }
        if let Some(from) = write.transfer_from.as_deref()
            && !is_valid_transfer_from(from)
        {
            return refused("invalid transfer source label");
        }
        if next.state != current.state && write.transfer_from.is_none() {
            check_transition(&cfg.workflow, &current.state, &next.state)?;
        }
        let normalize_due_spelling =
            write.normalize_due_spelling || next.due != current.due || write.set.contains("due");
        if normalize_due_spelling {
            validate_due(&next.due)?;
        }
        if write.transfer_from.is_some() {
            validate_task(&next, &cfg)?;
        } else {
            validate_task_edit(&current, &next, &cfg)?;
            for def in &cfg.fields {
                if write.set.contains(&def.name) {
                    validate_field(&def.name, next.fields.get(&def.name), &cfg)?;
                }
            }
        }
        validate_blocked_entry(&cfg, Some(&current.state), &next.state, &next.fields)?;
        let relinked = next.depends_on != current.depends_on;
        if relinked {
            self.check_links_for_client(Some(&current), &next, &cfg)?;
        }
        let closing = next.state != current.state
            && write.transfer_from.is_none()
            && !write.allow_open_sub_tasks
            && !cfg.workflow.terminal.contains(&current.state)
            && cfg.workflow.terminal.contains(&next.state);
        let reparented = next.parent != current.parent;
        let setting_parent = reparented && next.parent.is_some();
        let _parent_lock = if closing || setting_parent {
            self.acquire_parent_links_lock()?
        } else {
            None
        };
        if closing {
            self.check_close_sub_tasks(
                std::slice::from_ref(&current),
                &next.state,
                write.allow_open_sub_tasks,
                &cfg,
                true,
            )?;
        }
        if reparented {
            if next.parent.is_some() && self.backend.has_unrecognized_parent(current.uid.clone())? {
                return refused(format!(
                    "{} already has a non-task `parent` line in frontmatter; rename or remove it first",
                    current.key
                ));
            }
            if let Some(parent_uid) = &next.parent {
                self.validate_parent_assignment(&next.uid, &next.key, parent_uid, &cfg, true)?;
            }
        }
        let key = self.listed_key(&current)?;
        let message = if let Some(from) = write.transfer_from.as_deref() {
            format!("transfer update {key} from {from}: {}", next.title)
        } else if next.state != current.state {
            format!("{key} -> {}", next.state)
        } else if reparented {
            if next.parent.is_some() {
                format!("set parent of {key}")
            } else {
                format!("remove parent of {key}")
            }
        } else if relinked {
            format!("update {key} prerequisites")
        } else {
            format!("update {key}")
        };
        let open = self.begin_write_with_origin(
            &message,
            self.location(&current.uid),
            write.actor,
            write.command.as_ref(),
        );
        if setting_parent && let Some(p) = &next.parent {
            self.index
                .upsert_parent_link(&self.project, &next.uid, Some(p))?;
        }
        if let Err(err) = self.backend.put(
            next.clone(),
            Some(revision(&current)),
            PutOptions {
                normalize_due_spelling,
                set: write.set,
                operation,
                ..Default::default()
            },
        ) {
            if setting_parent {
                let _ = self.index.upsert_parent_link(
                    &self.project,
                    &next.uid,
                    current.parent.as_ref(),
                );
            }
            return Err(err.into());
        }
        self.clear_cached_dependency_snapshot();
        if reparented
            && next.parent.is_none()
            && let Err(err) = self
                .index
                .upsert_parent_link(&self.project, &next.uid, None)
        {
            self.warn(format!("parent index could not be updated: {err}"));
        }
        drop(_parent_lock);
        if let Some(from) = write.transfer_from.as_deref() {
            let notice = format!(
                "the last change received task(s) transferred from `{from}` and cannot be undone here — remove or move {key} manually if needed"
            );
            open.record_transfer(
                &message,
                self.location(&next.uid),
                write.command.as_ref(),
                &notice,
            );
            self.refresh_cache_or_warn();
            return Ok(self
                .backend
                .get(next.uid.clone())
                .ok()
                .flatten()
                .map_or_else(|| revision(&next), |stored| revision(&stored)));
        }
        self.finish_client_write(open, &next, &message, write.command.as_ref())
    }

    fn check_links_for_client(
        &self,
        current: Option<&Task>,
        next: &Task,
        cfg: &ProjectConfig,
    ) -> Result<(), AppError> {
        if current.is_none() && next.depends_on.is_empty() {
            return Ok(());
        }
        let before = current.map(|t| t.depends_on.as_slice()).unwrap_or_default();
        if has_link(before, MALFORMED_LINKS) {
            return Err(AppError::Dependency(format!(
                "{} has malformed depends_on frontmatter; repair it with cadet edit first",
                next.key
            )));
        }
        let mut snapshot = self.dependency_snapshot()?;
        if !snapshot.complete {
            return Err(AppError::Dependency(format!(
                "cannot change prerequisites from an incomplete project snapshot{}",
                snapshot.incomplete_suffix()
            )));
        }
        self.populate_foreign(&mut snapshot, &next.depends_on);
        let terminal = &cfg.workflow.terminal;
        if current.is_some() && !snapshot.graph(terminal).contains(next.uid.as_str()) {
            return Err(AppError::Dependency(format!(
                "{} has an ambiguous or missing UID",
                next.key
            )));
        }
        let mut linked = next.clone();
        linked.depends_on.retain(|link| has_link(before, link));
        for target in next
            .depends_on
            .iter()
            .filter(|link| !has_link(before, link))
        {
            let target_uid = TaskUid::parse(target);
            let is_unserved_target =
                snapshot
                    .foreign
                    .tasks
                    .iter()
                    .any(|(proj, authority, task, _)| {
                        authority.is_local()
                            && (task.uid.as_str() == target
                                || target_uid.as_ref() == Some(&task.uid))
                            && snapshot.foreign.unserved_projects.contains(proj)
                    });
            if is_unserved_target {
                return Err(AppError::Dependency(format!(
                    "prerequisite {target} does not identify a unique task in this project"
                )));
            }
            let link = snapshot.resolve_prerequisite(&linked, target, terminal)?;
            if !link.authority.is_local()
                || has_link(&linked.depends_on, target)
                || link.uid.as_str() != target
            {
                return refused(format!("{} lists a prerequisite incorrectly", next.key));
            }
            snapshot.link_prerequisite(&mut linked, &link, terminal)?;
        }
        Ok(())
    }

    fn finish_client_write(
        &self,
        write: OpenWrite,
        task: &Task,
        message: &str,
        command: Option<&TaskUid>,
    ) -> Result<Revision, AppError> {
        write.record(message, self.location(&task.uid), command);
        self.refresh_cache_or_warn();
        Ok(self
            .backend
            .get(task.uid.clone())
            .ok()
            .flatten()
            .map_or_else(|| revision(task), |stored| revision(&stored)))
    }

    pub fn delete_for_client(&self, delete: ClientDelete<'_>) -> Result<(), AppError> {
        self.require_capability(Capability::Delete)?;
        let Some(expected) = delete.expected else {
            return refused("a delete must name the revision it was based on");
        };
        let command = match (&delete.actor, delete.command) {
            (Some(_), None) => Some(TaskUid::generate()),
            (_, cmd) => cmd,
        };
        let task = self
            .read_to_change(delete.uid)?
            .ok_or(BackendError::NotFound)?;
        if let Some(want_key) = delete.expected_key
            && task.key != want_key
        {
            return refused(format!(
                "task is stored as {}, not {want_key} (it may come from another move)",
                task.key
            ));
        }
        if !matches_client_revision(
            &task,
            &expected,
            &self.backend.load_project()?.priorities,
            delete.strict_revision,
            delete.parent_aware,
        ) {
            return Err(BackendError::RevisionMismatch.into());
        }
        let report =
            self.delete_tasks_with_origin(&[task], command.as_ref(), delete.actor, true)?;
        report.error.map_or(Ok(()), Err)
    }
}
