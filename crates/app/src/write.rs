use crate::reconcile::{App, AppError};
use cadet_core::*;
use cadet_store_sqlite::{SnapshotCommit, TaskSummary};
use std::collections::{BTreeMap, BTreeSet};

/// Everything `add_with` needs to create a task. `title` is the only
/// required field; everything else falls back to the same defaults `add`
/// always used (`state` to the project workflow's `initial`, `priority` to
/// `Priority::default()`, `due`/`tags`/`fields` to empty).
#[derive(Debug, Clone, Default)]
pub struct TaskDraft {
    pub title: String,
    pub state: Option<String>,
    pub due: Option<String>,
    pub priority: Option<Priority>,
    pub tags: Vec<String>,
    pub fields: BTreeMap<String, FieldValue>,
    pub body: String,
}

/// Everything `update` can change on an existing task. Every field is a
/// no-op when left at its default: `None` means "leave alone" everywhere,
/// including `due`, where the outer `Option` distinguishes that from `Some(None)`
/// ("clear it") and a field entry's `Option<FieldValue>` distinguishes "leave
/// alone" (absent from the map) from "remove it" (`None`).
#[derive(Debug, Clone, Default)]
pub struct TaskChanges {
    pub title: Option<String>,
    pub state: Option<String>,
    pub due: Option<Option<String>>,
    pub priority: Option<Priority>,
    pub tags: Option<Vec<String>>,
    pub body: Option<String>,
    pub fields: BTreeMap<String, Option<FieldValue>>,
}

impl TaskChanges {
    fn named(&self) -> BTreeSet<String> {
        [
            ("title", self.title.is_some()),
            ("state", self.state.is_some()),
            ("due", self.due.is_some()),
            ("priority", self.priority.is_some()),
            ("tags", self.tags.is_some()),
        ]
        .into_iter()
        .filter(|(_, named)| *named)
        .map(|(key, _)| key.to_string())
        .chain(self.fields.keys().cloned())
        .collect()
    }

    fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.state.is_none()
            && self.due.is_none()
            && self.priority.is_none()
            && self.tags.is_none()
            && self.body.is_none()
            && self.fields.is_empty()
    }
}

pub(crate) fn validate_blocked_entry(
    cfg: &ProjectConfig,
    from: Option<&str>,
    to: &str,
    fields: &BTreeMap<String, FieldValue>,
) -> Result<(), CoreError> {
    if cfg.require_hold_reason
        && from != Some("blocked")
        && to == "blocked"
        && !matches!(fields.get("hold_reason"), Some(FieldValue::Str(reason)) if !reason.trim().is_empty())
    {
        return Err(CoreError::FieldType {
            field: "hold_reason".into(),
            expected: "a nonblank reason when entering blocked".into(),
        });
    }
    Ok(())
}

/// `TaskFilter` compares `due` as a plain string, so every `due` Cadet writes
/// must be its own canonical form. This is the only gate on that: `add_with`
/// and `update` are the only places Cadet chooses a new `due`.
pub(crate) fn validate_due(due: &Option<String>) -> Result<(), CoreError> {
    if let Some(d) = due
        && !matches!(canonical_due_date(d), Ok(canonical) if canonical == *d)
    {
        return Err(CoreError::FieldType {
            field: "due".to_string(),
            expected: "a date such as 2026-08-10".to_string(),
        });
    }
    Ok(())
}

pub struct DeletionReport {
    pub keys: Vec<TaskKey>,
    pub error: Option<AppError>,
}

fn partial(did: &'static str, tasks: &[Task], done: usize, cause: AppError) -> AppError {
    if done == 0 || done == tasks.len() {
        return cause;
    }
    let keys = |tasks: &[Task]| tasks.iter().map(|t| t.key.clone()).collect();
    AppError::Partial {
        did,
        done: keys(&tasks[..done]),
        left: keys(&tasks[done..]),
        cause: Box::new(cause),
    }
}

pub struct StateChangeReport {
    pub tasks: Vec<Task>,
    pub unblocked: Option<Vec<Task>>,
    pub error: Option<AppError>,
}

impl App {
    pub fn unowned_task_uids(&self) -> Result<std::collections::BTreeSet<TaskUid>, AppError> {
        let cfg = self.backend.load_project()?;
        if !cfg
            .fields
            .iter()
            .any(|field| field.name == "owner" && field.ty == FieldType::Str && !field.required)
        {
            return Err(BackendError::UnsafeOwnership(
                "listing unowned tasks requires an optional string owner field".into(),
            )
            .into());
        }
        Ok(self.backend.unowned_task_uids()?.into_iter().collect())
    }
    fn now() -> jiff::Timestamp {
        jiff::Timestamp::now()
    }

    fn refresh_cache(&self) -> Result<(), AppError> {
        self.clear_cached_dependency_snapshot();
        self.cache_complete
            .store(false, std::sync::atomic::Ordering::Relaxed);
        if self.index.cursor(&self.project)?.is_some() {
            self.reconcile_with(Self::now().as_millisecond(), false, false)?;
            return Ok(());
        }
        if let ChangeSet::Snapshot {
            snapshot,
            mut tasks,
            // `scan(None)` always yields a `Snapshot` (never a `Delta`) by
            // contract, so there is no cursor bookkeeping to do here — this
            // pass exists only to keep the display cache honest after a
            // write, independent of `reconcile`'s own cursor tracking.
            cursor: _,
        } = self.backend.scan(None)?
        {
            let cfg = self.backend.load_project()?;
            // Resolutions are discarded here on purpose: this path never
            // writes to a user file. It only has to leave the cache
            // consistent with what reconcile will settle on.
            self.resolve_duplicates(&mut tasks, &cfg.prefix)?;
            let observed: BTreeSet<&str> = snapshot
                .observed
                .iter()
                .filter_map(|o| o.uid.as_ref().map(TaskUid::as_str))
                .collect();
            let previously_cached = self.index.list_cached_entries(&self.project)?;
            // Queued, not dropped: a rejected pre-command reconcile returns
            // before it assembles anything, so this is the only pass that
            // sees these rows. Text the pre-command reconcile already warned
            // is identical, and the CLI dedups it per invocation.
            let observed_tasks: BTreeSet<TaskUid> =
                tasks.values().map(|task| task.uid.clone()).collect();
            let (cached, hidden) = self.assemble_cache(
                snapshot.complete,
                tasks,
                &observed,
                previously_cached.iter().map(|entry| &entry.task),
            )?;
            for notice in hidden {
                self.warn(notice);
            }
            self.index.commit_snapshot(
                &self.project,
                SnapshotCommit {
                    clear_pending: false,
                    high_water: None,
                    entries: None,
                    tasks: Some(&cached),
                    observed_tasks: Some(&observed_tasks),
                    reap_live_paths: None,
                    config_toml: &cfg.render_toml(),
                    cursor: None,
                },
            )?;
        }
        Ok(())
    }

    /// The backend write and the index update that precede every call to
    /// this are already durable; the cache is derived display data on top of
    /// them. A failure here must never make an already-successful write look
    /// like it failed — a user who retries duplicates the work. Exactly the
    /// reasoning `commit_or_warn` applies to git, and exactly what `add`,
    /// `done` and `rm` lacked when they exited 1 after their write had
    /// already landed.
    pub(crate) fn refresh_cache_or_warn(&self) {
        if let Err(e) = self.refresh_cache() {
            self.warn(format!(
                "change saved, but the task list could not be refreshed: {e}"
            ));
        }
    }

    /// The backend write and index update that precede this call are already
    /// durable — git is a local safety net on top of them, not the source of
    /// truth. A commit failure here (a broken repo, a permissions glitch)
    /// must not make an already-successful write look like it failed: that
    /// would make a caller (or a user hitting Ctrl-C and retrying) create a
    /// duplicate or try to delete something already gone. The change stays on
    /// disk either way; only the safety-net record of it is missing.
    ///
    /// `paths` names exactly the files cadet wrote. A backend with no
    /// filesystem reports none, and then there is nothing to commit.
    pub(crate) fn commit_or_warn(&self, message: &str, paths: &[String]) {
        self.commit_for_command_or_warn(message, paths, None);
    }

    pub(crate) fn commit_for_command_or_warn(
        &self,
        message: &str,
        paths: &[String],
        command: Option<&TaskUid>,
    ) {
        // No work tree, no safety net. Not a warning: a backend that stores
        // tasks in a database has nothing for git to hold, and saying so on
        // every write would be noise about a permanent property.
        let Some(git) = &self.git else { return };
        // Committing a write whose earlier state was not recorded would make undo delete the file.
        let unrecorded = self
            .snapshot_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let committed = match unrecorded {
            Some(e) => Err(e),
            None => git
                .commit_for_command(message, paths, command)
                .map_err(|e| e.to_string()),
        };
        if let Err(e) = committed {
            self.warn(format!(
                "change saved, but the safety net could not record it: {e}"
            ));
        }
    }

    pub fn record_before_write(&self, paths: &[String]) {
        let Some(git) = &self.git else { return };
        *self
            .snapshot_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) =
            git.record_before_write(paths).err().map(|e| e.to_string());
    }

    pub(crate) fn locations(&self, tasks: &[Task]) -> Vec<String> {
        if self.git.is_none() {
            return vec![];
        }
        tasks.iter().flat_map(|t| self.location(&t.uid)).collect()
    }

    /// The file the backend stores this task in, as a one-element pathspec for
    /// the safety net. Empty when the backend is not filesystem backed, or
    /// when the location can no longer be resolved — a safety-net gap is
    /// never worth failing a write that already succeeded.
    pub(crate) fn location(&self, uid: &TaskUid) -> Vec<String> {
        match self.backend.location_of(uid.clone()) {
            Ok(Some(p)) => vec![p],
            _ => vec![],
        }
    }

    pub fn add(&self, title: &str) -> Result<Task, AppError> {
        self.add_with(TaskDraft {
            title: title.to_string(),
            ..Default::default()
        })
    }

    pub fn add_with(&self, draft: TaskDraft) -> Result<Task, AppError> {
        let cfg = self.backend.load_project()?;
        let next = self.mint_next(&cfg.prefix, self.index.high_water(&self.project)?)?;
        let now = Self::now();
        let task = Task {
            uid: TaskUid::generate(),
            key: TaskKey::new(cfg.prefix.clone(), next),
            title: draft.title,
            // Creation has no "from" state, so the transition graph does not
            // apply — `validate_task` below still requires the state to be
            // declared, and minting a task straight into `done` to log
            // something already finished is legitimate, not a bug.
            state: draft.state.unwrap_or_else(|| cfg.workflow.initial.clone()),
            created: now,
            updated: now,
            due: draft.due,
            priority: draft.priority.unwrap_or_default(),
            tags: draft.tags,
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            fields: draft.fields,
            body: draft.body,
        };
        validate_due(&task.due)?;
        validate_task(&task, &cfg)?;
        validate_blocked_entry(&cfg, None, &task.state, &task.fields)?;
        // Before the write, or a number whose recording fails is given out again.
        self.index.bump_high_water(&self.project, next)?;
        self.backend.put(
            task.clone(),
            None,
            PutOptions {
                normalize_due_spelling: true,
                ..Default::default()
            },
        )?;
        self.refresh_cache_or_warn();
        let paths = self.location(&task.uid);
        self.commit_or_warn(&format!("add {}: {}", task.key, task.title), &paths);
        Ok(task)
    }

    /// Resolves a key via the index (one query), then reads the full task from
    /// the backend — the body and custom fields are not cached.
    pub fn get_by_key(&self, key: &TaskKey) -> Result<Task, AppError> {
        let summary = self
            .index
            .find_by_key(&self.project, key)?
            .ok_or_else(|| AppError::NoSuchKey(key.to_string()))?;
        let uid =
            TaskUid::parse(&summary.uid).ok_or_else(|| AppError::NoSuchKey(key.to_string()))?;
        self.backend
            .get(uid)?
            .ok_or_else(|| AppError::NoSuchKey(key.to_string()))
    }

    pub fn can_undo(&self) -> bool {
        self.git.as_ref().is_some_and(crate::GitNet::can_undo)
    }

    pub fn get_cached_by_key(&self, key: &TaskKey) -> Result<Task, AppError> {
        let summary = self
            .index
            .find_by_key(&self.project, key)?
            .ok_or_else(|| AppError::NoSuchKey(key.to_string()))?;
        let uid =
            TaskUid::parse(&summary.uid).ok_or_else(|| AppError::NoSuchKey(key.to_string()))?;
        self.index
            .get_cached_task(&self.project, &uid)?
            .ok_or_else(|| AppError::NoSuchKey(key.to_string()))
    }

    pub fn change_dependency(
        &self,
        key: &TaskKey,
        target: &str,
        add: bool,
    ) -> Result<Task, AppError> {
        let mut task = self.get_by_key(key)?;
        if task.key != *key {
            return Err(AppError::Dependency(format!(
                "{key} is being renumbered; retry after reconciliation"
            )));
        }
        let expected = revision(&task);
        if task
            .depends_on
            .iter()
            .any(|link| link == "<malformed depends_on>")
        {
            return Err(AppError::Dependency(format!(
                "{} has malformed depends_on frontmatter; repair it with cadet edit first",
                task.key
            )));
        }
        let cfg = self.backend.load_project()?;
        let mut snapshot = self.dependency_snapshot()?;
        if !snapshot.complete {
            return Err(AppError::Dependency(
                "cannot change prerequisites from an incomplete project snapshot".into(),
            ));
        }
        let terminal = &cfg.workflow.terminal;
        if !snapshot.graph(terminal).contains(task.uid.as_str()) {
            return Err(AppError::Dependency(format!(
                "{} has an ambiguous or missing UID",
                task.key
            )));
        }
        let target_uid = TaskUid::parse(target);
        let matches = |link: &String| {
            link == target
                || target_uid
                    .as_ref()
                    .is_some_and(|uid| TaskUid::parse(link).as_ref() == Some(uid))
        };
        if add {
            let uid = snapshot.resolve_prerequisite(&task, target, terminal)?;
            if task.depends_on.iter().any(matches) {
                return Ok(task);
            }
            snapshot.link_prerequisite(&mut task, &uid, terminal)?;
        } else {
            let previous = task.depends_on.len();
            task.depends_on.retain(|link| !matches(link));
            if task.depends_on.len() == previous {
                return Ok(task);
            }
        }
        task.updated = Self::now();
        self.record_before_write(&self.location(&task.uid));
        self.backend
            .put(task.clone(), Some(expected), PutOptions::default())?;
        self.refresh_cache_or_warn();
        self.commit_or_warn(
            &format!("update {} prerequisites", task.key),
            &self.location(&task.uid),
        );
        Ok(task)
    }

    pub fn set_state(&self, key: &TaskKey, state: &str) -> Result<Task, AppError> {
        self.update(
            key,
            TaskChanges {
                state: Some(state.to_string()),
                ..Default::default()
            },
        )
    }

    pub fn update(&self, key: &TaskKey, changes: TaskChanges) -> Result<Task, AppError> {
        self.update_checked(key, changes, None)
    }

    pub fn update_with_expected_revision(
        &self,
        uid: &TaskUid,
        expected_revision: &Revision,
        changes: TaskChanges,
    ) -> Result<Task, AppError> {
        let task = if self.git.is_some() {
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
                return Err(BackendError::NotFound.into());
            }
            if matching_paths.len() > 1 {
                return Err(BackendError::Malformed {
                    path: matching_paths.join(", "),
                    reason: format!(
                        "task UID {} appears in multiple files; reconcile before editing",
                        uid.as_str()
                    ),
                }
                .into());
            }
            tasks
                .get(matching_paths[0])
                .cloned()
                .ok_or(BackendError::NotFound)?
        } else {
            self.get_by_uid(uid)?.ok_or(BackendError::NotFound)?
        };
        if &revision(&task) != expected_revision {
            return Err(BackendError::RevisionMismatch.into());
        }
        if changes.is_empty() {
            return Ok(task);
        }
        let cfg = self.backend.load_project()?;
        self.apply_changes_to_task(
            &cfg,
            task,
            expected_revision.clone(),
            WriteOperation::Edit,
            changes,
        )
    }

    pub fn update_checked(
        &self,
        key: &TaskKey,
        changes: TaskChanges,
        expected: Option<(&TaskUid, &str, Option<&str>)>,
    ) -> Result<Task, AppError> {
        // A change set carrying nothing is a caller no-op, not a write: it
        // must not rewrite the file, bump `updated`, or leave a git commit
        // behind. `TaskChanges::default()` (e.g. before any field is set by
        // a CLI flag) is exactly this case.
        if expected.is_none() && changes.is_empty() {
            return self.get_by_key(key);
        }

        let cfg = self.backend.load_project()?;
        if let Some((uid, _, _)) = expected {
            self.backend.check_ownership(uid.clone())?;
        }
        let operation = match expected {
            None => WriteOperation::Edit,
            Some((_, _, None)) => WriteOperation::Claim,
            Some((_, _, Some(_))) => WriteOperation::Release,
        };
        let task = self.get_by_key(key)?;
        if let Some((uid, state, owner)) = expected {
            let actual_owner = task.fields.get("owner");
            let matches_owner = match owner {
                None => actual_owner.is_none(),
                Some(owner) => actual_owner == Some(&FieldValue::Str(owner.to_string())),
            };
            if &task.uid != uid || &task.key != key || task.state != state || !matches_owner {
                return Err(AppError::ClaimConflict);
            }
            if owner.is_none() {
                self.check_prerequisites(&task)?;
            }
        }
        let expected_rev = revision(&task);
        self.apply_changes_to_task(&cfg, task, expected_rev, operation, changes)
    }

    fn apply_changes_to_task(
        &self,
        cfg: &ProjectConfig,
        mut task: Task,
        expected: Revision,
        operation: WriteOperation,
        changes: TaskChanges,
    ) -> Result<Task, AppError> {
        let previous_state = task.state.clone();
        if let Some(state) = &changes.state {
            check_transition(&cfg.workflow, &task.state, state)?;
        }
        // Validate only what the caller actually supplied, never the merged
        // result: `task.due` may already carry a bad date hand-written
        // straight into the file (adoption never validates `due`), and that
        // is a pre-existing condition this call did not create and has no
        // obligation to fix. Rejecting the merge would make an unrelated
        // change — even a bare state transition — permanently impossible.
        // The amendment's own words: "you cannot fix a file that already
        // contains a bad date, but you can stop Cadet writing one."
        if let Some(due) = &changes.due {
            validate_due(due)?;
        }
        // A removal request for a name the project never declared is not a
        // no-op: the backend never put an undeclared key into `task.fields`
        // in the first place (that key is preserved on disk, untouched, at
        // the backend layer — it was never Cadet's to delete), so silently
        // succeeding here reports success for a request that changed
        // nothing.
        for (name, value) in &changes.fields {
            if value.is_none() && !cfg.fields.iter().any(|d| &d.name == name) {
                return Err(CoreError::UnknownField(name.clone()).into());
            }
        }
        let state_changed = changes.state.is_some();
        let normalize_due_spelling = changes.due.is_some();
        let set = changes.named();

        if let Some(title) = changes.title {
            task.title = title;
        }
        if let Some(state) = changes.state {
            task.state = state;
        }
        if let Some(due) = changes.due {
            task.due = due;
        }
        if let Some(priority) = changes.priority {
            task.priority = priority;
        }
        if let Some(tags) = changes.tags {
            task.tags = tags;
        }
        if let Some(body) = changes.body {
            task.body = body;
        }
        for (name, value) in changes.fields {
            match value {
                Some(v) => {
                    task.fields.insert(name, v);
                }
                None => {
                    task.fields.remove(&name);
                }
            }
        }
        task.updated = Self::now();

        validate_task(&task, cfg)?;
        validate_blocked_entry(cfg, Some(&previous_state), &task.state, &task.fields)?;
        self.record_before_write(&self.location(&task.uid));
        self.backend.put(
            task.clone(),
            Some(expected),
            PutOptions {
                normalize_due_spelling,
                set,
                operation,
            },
        )?;
        if operation == WriteOperation::Claim
            && !task.depends_on.is_empty()
            && !self.backend.rechecks_claims()
        {
            self.warn(format!(
                "this server does not recheck prerequisites when it applies a claim — {} was \
                 checked against the last scan only",
                task.key
            ));
        }
        self.refresh_cache_or_warn();
        let message = if state_changed {
            format!("{} -> {}", task.key, task.state)
        } else {
            format!("update {}", task.key)
        };
        let paths = self.location(&task.uid);
        self.commit_or_warn(&message, &paths);
        Ok(task)
    }

    pub fn check_blocked_entries(&self, keys: &[TaskKey], to_state: &str) -> Result<(), AppError> {
        let cfg = self.backend.load_project()?;
        if !cfg.require_hold_reason || to_state != "blocked" {
            return Ok(());
        }
        for task in self.resolve_batch(keys)? {
            validate_blocked_entry(&cfg, Some(&task.state), to_state, &task.fields)?;
        }
        Ok(())
    }

    /// Move many tasks into one state as a single administrative operation:
    /// one git commit and one cache refresh for the whole batch, not one per
    /// task. `cadet project state rm --move-to`, `state rename` and
    /// `doctor repair-state` are all this function.
    ///
    /// Only the destination is validated. The transition graph is skipped on
    /// purpose — the source state is typically one being removed, or one no
    /// longer declared at all, and both callers exist precisely to rescue
    /// tasks the ordinary write path refuses to touch. For the same reason
    /// the merged task is not revalidated: a task stranded by a hand edit may
    /// carry other pre-existing problems, and none of them are this call's to
    /// fix or to block on.
    pub fn move_tasks(&self, keys: &[TaskKey], to_state: &str) -> Result<usize, AppError> {
        let cfg = self.backend.load_project()?;
        if !cfg.workflow.states.iter().any(|s| s == to_state) {
            return Err(CoreError::UnknownState(to_state.to_string()).into());
        }
        let tasks = self.resolve_batch(keys)?;
        for task in &tasks {
            validate_blocked_entry(&cfg, Some(&task.state), to_state, &task.fields)?;
        }
        let tasks: Vec<Task> = tasks.into_iter().filter(|t| t.state != to_state).collect();
        self.record_before_write(&self.locations(&tasks));
        let now = Self::now();
        let mut paths = Vec::new();
        let mut moved = 0;
        let mut error = None;
        for task in &tasks {
            let next = Task {
                state: to_state.to_string(),
                updated: now,
                ..task.clone()
            };
            let options = PutOptions {
                operation: WriteOperation::MoveUnchecked,
                ..Default::default()
            };
            if let Err(e) = self.backend.put(next, Some(revision(task)), options) {
                error = Some(partial("moved", &tasks, moved, e.into()));
                break;
            }
            paths.extend(self.location(&task.uid));
            moved += 1;
        }
        if moved > 0 {
            self.finish_batch(&format!("move {moved} task(s) -> {to_state}"), &paths);
        }
        match error {
            Some(error) => Err(error),
            None => Ok(moved),
        }
    }

    /// The tail every batch write shares: refresh the cache once, commit once.
    /// Pairing these by hand at each call site is how one of them gets left
    /// out, or run per task and turned into N commits in the user's vault.
    fn finish_batch(&self, message: &str, paths: &[String]) {
        self.refresh_cache_or_warn();
        self.commit_or_warn(message, paths);
    }

    /// Resolves every key before any of them is written, so a typo in the
    /// last key of a batch does not leave the first three already applied.
    /// Deduplicates by uid: naming one task twice must not write it twice.
    fn resolve_batch(&self, keys: &[TaskKey]) -> Result<Vec<Task>, AppError> {
        let mut seen = BTreeSet::new();
        let mut tasks = Vec::new();
        for key in keys {
            let task = self.get_by_key(key)?;
            if seen.insert(task.uid.clone()) {
                tasks.push(task);
            }
        }
        Ok(tasks)
    }

    /// `cadet done`, for any number of keys. Unlike `move_tasks` this honours
    /// the transition graph — a workflow that forbids todo→done must still
    /// forbid it here — and like `resolve_batch` it checks every task before
    /// writing any.
    pub fn complete_tasks(
        &self,
        keys: &[TaskKey],
        reconciled: bool,
    ) -> Result<StateChangeReport, AppError> {
        let cfg = self.backend.load_project()?;
        let tasks = self.resolve_batch(keys)?;
        for task in &tasks {
            check_transition(&cfg.workflow, &task.state, "done")?;
        }
        let terminal = cfg.workflow.terminal.iter().any(|state| state == "done");
        let before = if terminal {
            self.completion_snapshot(reconciled)
        } else {
            None
        };
        self.record_before_write(&self.locations(&tasks));
        let now = Self::now();
        let mut paths = Vec::new();
        let mut completed = Vec::new();
        let mut error = None;
        for task in &tasks {
            let next = Task {
                state: "done".to_string(),
                updated: now,
                ..task.clone()
            };
            let written =
                self.backend
                    .put(next.clone(), Some(revision(task)), PutOptions::default());
            if let Err(failure) = written {
                if completed.is_empty() {
                    return Err(failure.into());
                }
                error = Some(partial("done", &tasks, completed.len(), failure.into()));
                break;
            }
            paths.extend(self.location(&task.uid));
            completed.push(next);
        }
        match completed.as_slice() {
            [] => {}
            [one] => self.finish_batch(&format!("{} -> done", one.key), &paths),
            many => self.finish_batch(&format!("done {} task(s)", many.len()), &paths),
        }
        let unblocked = if terminal {
            self.newly_unblocked(before, &completed, &cfg.workflow.terminal)
        } else {
            Some(Vec::new())
        };
        Ok(StateChangeReport {
            tasks: completed,
            unblocked,
            error,
        })
    }

    pub fn move_task(
        &self,
        key: &TaskKey,
        state: &str,
        reconciled: bool,
    ) -> Result<StateChangeReport, AppError> {
        let cfg = self.backend.load_project()?;
        let terminal = cfg
            .workflow
            .terminal
            .iter()
            .any(|candidate| candidate == state);
        let before = if terminal {
            self.completion_snapshot(reconciled)
        } else {
            None
        };
        let mut task = self.set_state(key, state)?;
        task.key = key.clone();
        let tasks = vec![task];
        let unblocked = if terminal {
            self.newly_unblocked(before, &tasks, &cfg.workflow.terminal)
        } else {
            Some(Vec::new())
        };
        Ok(StateChangeReport {
            tasks,
            unblocked,
            error: None,
        })
    }

    /// `cadet rm`, for any number of keys. Ten keys leave one commit.
    pub fn delete_many(&self, keys: &[TaskKey]) -> Result<DeletionReport, AppError> {
        self.delete_tasks(&self.resolve_batch(keys)?, None)
    }

    pub(crate) fn delete_tasks(
        &self,
        tasks: &[Task],
        command: Option<&TaskUid>,
    ) -> Result<DeletionReport, AppError> {
        self.check_deletion_dependencies(tasks)?;
        self.record_before_write(&self.locations(tasks));
        let mut paths = Vec::new();
        let mut keys = Vec::new();
        let mut error = None;
        for task in tasks {
            // Resolved before the delete: afterwards there is no file to
            // locate, and the safety net would never record the removal.
            let location = self.location(&task.uid);
            // An explicit `cadet rm` is certain, not inferred — the file's
            // absence is never going to be resolved by a sync tool catching
            // up. Retire the identity outright instead of leaving it in
            // `entries` for the next `reconcile` to rediscover, which would
            // look exactly like an ordinary external deletion: routed through
            // the deletion grace period (and counted in its mass-deletion
            // `ScanRejected` guard) for no reason, and misreported by
            // `cadet doctor` as still pending when the user already confirmed
            // it.
            match self.delete_and_forget(task) {
                Ok(Ok(())) => {}
                Ok(Err(e)) => self.warn(format!(
                    "{} was removed, but the task list could not be updated: {e}",
                    task.key
                )),
                Err(e) => {
                    error = Some(partial("removed", tasks, keys.len(), e));
                    break;
                }
            }
            paths.extend(location);
            keys.push(task.key.clone());
        }
        let message = match keys.as_slice() {
            [] => return error.map_or(Ok(DeletionReport { keys, error: None }), Err),
            [one] => format!("remove {one}"),
            many => format!("remove {} task(s)", many.len()),
        };
        self.refresh_cache_or_warn();
        self.commit_for_command_or_warn(&message, &paths, command);
        Ok(DeletionReport { keys, error })
    }

    fn delete_and_forget(
        &self,
        task: &Task,
    ) -> Result<Result<(), cadet_store_sqlite::IndexError>, AppError> {
        let delete = || -> Result<(), AppError> {
            Ok(self
                .backend
                .delete(task.uid.clone(), Some(revision(task)))?)
        };
        // Every project shares the index, so its lock is not held while a server answers.
        if self.backend.has_authoritative_snapshots() {
            delete()?;
            return Ok(self.index.forget(&self.project, &task.uid));
        }
        self.index.forget_with(&self.project, &task.uid, delete)
    }

    /// Every task whose state is not declared in the project's workflow —
    /// stranded by a hand edit, a pull, or another machine. The ordinary
    /// write path refuses all of them, so `doctor` reports them and
    /// `move_tasks` is the way out.
    pub fn stranded(&self) -> Result<Vec<TaskSummary>, AppError> {
        let cfg = self.backend.load_project()?;
        Ok(self
            .list_filtered(true, &TaskFilter::default())?
            .into_iter()
            .filter(|s| !cfg.workflow.states.contains(&s.state))
            .collect())
    }

    /// The text to open in `$EDITOR`, or an error for a backend that has no
    /// files. Resolved before anything is spawned, so an unsupported backend
    /// never launches an editor on nothing.
    pub fn edit_text(&self, key: &TaskKey) -> Result<TaskText, AppError> {
        let task = self.get_by_key(key)?;
        self.backend.read_text(task.uid)?.ok_or_else(|| {
            BackendError::Unsupported {
                capability: "edit".to_string(),
            }
            .into()
        })
    }

    pub fn save_edit(
        &self,
        key: &TaskKey,
        original: TaskText,
        edited: String,
    ) -> Result<String, AppError> {
        self.record_before_write(&self.location(&original.uid));
        match self.backend.merge_text(original, edited)? {
            TextMerge::Saved { path } => Ok(path),
            TextMerge::Conflict(both) => Err(AppError::EditConflict {
                key: key.clone(),
                both,
            }),
        }
    }

    /// Records a hand edit in the safety net. `GitNet::commit` no-ops on an
    /// empty diff, so an editor the user quit without saving leaves nothing
    /// behind.
    pub fn record_edit(&self, key: &TaskKey, path: &str) {
        self.commit_or_warn(
            &format!("edit {key}"),
            std::slice::from_ref(&path.to_string()),
        );
    }

    /// One key is a batch of one — same function, so the single and multi
    /// paths cannot drift apart.
    pub fn delete(&self, key: &TaskKey) -> Result<(), AppError> {
        let report = self.delete_many(std::slice::from_ref(key))?;
        report.error.map_or(Ok(()), Err)
    }

    /// The list view. One SQL query — never touches the backend (spec §3).
    /// `all` includes terminal states. Sorting happens in SQL.
    pub fn list(&self, all: bool) -> Result<Vec<TaskSummary>, AppError> {
        self.list_filtered(all, &TaskFilter::default())
    }

    /// Same as `list`, narrowed by `filter`. Filtering happens in Rust, not
    /// SQL: the tag and field predicates would each need a correlated
    /// subquery, and the list is already fully materialised for display.
    pub fn list_filtered(
        &self,
        all: bool,
        filter: &TaskFilter,
    ) -> Result<Vec<TaskSummary>, AppError> {
        let cfg = self.backend.load_project()?;
        self.list_with_config(&cfg, all, filter)
    }

    pub fn list_cached_filtered(
        &self,
        all: bool,
        filter: &TaskFilter,
    ) -> Result<Vec<TaskSummary>, AppError> {
        let cfg = self.load_cached_project()?;
        self.list_with_config(&cfg, all, filter)
    }

    fn list_with_config(
        &self,
        cfg: &ProjectConfig,
        all: bool,
        filter: &TaskFilter,
    ) -> Result<Vec<TaskSummary>, AppError> {
        // Naming a state explicitly is itself a request to see it, so the
        // terminal-state exclusion defers to that: `--state done` must not
        // be silently emptied by the same hiding that `--all` exists to
        // override. Without a state filter, the exclusion still applies.
        let include_terminal = all || !filter.states.is_empty();
        let mut rows =
            self.index
                .list_tasks(&self.project, include_terminal, &cfg.workflow.terminal)?;
        if !filter.is_empty() {
            rows.retain(|s| {
                filter.matches(&FilterTarget {
                    state: &s.state,
                    due: s.due.as_deref(),
                    priority: s.priority,
                    tags: &s.tags,
                    fields: &s.fields,
                })
            });
        }
        // The declared state order is the column order, Trello-style. The
        // sort is stable, so SQL's due/priority/key ordering survives inside
        // each group; a state the workflow no longer declares sorts last,
        // where `doctor` tells you to go looking for it. The store stays
        // workflow-agnostic — it has no idea states are ordered.
        rows.sort_by_key(|s| {
            cfg.workflow
                .states
                .iter()
                .position(|st| st == &s.state)
                .unwrap_or(cfg.workflow.states.len())
        });
        Ok(rows)
    }

    /// Unlike the write paths above, a failed undo must fail loudly: undo is
    /// not itself a write with a durable backend result to fall back on, so
    /// there is no already-successful outcome to protect by swallowing the
    /// error into a warning.
    ///
    /// A backend with no safety net has no undo either, and that must fail
    /// before any other work: a message about an empty repository would name
    /// the wrong cause when the truth is that this backend has nothing for
    /// git to hold at all.
    pub fn undo(&self) -> Result<(), AppError> {
        let Some(git) = &self.git else {
            return Err(BackendError::Unsupported {
                capability: "undo".to_string(),
            }
            .into());
        };
        git.undo()?;
        self.clear_cached_dependency_snapshot();
        Ok(())
    }
}

#[cfg(test)]
mod hold_reason_tests {
    use super::*;

    #[test]
    fn whitespace_reason_does_not_allow_entry() {
        let cfg = ProjectConfig::parse(
            r#"
[project]
id = "p"
prefix = "P"
[workflow]
states = ["todo", "blocked"]
initial = "todo"
[rules]
require_hold_reason = true
[[fields]]
name = "hold_reason"
type = "text"
"#,
        )
        .unwrap();
        let fields = BTreeMap::from([("hold_reason".into(), FieldValue::Str(" \t ".into()))]);
        assert!(validate_blocked_entry(&cfg, Some("todo"), "blocked", &fields).is_err());
    }
}

#[cfg(test)]
mod desktop_helpers_tests {
    use super::*;
    use crate::GitNet;
    use cadet_backend_markdown::MarkdownBackend;
    use cadet_store_sqlite::SqliteIndex;

    fn markdown_fixture() -> (tempfile::TempDir, std::path::PathBuf, App) {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::write(
            vault.join("project.toml"),
            "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\n\
             [tasks]\nmatch = \"frontmatter\"\n\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\n\
             initial = \"todo\"\nterminal = [\"done\"]\n",
        )
        .unwrap();
        let index = SqliteIndex::open(&dir.path().join("index.db")).unwrap();
        let git = GitNet::new(dir.path().join("p.git"), vault.clone());
        let app = App::new(
            Box::new(MarkdownBackend::new(vault.clone())),
            index,
            Some(git),
            "p".into(),
        );
        app.reconcile(1_000).unwrap();
        (dir, vault, app)
    }

    #[test]
    fn get_by_uid_survives_a_key_renumber() {
        let (_dir, vault, app) = markdown_fixture();
        let first = app.add("First").unwrap();
        let second = app.add("Second").unwrap();

        let second_path = app.edit_text(&second.key).unwrap().path;
        let raw = std::fs::read_to_string(&second_path).unwrap();
        let rewritten = raw.replace(&second.key.to_string(), &first.key.to_string());
        std::fs::write(&second_path, rewritten).unwrap();

        let report = app.reconcile(2_000).unwrap();
        assert_eq!(report.pending_renumber, 1);
        let report = app.reconcile(2_000 + crate::GRACE_MS + 1).unwrap();
        assert_eq!(report.renumbered, 1);

        let reloaded = app.get_by_uid(&second.uid).unwrap().unwrap();
        assert_eq!(reloaded.uid, second.uid);
        assert_ne!(reloaded.key, first.key);
        assert_ne!(reloaded.key, second.key);
        assert_eq!(reloaded.renumbered_from, Some(first.key));

        let (detail, deps, path) = app.load_detail_by_uid(&second.uid).unwrap();
        assert_eq!(detail.key, reloaded.key);
        assert!(deps.is_empty());
        assert!(
            path.as_deref()
                .is_some_and(|p| p.starts_with(vault.to_string_lossy().as_ref()))
        );
    }

    #[test]
    fn update_with_expected_revision_rejects_stale_and_updates_current() {
        let (_dir, _vault, app) = markdown_fixture();
        let task = app.add("Original").unwrap();
        let stale_rev = revision(&task);

        let updated = app
            .update_with_expected_revision(
                &task.uid,
                &stale_rev,
                TaskChanges {
                    title: Some("Updated".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(updated.title, "Updated");

        let err = app
            .update_with_expected_revision(
                &task.uid,
                &stale_rev,
                TaskChanges {
                    title: Some("Should fail".into()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(matches!(
            err,
            AppError::Backend(BackendError::RevisionMismatch)
        ));
        assert_eq!(app.get_by_uid(&task.uid).unwrap().unwrap().title, "Updated");
    }

    #[test]
    fn load_detail_and_list_eligibility_track_prerequisites_and_reuse_snapshot() {
        let (_dir, vault, app) = markdown_fixture();
        let blocker = app.add("Blocker").unwrap();
        let dependent = app.add("Dependent").unwrap();
        let independent = app.add("Independent").unwrap();

        app.change_dependency(&dependent.key, blocker.uid.as_str(), true)
            .unwrap();
        app.reconcile(2_000).unwrap();

        let summaries = app.list(true).unwrap();
        assert!(app.cached_dependency_snapshot.lock().unwrap().is_some());
        let eligibility = app.list_eligibility(&summaries).unwrap();
        assert!(app.cached_dependency_snapshot.lock().unwrap().is_none());

        let dep_elig = &eligibility[dependent.uid.as_str()];
        assert!(!dep_elig.is_eligible);
        assert_eq!(dep_elig.waits[0].reason, Some("unfinished"));
        assert!(eligibility[independent.uid.as_str()].is_eligible);

        let (detail, deps, path) = app.load_detail_by_uid(&dependent.uid).unwrap();
        assert_eq!(detail.uid, dependent.uid);
        assert_eq!(deps.len(), 1);
        assert_eq!(
            path.as_deref(),
            Some(vault.join("dependent.md").to_string_lossy().as_ref())
        );

        app.set_state(&blocker.key, "done").unwrap();
        app.reconcile(3_000).unwrap();
        let eligibility = app.list_eligibility(&app.list(true).unwrap()).unwrap();
        assert!(eligibility[dependent.uid.as_str()].is_eligible);
    }

    #[test]
    fn update_with_expected_revision_rejects_duplicate_uid_files_without_writing_copy() {
        let (_dir, vault, app) = markdown_fixture();
        let task = app.add("Zebra").unwrap();
        app.reconcile(2_000).unwrap();

        let original_path = vault.join("zebra.md");
        let copy_path = vault.join("alpha-copy.md");
        let original_raw = std::fs::read_to_string(&original_path).unwrap();
        std::fs::write(&copy_path, &original_raw).unwrap();
        app.reconcile(3_000).unwrap();

        let (detail, _, detail_path) = app.load_detail_by_uid(&task.uid).unwrap();
        assert_eq!(
            detail_path.as_deref(),
            Some(original_path.to_string_lossy().as_ref())
        );

        let err = app
            .update_with_expected_revision(
                &task.uid,
                &revision(&detail),
                TaskChanges {
                    title: Some("Edited".into()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(matches!(
            err,
            AppError::Backend(BackendError::Malformed { .. })
        ));
        assert_eq!(
            std::fs::read_to_string(&original_path).unwrap(),
            original_raw
        );
        assert_eq!(std::fs::read_to_string(&copy_path).unwrap(), original_raw);
    }
}
