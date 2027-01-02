use crate::git::{GitError, StartedWrite, Undo, WriteActor};
use crate::reconcile::{App, AppError};
use cadet_backend_markdown::{Frontmatter, parse_frontmatter};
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
    pub parent: Option<TaskUid>,
    pub fields: BTreeMap<String, FieldValue>,
    pub body: String,
}

impl TaskDraft {
    pub fn preview(self, cfg: &ProjectConfig, uid: TaskUid, now: jiff::Timestamp) -> Task {
        Task {
            uid,
            key: TaskKey::new(cfg.prefix.clone(), 0),
            title: self.title,
            state: self.state.unwrap_or_else(|| cfg.workflow.initial.clone()),
            created: now,
            updated: now,
            due: self.due,
            priority: self
                .priority
                .unwrap_or_else(|| cfg.priorities.default_priority()),
            tags: self.tags,
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: self.parent,
            fields: cfg.with_field_defaults(self.fields),
            body: self.body,
        }
    }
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
    pub fn validate_fields(&self, cfg: &ProjectConfig) -> Result<(), CoreError> {
        self.fields
            .iter()
            .try_for_each(|(name, value)| validate_field(name, value.as_ref(), cfg))
    }

    pub fn apply_to(self, task: &mut Task) {
        if let Some(title) = self.title {
            task.title = title;
        }
        if let Some(state) = self.state {
            task.state = state;
        }
        if let Some(due) = self.due {
            task.due = due;
        }
        if let Some(priority) = self.priority {
            task.priority = priority;
        }
        if let Some(tags) = self.tags {
            task.tags = tags;
        }
        if let Some(body) = self.body {
            task.body = body;
        }
        for (name, value) in self.fields {
            if let Some(value) = value {
                task.fields.insert(name, value);
            } else {
                task.fields.remove(&name);
            }
        }
    }

    fn named(&self) -> BTreeSet<String> {
        [
            ("title", self.title.is_some()),
            ("state", self.state.is_some()),
            ("due", self.due.is_some()),
            ("priority", self.priority.is_some()),
            ("tags", self.tags.is_some()),
            ("body", self.body.is_some()),
        ]
        .into_iter()
        .filter(|(_, named)| *named)
        .map(|(key, _)| key.to_string())
        .chain(self.fields.keys().cloned())
        .collect()
    }

    // What these changes need beside `ChangeState`: one field alone its own right, a mix `Edit`.
    pub fn edit_capability(&self) -> Option<Capability> {
        let named = self.named();
        edit_capability_for(named.iter().map(String::as_str))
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

    fn has_non_state_edits_ignoring_owner(&self) -> bool {
        self.title.is_some()
            || self.due.is_some()
            || self.priority.is_some()
            || self.tags.is_some()
            || self.body.is_some()
            || self.fields.keys().any(|k| k != "owner")
    }
}

pub fn edit_capability_for<'a>(names: impl IntoIterator<Item = &'a str>) -> Option<Capability> {
    let names: BTreeSet<&str> = names.into_iter().collect();
    let mut names = names.into_iter();
    match (names.next(), names.next()) {
        (None | Some("state"), None) => None,
        (Some("title"), None) => Some(Capability::EditTitle),
        (Some("body"), None) => Some(Capability::EditDescription),
        (Some("priority"), None) => Some(Capability::EditPriority),
        (Some("tags"), None) => Some(Capability::EditTags),
        _ => Some(Capability::Edit),
    }
}

fn changes_are_noop(task: &Task, changes: &TaskChanges) -> bool {
    changes.title.is_none()
        && changes.state.is_none()
        && changes.due.is_none()
        && changes.priority.is_none()
        && changes.tags.is_none()
        && changes.fields.is_empty()
        && changes.body.as_ref().is_none_or(|b| b == &task.body)
}

fn validate_terminal_target(
    cfg: &ProjectConfig,
    project: &str,
    target_state: &str,
) -> Result<(), AppError> {
    if !cfg.workflow.states.iter().any(|s| s == target_state) {
        return Err(CoreError::UnknownState(target_state.to_string()).into());
    }
    if !cfg.workflow.terminal.iter().any(|s| s == target_state) {
        return Err(AppError::Refused(format!(
            "state `{target_state}` is not a terminal state in project `{project}`"
        )));
    }
    Ok(())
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

fn should_change_priority(raw_stored: Option<&str>, from: &Priority, to: &Priority) -> bool {
    let Some(raw) = raw_stored else {
        return false;
    };
    Priorities::eq_name(raw, from.as_str()) && raw != to.as_str()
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

pub(crate) struct OpenWrite<'a> {
    app: &'a App,
    write: Option<StartedWrite>,
    paths_known: bool,
    creates: Option<TaskUid>,
    actor: Option<WriteActor>,
}

impl OpenWrite<'_> {
    /// Commits what was written. The backend write is already durable, and git is a local safety
    /// net on top of it, so a failure here is a warning: an error would make a caller repeat a
    /// change that has happened.
    pub(crate) fn record(
        mut self,
        message: &str,
        paths: Result<Vec<String>, GitError>,
        command: Option<&TaskUid>,
    ) {
        let (Some(git), Some(write)) = (&self.app.git, self.write.take()) else {
            self.app.note_write(LastWrite::NoHistory);
            return;
        };
        match git.finish_with_actor(write, message, paths, command, self.actor.as_ref()) {
            Ok(Some(id)) => self.app.note_write(LastWrite::Recorded(id)),
            Ok(None) => {}
            Err(e) => self.app.warn_unrecorded("change saved", &e.to_string()),
        }
    }

    pub(crate) fn record_transfer(
        mut self,
        message: &str,
        paths: Result<Vec<String>, GitError>,
        command: Option<&TaskUid>,
        transfer_notice: &str,
    ) {
        let (Some(git), Some(write)) = (&self.app.git, self.write.take()) else {
            self.app.note_write(LastWrite::NoHistory);
            return;
        };
        match git.finish_transfer_with_actor(
            write,
            message,
            paths,
            command,
            transfer_notice,
            self.actor.as_ref(),
        ) {
            Ok(Some(id)) => self.app.note_write(LastWrite::Recorded(id)),
            Ok(None) => {}
            Err(e) => self.app.warn_unrecorded("change saved", &e.to_string()),
        }
    }
}

impl Drop for OpenWrite<'_> {
    fn drop(&mut self) {
        let (Some(git), Some(write)) = (&self.app.git, self.write.take()) else {
            return;
        };
        let made_a_file = match &self.creates {
            Some(uid) => !matches!(self.app.backend.location_of(uid.clone()), Ok(None)),
            None => !self.paths_known,
        };
        match git.abandon(write, made_a_file) {
            Ok(false) => {}
            Ok(true) => self
                .app
                .warn_unrecorded("a file may have changed", "the write failed"),
            Err(e) => self
                .app
                .warn_unrecorded("a file may have changed", &e.to_string()),
        }
    }
}

/// What became of the last change an [`App`] made to a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LastWrite {
    /// The id undo knows it by.
    Recorded(String),
    Unrecorded,
    /// The backend has no undo.
    NoHistory,
}

/// What undo does to one task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoneTask {
    pub key: TaskKey,
    pub title: String,
    pub effect: UndoEffect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoEffect {
    /// The change had created the task.
    Removed,
    /// The change had deleted the task.
    Restored,
    /// The values it goes back to, by name. One that it did not have is empty.
    Changed {
        values: Vec<(String, String)>,
        body: bool,
    },
}

/// The change that undo would take back, or has taken back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoneChange {
    pub id: String,
    pub at: jiff::Timestamp,
    /// What was recorded for each write of the change, newest first.
    pub changes: Vec<String>,
    pub keys: Vec<TaskKey>,
    pub tasks: Vec<UndoneTask>,
    /// Files whose newer version is lost with it. Only `force` allows that.
    pub overwrites: Vec<String>,
    /// Stands for the text of those files, to notice another edit within the same process.
    pub newer_version: u64,
}

pub(crate) fn undone_task(
    (next, now): (Option<&[u8]>, Option<&[u8]>),
    waiting: &BTreeMap<TaskUid, TaskKey>,
) -> Option<UndoneTask> {
    let front = |text: Option<&[u8]>| parse_frontmatter(std::str::from_utf8(text?).ok()?);
    let (next, now) = (front(next), front(now));
    let shown = next.as_ref().or(now.as_ref())?;
    let value = |front: &Frontmatter, name: &str| match front.get(name) {
        Some(value) => value.to_owned(),
        None => front.list(name).join(", "),
    };
    let effect = match (&next, &now) {
        (None, _) => UndoEffect::Removed,
        (_, None) => UndoEffect::Restored,
        (Some(next), Some(now)) => {
            let names: BTreeSet<&str> = next.keys().chain(now.keys()).collect();
            let values = names
                .into_iter()
                .filter(|name| *name != "updated" && value(next, name) != value(now, name))
                .map(|name| (name.to_owned(), value(next, name)))
                .collect();
            UndoEffect::Changed {
                values,
                body: next.body != now.body,
            }
        }
    };
    Some(UndoneTask {
        key: key_in(shown, waiting)?,
        title: shown.get("title").unwrap_or_default().to_owned(),
        effect,
    })
}

fn front_value(text: Option<&[u8]>, name: &str) -> Option<String> {
    let front = parse_frontmatter(std::str::from_utf8(text?).ok()?)?;
    front.get(name).map(str::to_owned)
}

pub(crate) fn key_in(front: &Frontmatter, waiting: &BTreeMap<TaskUid, TaskKey>) -> Option<TaskKey> {
    let listed = front.get("uid").and_then(TaskUid::parse);
    let listed = listed.and_then(|uid| waiting.get(&uid).cloned());
    listed.or_else(|| TaskKey::parse(front.get("key")?))
}

fn described(undo: &Undo, waiting: &BTreeMap<TaskUid, TaskKey>) -> UndoneChange {
    let mut keys: Vec<TaskKey> = undo
        .files()
        .flat_map(|(next, now)| [now, next])
        .filter_map(|text| parse_frontmatter(std::str::from_utf8(text?).ok()?))
        .filter_map(|front| key_in(&front, waiting))
        .collect();
    keys.sort();
    keys.dedup();
    UndoneChange {
        id: undo.id.clone(),
        at: undo.at,
        changes: undo.changes.clone(),
        keys,
        tasks: undo
            .files()
            .filter_map(|file| undone_task(file, waiting))
            .collect(),
        overwrites: undo.overwrites.clone(),
        newer_version: undo.newer_version(),
    }
}

pub struct DeletionReport {
    pub keys: Vec<TaskKey>,
    pub error: Option<AppError>,
}

fn joined(keys: &[TaskKey]) -> String {
    let keys: Vec<String> = keys.iter().map(TaskKey::to_string).collect();
    keys.join(", ")
}

fn partial(did: &'static str, keys: &[TaskKey], done: usize, cause: AppError) -> AppError {
    if done == 0 || done == keys.len() {
        return cause;
    }
    AppError::Partial {
        did,
        done: keys[..done].to_vec(),
        left: keys[done..].to_vec(),
        cause: Box::new(cause),
    }
}

pub struct StateChangeReport {
    pub tasks: Vec<Task>,
    pub unblocked: Option<Vec<Task>>,
    pub completed_parents: Vec<crate::CompletedParent>,
    pub error: Option<AppError>,
}

pub enum BodyEdit {
    Replace {
        body: String,
        expected: Option<Revision>,
    },
    Append(String),
}

fn append_description(body: &str, note: &str) -> String {
    let content_end = body.trim_end().len();
    if content_end == 0 {
        return note.to_owned();
    }

    let last_line_tail = body[content_end..].split('\n').next().unwrap_or_default();
    let (last_line_tail, eol) = match last_line_tail.strip_suffix('\r') {
        Some(tail) => (tail, "\r\n"),
        None => (last_line_tail, "\n"),
    };
    let leading_whitespace = &note[..note.len() - note.trim_start().len()];
    let note_start = leading_whitespace
        .rfind('\n')
        .map_or(0, |newline| newline + 1);
    format!(
        "{}{last_line_tail}{eol}{eol}{}",
        &body[..content_end],
        &note[note_start..],
    )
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
            let observed: BTreeSet<&str> = snapshot
                .observed
                .iter()
                .filter_map(|o| o.uid.as_ref().map(TaskUid::as_str))
                .collect();
            let view = self.index.view(&self.project)?;
            let excluded_uids: BTreeSet<TaskUid> = snapshot
                .path_filter
                .as_ref()
                .map(|filter| {
                    view.entries
                        .iter()
                        .filter(|e| !observed.contains(e.uid.as_str()) && !filter.matches(&e.path))
                        .map(|e| e.uid.clone())
                        .collect()
                })
                .unwrap_or_default();
            let shown = self.free_shown_keys(&tasks, &cfg.prefix)?;
            let resolved = self.resolve_duplicates(&mut tasks, &cfg.prefix, &shown)?;
            self.keep_shown_keys(&resolved, &[], snapshot.complete, &excluded_uids)?;
            let previously_cached = self.index.list_cached_entries(&self.project)?;
            let filter_matches = cfg
                .task_path_filter()
                .ok()
                .and_then(|filter| (!filter.is_unfiltered()).then_some(filter))
                == snapshot.path_filter;
            let persisted_hw = self.backend.persisted_high_water()?;
            let live_max = self
                .max_snapshot_key_number(&cfg, &snapshot, &tasks)?
                .unwrap_or(0);
            let index_hw = self.index.high_water(&self.project)?;
            let effective_hw = index_hw.max(live_max).max(persisted_hw.unwrap_or(0));
            let durable_hw_current =
                effective_hw == 0 || persisted_hw.is_some_and(|p| p >= effective_hw);
            let clean_entries = if snapshot.complete
                && snapshot.unreadable.is_empty()
                && snapshot.unmaterialised.is_empty()
                && filter_matches
                && durable_hw_current
                && excluded_uids.is_empty()
                && shown.is_empty()
                && resolved.is_clean()
                && view.pending.is_empty()
                && view.pending_deletions.is_empty()
                && self.index.pending_renumbers(&self.project)?.is_empty()
                && view
                    .entries
                    .iter()
                    .all(|e| observed.contains(e.uid.as_str()))
            {
                let now_ms = Self::now().as_millisecond();
                let first_seen: BTreeMap<&str, i64> = view
                    .entries
                    .iter()
                    .map(|e| (e.uid.as_str(), e.first_seen_ms))
                    .collect();
                let mut seen_uids = BTreeSet::new();
                let mut entries = Vec::with_capacity(snapshot.observed.len());
                let mut all_unique = true;
                for o in &snapshot.observed {
                    let Some(uid) = o.uid.as_ref() else {
                        all_unique = false;
                        break;
                    };
                    if !seen_uids.insert(uid.as_str()) {
                        all_unique = false;
                        break;
                    }
                    entries.push(IndexEntry {
                        uid: uid.clone(),
                        path: o.path.clone(),
                        revision: o.revision.clone(),
                        first_seen_ms: first_seen.get(uid.as_str()).copied().unwrap_or(now_ms),
                    });
                }
                all_unique.then_some(entries)
            } else {
                None
            };
            let high_water = (effective_hw > index_hw).then_some(effective_hw);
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
                &excluded_uids,
                previously_cached.iter().map(|entry| &entry.task),
            )?;
            let has_hidden = !hidden.is_empty();
            let clean_entries =
                clean_entries.filter(|e| hidden.is_empty() && e.len() == cached.len());
            let hierarchy = if clean_entries.is_some() {
                self.hierarchy_for_cache(snapshot.complete)?
            } else {
                None
            };
            for notice in hidden {
                self.warn(notice);
            }
            self.index.commit_snapshot(
                &self.project,
                SnapshotCommit {
                    clear_pending: false,
                    high_water: clean_entries.as_ref().and(high_water),
                    entries: clean_entries.as_deref(),
                    tasks: Some(&cached),
                    observed_tasks: Some(&observed_tasks),
                    reap_live_paths: None,
                    config_toml: &cfg.render_toml(),
                    cursor: None,
                    hierarchy,
                },
            )?;
            self.cache_complete.store(
                snapshot.complete && !resolved.refused() && !has_hidden,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        Ok(())
    }

    pub fn cache_refreshed(&self) -> bool {
        self.cache_complete
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn authoritative_written_task(&self, fallback: Task) -> Task {
        if self.backend.has_authoritative_snapshots()
            && self.cache_refreshed()
            && let Ok(Some(authoritative)) =
                self.index.get_cached_task(&self.project, &fallback.uid)
        {
            return authoritative;
        }
        fallback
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

    // Marks a change to task files before the first of them changes. Dropping what this returns
    // without `record` means the write failed.
    pub(crate) fn begin_write(
        &self,
        what: &str,
        paths: Result<Vec<String>, GitError>,
    ) -> OpenWrite<'_> {
        self.begin_write_with_origin(what, paths, None, None)
    }

    pub(crate) fn begin_write_with_origin(
        &self,
        what: &str,
        paths: Result<Vec<String>, GitError>,
        actor: Option<WriteActor>,
        command: Option<&TaskUid>,
    ) -> OpenWrite<'_> {
        let git = self.git.as_ref();
        OpenWrite {
            app: self,
            paths_known: paths.is_ok(),
            write: git.map(|git| {
                git.begin_with_origin(
                    what,
                    paths,
                    false,
                    actor.as_ref().map(WriteActor::id),
                    command,
                )
            }),
            creates: None,
            actor,
        }
    }

    pub(crate) fn begin_create(&self, what: &str, uid: &TaskUid) -> OpenWrite<'_> {
        self.begin_create_with_origin(what, uid, None, None)
    }

    pub(crate) fn begin_create_with_origin(
        &self,
        what: &str,
        uid: &TaskUid,
        actor: Option<WriteActor>,
        command: Option<&TaskUid>,
    ) -> OpenWrite<'_> {
        let git = self.git.as_ref();
        OpenWrite {
            app: self,
            paths_known: true,
            write: git.map(|git| {
                git.begin_with_origin(
                    what,
                    Ok(vec![]),
                    true,
                    actor.as_ref().map(WriteActor::id),
                    command,
                )
            }),
            creates: Some(uid.clone()),
            actor,
        }
    }

    pub(crate) fn begin_transfer_write(
        &self,
        what: &str,
        snapshot_paths: Result<Vec<String>, GitError>,
    ) -> OpenWrite<'_> {
        let git = self.git.as_ref();
        OpenWrite {
            app: self,
            paths_known: false,
            write: git.map(|git| git.begin(what, snapshot_paths, true)),
            creates: None,
            actor: None,
        }
    }

    // Adoptions and renumberings follow from what is in the folder and may come from any command,
    // `ls` included, so undo steps over them. If this fails, the next change to such a file
    // records it first.
    pub(crate) fn record_before_reconcile(&self, names: &[String]) {
        if let Some(git) = &self.git
            && !names.is_empty()
        {
            self.warn_reconcile_snapshots(
                "the text before rewriting",
                "the text before rewriting ",
                git.record_before_reconcile(names),
            );
        }
    }

    pub(crate) fn record_rewritten(&self, names: &[String]) {
        if let Some(git) = &self.git
            && !names.is_empty()
        {
            self.warn_reconcile_snapshots(
                "what was written",
                "what was written to ",
                git.record_rewritten(names),
            );
        }
    }

    fn warn_reconcile_snapshots(
        &self,
        what: &str,
        what_named: &str,
        errors: Vec<(Vec<String>, GitError)>,
    ) {
        for (names, err) in errors {
            if names.is_empty() {
                self.warn(format!("the safety net could not record {what}: {err}"));
            } else {
                self.warn(format!(
                    "the safety net could not record {what_named}{}: {err}",
                    names.join(", ")
                ));
            }
        }
    }

    pub(crate) fn warn_unrecorded(&self, done: &str, reason: &str) {
        self.unrecorded
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.note_write(LastWrite::Unrecorded);
        self.warn(format!(
            "{done}, but the safety net could not record it: {reason} — `undo` cannot take this \
             change back"
        ));
    }

    /// Whether something this `App` wrote is missing from the undo history. Always false for a
    /// backend that has none.
    pub fn left_unrecorded(&self) -> bool {
        self.unrecorded.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn note_write(&self, write: LastWrite) {
        *self.last_write.lock().unwrap_or_else(|e| e.into_inner()) = Some(write);
    }

    /// `None` as long as this `App` has changed no task.
    pub fn last_write(&self) -> Option<LastWrite> {
        let last = self.last_write.lock().unwrap_or_else(|e| e.into_inner());
        last.clone()
    }

    pub(crate) fn locations(&self, tasks: &[Task]) -> Result<Vec<String>, GitError> {
        let paths: Result<Vec<_>, _> = tasks.iter().map(|t| self.location(&t.uid)).collect();
        Ok(paths?.concat())
    }

    /// The file the backend stores this task in, for the safety net. Empty without one.
    pub(crate) fn location(&self, uid: &TaskUid) -> Result<Vec<String>, GitError> {
        if self.git.is_none() {
            return Ok(vec![]);
        }
        match self.backend.location_of(uid.clone()) {
            Ok(Some(path)) => Ok(vec![path]),
            Ok(None) => Err(GitError::NoFile(format!(
                "no file has the uid {}",
                uid.as_str()
            ))),
            Err(e) => Err(GitError::NoFile(e.to_string())),
        }
    }

    pub fn add(&self, title: &str) -> Result<Task, AppError> {
        self.add_with(TaskDraft {
            title: title.to_string(),
            ..Default::default()
        })
    }

    pub fn add_with(&self, draft: TaskDraft) -> Result<Task, AppError> {
        self.add_with_outcome(draft).map(|o| o.task)
    }

    pub fn add_with_outcome(
        &self,
        draft: TaskDraft,
    ) -> Result<crate::ParentChangeOutcome, AppError> {
        self.add_with_uid(draft, TaskUid::generate())
    }

    pub fn add_with_uid(
        &self,
        draft: TaskDraft,
        uid: TaskUid,
    ) -> Result<crate::ParentChangeOutcome, AppError> {
        self.require_capability(Capability::Create)?;
        if draft.parent.is_some() {
            self.require_capability(Capability::ChangeParent)?;
        }
        self.check_no_open_prefix_migration()?;
        let cfg = self.backend.load_project()?;
        let preview = draft.preview(&cfg, uid.clone(), Self::now());
        if !preview.priority.is_legacy() && !self.backend.supports_custom_priorities()? {
            return Err(BackendError::Refused(UNSUPPORTED_CUSTOM_PRIORITIES_MESSAGE.into()).into());
        }
        if preview.parent.is_some() && !self.backend.supports_parent()? {
            return Err(BackendError::Refused(UNSUPPORTED_PARENT_MESSAGE.into()).into());
        }
        validate_due(&preview.due)?;
        validate_task(&preview, &cfg)?;
        validate_blocked_entry(&cfg, None, &preview.state, &preview.fields)?;
        let _parent_lock = if preview.parent.is_some() {
            self.acquire_parent_links_lock()?
        } else {
            None
        };
        let parent_terminal = match &preview.parent {
            Some(parent_uid) => {
                self.validate_parent_assignment(&uid, &preview.key, parent_uid, &cfg, false)?
            }
            None => None,
        };
        let next = self.reserve_next_key(&cfg.prefix, self.last_key_number_with_cfg(&cfg)?)?;
        let task = Task {
            key: TaskKey::new(cfg.prefix.clone(), next),
            ..preview
        };
        let message = format!("add {}: {}", task.key, task.title);
        let write = self.begin_create(&message, &task.uid);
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
        write.record(&message, self.location(&task.uid), None);
        self.refresh_cache_or_warn();
        let task = self.authoritative_written_task(task);
        Ok(crate::ParentChangeOutcome {
            task,
            parent_terminal,
        })
    }

    /// Resolves a key via the index (one query), then reads the full task from
    /// the backend — the body and custom fields are not cached.
    pub fn get_by_key(&self, key: &TaskKey) -> Result<Task, AppError> {
        self.read_listed(&self.uid_of(key)?)?
            .ok_or_else(|| AppError::NoSuchKey(key.to_string()))
    }

    pub(crate) fn get_to_change(&self, key: &TaskKey) -> Result<Task, AppError> {
        self.read_to_change(&self.uid_of(key)?)?
            .ok_or_else(|| AppError::NoSuchKey(key.to_string()))
    }

    fn uid_of(&self, key: &TaskKey) -> Result<TaskUid, AppError> {
        if let Some(uid) = self
            .index
            .find_by_key(&self.project, key)?
            .and_then(|summary| TaskUid::parse(&summary.uid))
        {
            return Ok(uid);
        }
        if let Some(canonical) = self.resolve_key_alias(key)?
            && let Some(uid) = self
                .index
                .find_by_key(&self.project, &canonical)?
                .and_then(|summary| TaskUid::parse(&summary.uid))
        {
            return Ok(uid);
        }
        Err(AppError::NoSuchKey(key.to_string()))
    }

    pub fn has_key(&self, key: &TaskKey) -> Result<bool, AppError> {
        Ok(self.index.find_by_key(&self.project, key)?.is_some())
    }

    pub fn can_undo(&self) -> bool {
        if self.check_no_open_prefix_migration().is_err()
            || self.check_no_open_transfer_for_project().is_err()
        {
            return false;
        }
        self.git.as_ref().is_some_and(crate::GitNet::can_undo)
    }

    pub fn get_cached_by_key(&self, key: &TaskKey) -> Result<Task, AppError> {
        let uid = match self
            .index
            .find_by_key(&self.project, key)?
            .and_then(|summary| TaskUid::parse(&summary.uid))
        {
            Some(uid) => uid,
            None => match self.resolve_cached_key_alias(key)? {
                Some(canonical) => self
                    .index
                    .find_by_key(&self.project, &canonical)?
                    .and_then(|summary| TaskUid::parse(&summary.uid))
                    .ok_or_else(|| AppError::NoSuchKey(key.to_string()))?,
                None => return Err(AppError::NoSuchKey(key.to_string())),
            },
        };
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
        self.change_dependency_inner(key, target, add, false)
    }

    pub fn remove_dependency_by_uid(&self, key: &TaskKey, raw: &str) -> Result<Task, AppError> {
        self.change_dependency_inner(key, raw, false, true)
    }

    fn change_dependency_inner(
        &self,
        key: &TaskKey,
        target: &str,
        add: bool,
        match_bare_uid: bool,
    ) -> Result<Task, AppError> {
        self.require_capability(Capability::ChangeDependencies)?;
        let canonical = self.canonicalize_key(key)?;
        let mut task = self.get_to_change(&canonical)?;
        if task.key != canonical {
            return Err(AppError::Dependency(format!(
                "{} is being renumbered; retry after reconciliation",
                self.display_key(&canonical)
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
                self.display_key(&task.key)
            )));
        }
        let cfg = self.backend.load_project()?;
        let mut snapshot = self.dependency_snapshot()?;
        if !snapshot.complete {
            return Err(AppError::Dependency(format!(
                "cannot change prerequisites from an incomplete project snapshot{}",
                snapshot.incomplete_suffix()
            )));
        }
        if add {
            let mut needed = task.depends_on.clone();
            needed.push(target.to_string());
            self.populate_foreign(&mut snapshot, &needed);
        }
        let terminal = &cfg.workflow.terminal;
        if !snapshot.graph(terminal).contains(task.uid.as_str()) {
            return Err(AppError::Dependency(format!(
                "{} has an ambiguous or missing UID",
                self.display_key(&task.key)
            )));
        }
        if add {
            let link = snapshot.resolve_prerequisite(&task, target, terminal)?;
            let canonical = link.canonical();
            if task
                .depends_on
                .iter()
                .any(|existing| DependencyLink::matches_stored(existing, &canonical))
            {
                return Ok(task);
            }
            snapshot.link_prerequisite(&mut task, &link, terminal)?;
        } else {
            let previous = task.depends_on.len();
            if match_bare_uid && let Some(uid) = TaskUid::parse(target) {
                let matching: Vec<String> = task
                    .depends_on
                    .iter()
                    .filter(|existing| {
                        existing.as_str() == target
                            || DependencyLink::parse(existing)
                                .is_some_and(|parsed| parsed.uid == uid)
                    })
                    .cloned()
                    .collect();
                if matching.len() > 1 {
                    return Err(AppError::Dependency(format!(
                        "{target} matches multiple prerequisites ({}) — pass the full reference to remove one",
                        matching.join(", ")
                    )));
                }
                task.depends_on.retain(|existing| {
                    !(existing.as_str() == target
                        || DependencyLink::parse(existing).is_some_and(|parsed| parsed.uid == uid))
                });
            } else {
                task.depends_on
                    .retain(|existing| !DependencyLink::matches_stored(existing, target));
            }
            if task.depends_on.len() == previous {
                return Ok(task);
            }
        }
        task.updated = Self::now();
        let message = format!("update {} prerequisites", task.key);
        let write = self.begin_write(&message, self.location(&task.uid));
        self.backend
            .put(task.clone(), Some(expected), PutOptions::default())?;
        write.record(&message, self.location(&task.uid), None);
        self.refresh_cache_or_warn();
        Ok(self.authoritative_written_task(task))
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

    pub fn update_checking_noop(
        &self,
        key: &TaskKey,
        changes: TaskChanges,
    ) -> Result<(Task, bool), AppError> {
        self.update_checked_reporting(key, changes, None)
    }

    pub fn exact_body(&self) -> bool {
        self.backend.exact_body()
    }

    pub fn exact_tags(&self) -> bool {
        self.backend.exact_tags()
    }

    pub fn edit_body(&self, key: &TaskKey, edit: BodyEdit) -> Result<bool, AppError> {
        let required = match edit {
            BodyEdit::Replace { .. } => Capability::EditDescription,
            BodyEdit::Append(_) => Capability::Edit,
        };
        self.require_capability(required)?;
        if let BodyEdit::Replace {
            body,
            expected: None,
        } = edit
        {
            return self
                .update_checking_noop(
                    key,
                    TaskChanges {
                        body: Some(body),
                        ..Default::default()
                    },
                )
                .map(|(_, changed)| changed);
        }

        let cfg = self.backend.load_project()?;
        let mut retries = if self.backend.is_remote() && matches!(edit, BodyEdit::Append(_)) {
            7
        } else {
            0
        };
        loop {
            let task = self.get_to_change(key)?;
            let current = revision(&task);
            let body = match &edit {
                BodyEdit::Replace { body, expected } => {
                    if expected.as_ref() != Some(&current) {
                        return Err(BackendError::RevisionMismatch.into());
                    }
                    body.clone()
                }
                BodyEdit::Append(note) => append_description(&task.body, note),
            };
            let changes = TaskChanges {
                body: Some(body),
                ..Default::default()
            };
            if changes_are_noop(&task, &changes)
                && !self.backend.has_pending_write(task.uid.clone())?
            {
                return Ok(false);
            }
            match self.apply_changes_to_task(&cfg, task, current, WriteOperation::Edit, changes) {
                Err(AppError::Backend(BackendError::RevisionMismatch)) if retries > 0 => {
                    retries -= 1
                }
                result => return result.map(|_| true),
            }
        }
    }

    pub fn update_with_expected_revision(
        &self,
        uid: &TaskUid,
        expected_revision: &Revision,
        changes: TaskChanges,
    ) -> Result<Task, AppError> {
        self.update_with_expected_revision_and_values(
            uid,
            expected_revision,
            None,
            None,
            None,
            changes,
        )
    }

    pub fn update_with_expected_revision_and_values(
        &self,
        uid: &TaskUid,
        expected_revision: &Revision,
        expected_title: Option<&str>,
        expected_body: Option<&str>,
        expected_tags: Option<&[String]>,
        changes: TaskChanges,
    ) -> Result<Task, AppError> {
        if changes.state.is_some() {
            self.require_capability(Capability::ChangeState)?;
        }
        if let Some(needed) = changes.edit_capability() {
            self.require_capability(needed)?;
        }
        let task = self.read_to_change(uid)?.ok_or(BackendError::NotFound)?;
        if &revision(&task) != expected_revision {
            return Err(BackendError::RevisionMismatch.into());
        }
        if self.backend.exact_body()
            && (expected_title.is_some_and(|expected| task.title != expected)
                || expected_body.is_some_and(|expected| task.body != expected))
        {
            return Err(BackendError::RevisionMismatch.into());
        }
        if self.backend.exact_tags() && expected_tags.is_some_and(|expected| task.tags != expected)
        {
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
        self.update_checked_reporting(key, changes, expected)
            .map(|(task, _)| task)
    }

    fn update_checked_reporting(
        &self,
        key: &TaskKey,
        changes: TaskChanges,
        expected: Option<(&TaskUid, &str, Option<&str>)>,
    ) -> Result<(Task, bool), AppError> {
        // A change set carrying nothing is a caller no-op, not a write: it
        // must not rewrite the file, bump `updated`, or leave a git commit
        // behind. `TaskChanges::default()` (e.g. before any field is set by
        // a CLI flag) is exactly this case.
        if expected.is_none() && changes.is_empty() {
            return self.get_by_key(key).map(|task| (task, false));
        }
        let ownership = expected.is_some();
        let ownership_with_state = expected.is_some_and(|(_, from_state, _)| {
            changes
                .state
                .as_deref()
                .is_some_and(|next| next != from_state)
        });
        if ownership {
            self.require_capability(Capability::Claim)?;
            self.require_capability(Capability::ChangeState)?;
        } else if changes.state.is_some() {
            self.require_capability(Capability::ChangeState)?;
        }
        let needed = if ownership_with_state {
            changes
                .has_non_state_edits_ignoring_owner()
                .then_some(Capability::Edit)
        } else if ownership {
            changes.edit_capability().map(|_| Capability::Edit)
        } else {
            changes.edit_capability()
        };
        if let Some(needed) = needed {
            self.require_capability(needed)?;
        }

        let cfg = self.backend.load_project()?;
        let canonical = self.canonicalize_key(key)?;
        let task = self.get_to_change(&canonical)?;
        if expected.is_none()
            && changes_are_noop(&task, &changes)
            && !self.backend.has_pending_write(task.uid.clone())?
        {
            return Ok((task, false));
        }
        if let Some((uid, _, _)) = expected {
            self.backend.check_ownership(uid.clone())?;
        }
        let operation = match expected {
            None => WriteOperation::Edit,
            Some((_, _, None)) => WriteOperation::Claim,
            Some((_, _, Some(_))) => WriteOperation::Release,
        };
        if let Some((uid, state, owner)) = expected {
            let actual_owner = task.fields.get("owner");
            let matches_owner = match owner {
                None => actual_owner.is_none(),
                Some(owner) => actual_owner == Some(&FieldValue::Str(owner.to_string())),
            };
            if &task.uid != uid || task.key != canonical || task.state != state || !matches_owner {
                return Err(AppError::ClaimConflict);
            }
            let mut next = task.clone();
            changes.clone().apply_to(&mut next);
            crate::serve::check_owner_change(&cfg, &task, &next, operation)?;
            if owner.is_none() {
                self.check_prerequisites(&task)?;
            }
        }
        let expected_rev = revision(&task);
        self.apply_changes_to_task(&cfg, task, expected_rev, operation, changes)
            .map(|updated| (updated, true))
    }

    fn apply_changes_to_task(
        &self,
        cfg: &ProjectConfig,
        task: Task,
        expected: Revision,
        operation: WriteOperation,
        changes: TaskChanges,
    ) -> Result<Task, AppError> {
        self.apply_changes_to_task_with_force(cfg, task, expected, operation, changes, false)
    }

    fn apply_changes_to_task_with_force(
        &self,
        cfg: &ProjectConfig,
        mut task: Task,
        expected: Revision,
        operation: WriteOperation,
        changes: TaskChanges,
        allow_open_sub_tasks: bool,
    ) -> Result<Task, AppError> {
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
        changes.validate_fields(cfg)?;
        if let Some(priority) = &changes.priority
            && !priority.is_legacy()
            && !self.backend.supports_custom_priorities()?
        {
            return Err(BackendError::Refused(UNSUPPORTED_CUSTOM_PRIORITIES_MESSAGE.into()).into());
        }
        let previous = task.clone();
        let state_changed = changes.state.is_some();
        let closing = changes.state.as_deref().is_some_and(|state| {
            !allow_open_sub_tasks
                && state != previous.state
                && !cfg.workflow.terminal.contains(&previous.state)
                && cfg.workflow.terminal.iter().any(|s| s == state)
        });
        let normalize_due_spelling = changes.due.is_some();
        let set = changes.named();
        let expected_title = changes.title.is_some().then(|| previous.title.clone());
        let expected_body = changes.body.is_some().then(|| previous.body.clone());
        let expected_priority = changes
            .priority
            .is_some()
            .then(|| previous.priority.clone());
        let expected_tags = changes.tags.is_some().then(|| previous.tags.clone());

        changes.apply_to(&mut task);
        task.updated = Self::now();

        validate_task_edit(&previous, &task, cfg)?;
        validate_blocked_entry(cfg, Some(&previous.state), &task.state, &task.fields)?;
        let _parent_lock = if closing {
            self.acquire_parent_links_lock()?
        } else {
            None
        };
        if closing {
            self.check_close_sub_tasks(
                std::slice::from_ref(&previous),
                &task.state,
                allow_open_sub_tasks,
                cfg,
                false,
            )?;
        }
        let key = self.listed_key(&task)?;
        let message = if state_changed {
            format!("{key} -> {}", task.state)
        } else {
            format!("update {key}")
        };
        let write = self.begin_write(&message, self.location(&task.uid));
        self.backend.put(
            task.clone(),
            Some(expected),
            PutOptions {
                normalize_due_spelling,
                set,
                expected_title,
                expected_body,
                expected_priority,
                expected_tags,
                operation,
                allow_open_sub_tasks,
                ..Default::default()
            },
        )?;
        drop(_parent_lock);
        if operation == WriteOperation::Claim
            && !task.depends_on.is_empty()
            && !self.backend.rechecks_claims()
        {
            self.warn(format!(
                "this server does not recheck prerequisites when it applies a claim — {} was \
                 checked against the last scan only",
                self.display_key(&task.key)
            ));
        }
        write.record(&message, self.location(&task.uid), None);
        self.refresh_cache_or_warn();
        Ok(self.authoritative_written_task(task))
    }

    pub fn check_can_move(&self, keys: &[TaskKey], to_state: &str) -> Result<(), AppError> {
        let cfg = self.backend.load_project()?;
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
        self.require_capability(Capability::ChangeState)?;
        let cfg = self.backend.load_project()?;
        if !cfg.workflow.states.iter().any(|s| s == to_state) {
            return Err(CoreError::UnknownState(to_state.to_string()).into());
        }
        let tasks = self.resolve_batch(keys)?;
        for task in &tasks {
            validate_blocked_entry(&cfg, Some(&task.state), to_state, &task.fields)?;
        }
        let tasks: Vec<Task> = tasks.into_iter().filter(|t| t.state != to_state).collect();
        let keys = self.listed_keys(&tasks)?;
        let what = format!("move {} -> {to_state}", joined(&keys));
        let write = self.begin_write(&what, self.locations(&tasks));
        let now = Self::now();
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
                allow_open_sub_tasks: true,
                ..Default::default()
            };
            if let Err(e) = self.backend.put(next, Some(revision(task)), options) {
                error = Some(partial("moved", &keys, moved, e.into()));
                break;
            }
            moved += 1;
        }
        if moved > 0 {
            let message = format!("move {moved} task(s) -> {to_state}");
            write.record(&message, self.locations(&tasks[..moved]), None);
            self.refresh_cache_or_warn();
        }
        match error {
            Some(error) => Err(error),
            None => Ok(moved),
        }
    }

    pub fn task_holds_raw_priority(
        &self,
        uid: &TaskUid,
        priority: &Priority,
    ) -> Result<bool, AppError> {
        let Some(raw) = self.backend.raw_priority(uid.clone())? else {
            return Ok(false);
        };
        Ok(raw.is_some_and(|stored| Priorities::eq_name(&stored, priority.as_str())))
    }

    pub fn change_priorities(
        &self,
        keys: &[TaskKey],
        from: &Priority,
        to: &Priority,
    ) -> Result<usize, AppError> {
        self.require_capability(Capability::Edit)?;
        let cfg = self.backend.load_project()?;
        if !cfg.priorities.contains(to) {
            return Err(CoreError::UnknownPriority {
                value: to.as_str().to_string(),
                declared: cfg.priorities.values.clone(),
            }
            .into());
        }
        if !to.is_legacy() && !self.backend.supports_custom_priorities()? {
            return Err(BackendError::Refused(UNSUPPORTED_CUSTOM_PRIORITIES_MESSAGE.into()).into());
        }
        let resolved = self.resolve_batch(keys)?;
        let mut tasks = Vec::new();
        for task in resolved {
            let raw = self.backend.raw_priority(task.uid.clone())?;
            if raw.is_some_and(|stored| should_change_priority(stored.as_deref(), from, to)) {
                tasks.push(task);
            }
        }
        if tasks.is_empty() {
            return Ok(0);
        }
        let keys = self.listed_keys(&tasks)?;
        let what = format!("set priority {} -> {to}", joined(&keys));
        let write = self.begin_write(&what, self.locations(&tasks));
        let now = Self::now();
        let mut updated = 0;
        let mut error = None;
        for task in &tasks {
            let next = Task {
                priority: to.clone(),
                updated: now,
                ..task.clone()
            };
            let options = PutOptions {
                set: ["priority".to_string()].into(),
                ..Default::default()
            };
            if let Err(e) = self.backend.put(next, Some(revision(task)), options) {
                error = Some(partial("updated", &keys, updated, e.into()));
                break;
            }
            updated += 1;
        }
        if updated > 0 {
            let message = format!("set priority {updated} task(s) -> {to}");
            write.record(&message, self.locations(&tasks[..updated]), None);
            self.refresh_cache_or_warn();
        }
        match error {
            Some(error) => Err(error),
            None => Ok(updated),
        }
    }

    fn key_reassigned_error(&self, key: &TaskKey) -> AppError {
        let shown = self.display_key(key);
        AppError::Refused(format!(
            "{shown} changed or was reassigned while waiting for confirmation; nothing was changed — review the task list and retry"
        ))
    }

    pub fn resolve_task_uids(&self, keys: &[TaskKey]) -> Result<Vec<(TaskKey, TaskUid)>, AppError> {
        self.check_no_open_prefix_migration()?;
        let mut uids: Vec<(TaskKey, TaskUid)> = Vec::new();
        for key in keys {
            let canonical = self.canonicalize_key(key)?;
            let uid = self.uid_of(&canonical)?;
            self.check_no_open_transfer(&uid)?;
            if uids.iter().all(|(_, known)| *known != uid) {
                if let Some(err) = self.unreadable_task_error(&uid)? {
                    return Err(err);
                }
                uids.push((canonical, uid));
            }
        }
        Ok(uids)
    }

    /// Resolves every key before any of them is written, so a typo in the
    /// last key of a batch does not leave the first three already applied.
    /// Deduplicates by uid: naming one task twice must not write it twice.
    fn resolve_batch(&self, keys: &[TaskKey]) -> Result<Vec<Task>, AppError> {
        let uids = self.resolve_task_uids(keys)?;
        let mut stored = self.stored(uids.iter().map(|(_, uid)| uid.clone()).collect())?;
        let tasks = uids.into_iter().map(|(key, uid)| {
            let files = stored.remove(&uid);
            self.only_file(files.ok_or_else(|| AppError::NoSuchKey(key.to_string()))?)
        });
        tasks.collect()
    }

    fn resolve_expected_batch(
        &self,
        expected: &[(TaskKey, TaskUid)],
    ) -> Result<Vec<Task>, AppError> {
        self.check_no_open_prefix_migration()?;
        let mut checked: Vec<(TaskKey, TaskKey, TaskUid)> = Vec::with_capacity(expected.len());
        for (key, expected_uid) in expected {
            let canonical = self.canonicalize_key(key)?;
            let current_uid = self
                .index
                .find_by_key(&self.project, &canonical)?
                .and_then(|summary| TaskUid::parse(&summary.uid));
            if current_uid.as_ref() != Some(expected_uid) {
                return Err(self.key_reassigned_error(key));
            }
            self.check_no_open_transfer(expected_uid)?;
            if checked.iter().all(|(_, _, known)| known != expected_uid) {
                if let Some(err) = self.unreadable_task_error(expected_uid)? {
                    return Err(err);
                }
                checked.push((key.clone(), canonical, expected_uid.clone()));
            }
        }
        let mut stored = self.stored(checked.iter().map(|(_, _, uid)| uid.clone()).collect())?;
        let mut resolved = Vec::with_capacity(checked.len());
        for (key, canonical, expected_uid) in checked {
            let Some(files) = stored.remove(&expected_uid) else {
                return Err(self.key_reassigned_error(&key));
            };
            let task = self.only_file(files)?;
            if task.uid != expected_uid || self.listed_key(&task)? != canonical {
                return Err(self.key_reassigned_error(&key));
            }
            resolved.push(task);
        }
        Ok(resolved)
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
        self.complete_tasks_with_force(keys, reconciled, false)
    }

    pub fn complete_tasks_with_force(
        &self,
        keys: &[TaskKey],
        reconciled: bool,
        force: bool,
    ) -> Result<StateChangeReport, AppError> {
        self.require_capability(Capability::ChangeState)?;
        let cfg = self.backend.load_project()?;
        let tasks = self.order_tasks_children_before_parents(self.resolve_batch(keys)?);
        let target_state = match crate::resolve_completion_target(&cfg) {
            crate::CompletionTarget::Resolved(state) => state.to_string(),
            crate::CompletionTarget::NoneConfigured => {
                return Err(AppError::NoTerminalState {
                    project: self.project.clone(),
                });
            }
            crate::CompletionTarget::Choose(states) => {
                return Err(AppError::MultipleTerminalStates {
                    project: self.project.clone(),
                    states: states.into_iter().map(str::to_string).collect(),
                });
            }
        };
        self.complete_tasks_in_config(&cfg, tasks, &target_state, reconciled, force)
    }

    pub fn complete_tasks_to_expected_with_force(
        &self,
        expected: &[(TaskKey, TaskUid)],
        target_state: &str,
        reconciled: bool,
        force: bool,
    ) -> Result<StateChangeReport, AppError> {
        self.require_capability(Capability::ChangeState)?;
        let cfg = self.backend.load_project()?;
        validate_terminal_target(&cfg, &self.project, target_state)?;
        let tasks =
            self.order_tasks_children_before_parents(self.resolve_expected_batch(expected)?);
        self.complete_tasks_in_config(&cfg, tasks, target_state, reconciled, force)
    }

    fn complete_tasks_in_config(
        &self,
        cfg: &ProjectConfig,
        tasks: Vec<Task>,
        target_state: &str,
        reconciled: bool,
        force: bool,
    ) -> Result<StateChangeReport, AppError> {
        let keys = self.listed_keys(&tasks)?;
        for task in &tasks {
            check_transition(&cfg.workflow, &task.state, target_state)?;
            validate_blocked_entry(cfg, Some(&task.state), target_state, &task.fields)?;
        }
        let closing_any = !force
            && tasks
                .iter()
                .any(|t| t.state != target_state && !cfg.workflow.terminal.contains(&t.state));
        let _parent_lock = if closing_any {
            self.acquire_parent_links_lock()?
        } else {
            None
        };
        if closing_any {
            self.check_close_sub_tasks(&tasks, target_state, force, cfg, false)?;
        }
        let before = self.completion_snapshot(reconciled);
        let what = format!("{} -> {target_state}", joined(&keys));
        let write = self.begin_write(&what, self.locations(&tasks));
        let now = Self::now();
        let mut completed = Vec::new();
        let mut was_open_uids = BTreeSet::new();
        let mut error = None;
        for task in &tasks {
            let was_open = !cfg.workflow.terminal.contains(&task.state);
            let next = Task {
                state: target_state.to_string(),
                updated: now,
                ..task.clone()
            };
            let written = self.backend.put(
                next.clone(),
                Some(revision(task)),
                PutOptions {
                    allow_open_sub_tasks: force,
                    ..Default::default()
                },
            );
            if let Err(failure) = written {
                if completed.is_empty() {
                    return Err(failure.into());
                }
                error = Some(partial("done", &keys, completed.len(), failure.into()));
                break;
            }
            if was_open {
                was_open_uids.insert(next.uid.clone());
            }
            completed.push(next);
        }
        drop(_parent_lock);
        let message = match &keys[..completed.len()] {
            [] => None,
            [one] => Some(format!("{one} -> {target_state}")),
            many if target_state == "done" => Some(format!("done {} task(s)", many.len())),
            many => Some(format!("complete {} task(s) -> {target_state}", many.len())),
        };
        if let Some(message) = message {
            write.record(&message, self.locations(&completed), None);
            self.refresh_cache_or_warn();
        }
        let completed: Vec<Task> = completed
            .into_iter()
            .map(|task| self.authoritative_written_task(task))
            .collect();
        let closed: Vec<Task> = completed
            .iter()
            .filter(|task| cfg.workflow.terminal.contains(&task.state))
            .cloned()
            .collect();
        let newly_closed: Vec<Task> = closed
            .iter()
            .filter(|task| was_open_uids.contains(&task.uid))
            .cloned()
            .collect();
        let unblocked = self.newly_unblocked(before, &closed, &cfg.workflow.terminal);
        let completed_parents = self.completed_parents_after_close(&newly_closed, cfg);
        let completed = completed.into_iter().zip(keys);
        Ok(StateChangeReport {
            tasks: completed.map(|(task, key)| Task { key, ..task }).collect(),
            unblocked,
            completed_parents,
            error,
        })
    }

    pub fn move_task(
        &self,
        key: &TaskKey,
        state: &str,
        reconciled: bool,
    ) -> Result<StateChangeReport, AppError> {
        self.move_task_with_force(key, state, reconciled, false)
    }

    pub fn move_task_with_force(
        &self,
        key: &TaskKey,
        state: &str,
        reconciled: bool,
        force: bool,
    ) -> Result<StateChangeReport, AppError> {
        self.move_task_inner(key, state, reconciled, force, false)
    }

    pub fn complete_task_to_with_force(
        &self,
        key: &TaskKey,
        state: &str,
        reconciled: bool,
        force: bool,
    ) -> Result<StateChangeReport, AppError> {
        self.move_task_inner(key, state, reconciled, force, true)
    }

    fn move_task_inner(
        &self,
        key: &TaskKey,
        state: &str,
        reconciled: bool,
        force: bool,
        require_terminal: bool,
    ) -> Result<StateChangeReport, AppError> {
        self.require_capability(Capability::ChangeState)?;
        let cfg = self.backend.load_project()?;
        if require_terminal {
            validate_terminal_target(&cfg, &self.project, state)?;
        }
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
        let canonical = self.canonicalize_key(key)?;
        let existing = self.get_to_change(&canonical)?;
        let was_open = !cfg.workflow.terminal.contains(&existing.state);
        let expected_rev = revision(&existing);
        let mut task = self.apply_changes_to_task_with_force(
            &cfg,
            existing,
            expected_rev,
            WriteOperation::Edit,
            TaskChanges {
                state: Some(state.to_string()),
                ..Default::default()
            },
            force,
        )?;
        task.key = canonical;
        let became_terminal = terminal && cfg.workflow.terminal.contains(&task.state);
        let tasks = vec![task];
        let unblocked = if became_terminal {
            self.newly_unblocked(before, &tasks, &cfg.workflow.terminal)
        } else {
            Some(Vec::new())
        };
        let completed_parents = if became_terminal && was_open {
            self.completed_parents_after_close(&tasks, &cfg)
        } else {
            Vec::new()
        };
        Ok(StateChangeReport {
            tasks,
            unblocked,
            completed_parents,
            error: None,
        })
    }

    /// `cadet rm`, for any number of keys. Ten keys leave one commit.
    pub fn delete_many(&self, keys: &[TaskKey]) -> Result<DeletionReport, AppError> {
        self.require_capability(Capability::Delete)?;
        self.delete_tasks(&self.resolve_batch(keys)?, None)
    }

    pub(crate) fn delete_tasks(
        &self,
        tasks: &[Task],
        command: Option<&TaskUid>,
    ) -> Result<DeletionReport, AppError> {
        self.delete_tasks_with_origin(tasks, command, None, false)
    }

    pub(crate) fn delete_tasks_with_origin(
        &self,
        tasks: &[Task],
        command: Option<&TaskUid>,
        actor: Option<WriteActor>,
        on_server: bool,
    ) -> Result<DeletionReport, AppError> {
        self.require_capability(Capability::Delete)?;
        self.check_no_open_prefix_migration()?;
        for task in tasks {
            self.check_no_open_transfer(&task.uid)?;
        }
        let _parent_lock = self.acquire_parent_links_lock()?;
        let preloaded_peers = self.check_deletion_dependencies(tasks, on_server)?;
        self.check_deletion_sub_tasks(tasks, on_server, preloaded_peers.as_deref())?;
        let ordered = self.order_tasks_children_before_parents(tasks.to_vec());
        let tasks = ordered.as_slice();
        let listed = self.listed_keys(tasks)?;
        // Resolved before the first delete: afterwards there is no file to locate.
        let paths = tasks.iter().map(|task| self.location(&task.uid));
        let paths: Result<Vec<Vec<String>>, GitError> = paths.collect();
        let named = paths.as_ref().map(|paths| paths.concat());
        let write = self.begin_write_with_origin(
            &format!("remove {}", joined(&listed)),
            named.map_err(|e| GitError::NoFile(e.to_string())),
            actor,
            command,
        );
        let local_cfg = if self.backend.has_authoritative_snapshots() {
            None
        } else {
            Some(self.backend.load_project()?)
        };
        let mut keys = Vec::new();
        let mut error = None;
        for (task, key) in tasks.iter().zip(&listed) {
            // An explicit `cadet rm` is certain, not inferred — the file's
            // absence is never going to be resolved by a sync tool catching
            // up. Retire the identity outright instead of leaving it in
            // `entries` for the next `reconcile` to rediscover, which would
            // look exactly like an ordinary external deletion: routed through
            // the deletion grace period (and counted in its mass-deletion
            // `ScanRejected` guard) for no reason, and misreported by
            // `cadet doctor` as still pending when the user already confirmed
            // it.
            match self.delete_and_forget(task, local_cfg.as_ref()) {
                Ok(Ok(())) => {}
                Ok(Err(e)) => self.warn(format!(
                    "{} was removed, but the task list could not be updated: {e}",
                    self.display_key(key)
                )),
                Err(e) => {
                    error = Some(partial("removed", &listed, keys.len(), e));
                    break;
                }
            }
            keys.push(key.clone());
        }
        drop(_parent_lock);
        let message = match keys.as_slice() {
            [] => return error.map_or(Ok(DeletionReport { keys, error: None }), Err),
            [one] => format!("remove {one}"),
            many => format!("remove {} task(s)", many.len()),
        };
        let removed = paths.and_then(|paths| {
            let removed = paths[..keys.len()].concat();
            match removed
                .iter()
                .find(|path| std::path::Path::new(path).exists())
            {
                Some(path) => Err(GitError::NoFile(format!("{path} is still there"))),
                None => Ok(removed),
            }
        });
        write.record(&message, removed, command);
        self.refresh_cache_or_warn();
        Ok(DeletionReport { keys, error })
    }

    fn delete_and_forget(
        &self,
        task: &Task,
        local_cfg: Option<&ProjectConfig>,
    ) -> Result<Result<(), cadet_store_sqlite::IndexError>, AppError> {
        // Every project shares the index, so its lock is not held while a server answers.
        if self.backend.has_authoritative_snapshots() {
            self.backend
                .delete(task.uid.clone(), Some(revision(task)))?;
            return Ok(self.index.forget(&self.project, &task.uid));
        }
        let owned_cfg;
        let cfg = match local_cfg {
            Some(cfg) => cfg,
            None => {
                owned_cfg = self.backend.load_project()?;
                &owned_cfg
            }
        };
        let floor = self.persisted_high_water_floor(cfg)?;
        let high_water = if cfg.has_prefix(&task.key.prefix) {
            floor.max(task.key.number)
        } else {
            floor
        };
        let delete = || -> Result<(), AppError> {
            self.backend.persist_high_water(high_water)?;
            Ok(self
                .backend
                .delete(task.uid.clone(), Some(revision(task)))?)
        };
        self.index.forget_with_high_water(
            &self.project,
            &task.uid,
            (high_water > 0).then_some(high_water),
            delete,
        )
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
        self.require_capability(Capability::EditRawText)?;
        let task = self.get_to_change(key)?;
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
    ) -> Result<(), AppError> {
        self.require_capability(Capability::EditRawText)?;
        self.check_no_open_prefix_migration()?;
        self.check_no_open_transfer(&original.uid)?;
        let cfg = self.backend.load_project()?;
        let live_task = self.backend.get(original.uid.clone())?;
        let old_fm = parse_frontmatter(&original.text);
        let new_fm = parse_frontmatter(&edited);
        let orig_state = old_fm
            .as_ref()
            .and_then(|fm| fm.get("state"))
            .map(str::trim);
        let live_state = live_task.as_ref().map(|t| t.state.as_str()).or(orig_state);
        let new_state = new_fm
            .as_ref()
            .and_then(|fm| fm.get("state"))
            .map(str::trim);
        let edited_changed_state = new_state != orig_state;
        let closing = edited_changed_state
            && matches!(
                (live_state, new_state),
                (Some(old), Some(new))
                    if old != new
                        && !cfg.workflow.terminal.iter().any(|s| s == old)
                        && cfg.workflow.terminal.iter().any(|s| s == new)
            );
        let orig_parent = old_fm.as_ref().and_then(|fm| fm.parent_uid());
        let live_parent = live_task
            .as_ref()
            .map_or_else(|| orig_parent.clone(), |t| t.parent.clone());
        let new_parent = new_fm.as_ref().and_then(|fm| fm.parent_uid());
        let edited_changed_parent = new_parent != orig_parent;
        let setting_parent =
            edited_changed_parent && new_parent.is_some() && new_parent != live_parent;
        let _parent_lock = if closing || setting_parent {
            self.acquire_parent_links_lock()?
        } else {
            None
        };
        if setting_parent && let Some(parent_uid) = &new_parent {
            self.validate_parent_assignment(&original.uid, key, parent_uid, &cfg, false)?;
        }
        if closing
            && let Some(new_s) = new_state
            && let Some(cur) = &live_task
        {
            self.check_close_sub_tasks(std::slice::from_ref(cur), new_s, false, &cfg, false)?;
        }
        let message = format!("edit {key}");
        // The backend writes the file that was opened, and a copy with the same uid may come first.
        let paths = self.location(&original.uid).map(|mut paths| {
            if self.git.is_some() && !paths.contains(&original.path) {
                paths.push(original.path.clone());
            }
            paths
        });
        let write = self.begin_write(&message, paths);
        let task_uid = original.uid.clone();
        if setting_parent && let Some(parent_uid) = &new_parent {
            self.index
                .upsert_parent_link(&self.project, &task_uid, Some(parent_uid))?;
        }
        let merged = match self.backend.merge_text(original, edited) {
            Ok(merged) => merged,
            Err(err) => {
                if setting_parent {
                    let _ = self.index.upsert_parent_link(
                        &self.project,
                        &task_uid,
                        live_parent.as_ref(),
                    );
                }
                return Err(err.into());
            }
        };
        if matches!(merged, TextMerge::Saved { .. }) {
            self.clear_cached_dependency_snapshot();
            if edited_changed_parent
                && new_parent.is_none()
                && let Err(err) = self
                    .index
                    .upsert_parent_link(&self.project, &task_uid, None)
            {
                self.warn(format!("parent index could not be updated: {err}"));
            }
        } else if setting_parent {
            let _ = self
                .index
                .upsert_parent_link(&self.project, &task_uid, live_parent.as_ref());
        }
        drop(_parent_lock);
        match merged {
            TextMerge::Saved { path } => {
                write.record(&message, Ok(vec![path]), None);
                Ok(())
            }
            TextMerge::Conflict(both) => Err(AppError::EditConflict {
                key: key.clone(),
                both,
            }),
        }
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
        if self.backend.supports_raw_markdown() {
            let path_filter = cfg.task_path_filter()?;
            if !path_filter.is_unfiltered() {
                let paths: std::collections::HashMap<String, String> = self
                    .index
                    .view(&self.project)?
                    .entries
                    .into_iter()
                    .map(|e| (e.uid.as_str().to_owned(), e.path))
                    .collect();
                rows.retain(|s| paths.get(&s.uid).is_none_or(|p| path_filter.matches(p)));
            }
        }
        if !filter.is_empty() {
            rows.retain(|s| {
                filter.matches(&FilterTarget {
                    state: &s.state,
                    due: s.due.as_deref(),
                    priority: &s.priority,
                    tags: &s.tags,
                    fields: &s.fields,
                })
            });
        }
        rows.sort_by(|a, b| {
            let sa = cfg
                .workflow
                .states
                .iter()
                .position(|st| st == &a.state)
                .unwrap_or(cfg.workflow.states.len());
            let sb = cfg
                .workflow
                .states
                .iter()
                .position(|st| st == &b.state)
                .unwrap_or(cfg.workflow.states.len());
            sa.cmp(&sb)
                .then_with(|| a.due.is_none().cmp(&b.due.is_none()))
                .then_with(|| a.due.cmp(&b.due))
                .then_with(|| {
                    cfg.priorities
                        .rank(&a.priority)
                        .cmp(&cfg.priorities.rank(&b.priority))
                })
                .then_with(|| a.key.number.cmp(&b.key.number))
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
    pub fn undo(&self) -> Result<UndoneChange, AppError> {
        self.undo_change(None, false)
    }

    /// What `undo` would take back now. An error if it would refuse.
    pub fn next_undo(&self, force: bool) -> Result<UndoneChange, AppError> {
        Ok(described(
            &self.plan_undo(force, true)?.1,
            &self.waiting_keys()?,
        ))
    }

    /// Undoes the last change, and only if it is still the one with this `id`.
    pub fn undo_change(&self, id: Option<&str>, force: bool) -> Result<UndoneChange, AppError> {
        let (git, undo) = self.plan_undo(force, false)?;
        if let Some(id) = id
            && !undo.is(id)
        {
            return Err(GitError::NotLast {
                given: id.to_owned(),
                last: undo.id,
            }
            .into());
        }
        let needs_lock = self.undo_touches_hierarchy(&undo)?;
        let _parent_lock = if needs_lock {
            self.acquire_parent_links_lock()?
        } else {
            None
        };
        if needs_lock {
            let filter = self.backend.load_project()?.task_path_filter()?;
            let excluded: Vec<String> = undo
                .paths()
                .filter(|path| *path != "project.toml" && !filter.matches(path))
                .map(str::to_owned)
                .collect();
            if !excluded.is_empty() {
                return Err(GitError::ExcludedByFilter(excluded).into());
            }
            self.check_undo_hierarchy(&undo)?;
        }
        let change = described(&undo, &self.waiting_keys()?);
        let parent_links = if needs_lock {
            self.pre_write_undo_parent_links(undo.files())?
        } else {
            crate::parent::UndoParentLinks::default()
        };
        if let Err(err) = git.carry_out(&undo) {
            self.rollback_undo_parent_links(parent_links);
            return Err(err.into());
        }
        self.clear_undo_parent_links(parent_links);
        drop(_parent_lock);
        if undo.restored_file("project.toml").is_some() {
            self.pop_completed_prefix_rename_for_git_commit(&change.id);
        }
        self.clear_cached_dependency_snapshot();
        Ok(change)
    }

    pub(crate) fn plan_undo(
        &self,
        force: bool,
        check_hierarchy: bool,
    ) -> Result<(&crate::GitNet, Undo), AppError> {
        self.check_no_open_prefix_migration()?;
        self.check_no_open_transfer_for_project()?;
        let Some(git) = &self.git else {
            return Err(BackendError::Unsupported {
                capability: "undo".to_string(),
            }
            .into());
        };
        let current_cfg = self.backend.load_project()?;
        let filter = current_cfg.task_path_filter()?;
        let undo = git.plan_undo_filtered(force, Some(&filter))?;
        if check_hierarchy {
            self.check_undo_hierarchy(&undo)?;
        }
        if !force {
            let effective_cfg = restored_project_config(&undo)?;
            let cfg = effective_cfg.as_ref().unwrap_or(&current_cfg);
            check_restored_states(&undo, &cfg.workflow.states)?;
            check_restored_priorities(&undo, &cfg.priorities)?;
            check_restored_prefixes(&undo, &cfg.prefix)?;
            if let Some(restored_cfg) = &effective_cfg
                && restored_cfg.prefix != current_cfg.prefix
            {
                self.check_undo_prefix_config_change(&undo, &current_cfg, restored_cfg)?;
            }
        }
        Ok((git, undo))
    }

    fn check_undo_prefix_config_change(
        &self,
        undo: &Undo,
        current_cfg: &ProjectConfig,
        restored_cfg: &ProjectConfig,
    ) -> Result<(), AppError> {
        let restored_uids: BTreeSet<TaskUid> = undo
            .files()
            .filter_map(|(next, _)| front_value(next, "uid").and_then(|s| TaskUid::parse(&s)))
            .collect();
        let listed = self.index.list_tasks(&self.project, true, &[])?;
        let mut stranded: Vec<TaskKey> = listed
            .into_iter()
            .filter(|t| {
                t.key.prefix == current_cfg.prefix
                    && TaskUid::parse(&t.uid).is_none_or(|uid| !restored_uids.contains(&uid))
            })
            .map(|t| t.key)
            .collect();
        if !stranded.is_empty() {
            stranded.sort();
            return Err(AppError::UndeclaredPrefix {
                tasks: stranded,
                prefix: current_cfg.prefix.clone(),
            });
        }
        if !restored_cfg.prefix_aliases.contains(&current_cfg.prefix) {
            let transfers = self.backend.list_transfers()?;
            if let Some((path, reason)) = transfers.malformed.first() {
                return Err(AppError::Refused(format!(
                    "malformed transfer record `{path}` ({reason}) — repair it before undoing"
                )));
            }
            if let Some(rec) = transfers
                .records
                .iter()
                .find(|r| r.from_key.prefix == current_cfg.prefix)
            {
                return Err(AppError::Refused(format!(
                    "undo would drop prefix `{}` while transfer record `{}` still uses it — run `cadet project prefix rename {} {}` instead",
                    current_cfg.prefix,
                    rec.from_key,
                    crate::shell_quote_arg(&restored_cfg.prefix),
                    crate::shell_quote_arg(&self.project),
                )));
            }
        }
        Ok(())
    }
}

fn restored_project_config(undo: &Undo) -> Result<Option<ProjectConfig>, AppError> {
    let Some(bytes) = undo.restored_file("project.toml") else {
        return Ok(None);
    };
    let text = std::str::from_utf8(bytes).map_err(|e| {
        AppError::Refused(format!(
            "undo would restore invalid UTF-8 in project.toml ({e}) — nothing was changed"
        ))
    })?;
    let cfg = ProjectConfig::parse(text).map_err(|e| {
        AppError::Refused(format!(
            "undo would restore an invalid project.toml ({e}) — nothing was changed"
        ))
    })?;
    Ok(Some(cfg))
}

fn check_restored_prefixes(undo: &Undo, expected_prefix: &str) -> Result<(), AppError> {
    check_restored_prefixes_files(undo.files(), expected_prefix)
}

pub(crate) fn check_restored_prefixes_files<'a>(
    files: impl Iterator<Item = (Option<&'a [u8]>, Option<&'a [u8]>)>,
    expected_prefix: &str,
) -> Result<(), AppError> {
    let mut stranded = files.filter_map(|(next, now)| {
        let key = TaskKey::parse(&front_value(next, "key")?)?;
        if key.prefix == expected_prefix {
            return None;
        }
        if front_value(now, "key")
            .and_then(|raw| TaskKey::parse(&raw))
            .is_some_and(|current| current.prefix == key.prefix)
        {
            return None;
        }
        Some(key)
    });
    let Some(first) = stranded.next() else {
        return Ok(());
    };
    let prefix = first.prefix.clone();
    let mut tasks: Vec<TaskKey> = std::iter::once(first)
        .chain(stranded.filter(|k| k.prefix == prefix))
        .collect();
    tasks.sort();
    Err(AppError::UndeclaredPrefix { tasks, prefix })
}

// `project state rename` and `rm` change the workflow, which is not in the history.
fn check_restored_states(undo: &Undo, declared: &[String]) -> Result<(), AppError> {
    check_restored_states_files(undo.files(), declared)
}

pub(crate) fn check_restored_states_files<'a>(
    files: impl Iterator<Item = (Option<&'a [u8]>, Option<&'a [u8]>)>,
    declared: &[String],
) -> Result<(), AppError> {
    let mut stranded = files.filter_map(|(next, _)| {
        let state = front_value(next, "state")?;
        let key = TaskKey::parse(&front_value(next, "key")?)?;
        (!declared.contains(&state)).then_some((key, state))
    });
    let Some((key, state)) = stranded.next() else {
        return Ok(());
    };
    let others = stranded.filter(|(_, other)| *other == state);
    Err(AppError::UndeclaredState {
        tasks: std::iter::once(key)
            .chain(others.map(|(key, _)| key))
            .collect(),
        state,
    })
}

// `project priority rename` and `rm` change `[priorities]`, which is not in the history.
fn check_restored_priorities(
    undo: &Undo,
    priorities: &cadet_core::Priorities,
) -> Result<(), AppError> {
    check_restored_priorities_files(undo.files(), priorities)
}

pub(crate) fn check_restored_priorities_files<'a>(
    files: impl Iterator<Item = (Option<&'a [u8]>, Option<&'a [u8]>)>,
    priorities: &cadet_core::Priorities,
) -> Result<(), AppError> {
    let mut stranded = files.filter_map(|(next, now)| {
        let priority = front_value(next, "priority").filter(|p| !p.trim().is_empty())?;
        if priorities.resolve(&priority).is_some() {
            return None;
        }
        if front_value(now, "priority")
            .is_some_and(|current| cadet_core::Priorities::eq_name(&current, &priority))
        {
            return None;
        }
        let key = TaskKey::parse(&front_value(next, "key")?)?;
        Some((key, priority))
    });
    let Some((key, priority)) = stranded.next() else {
        return Ok(());
    };
    let others = stranded.filter(|(_, other)| cadet_core::Priorities::eq_name(other, &priority));
    let mut tasks: Vec<TaskKey> = std::iter::once(key)
        .chain(others.map(|(key, _)| key))
        .collect();
    tasks.sort();
    Err(AppError::UndeclaredPriority { tasks, priority })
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
        let files = "`zebra.md` and its copy `alpha-copy.md`";
        assert!(matches!(&err, AppError::Refused(text) if text.contains(files)));
        assert_eq!(
            std::fs::read_to_string(&original_path).unwrap(),
            original_raw
        );
        assert_eq!(std::fs::read_to_string(&copy_path).unwrap(), original_raw);
    }

    #[test]
    fn update_refuses_explicitly_setting_a_field_to_its_already_invalid_on_disk_value() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::write(
            vault.join("project.toml"),
            "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\n\
             [tasks]\nmatch = \"frontmatter\"\n\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\n\
             initial = \"todo\"\nterminal = [\"done\"]\n\n\
             [[fields]]\nname = \"estimate\"\ntype = \"int\"\n",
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
        let task = app.add("Bad estimate").unwrap();
        let path = vault.join("bad-estimate.md");
        let original = std::fs::read_to_string(&path).unwrap();
        let with_bad = original.replace("state: todo\n", "state: todo\nestimate: 3h\n");
        std::fs::write(&path, &with_bad).unwrap();
        app.reconcile(2_000).unwrap();

        let err = app
            .update(
                &task.key,
                TaskChanges {
                    fields: BTreeMap::from([(
                        "estimate".into(),
                        Some(FieldValue::Str("3h".into())),
                    )]),
                    ..Default::default()
                },
            )
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("estimate") && msg.contains("3h"), "{msg}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), with_bad);
    }

    #[test]
    fn adding_a_tag_preserves_hand_written_hash_tags() {
        let (_dir, vault, app) = markdown_fixture();
        let task = app.add("Tagged").unwrap();
        let path = vault.join("tagged.md");
        let original = std::fs::read_to_string(&path).unwrap();
        let with_tags = original.replace(
            "state: todo\n",
            "state: todo\ntags:\n  - #urgent\n  - fix #12\n  - plain\n",
        );
        std::fs::write(&path, &with_tags).unwrap();
        app.reconcile(2_000).unwrap();

        let loaded = app.get_by_uid(&task.uid).unwrap().unwrap();
        assert_eq!(loaded.tags, vec!["#urgent", "fix #12", "plain"]);

        let mut next_tags = loaded.tags.clone();
        next_tags.push("extra".into());
        let updated = app
            .update(
                &task.key,
                TaskChanges {
                    tags: Some(next_tags),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(updated.tags, vec!["#urgent", "fix #12", "plain", "extra"]);

        let reloaded = app.get_by_uid(&task.uid).unwrap().unwrap();
        assert_eq!(reloaded.tags, vec!["#urgent", "fix #12", "plain", "extra"]);
    }

    #[test]
    fn complete_tasks_uses_workflow_terminal_states_and_rejects_non_terminal_targets() {
        let with_workflow = |workflow: &str| {
            let dir = tempfile::tempdir().unwrap();
            let vault = dir.path().join("vault");
            std::fs::create_dir_all(&vault).unwrap();
            std::fs::write(
                vault.join("project.toml"),
                format!("[project]\nid = \"p\"\nprefix = \"T\"\n[workflow]\n{workflow}\n"),
            )
            .unwrap();
            let backend = cadet_backend_markdown::MarkdownBackend::new(vault);
            let index = cadet_store_sqlite::SqliteIndex::open_in_memory().unwrap();
            let app = App::new(Box::new(backend), index, None, "p".into());
            app.reconcile(1_000).unwrap();
            (dir, app)
        };

        let (_d1, pref) = with_workflow(
            "states = [\"open\", \"shipped\", \"done\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"done\"]",
        );
        let t1 = pref.add("Prefer done").unwrap();
        let report = pref
            .complete_tasks(std::slice::from_ref(&t1.key), true)
            .unwrap();
        assert_eq!(report.tasks[0].state, "done");

        let (_d2, sole) = with_workflow(
            "states = [\"open\", \"done\", \"closed\"]\ninitial = \"open\"\nterminal = [\"closed\"]",
        );
        let t2 = sole.add("Sole closed").unwrap();
        let report = sole
            .complete_tasks(std::slice::from_ref(&t2.key), true)
            .unwrap();
        assert_eq!(report.tasks[0].state, "closed");

        let (_d3, multi) = with_workflow(
            "states = [\"open\", \"shipped\", \"wontfix\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"wontfix\"]",
        );
        let t3 = multi.add("Choose one").unwrap();
        let err = multi
            .complete_tasks(std::slice::from_ref(&t3.key), true)
            .err()
            .unwrap();
        assert!(matches!(
            err,
            AppError::MultipleTerminalStates { ref states, .. }
                if states == &["shipped", "wontfix"]
        ));
        let t3_target = [(t3.key.clone(), t3.uid.clone())];
        let non_terminal_err = multi
            .complete_tasks_to_expected_with_force(&t3_target, "open", true, false)
            .err()
            .unwrap();
        assert!(
            non_terminal_err
                .to_string()
                .contains("not a terminal state"),
            "{non_terminal_err}"
        );
        let report = multi
            .complete_tasks_to_expected_with_force(&t3_target, "wontfix", true, false)
            .unwrap();
        assert_eq!(report.tasks[0].state, "wontfix");

        let (_d4, empty) =
            with_workflow("states = [\"open\", \"active\"]\ninitial = \"open\"\nterminal = []");
        let t4 = empty.add("No terminal").unwrap();
        let err = empty
            .complete_tasks(std::slice::from_ref(&t4.key), true)
            .err()
            .unwrap();
        assert!(matches!(err, AppError::NoTerminalState { .. }));
    }

    #[test]
    fn complete_tasks_to_expected_refuses_reassigned_keys_before_writing_batch() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::write(
            vault.join("project.toml"),
            "[project]\nid = \"p\"\nprefix = \"T\"\n\
             [workflow]\nstates = [\"open\", \"shipped\", \"wontfix\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"wontfix\"]\n",
        )
        .unwrap();
        let backend = cadet_backend_markdown::MarkdownBackend::new(vault.clone());
        let index = cadet_store_sqlite::SqliteIndex::open_in_memory().unwrap();
        let app = App::new(Box::new(backend), index, None, "p".into());
        app.reconcile(1_000).unwrap();

        let alpha = app.add("alpha").unwrap();
        let beta = app.add("beta").unwrap();
        let charlie = app.add("charlie").unwrap();
        let targets = app
            .resolve_task_uids(&[alpha.key.clone(), beta.key.clone()])
            .unwrap();

        let mut swapped = 0usize;
        for entry in std::fs::read_dir(&vault).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let raw = std::fs::read_to_string(&path).unwrap();
            let next = if raw.contains("key: T-2\n") {
                swapped += 1;
                raw.replacen("key: T-2\n", "key: T-3\n", 1)
            } else if raw.contains("key: T-3\n") {
                swapped += 1;
                raw.replacen("key: T-3\n", "key: T-2\n", 1)
            } else {
                continue;
            };
            std::fs::write(&path, next).unwrap();
        }
        assert_eq!(swapped, 2);
        app.reconcile(2_000).unwrap();

        for force in [false, true] {
            let err = app
                .complete_tasks_to_expected_with_force(&targets, "shipped", true, force)
                .err()
                .unwrap();
            assert!(
                matches!(err, AppError::Refused(ref msg) if msg.contains("T-2") && msg.contains("reassigned") && msg.contains("retry")),
                "force={force}: {err}"
            );
        }

        assert_eq!(app.get_by_uid(&alpha.uid).unwrap().unwrap().state, "open");
        assert_eq!(app.get_by_uid(&beta.uid).unwrap().unwrap().state, "open");
        assert_eq!(app.get_by_uid(&charlie.uid).unwrap().unwrap().state, "open");

        let non_terminal = app
            .complete_task_to_with_force(&alpha.key, "open", true, false)
            .err()
            .unwrap();
        assert!(
            non_terminal.to_string().contains("not a terminal state"),
            "{non_terminal}"
        );
    }
}
