use crate::git::GitNet;
use cadet_core::*;
use cadet_store_sqlite::{CachedTask, DeltaCommit, SnapshotCommit, SqliteIndex};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingTask {
    pub uid: TaskUid,
    pub key: TaskKey,
    pub title: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingInspection {
    pub missing: Vec<MissingTask>,
    pub total: usize,
    pub notes_without_uid: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldWrite {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Default, PartialEq)]
pub struct ReconcileReport {
    pub adopted: usize,
    pub pending_adoption: usize,
    pub updated: usize,
    pub renamed: usize,
    pub copies: usize,
    pub pending_deletion: usize,
    pub deleted: usize,
    pub filtered: usize,
    pub renumbered: usize,
    pub pending_renumber: usize,
    /// Rows this pass kept out of the task list: a duplicate group nothing
    /// could renumber, or a delta row dropped from the batch.
    pub held_from_list: usize,
    /// Notes this pass could not turn into tasks because key numbers ran out.
    /// Not a task yet, so not a row missing from any listing.
    pub held_adoptions: usize,
    pub held_write_adoptions: usize,
    /// `None` when the scan was trusted. The reason matters to the user:
    /// "a large number of tasks disappeared" and "one file could not be read"
    /// call for completely different responses.
    pub scan_rejected: Option<RejectReason>,
    // Set even when the scan was accepted.
    pub incomplete_scan: bool,
    pub partial_reason: Option<String>,
    pub unreadable_paths: Vec<String>,
    pub unmaterialised_paths: Vec<String>,
    pub held_writes: Vec<HeldWrite>,
    pub missing_tasks: Vec<MissingTask>,
    pub damaged_tasks: Vec<MissingTask>,
    pub known_tasks: usize,
}

pub fn format_path_list(paths: &[String]) -> String {
    if paths.len() <= 5 {
        paths.join(", ")
    } else {
        format!("{}, and {} more", paths[..5].join(", "), paths.len() - 5)
    }
}

pub fn format_mass_missing_message(
    missing: &[MissingTask],
    damaged: &[MissingTask],
    total: usize,
    remote: bool,
) -> String {
    if total > 0 && missing.len() == total && damaged.is_empty() {
        return format!(
            "none of the {total} task files is there; is the folder complete (mounted, synced)? put the files back; nothing was deleted"
        );
    }
    let how = if remote {
        "put the files back or run `cadet doctor accept-missing` on the machine that holds the files"
    } else {
        "put the files back or run `cadet doctor accept-missing`"
    };
    if missing.is_empty() && damaged.is_empty() {
        return format!(
            "scan rejected: an unexpectedly large number of tasks disappeared; nothing was deleted; {how}"
        );
    }
    let mut parts = Vec::new();
    if !missing.is_empty() {
        let named: Vec<String> = missing
            .iter()
            .map(|m| format!("{} ({})", m.key, m.path))
            .collect();
        parts.push(format!(
            "{} of {total} task files are missing ({})",
            missing.len(),
            format_path_list(&named),
        ));
    }
    if !damaged.is_empty() {
        let dpaths: Vec<String> = damaged.iter().map(|m| m.path.clone()).collect();
        parts.push(format!(
            "still there, but without a readable uid: {} — repair them",
            format_path_list(&dpaths)
        ));
    }
    if missing.is_empty() {
        format!("{}; nothing was deleted", parts.join("; "))
    } else {
        format!("{}; nothing was deleted; {how}", parts.join("; "))
    }
}

pub fn format_incomplete_warnings(report: &ReconcileReport) -> Vec<String> {
    let mut warnings = Vec::new();
    match &report.scan_rejected {
        Some(RejectReason::SuspectedIncompleteScan) => warnings.push(format_mass_missing_message(
            &report.missing_tasks,
            &report.damaged_tasks,
            report.known_tasks,
            false,
        )),
        Some(RejectReason::Incomplete) => {
            if !report.unreadable_paths.is_empty() {
                warnings.push(format!(
                    "scan rejected: could not read {}; nothing was deleted",
                    format_path_list(&report.unreadable_paths)
                ));
            }
            if !report.unmaterialised_paths.is_empty() {
                warnings.push(format!(
                    "scan rejected: not downloaded yet (wait for your sync tool to finish): {}; nothing was deleted",
                    format_path_list(&report.unmaterialised_paths)
                ));
            }
            if report.unreadable_paths.is_empty() && report.unmaterialised_paths.is_empty() {
                warnings.push(
                    "scan rejected: the server could not read every task file; its log names them; nothing was deleted"
                        .into(),
                );
            }
        }
        None if report.incomplete_scan => {
            if !report.unreadable_paths.is_empty() {
                warnings.push(format!(
                    "scan incomplete: could not read {}",
                    format_path_list(&report.unreadable_paths)
                ));
            }
            if !report.unmaterialised_paths.is_empty() {
                warnings.push(format!(
                    "scan incomplete: not downloaded yet (wait for your sync tool to finish): {}",
                    format_path_list(&report.unmaterialised_paths)
                ));
            }
            if report.unreadable_paths.is_empty() && report.unmaterialised_paths.is_empty() {
                if let Some(reason) = &report.partial_reason {
                    warnings.push(format!("scan incomplete: {reason}"));
                } else {
                    warnings.push(
                        "the server could not read every task file; its log names them".into(),
                    );
                }
            }
        }
        None => {}
    }
    warnings
}

pub const GRACE_MS: i64 = 60_000;

enum CleanSnapshotStatus {
    AlreadyCurrent,
    NeedsMetadataCommit,
    Dirty,
}

struct CleanSnapshotInput<'a> {
    snap: &'a Snapshot,
    parsed: &'a std::collections::BTreeMap<String, Task>,
    view: &'a IndexView,
    cached_by_uid: &'a std::collections::BTreeMap<String, CachedTask>,
    cfg_toml: &'a str,
    snap_cursor: Option<&'a Cursor>,
    hierarchy: Option<&'a cadet_store_sqlite::CachedHierarchy>,
}

fn snapshot_matches_index(snapshot: &Snapshot, view: &IndexView) -> bool {
    if !snapshot.complete || snapshot.observed.len() != view.entries.len() {
        return false;
    }
    let mut observed_set = std::collections::BTreeSet::new();
    for observed in &snapshot.observed {
        let Some(uid) = &observed.uid else {
            return false;
        };
        if !observed_set.insert((uid, observed.path.as_str(), &observed.revision)) {
            return false;
        }
    }
    let indexed: std::collections::BTreeSet<_> = view
        .entries
        .iter()
        .map(|entry| (&entry.uid, entry.path.as_str(), &entry.revision))
        .collect();
    observed_set == indexed
}

fn entries_match(current: &[IndexEntry], next: &[IndexEntry]) -> bool {
    if current.len() != next.len() {
        return false;
    }
    fn identity(entry: &IndexEntry) -> (&TaskUid, &str, &Revision) {
        (&entry.uid, entry.path.as_str(), &entry.revision)
    }
    let current: std::collections::BTreeSet<_> = current.iter().map(identity).collect();
    let next: std::collections::BTreeSet<_> = next.iter().map(identity).collect();
    current == next
}

fn cache_matches<'a>(
    task_count: usize,
    tasks: impl Iterator<Item = &'a Task>,
    cached: &std::collections::BTreeMap<String, CachedTask>,
    observed: Option<&std::collections::BTreeSet<TaskUid>>,
) -> bool {
    task_count == cached.len()
        && tasks.into_iter().all(|task| {
            cached.get(task.uid.as_str()).is_some_and(|entry| {
                let is_observed = observed.is_none_or(|ids| ids.contains(&task.uid));
                if is_observed {
                    entry.updated_known && entry.task == *task
                } else {
                    entry.task.uid == task.uid
                        && entry.task.key == task.key
                        && entry.task.title == task.title
                        && entry.task.state == task.state
                        && entry.task.created == task.created
                        && (!entry.updated_known || entry.task.updated == task.updated)
                        && entry.task.due == task.due
                        && entry.task.priority == task.priority
                        && entry.task.tags == task.tags
                        && entry.task.renumbered_from == task.renumbered_from
                        && entry.task.possible_duplicate_of == task.possible_duplicate_of
                        && entry.task.depends_on == task.depends_on
                        && entry.task.parent == task.parent
                        && entry.task.fields == task.fields
                        && entry.task.body == task.body
                }
            })
        })
}

/// What `cadet doctor` reports about renumbering. Both figures are standing
/// state read fresh, not a tally of what one reconcile pass did.
#[derive(Debug, Default, PartialEq)]
pub struct RenumberStatus {
    /// Tasks on disk carrying a `renumbered_from` breadcrumb.
    pub recorded: usize,
    /// Collisions resolved in the index but still waiting out the §5 grace
    /// period before the file is rewritten.
    pub pending: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error(transparent)]
    Backend(#[from] BackendError),
    #[error(transparent)]
    Index(#[from] cadet_store_sqlite::IndexError),
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error(transparent)]
    Git(#[from] crate::git::GitError),
    #[error(
        "undo would put {} in the state `{state}`, which this project does not have — nothing was \
         changed", keys(.tasks)
    )]
    UndeclaredState { tasks: Vec<TaskKey>, state: String },
    #[error(
        "undo would give {} the priority `{priority}`, which this project does not have — nothing \
         was changed", keys(.tasks)
    )]
    UndeclaredPriority {
        tasks: Vec<TaskKey>,
        priority: String,
    },
    #[error(
        "undo would give {} the prefix `{prefix}`, which does not match this project — nothing \
         was changed", keys(.tasks)
    )]
    UndeclaredPrefix { tasks: Vec<TaskKey>, prefix: String },
    #[error(
        "project `{project}` has no task key numbers left: the next key would have to be above {exhausted}, the largest a key number can be"
    )]
    KeySpaceExhausted { project: String, exhausted: u32 },
    #[error("no task with key {0}")]
    NoSuchKey(String),
    #[error("no cached project data for `{0}` — sync while online first")]
    NoCachedProject(String),
    #[error("task no longer matches the expected identity, state, or owner")]
    ClaimConflict,
    #[error("{0}")]
    Dependency(String),
    #[error("{0}")]
    Refused(String),
    #[error("project `{project}` has no terminal states configured, so completion is unavailable")]
    NoTerminalState { project: String },
    #[error(
        "project `{project}` has multiple terminal states ({}) — choose one explicitly",
        .states.join(", ")
    )]
    MultipleTerminalStates {
        project: String,
        states: Vec<String>,
    },
    #[error("{client_message}")]
    TransferCheckFailed {
        client_message: String,
        log_detail: String,
    },
    #[error("the project is busy — try again")]
    Busy,
    #[error("the project cannot be read completely: {0}")]
    Incomplete(String),
    #[error("{cause} — {did}: {}; not {did}: {}", keys(.done), keys(.left))]
    Partial {
        did: &'static str,
        done: Vec<TaskKey>,
        left: Vec<TaskKey>,
        cause: Box<AppError>,
    },
    #[error("{cause}; duplicate-key renumbering already saved {} during refresh — check with `cadet ls`", keys(.renumbered))]
    RefreshWriteFailed {
        renumbered: Vec<TaskKey>,
        cause: Box<AppError>,
    },
    #[error("{key} was changed while you were editing it, and your edit also changed {}", .both.join(", "))]
    EditConflict { key: TaskKey, both: Vec<String> },
}

fn wrap_refresh_error(renumbered: Vec<TaskKey>, err: AppError) -> AppError {
    if renumbered.is_empty() {
        err
    } else {
        AppError::RefreshWriteFailed {
            renumbered,
            cause: Box::new(err),
        }
    }
}

fn keys(keys: &[TaskKey]) -> String {
    let keys: Vec<String> = keys.iter().map(TaskKey::to_string).collect();
    keys.join(", ")
}

impl AppError {
    /// Whether `force` makes undo go ahead all the same.
    pub fn yields_to_force(&self) -> bool {
        use crate::git::GitError::{ChangedSince, Unrecorded};
        matches!(
            self,
            Self::UndeclaredState { .. }
                | Self::UndeclaredPriority { .. }
                | Self::UndeclaredPrefix { .. }
                | Self::Git(ChangedSince(_) | Unrecorded { .. })
        )
    }

    pub fn is_unavailable(&self) -> bool {
        matches!(
            self,
            Self::Backend(
                BackendError::Unavailable(_)
                    | BackendError::ProjectUnavailable(_)
                    | BackendError::RateLimited { .. }
            )
        )
    }

    pub fn is_project_unavailable(&self) -> bool {
        matches!(self, Self::Backend(BackendError::ProjectUnavailable(_)))
    }
}

pub struct App {
    pub(crate) backend: Box<dyn Backend>,
    pub(crate) index: SqliteIndex,
    pub(crate) git: Option<GitNet>,
    pub(crate) project: String,
    /// Non-fatal warnings queued by a write (currently: a failed safety-net
    /// commit). The backend is the source of truth and git is a local
    /// convenience on top of it, so a commit failure must never fail the
    /// operation that produced it — but it also must not vanish silently.
    /// `app` is a library and must not print to the terminal itself; a
    /// caller (the CLI) drains this and decides how to show it.
    pub(crate) warnings: std::sync::Mutex<Vec<String>>,
    pub(crate) cache_complete: std::sync::atomic::AtomicBool,
    pub(crate) unrecorded: std::sync::atomic::AtomicBool,
    pub(crate) last_write: std::sync::Mutex<Option<crate::LastWrite>>,
    pub(crate) cached_dependency_snapshot:
        std::sync::Mutex<Option<(Snapshot, std::collections::BTreeMap<String, Task>)>>,
    pub(crate) scan_incomplete: std::sync::atomic::AtomicBool,
    pub(crate) incomplete_paths: std::sync::Mutex<(Vec<String>, Vec<String>)>,
    pub(crate) last_incomplete_paths: std::sync::Mutex<(Vec<String>, Vec<String>)>,
    pub(crate) held_writes: std::sync::Mutex<Vec<HeldWrite>>,
    pub(crate) foreign_reader: Option<std::sync::Arc<dyn crate::ForeignProjectReader>>,
    pub(crate) transfers_dir: Option<std::path::PathBuf>,
    pub(crate) migrations_dir: Option<std::path::PathBuf>,
}

impl App {
    pub fn new(
        backend: Box<dyn Backend>,
        index: SqliteIndex,
        git: Option<GitNet>,
        project: String,
    ) -> Self {
        Self {
            backend,
            index,
            git,
            project,
            warnings: std::sync::Mutex::new(Vec::new()),
            cache_complete: std::sync::atomic::AtomicBool::new(false),
            unrecorded: std::sync::atomic::AtomicBool::new(false),
            last_write: std::sync::Mutex::default(),
            cached_dependency_snapshot: std::sync::Mutex::new(None),
            scan_incomplete: std::sync::atomic::AtomicBool::new(false),
            incomplete_paths: std::sync::Mutex::default(),
            last_incomplete_paths: std::sync::Mutex::default(),
            held_writes: std::sync::Mutex::default(),
            foreign_reader: None,
            transfers_dir: None,
            migrations_dir: None,
        }
    }

    pub fn with_foreign_reader(
        mut self,
        reader: std::sync::Arc<dyn crate::ForeignProjectReader>,
    ) -> Self {
        self.foreign_reader = Some(reader);
        self
    }

    pub fn with_transfers_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.transfers_dir = Some(dir);
        self
    }

    pub fn with_migrations_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.migrations_dir = Some(dir);
        self
    }

    pub fn drain_incomplete_paths(&self) -> (Vec<String>, Vec<String>) {
        let mut guard = self
            .incomplete_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    }

    pub fn drain_held_writes(&self) -> Vec<HeldWrite> {
        std::mem::take(&mut *self.held_writes.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn scan_incomplete(&self) -> bool {
        self.scan_incomplete
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn clear_cached_dependency_snapshot(&self) {
        *self
            .cached_dependency_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub(crate) fn store_cached_dependency_snapshot(
        &self,
        snapshot: Snapshot,
        tasks: std::collections::BTreeMap<String, Task>,
    ) {
        *self
            .cached_dependency_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((snapshot, tasks));
    }

    pub(crate) fn take_cached_dependency_snapshot(
        &self,
    ) -> Option<(Snapshot, std::collections::BTreeMap<String, Task>)> {
        self.cached_dependency_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    pub(crate) fn peek_cached_dependency_snapshot(
        &self,
    ) -> Option<(Snapshot, std::collections::BTreeMap<String, Task>)> {
        self.cached_dependency_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn clear_index(&self) -> Result<(), AppError> {
        self.clear_cached_dependency_snapshot();
        self.cache_complete
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.scan_incomplete
            .store(false, std::sync::atomic::Ordering::Relaxed);
        *self
            .last_incomplete_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = (Vec::new(), Vec::new());
        self.index.clear(&self.project)?;
        Ok(())
    }

    pub fn earliest_pending_since_ms(&self) -> Result<Option<i64>, AppError> {
        Ok(self.index.earliest_pending_since_ms(&self.project)?)
    }

    pub fn indexed_paths(&self) -> Result<Vec<String>, AppError> {
        let view = self.index.view(&self.project)?;
        Ok(view
            .entries
            .into_iter()
            .map(|entry| entry.path)
            .chain(view.pending.into_keys())
            .collect())
    }

    pub fn load_project(&self) -> Result<ProjectConfig, AppError> {
        Ok(self.backend.load_project()?)
    }

    pub fn load_cached_project(&self) -> Result<ProjectConfig, AppError> {
        if self.backend.is_remote() && !self.index.has_synced_project(&self.project)? {
            return Err(AppError::NoCachedProject(self.project.clone()));
        }
        let toml = self
            .index
            .cached_project_config(&self.project)?
            .ok_or_else(|| AppError::NoCachedProject(self.project.clone()))?;
        Ok(ProjectConfig::parse(&toml)?)
    }

    // Values are coerced to their declared type on read, so a declaration change outdates them.
    fn cached_values_are_outdated(&self) -> Result<bool, AppError> {
        if self.backend.has_authoritative_snapshots() || self.index.cursor(&self.project)?.is_none()
        {
            return Ok(false);
        }
        let current = self.backend.load_project()?.render_toml();
        Ok(self
            .index
            .cached_project_config(&self.project)?
            .is_some_and(|cached| cached != current))
    }

    fn reconcile_cursor(&self) -> Result<Option<Cursor>, AppError> {
        if self.index.needs_timestamp_backfill(&self.project)? {
            return Ok(None);
        }
        let cursor = if self.cached_values_are_outdated()? {
            None
        } else {
            self.index.cursor(&self.project)?
        };
        if cursor.as_ref().is_some_and(Cursor::is_snapshot_digest)
            && self
                .index
                .cached_hierarchy(&self.project)?
                .is_none_or(|hierarchy| hierarchy.incomplete)
        {
            return Ok(None);
        }
        Ok(Some(cursor.unwrap_or_else(|| Cursor(b"0".to_vec()))))
    }

    pub(crate) fn persisted_high_water_floor(&self, cfg: &ProjectConfig) -> Result<u32, AppError> {
        let transferred = self.max_transferred_key_number_for_config(cfg)?;
        let reserved = self.max_open_transfer_target_key_number_for_config(cfg)?;
        let persisted = self.backend.persisted_high_water()?.unwrap_or(0);
        Ok(self
            .index
            .high_water(&self.project)?
            .max(transferred)
            .max(reserved)
            .max(persisted))
    }

    pub(crate) fn last_key_number_with_cfg(&self, cfg: &ProjectConfig) -> Result<u32, AppError> {
        let shown = self.index.shown_keys(&self.project)?.into_values().max();
        Ok(self
            .persisted_high_water_floor(cfg)?
            .max(shown.unwrap_or_default()))
    }

    pub(crate) fn record_high_water(&self, value: u32) -> Result<(), AppError> {
        if self.backend.has_authoritative_snapshots() {
            let effective = self.index.high_water(&self.project)?.max(value);
            if effective > 0 {
                self.index.bump_high_water(&self.project, effective)?;
            }
            self.backend.persist_high_water(effective)?;
            return Ok(());
        }
        self.index
            .bump_high_water_with(&self.project, value, |effective| {
                Ok(self.backend.persist_high_water(effective)?)
            })
    }

    pub(crate) fn reserve_local_key_number(
        &self,
        floor: u32,
        index_hw: u32,
    ) -> Result<u32, AppError> {
        let base = floor.max(index_hw);
        match self.backend.reserve_next_key_number(base) {
            Ok(Some(n)) => Ok(n),
            Ok(None) => base
                .checked_add(1)
                .ok_or_else(|| AppError::KeySpaceExhausted {
                    project: self.project.clone(),
                    exhausted: base,
                }),
            Err(BackendError::KeySpaceExhausted) => Err(AppError::KeySpaceExhausted {
                project: self.project.clone(),
                exhausted: u32::MAX,
            }),
            Err(err) => Err(err.into()),
        }
    }

    pub(crate) fn reserve_next_key(&self, prefix: &str, floor: u32) -> Result<u32, AppError> {
        match self.backend.allocate_key_number(prefix.to_string()) {
            Ok(Some(n)) => {
                self.index.bump_high_water(&self.project, n)?;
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
        self.index
            .reserve_high_water_with(&self.project, |index_hw| {
                self.reserve_local_key_number(floor, index_hw)
            })
    }

    fn persist_high_water_after_write(&self, value: u32, warn_state: &mut bool) {
        if let Err(err) = self.backend.persist_high_water(value)
            && !*warn_state
        {
            self.warn(format!("could not persist key high-water mark: {err}"));
            *warn_state = true;
        }
    }

    fn sync_persisted_high_water_in_reconcile(
        &self,
        effective_hw: u32,
        live_max: u32,
        persisted_hw: Option<u32>,
    ) -> Result<(), AppError> {
        if effective_hw == 0
            || persisted_hw.is_some_and(|p| p >= effective_hw)
            || !self.backend.capabilities().any_write()
        {
            return Ok(());
        }
        match self.backend.persist_high_water(effective_hw) {
            Ok(()) => Ok(()),
            Err(err @ BackendError::Io(_)) => {
                if effective_hw > live_max {
                    self.warn(format!("could not persist key high-water mark: {err}"));
                }
                Ok(())
            }
            Err(err) => Err(err.into()),
        }
    }

    // An older build does not know these numbers and may have given one away.
    pub(crate) fn free_shown_keys(
        &self,
        parsed: &std::collections::BTreeMap<String, Task>,
        prefix: &str,
    ) -> Result<std::collections::BTreeMap<TaskUid, u32>, AppError> {
        let held: std::collections::BTreeSet<u32> = parsed
            .values()
            .filter(|task| task.key.prefix == prefix)
            .map(|task| task.key.number)
            .collect();
        let mut free = std::collections::BTreeMap::new();
        for (uid, number) in self.index.shown_keys(&self.project)? {
            if !held.contains(&number) && !self.index.is_key_reserved(&self.project, number)? {
                free.insert(uid, number);
            }
        }
        Ok(free)
    }

    pub(crate) fn keep_shown_keys(
        &self,
        resolved: &DuplicateResolution,
        written: &[String],
        complete: bool,
        filtered_uids: &std::collections::BTreeSet<TaskUid>,
    ) -> Result<(), AppError> {
        let before = self.index.shown_keys(&self.project)?;
        let mut after = if complete {
            std::collections::BTreeMap::new()
        } else {
            before
                .iter()
                .filter(|(uid, _)| !filtered_uids.contains(*uid))
                .map(|(uid, num)| (uid.clone(), *num))
                .collect()
        };
        for change in &resolved.changes {
            if written.contains(&change.path) {
                after.remove(&change.uid);
                continue;
            }
            after.insert(change.uid.clone(), change.to.number);
            if let Some(number) = before.get(&change.uid).filter(|n| **n != change.to.number) {
                let given_away = TaskKey::new(change.to.prefix.clone(), *number);
                self.warn(format!(
                    "{} was given to another task — `{}` is now {}",
                    self.display_key(&given_away),
                    change.path,
                    self.display_key(&change.to)
                ));
            }
        }
        if after != before {
            self.index.set_shown_keys(&self.project, &after)?;
        }
        Ok(())
    }

    pub(crate) fn mint_next(&self, prefix: &str, from: u32) -> Result<u32, AppError> {
        match self.backend.allocate_key_number(prefix.to_string()) {
            Ok(Some(n)) => {
                self.index.bump_high_water(&self.project, n)?;
                Ok(n)
            }
            Ok(None) => from
                .checked_add(1)
                .ok_or_else(|| AppError::KeySpaceExhausted {
                    project: self.project.clone(),
                    exhausted: from,
                }),
            Err(BackendError::KeySpaceExhausted) => Err(AppError::KeySpaceExhausted {
                project: self.project.clone(),
                exhausted: u32::MAX,
            }),
            Err(err) => Err(err.into()),
        }
    }

    /// Standing renumber state, for `cadet doctor`.
    ///
    /// Deliberately not `ReconcileReport::renumbered`. A renumber fires in
    /// whichever command reconciles first — almost never `doctor` itself —
    /// so by the time a user asks, this pass has nothing left to do and the
    /// report reads `renumbered: 0`, which is indistinguishable from "no
    /// renumber ever happened". `recorded` counts the durable evidence
    /// instead: the `renumbered_from` breadcrumb §5 requires the loser to
    /// carry. Worth the extra scan — `doctor` is a diagnostic, not a hot path.
    pub fn renumber_status(&self) -> Result<RenumberStatus, AppError> {
        let recorded = match self.backend.scan(None)? {
            ChangeSet::Snapshot { tasks, .. } => tasks
                .values()
                .filter(|t| t.renumbered_from.is_some())
                .count(),
            _ => 0,
        };
        Ok(RenumberStatus {
            recorded,
            pending: self.index.pending_renumbers(&self.project)?.len(),
        })
    }

    /// Records a non-fatal warning for a caller to surface later. Never
    /// fails: a poisoned lock still gets the warning appended rather than
    /// losing it.
    pub(crate) fn warn(&self, message: String) {
        let mut w = self.warnings.lock().unwrap_or_else(|e| e.into_inner());
        w.push(message);
    }

    fn hold_back_rows(
        &self,
        parsed: &mut std::collections::BTreeMap<String, Task>,
        ids: &std::collections::BTreeSet<&str>,
        floor: u32,
        held_from_list: &mut usize,
    ) {
        let needed = ids.iter().filter(|id| parsed.contains_key(**id)).count() as u64;
        for id in ids {
            if let Some(task) = parsed.remove(*id) {
                self.warn(held_back_warning(floor, needed, &task.title));
                *held_from_list += 1;
            }
        }
    }

    fn hold_back_readonly_rows(
        &self,
        parsed: &mut std::collections::BTreeMap<String, Task>,
        ids: &std::collections::BTreeSet<&str>,
        held_from_list: &mut usize,
    ) {
        for id in ids {
            if let Some(task) = parsed.remove(*id) {
                self.warn(readonly_duplicate_warning(&task.title));
                *held_from_list += 1;
            }
        }
    }

    fn report_unsettled(&self, resolved: &DuplicateResolution) {
        for copy in &resolved.copies {
            self.warn(duplicate_identity_warning(copy));
        }
        for group in &resolved.unresolved {
            let needed = group.members.len() as u64 - 1;
            for member in &group.members {
                self.warn(unresolvable_duplicate_warning(
                    group.floor,
                    needed,
                    &self.display_key(&group.key),
                    &member.task.title,
                ));
            }
        }
    }

    pub fn project(&self) -> &str {
        &self.project
    }

    pub fn capabilities(&self) -> SourceCapabilities {
        self.backend.capabilities()
    }

    pub(crate) fn require_capability(&self, cap: Capability) -> Result<(), AppError> {
        if !self.backend.capabilities().supports(cap) {
            return Err(BackendError::Unsupported {
                capability: cap.label().to_string(),
            }
            .into());
        }
        Ok(())
    }

    pub fn foreign_reader(&self) -> Option<&dyn crate::ForeignProjectReader> {
        self.foreign_reader.as_deref()
    }

    pub(crate) fn display_key<'a>(&self, key: &'a TaskKey) -> std::borrow::Cow<'a, TaskKey> {
        self.display_key_in(&self.project, key)
    }

    pub(crate) fn display_key_in<'a>(
        &self,
        project: &str,
        key: &'a TaskKey,
    ) -> std::borrow::Cow<'a, TaskKey> {
        match self.foreign_reader() {
            Some(reader) => reader.display_key(project, key),
            None => std::borrow::Cow::Borrowed(key),
        }
    }

    /// Takes and clears every warning queued since the last drain. Intended
    /// for a caller (the CLI) to poll after a write.
    pub fn drain_warnings(&self) -> Vec<String> {
        let mut w = self.warnings.lock().unwrap_or_else(|e| e.into_inner());
        let mut warnings = std::mem::take(&mut *w);
        warnings.extend(self.backend.drain_warnings());
        if let Some(reader) = &self.foreign_reader {
            warnings.extend(reader.drain_warnings());
        }
        warnings
    }

    pub fn reconcile(&self, now_ms: i64) -> Result<ReconcileReport, AppError> {
        self.reconcile_with_config(now_ms, None)
    }

    pub fn reconcile_read_only(&self) -> Result<bool, AppError> {
        self.clear_cached_dependency_snapshot();
        self.cache_complete
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.scan_incomplete
            .store(false, std::sync::atomic::Ordering::Relaxed);
        *self
            .last_incomplete_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = (Vec::new(), Vec::new());
        if self.backend.has_authoritative_snapshots()
            || self.backend.snapshots_are_complete_truth()
            || self.backend.is_remote()
            || !matches!(self.open_prefix_migration(), Ok(None))
        {
            return Ok(false);
        }
        let Some(ChangeSet::Snapshot {
            snapshot: snap,
            tasks: parsed,
            cursor: snap_cursor,
        }) = self.backend.scan_for_reconcile(None)?
        else {
            return Ok(false);
        };
        if !snap.complete || !snap.unreadable.is_empty() || !snap.unmaterialised.is_empty() {
            return Ok(false);
        }
        let cfg = self.backend.load_project()?;
        let expected_filter = cfg
            .task_path_filter()
            .ok()
            .and_then(|filter| (!filter.is_unfiltered()).then_some(filter));
        if expected_filter != snap.path_filter {
            return Ok(false);
        }
        let cfg_toml = cfg.render_toml();
        let persisted_hw = self.backend.persisted_high_water()?;
        let live_max = self
            .max_snapshot_key_number(&cfg, &snap, &parsed)?
            .unwrap_or(0);
        let hierarchy = self.hierarchy_for_cache(snap.complete)?;
        let is_current = self.index.read_together(|| -> Result<bool, AppError> {
            let index_hw = self.index.high_water(&self.project)?;
            let effective_hw = index_hw.max(live_max).max(persisted_hw.unwrap_or(0));
            if effective_hw > index_hw {
                return Ok(false);
            }
            if effective_hw > 0 && !persisted_hw.is_some_and(|p| p >= effective_hw) {
                return Ok(false);
            }
            let view = self.index.view(&self.project)?;
            let cached_by_uid: std::collections::BTreeMap<String, CachedTask> = self
                .index
                .list_cached_entries(&self.project)?
                .into_iter()
                .map(|entry| (entry.task.uid.as_str().to_string(), entry))
                .collect();
            Ok(matches!(
                self.clean_snapshot_status(CleanSnapshotInput {
                    snap: &snap,
                    parsed: &parsed,
                    view: &view,
                    cached_by_uid: &cached_by_uid,
                    cfg_toml: &cfg_toml,
                    snap_cursor: snap_cursor.as_ref(),
                    hierarchy: hierarchy.as_ref(),
                })?,
                CleanSnapshotStatus::AlreadyCurrent
            ))
        })?;
        if is_current {
            self.store_cached_dependency_snapshot(snap, parsed);
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) fn max_snapshot_key_number(
        &self,
        cfg: &ProjectConfig,
        snap: &Snapshot,
        parsed: &std::collections::BTreeMap<String, Task>,
    ) -> Result<Option<u32>, AppError> {
        let max_transferred = self
            .max_transferred_key_number_for_config(cfg)?
            .max(self.max_open_transfer_target_key_number_for_config(cfg)?);
        Ok(parsed
            .values()
            .map(|t| &t.key)
            .chain(snap.unreadable_keys.iter())
            .filter(|k| cfg.has_prefix(&k.prefix))
            .map(|k| k.number)
            .chain((max_transferred > 0).then_some(max_transferred))
            .max())
    }

    fn clean_snapshot_status(
        &self,
        input: CleanSnapshotInput<'_>,
    ) -> Result<CleanSnapshotStatus, AppError> {
        if !(snapshot_matches_index(input.snap, input.view)
            && input.view.pending.is_empty()
            && input.view.pending_deletions.is_empty()
            && self.index.pending_renumbers(&self.project)?.is_empty()
            && self.index.shown_keys(&self.project)?.is_empty()
            && cache_matches(
                input.parsed.len(),
                input.parsed.values(),
                input.cached_by_uid,
                None,
            ))
        {
            return Ok(CleanSnapshotStatus::Dirty);
        }
        let metadata_current = self.index.cached_project_config(&self.project)?.as_deref()
            == Some(input.cfg_toml)
            && self.index.cursor(&self.project)?.as_ref() == input.snap_cursor
            && self.index.cached_hierarchy(&self.project)?.as_ref() == input.hierarchy;
        if metadata_current {
            Ok(CleanSnapshotStatus::AlreadyCurrent)
        } else {
            Ok(CleanSnapshotStatus::NeedsMetadataCommit)
        }
    }

    pub fn reconcile_with_config(
        &self,
        now_ms: i64,
        preloaded_cfg: Option<&ProjectConfig>,
    ) -> Result<ReconcileReport, AppError> {
        let empty = std::collections::BTreeSet::new();
        let report = self.reconcile_with_options_and_config(
            now_ms,
            false,
            false,
            true,
            &empty,
            preloaded_cfg,
        )?;
        if self.backend.has_authoritative_snapshots()
            && report.scan_rejected.is_none()
            && !report.incomplete_scan
        {
            self.index.record_sync(&self.project, now_ms)?;
        }
        Ok(report)
    }

    pub fn last_sync_ms(&self) -> Result<Option<i64>, AppError> {
        Ok(self.index.last_sync(&self.project)?)
    }

    /// Adopts every currently pending hand-written note immediately,
    /// skipping the rest of its grace period: the user invoking `cadet
    /// adopt` is exactly the confirmation the grace period exists to wait
    /// for. Deletion grace periods are untouched.
    pub fn adopt_pending(&self, now_ms: i64) -> Result<ReconcileReport, AppError> {
        self.check_no_open_prefix_migration()?;
        self.reconcile_with(now_ms, true, false)
    }

    /// Reconciles as `reconcile` does, except a uid observed absent for the
    /// FIRST time in this pass is deleted at once instead of entering the
    /// normal deletion grace period. Meant to be called exactly once,
    /// immediately after `undo`: restoring the previous commit's files makes an absence
    /// intentional, not a possible sync artefact, so there is nothing to
    /// wait out. A uid that already had a `pending_deletions` record before
    /// this pass — mid grace period for a reason unrelated to the undo —
    /// is left exactly as it was; see `ScanClock::immediate_deletion`.
    pub fn reconcile_after_undo(&self, now_ms: i64) -> Result<ReconcileReport, AppError> {
        let replaced = || self.git.as_ref().is_some_and(crate::GitNet::is_replaced);
        let report = if replaced() {
            Ok(ReconcileReport::default())
        } else {
            self.reconcile_with(now_ms, false, true)
        };
        if !replaced() {
            return report;
        }
        // What was cached may describe either folder; the next command reads it all again.
        self.clear_index()?;
        self.warn(
            "the project folder was moved or replaced while undo ran, so its cached tasks were \
             cleared"
                .into(),
        );
        Ok(ReconcileReport::default())
    }

    pub(crate) fn reconcile_with(
        &self,
        now_ms: i64,
        force_adopt: bool,
        immediate_deletion: bool,
    ) -> Result<ReconcileReport, AppError> {
        let empty = std::collections::BTreeSet::new();
        self.reconcile_with_options(now_ms, force_adopt, immediate_deletion, true, &empty)
    }

    pub(crate) fn reconcile_with_options(
        &self,
        now_ms: i64,
        force_adopt: bool,
        immediate_deletion: bool,
        warn_held_writes: bool,
        accepted_missing: &std::collections::BTreeSet<TaskUid>,
    ) -> Result<ReconcileReport, AppError> {
        self.reconcile_with_options_and_config(
            now_ms,
            force_adopt,
            immediate_deletion,
            warn_held_writes,
            accepted_missing,
            None,
        )
    }

    pub(crate) fn hierarchy_for_cache(
        &self,
        complete: bool,
    ) -> Result<Option<cadet_store_sqlite::CachedHierarchy>, AppError> {
        Ok(Some(cadet_store_sqlite::CachedHierarchy {
            supported: self.backend.supports_parent()?,
            incomplete: !complete,
            meta: self.backend.last_scan_sub_task_meta(),
        }))
    }

    fn reconcile_with_options_and_config(
        &self,
        now_ms: i64,
        force_adopt: bool,
        immediate_deletion: bool,
        warn_held_writes: bool,
        accepted_missing: &std::collections::BTreeSet<TaskUid>,
        preloaded_cfg: Option<&ProjectConfig>,
    ) -> Result<ReconcileReport, AppError> {
        self.clear_cached_dependency_snapshot();
        self.cache_complete
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.scan_incomplete
            .store(false, std::sync::atomic::Ordering::Relaxed);
        *self
            .last_incomplete_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = (Vec::new(), Vec::new());
        let Some(scan) = self.backend.scan_for_reconcile(self.reconcile_cursor()?)? else {
            let owned_cfg;
            let cfg = match preloaded_cfg {
                Some(cfg) => cfg,
                None => {
                    owned_cfg = self.backend.load_project()?;
                    &owned_cfg
                }
            };
            let cfg_toml = cfg.render_toml();
            if self.index.cached_project_config(&self.project)?.as_deref()
                != Some(cfg_toml.as_str())
            {
                self.index.cache_project_config(&self.project, &cfg_toml)?;
            }
            let persisted_hw = self.backend.persisted_high_water()?;
            let index_hw = self.index.high_water(&self.project)?;
            let effective_hw = index_hw.max(persisted_hw.unwrap_or(0));
            if effective_hw > index_hw {
                self.index.bump_high_water(&self.project, effective_hw)?;
            }
            if effective_hw > persisted_hw.unwrap_or(0) {
                let max_transferred = self
                    .max_transferred_key_number_for_config(cfg)?
                    .max(self.max_open_transfer_target_key_number_for_config(cfg)?);
                let cached_max = self
                    .index
                    .list_cached_entries(&self.project)?
                    .into_iter()
                    .map(|entry| entry.task.key)
                    .filter(|k| cfg.has_prefix(&k.prefix))
                    .map(|k| k.number)
                    .chain((max_transferred > 0).then_some(max_transferred))
                    .max()
                    .unwrap_or(0);
                let effective_hw = effective_hw.max(cached_max);
                if effective_hw > index_hw {
                    self.index.bump_high_water(&self.project, effective_hw)?;
                }
                self.sync_persisted_high_water_in_reconcile(
                    effective_hw,
                    cached_max,
                    persisted_hw,
                )?;
            }
            self.cache_complete
                .store(true, std::sync::atomic::Ordering::Relaxed);
            return Ok(ReconcileReport::default());
        };
        let (snap, mut parsed, snap_cursor) = match scan {
            ChangeSet::Snapshot {
                snapshot,
                tasks,
                cursor,
            } => (snapshot, tasks, cursor),
            ChangeSet::Delta {
                upserts,
                deletes,
                cursor,
            } => {
                return self.apply_delta(
                    upserts,
                    deletes,
                    Some(cursor),
                    None,
                    now_ms,
                    preloaded_cfg,
                );
            }
            ChangeSet::Partial {
                upserts,
                deletes,
                reason,
            } => {
                return self.apply_delta(
                    upserts,
                    deletes,
                    None,
                    Some(reason),
                    now_ms,
                    preloaded_cfg,
                );
            }
        };
        let owned_cfg;
        let cfg = match preloaded_cfg {
            Some(cfg) => cfg,
            None => {
                owned_cfg = self.backend.load_project()?;
                &owned_cfg
            }
        };
        let cfg_toml = cfg.render_toml();
        if self.backend.snapshots_are_complete_truth() && snap.complete {
            return self.apply_authoritative_snapshot(
                cfg,
                &cfg_toml,
                snap,
                parsed,
                snap_cursor,
                now_ms,
            );
        }
        // Spec §5: the high-water mark is the maximum over the keys LIVE IN
        // THE SNAPSHOT, the stored mark, and quarantined files' keys — not
        // the stored mark alone. Deleting the index takes the stored mark
        // with it, and a first sync from another device never had one, so
        // without this every rebuild starts minting at 1 again and hands out
        // keys that are already on disk. Must run before the outcomes loop:
        // `adopt` mints from this mark.
        let prefix = cfg.prefix.as_str();
        let view = self.index.view(&self.project)?;
        let cached_by_uid: std::collections::BTreeMap<String, CachedTask> = self
            .index
            .list_cached_entries(&self.project)?
            .into_iter()
            .map(|entry| (entry.task.uid.as_str().to_string(), entry))
            .collect();
        let persisted_hw = self.backend.persisted_high_water()?;
        let live_max = self
            .max_snapshot_key_number(cfg, &snap, &parsed)?
            .unwrap_or(0);
        let index_hw = self.index.high_water(&self.project)?;
        let effective_hw = index_hw.max(live_max).max(persisted_hw.unwrap_or(0));
        if effective_hw > index_hw {
            self.index.bump_high_water(&self.project, effective_hw)?;
        }
        if !snap.complete || !snap.unreadable.is_empty() || !snap.unmaterialised.is_empty() {
            self.scan_incomplete
                .store(true, std::sync::atomic::Ordering::Relaxed);
            *self
                .last_incomplete_paths
                .lock()
                .unwrap_or_else(|e| e.into_inner()) =
                (snap.unreadable.clone(), snap.unmaterialised.clone());
        }
        let hierarchy = self.hierarchy_for_cache(snap.complete)?;
        match self.clean_snapshot_status(CleanSnapshotInput {
            snap: &snap,
            parsed: &parsed,
            view: &view,
            cached_by_uid: &cached_by_uid,
            cfg_toml: &cfg_toml,
            snap_cursor: snap_cursor.as_ref(),
            hierarchy: hierarchy.as_ref(),
        })? {
            CleanSnapshotStatus::AlreadyCurrent => {
                self.sync_persisted_high_water_in_reconcile(effective_hw, live_max, persisted_hw)?;
                self.store_cached_dependency_snapshot(snap, parsed);
                return Ok(ReconcileReport::default());
            }
            CleanSnapshotStatus::NeedsMetadataCommit => {
                self.sync_persisted_high_water_in_reconcile(effective_hw, live_max, persisted_hw)?;
                self.index.commit_snapshot(
                    &self.project,
                    SnapshotCommit {
                        clear_pending: false,
                        high_water: None,
                        entries: None,
                        tasks: None,
                        observed_tasks: None,
                        reap_live_paths: None,
                        config_toml: &cfg_toml,
                        cursor: snap_cursor.as_ref(),
                        hierarchy,
                    },
                )?;
                self.store_cached_dependency_snapshot(snap, parsed);
                return Ok(ReconcileReport::default());
            }
            CleanSnapshotStatus::Dirty => {}
        }
        let has_duplicate_uid = {
            let mut seen = std::collections::BTreeSet::new();
            snap.observed
                .iter()
                .filter_map(|o| o.uid.as_ref())
                .any(|u| !seen.insert(u))
        };
        let needs_dep_snapshot = !snap.complete
            || snap.observed.iter().any(|o| o.unsafe_dependency_target)
            || !view.pending_deletions.is_empty()
            || has_duplicate_uid
            || parsed.values().any(|task| !task.depends_on.is_empty());
        let raw_snapshot = needs_dep_snapshot.then(|| (snap.clone(), parsed.clone()));
        let clock = ScanClock {
            now_ms,
            grace_ms: GRACE_MS,
            immediate_deletion,
        };
        let mut outcomes = resolve_identity_accepting(&snap, &view, clock, accepted_missing);
        if force_adopt {
            for o in outcomes.iter_mut() {
                match o {
                    Outcome::PendingAdoption { path } => {
                        *o = Outcome::Adopt { path: path.clone() };
                    }
                    Outcome::PendingCopy { source, path } => {
                        *o = Outcome::Copy {
                            source: source.clone(),
                            path: path.clone(),
                        };
                    }
                    _ => {}
                }
            }
        }

        let mut report = ReconcileReport {
            incomplete_scan: !snap.complete,
            unreadable_paths: snap.unreadable.clone(),
            unmaterialised_paths: snap.unmaterialised.clone(),
            ..Default::default()
        };
        let mut adoption_held = false;
        let mut high_water_warned = false;
        let mut observed_external_adopt = false;
        let mut rewritten: Vec<String> = Vec::new();
        if let Some(Outcome::ScanRejected { reason }) = outcomes
            .iter()
            .find(|o| matches!(o, Outcome::ScanRejected { .. }))
        {
            report.scan_rejected = Some(reason.clone());
            if *reason == RejectReason::SuspectedIncompleteScan {
                let (missing, damaged, total, _) =
                    self.collect_missing_and_damaged(&snap, &view)?;
                report.known_tasks = total;
                report.missing_tasks = missing;
                report.damaged_tasks = damaged;
            }
            if let Some(filter) = &snap.path_filter {
                let observed_uids: std::collections::BTreeSet<&TaskUid> = snap
                    .observed
                    .iter()
                    .filter_map(|o| o.uid.as_ref())
                    .collect();
                let mut forgot_any = false;
                for e in &view.entries {
                    if !observed_uids.contains(&e.uid) && !filter.matches(&e.path) {
                        self.index.forget(&self.project, &e.uid)?;
                        report.filtered += 1;
                        forgot_any = true;
                    }
                }
                for path in view.pending.keys() {
                    if !filter.matches(path) {
                        self.index.clear_pending(&self.project, path)?;
                    }
                }
                for path in self.index.pending_renumbers(&self.project)?.keys() {
                    if !filter.matches(path) {
                        self.index.clear_pending_renumber(&self.project, path)?;
                    }
                }
                if forgot_any {
                    self.sync_persisted_high_water_in_reconcile(
                        effective_hw,
                        live_max,
                        persisted_hw,
                    )?;
                    self.index.cache_project_config(&self.project, &cfg_toml)?;
                    if self.index.cached_hierarchy(&self.project)?.is_some() {
                        self.index.mark_hierarchy_incomplete(&self.project)?;
                    }
                }
            }
            return Ok(report);
        }

        let prefix_migration_open = !matches!(self.open_prefix_migration(), Ok(None));
        let mut entries: Vec<IndexEntry> = Vec::new();
        let mut filtered_uids: std::collections::BTreeSet<TaskUid> =
            std::collections::BTreeSet::new();
        let observed_by_path = |p: &str| snap.observed.iter().find(|o| o.path == p);
        let to_adopt: Vec<String> = if prefix_migration_open {
            Vec::new()
        } else {
            outcomes
                .iter()
                .filter_map(|outcome| match outcome {
                    Outcome::Adopt { path }
                        if observed_by_path(path)
                            .and_then(|o| o.uid.as_ref())
                            .is_none() =>
                    {
                        Some(path.clone())
                    }
                    Outcome::Copy { path, .. } => Some(path.clone()),
                    _ => None,
                })
                .collect()
        };
        self.record_before_reconcile(&to_adopt);

        // Tasks the scan didn't observe (`PendingDeletion`, or an unreadable or
        // unmaterialised `Unchanged` task) still have to survive the
        // `cache_tasks` replace below, or a task in its grace period or
        // temporarily unreadable would vanish from `list()`.
        for outcome in &outcomes {
            match outcome {
                Outcome::PendingAdoption { path } => {
                    report.pending_adoption += 1;
                    if let Some(o) = observed_by_path(path) {
                        self.index
                            .mark_pending(&self.project, path, &o.revision, now_ms)?;
                    }
                }
                Outcome::Adopt { path } => {
                    let adopted = match observed_by_path(path).and_then(|o| o.uid.clone()) {
                        // The observed file already carries a valid uid — the index
                        // just doesn't recognise it (e.g. right after `clear_index`).
                        // Register the existing identity as-is: `self.adopt` calls
                        // `Backend::adopt`, which unconditionally stamps a FRESH uid,
                        // and would otherwise mint a new identity for every task on
                        // the vault on every rebuild.
                        Some(uid) => {
                            if let Some(o) = observed_by_path(path) {
                                entries.push(IndexEntry {
                                    uid,
                                    path: path.clone(),
                                    revision: o.revision.clone(),
                                    first_seen_ms: now_ms,
                                });
                            }
                            true
                        }
                        None if prefix_migration_open => {
                            report.pending_adoption += 1;
                            false
                        }
                        None => {
                            let outcome = self.adopt(
                                path,
                                now_ms,
                                &mut entries,
                                &mut parsed,
                                None,
                                &mut report,
                                &mut high_water_warned,
                            )?;
                            match outcome {
                                AdoptOutcome::Written => {
                                    rewritten.push(path.clone());
                                    true
                                }
                                AdoptOutcome::ObservedExisting => {
                                    observed_external_adopt = true;
                                    true
                                }
                                AdoptOutcome::Held => false,
                            }
                        }
                    };
                    if !adopted {
                        adoption_held = true;
                        report.held_adoptions += 1;
                    }
                    if adopted {
                        report.adopted += 1;
                        // The pending row must survive any failed adoption attempt.
                        // Clear the pending-adoption record for this path. Paths, unlike
                        // uids, are reused — delete a file and create another at the same
                        // name and a stale `since_ms` would let the newcomer adopt with no
                        // grace period at all. Same bug class as `clear_pending_deletion`,
                        // on the adoption side.
                        self.index.clear_pending(&self.project, path)?;
                    }
                }
                Outcome::Update { uid, path } => {
                    report.updated += 1;
                    // Reclaiming a uid MUST clear any pending-deletion record for it.
                    // Otherwise a task that vanishes, returns, then vanishes again is
                    // deleted immediately next scan: the stale timestamp is already
                    // older than the grace period, so guard 3 never fires.
                    // `resolve_identity` cannot do this itself — it is pure and holds
                    // only an immutable `&IndexView`.
                    if view.pending_deletions.contains_key(uid) {
                        self.index.clear_pending_deletion(&self.project, uid)?;
                    }
                    if let Some(o) = observed_by_path(path) {
                        entries.push(IndexEntry {
                            uid: uid.clone(),
                            path: path.clone(),
                            revision: o.revision.clone(),
                            first_seen_ms: now_ms,
                        });
                    }
                }
                Outcome::Rename { uid, to } => {
                    report.renamed += 1;
                    if view.pending_deletions.contains_key(uid) {
                        self.index.clear_pending_deletion(&self.project, uid)?;
                    }
                    if let Some(o) = observed_by_path(to) {
                        entries.push(IndexEntry {
                            uid: uid.clone(),
                            path: to.clone(),
                            revision: o.revision.clone(),
                            first_seen_ms: now_ms,
                        });
                    }
                }
                Outcome::PendingCopy { source, path } => {
                    report.pending_adoption += 1;
                    if let Some(o) = observed_by_path(path) {
                        self.index
                            .mark_pending(&self.project, path, &o.revision, now_ms)?;
                    }
                    // Drop it from the parsed set for as long as it is
                    // pending. Its uid still belongs to the file it was
                    // copied from, and both the `entries` and `tasks` tables
                    // are keyed on `(project, uid)` — caching it here would
                    // overwrite the original with the copy rather than show
                    // both.
                    parsed.remove(path);
                    let recorded = view.entries.iter().find(|entry| &entry.uid == source);
                    let original = snap
                        .observed
                        .iter()
                        .filter(|o| o.uid.as_ref() == Some(source))
                        .map(|o| &o.path)
                        .min_by_key(|p| (recorded.is_none_or(|entry| entry.path != **p), *p));
                    if let Some(original) = original {
                        self.warn(pending_copy_warning(path, original));
                    }
                }
                Outcome::Copy { source, path } if prefix_migration_open => {
                    adoption_held = true;
                    report.pending_adoption += 1;
                    parsed.remove(path);
                    let _ = source;
                }
                Outcome::Copy { source, path } => {
                    // A file that silently lost its identity must say so.
                    // This is the only path that hands a file a uid it did
                    // not have before, and it is not the renumber path, so
                    // `renumbered_from` never gets written here — without
                    // this the copy carries no breadcrumb at all.
                    let outcome = self.adopt(
                        path,
                        now_ms,
                        &mut entries,
                        &mut parsed,
                        Some(source),
                        &mut report,
                        &mut high_water_warned,
                    )?;
                    let adopted = match outcome {
                        AdoptOutcome::Written => {
                            rewritten.push(path.clone());
                            true
                        }
                        AdoptOutcome::ObservedExisting => {
                            observed_external_adopt = true;
                            true
                        }
                        AdoptOutcome::Held => false,
                    };
                    if !adopted {
                        parsed.remove(path);
                        adoption_held = true;
                        report.held_adoptions += 1;
                    }
                    if adopted {
                        report.copies += 1;
                        // The pending row must survive any failed adoption attempt.
                        // Same reason `Adopt` clears it: this path's pending
                        // record has served its purpose, and paths are reused. A
                        // stale row would grant whatever file appears here next
                        // an adoption with no grace period at all.
                        self.index.clear_pending(&self.project, path)?;
                    }
                }
                Outcome::PendingDeletion { uid } => {
                    report.pending_deletion += 1;
                    self.index
                        .mark_pending_deletion(&self.project, uid, now_ms)?;
                    if let Some(e) = view.entries.iter().find(|e| &e.uid == uid) {
                        entries.push(e.clone());
                    }
                }
                Outcome::Unchanged { uid } => {
                    if view.pending_deletions.contains_key(uid) {
                        self.index.clear_pending_deletion(&self.project, uid)?;
                    }
                    if let Some(e) = view.entries.iter().find(|e| &e.uid == uid) {
                        entries.push(e.clone());
                    }
                }
                Outcome::Delete { uid } => {
                    report.deleted += 1;
                    // A confirmed deletion must retire its `pending_deletions`
                    // row, not just leave it stale: `carry_absent_tasks`
                    // (see below, and `refresh_cache`) trusts that table as
                    // "still mid grace period" — an uncleared row would let a
                    // just-deleted task get silently resurrected into the
                    // cache by nothing more than an unrelated later write.
                    self.index.clear_pending_deletion(&self.project, uid)?;
                }
                Outcome::Filtered { uid } => {
                    report.filtered += 1;
                    filtered_uids.insert(uid.clone());
                    if view.pending_deletions.contains_key(uid) {
                        self.index.clear_pending_deletion(&self.project, uid)?;
                    }
                }
                Outcome::ScanRejected { .. } => unreachable!("handled above"),
            }
        }

        if let Some(filter) = &snap.path_filter {
            for path in view.pending.keys() {
                if !filter.matches(path) {
                    self.index.clear_pending(&self.project, path)?;
                }
            }
            for path in self.index.pending_renumbers(&self.project)?.keys() {
                if !filter.matches(path) {
                    self.index.clear_pending_renumber(&self.project, path)?;
                }
            }
        }

        let shown = self.free_shown_keys(&parsed, prefix)?;
        let resolved = self.resolve_duplicates(&mut parsed, prefix, &shown)?;
        self.report_unsettled(&resolved);
        let renumbered = if prefix_migration_open {
            Vec::new()
        } else {
            self.apply_renumbers(
                now_ms,
                &snap,
                &resolved,
                &parsed,
                &mut entries,
                &mut report,
                &mut high_water_warned,
            )?
        };
        self.keep_shown_keys(&resolved, &renumbered, snap.complete, &filtered_uids)?;
        rewritten.extend(renumbered);
        self.record_rewritten(&rewritten);
        if !resolved.refused() && !high_water_warned {
            let final_hw = self.index.high_water(&self.project)?.max(effective_hw);
            self.sync_persisted_high_water_in_reconcile(final_hw, live_max, persisted_hw)?;
        }
        *self.held_writes.lock().unwrap_or_else(|e| e.into_inner()) = report.held_writes.clone();
        if warn_held_writes && let Some(warning) = format_held_writes_warning(&report.held_writes) {
            self.warn(warning);
        }

        let entries_changed = !entries_match(&view.entries, &entries);
        // `apply` replaces `entries` wholesale, so any uid it just dropped
        // leaves its pending-deletion row behind with nothing left to reap
        // it. Read AFTER `apply` for exactly that reason.
        let live_paths: std::collections::BTreeSet<String> =
            snap.observed.iter().map(|o| o.path.clone()).collect();
        // Cache the parsed content so every later read is a SQL query, never a
        // file read (spec §3). The scan already parsed these — this is free.
        // Runs AFTER the outcomes loop and the reap above so it sees this
        // pass's own mark_pending_deletion/clear_pending_deletion calls.
        let observed_uids: std::collections::BTreeSet<&str> = snap
            .observed
            .iter()
            .filter_map(|o| o.uid.as_ref().map(TaskUid::as_str))
            .collect();
        let observed_tasks: std::collections::BTreeSet<TaskUid> =
            parsed.values().map(|task| task.uid.clone()).collect();
        let (cached, hidden) = self.assemble_cache(
            snap.complete,
            parsed,
            &observed_uids,
            &filtered_uids,
            cached_by_uid.values().map(|entry| &entry.task),
        )?;
        report.held_from_list += hidden.len();
        for notice in hidden {
            self.warn(notice);
        }
        let cache_changed = !cache_matches(
            cached.len(),
            cached.iter(),
            &cached_by_uid,
            Some(&observed_tasks),
        );
        // A backend that can resume incrementally hands back a cursor even
        // on the snapshot path (a stale or lost cursor falling back to a
        // full resync, or a first-ever scan) — store it, or every reconcile
        // after this one asks from zero again and gets a full snapshot
        // forever, having gained nothing from the resync it just paid for.
        // `backend-markdown` always returns `None` here, so this is a no-op
        // for it. Last, mirroring `apply_delta`: a failure before this line
        // just repeats the same (idempotent) snapshot next time.
        // A refused pass holds the cursor for `apply_delta`'s reason at the
        // matching guard below; the next scan asks from zero and warns again.
        // A held adoption is the third such pass: its file is still unstamped.
        let cursor = if !resolved.refused() && !adoption_held {
            snap_cursor.as_ref()
        } else {
            None
        };
        self.index.commit_snapshot(
            &self.project,
            SnapshotCommit {
                clear_pending: false,
                high_water: None,
                entries: entries_changed.then_some(entries.as_slice()),
                tasks: cache_changed.then_some(cached.as_slice()),
                observed_tasks: Some(&observed_tasks),
                // An incomplete scan is not evidence a path is gone, so the
                // path-keyed tables keep their rows until a whole-scan view says
                // otherwise. Same reasoning as §5 guard 1 for deletions.
                reap_live_paths: snap.complete.then_some(&live_paths),
                config_toml: &cfg_toml,
                cursor,
                hierarchy: self.hierarchy_for_cache(snap.complete && report.held_from_list == 0)?,
            },
        )?;
        if rewritten.is_empty()
            && !observed_external_adopt
            && report.scan_rejected.is_none()
            && let Some((snap, tasks)) = raw_snapshot
        {
            self.store_cached_dependency_snapshot(snap, tasks);
        }
        Ok(report)
    }

    fn apply_authoritative_snapshot(
        &self,
        cfg: &ProjectConfig,
        cfg_toml: &str,
        snap: Snapshot,
        mut parsed: std::collections::BTreeMap<String, Task>,
        snap_cursor: Option<Cursor>,
        now_ms: i64,
    ) -> Result<ReconcileReport, AppError> {
        let persisted_hw = self.backend.persisted_high_water()?;
        let max_transferred = self
            .max_transferred_key_number_for_config(cfg)?
            .max(self.max_open_transfer_target_key_number_for_config(cfg)?);
        let live_max = parsed
            .values()
            .map(|t| &t.key)
            .filter(|k| cfg.has_prefix(&k.prefix))
            .map(|k| k.number)
            .chain((max_transferred > 0).then_some(max_transferred))
            .max()
            .unwrap_or(0);
        let index_hw = self.index.high_water(&self.project)?;
        let floor_hw = max_transferred.max(persisted_hw.unwrap_or(0));
        if floor_hw > index_hw {
            self.index.bump_high_water(&self.project, floor_hw)?;
        }
        let view = self.index.view(&self.project)?;
        let cached_by_uid: std::collections::BTreeMap<String, CachedTask> = self
            .index
            .list_cached_entries(&self.project)?
            .into_iter()
            .map(|entry| (entry.task.uid.as_str().to_string(), entry))
            .collect();
        if snapshot_matches_index(&snap, &view)
            && view.pending.is_empty()
            && view.pending_deletions.is_empty()
            && self.index.pending_renumbers(&self.project)?.is_empty()
            && cache_matches(parsed.len(), parsed.values(), &cached_by_uid, None)
        {
            let effective_hw = index_hw.max(floor_hw).max(live_max);
            if effective_hw > index_hw.max(floor_hw) {
                self.index.bump_high_water(&self.project, effective_hw)?;
            }
            self.sync_persisted_high_water_in_reconcile(effective_hw, live_max, persisted_hw)?;
            let hierarchy = self.hierarchy_for_cache(snap.complete)?;
            if self.index.cached_project_config(&self.project)?.as_deref() != Some(cfg_toml)
                || self.index.cursor(&self.project)? != snap_cursor
                || self.index.cached_hierarchy(&self.project)? != hierarchy
            {
                self.index.commit_snapshot(
                    &self.project,
                    SnapshotCommit {
                        clear_pending: false,
                        high_water: None,
                        entries: None,
                        tasks: None,
                        observed_tasks: None,
                        reap_live_paths: None,
                        config_toml: cfg_toml,
                        cursor: snap_cursor.as_ref(),
                        hierarchy,
                    },
                )?;
            }
            self.cache_complete
                .store(true, std::sync::atomic::Ordering::Relaxed);
            return Ok(ReconcileReport::default());
        }

        let known: std::collections::BTreeMap<TaskUid, i64> = view
            .entries
            .iter()
            .map(|e| (e.uid.clone(), e.first_seen_ms))
            .collect();
        let observed_uids: std::collections::BTreeSet<TaskUid> =
            parsed.values().map(|t| t.uid.clone()).collect();
        let mut report = ReconcileReport::default();
        for uid in &observed_uids {
            if known.contains_key(uid) {
                report.updated += 1;
            } else {
                report.adopted += 1;
            }
        }
        report.deleted = known
            .keys()
            .filter(|uid| !observed_uids.contains(*uid))
            .count();

        let is_snapshot_digest = snap_cursor.as_ref().is_some_and(Cursor::is_snapshot_digest);
        let keeps_key = |task: &Task| {
            is_snapshot_digest
                && cached_by_uid
                    .get(task.uid.as_str())
                    .is_some_and(|cached| cached.task.key == task.key)
        };
        let resolved = self.resolve_duplicates_preserving(
            &mut parsed,
            &cfg.prefix,
            &Default::default(),
            keeps_key,
        )?;
        self.report_unsettled(&resolved);
        for group in &resolved.unresolved {
            if group
                .members
                .first()
                .is_some_and(|member| keeps_key(&member.task))
            {
                let dropped = group.members[1..]
                    .iter()
                    .map(|member| member.path.as_str())
                    .collect();
                self.hold_back_rows(
                    &mut parsed,
                    &dropped,
                    group.floor,
                    &mut report.held_from_list,
                );
            }
        }
        let mut updated_revs: std::collections::BTreeMap<TaskUid, Revision> =
            std::collections::BTreeMap::new();
        let mut renumbered_keys: Vec<TaskKey> = Vec::new();
        let mut high_water_warned = false;
        if !resolved.changes.is_empty() && !self.backend.capabilities().supports(Capability::Edit) {
            let dropped: std::collections::BTreeSet<&str> =
                resolved.changes.iter().map(|c| c.path.as_str()).collect();
            self.hold_back_readonly_rows(&mut parsed, &dropped, &mut report.held_from_list);
        } else {
            for (i, change) in resolved.changes.iter().enumerate() {
                let Some(task) = parsed.get_mut(&change.path) else {
                    continue;
                };
                match self.backend.allocate_key_number(cfg.prefix.clone()) {
                    Ok(Some(n)) => {
                        task.key = TaskKey::new(cfg.prefix.clone(), n);
                    }
                    Ok(None) => {}
                    Err(BackendError::KeySpaceExhausted) => {
                        let dropped: std::collections::BTreeSet<&str> = resolved.changes[i..]
                            .iter()
                            .map(|c| c.path.as_str())
                            .collect();
                        self.hold_back_rows(
                            &mut parsed,
                            &dropped,
                            u32::MAX,
                            &mut report.held_from_list,
                        );
                        break;
                    }
                    Err(err) => return Err(wrap_refresh_error(renumbered_keys, err.into())),
                }
                let rev = self
                    .backend
                    .put(
                        task.clone(),
                        Some(change.on_disk.clone()),
                        PutOptions::default(),
                    )
                    .map_err(|err| wrap_refresh_error(renumbered_keys.clone(), err.into()))?;
                renumbered_keys.push(task.key.clone());
                self.persist_high_water_after_write(task.key.number, &mut high_water_warned);
                self.index
                    .bump_high_water(&self.project, task.key.number)
                    .map_err(|err| wrap_refresh_error(renumbered_keys.clone(), err.into()))?;
                updated_revs.insert(task.uid.clone(), rev);
                report.renumbered += 1;
            }
        }

        let entries: Vec<IndexEntry> = parsed
            .iter()
            .map(|(path, task)| IndexEntry {
                uid: task.uid.clone(),
                path: path.clone(),
                revision: updated_revs
                    .get(&task.uid)
                    .cloned()
                    .unwrap_or_else(|| revision(task)),
                first_seen_ms: known.get(&task.uid).copied().unwrap_or(now_ms),
            })
            .collect();
        let (cached, hidden) = self
            .assemble_cache(
                false,
                parsed,
                &std::collections::BTreeSet::new(),
                &std::collections::BTreeSet::new(),
                std::iter::empty(),
            )
            .map_err(|err| wrap_refresh_error(renumbered_keys.clone(), err))?;
        report.held_from_list += hidden.len();
        for notice in hidden {
            self.warn(notice);
        }
        let high_water = if resolved.refused() {
            None
        } else {
            cached
                .iter()
                .filter(|t| cfg.has_prefix(&t.key.prefix))
                .map(|t| t.key.number)
                .chain((floor_hw > 0).then_some(floor_hw))
                .max()
        };
        if !resolved.refused() && report.held_from_list == 0 && !high_water_warned {
            let final_hw = self
                .index
                .high_water(&self.project)
                .map_err(|err| wrap_refresh_error(renumbered_keys.clone(), err.into()))?
                .max(high_water.unwrap_or(0));
            self.sync_persisted_high_water_in_reconcile(final_hw, live_max, persisted_hw)
                .map_err(|err| wrap_refresh_error(renumbered_keys.clone(), err))?;
        }
        let cursor = if !resolved.refused() && report.held_from_list == 0 {
            snap_cursor.as_ref()
        } else {
            None
        };
        let hierarchy = self
            .hierarchy_for_cache(snap.complete && report.held_from_list == 0)
            .map_err(|err| wrap_refresh_error(renumbered_keys.clone(), err))?;
        self.index
            .commit_snapshot(
                &self.project,
                SnapshotCommit {
                    clear_pending: true,
                    high_water,
                    entries: Some(&entries),
                    tasks: Some(&cached),
                    observed_tasks: None,
                    reap_live_paths: None,
                    config_toml: cfg_toml,
                    cursor,
                    hierarchy,
                },
            )
            .map_err(|err| wrap_refresh_error(renumbered_keys, err.into()))?;
        self.cache_complete.store(
            !resolved.refused() && report.held_from_list == 0,
            std::sync::atomic::Ordering::Relaxed,
        );
        Ok(report)
    }

    /// A delta is authoritative. The adoption and deletion grace periods exist
    /// because a filesystem is ambiguous — a missing file might be deleted or
    /// might be a sync tool mid-flight. A backend that tells you what changed
    /// has no such ambiguity, so none of that machinery applies.
    fn apply_delta(
        &self,
        upserts: Vec<Task>,
        deletes: Vec<TaskUid>,
        cursor: Option<Cursor>,
        partial_reason: Option<Option<String>>,
        now_ms: i64,
        preloaded_cfg: Option<&ProjectConfig>,
    ) -> Result<ReconcileReport, AppError> {
        let is_partial = partial_reason.is_some();
        let owned_cfg;
        let cfg = match preloaded_cfg {
            Some(cfg) => cfg,
            None => {
                owned_cfg = self.backend.load_project()?;
                &owned_cfg
            }
        };
        let cfg_toml = cfg.render_toml();
        let prefix = cfg.prefix.as_str();
        let persisted_hw = self.backend.persisted_high_water()?;
        let max_transferred = self
            .max_transferred_key_number_for_config(cfg)?
            .max(self.max_open_transfer_target_key_number_for_config(cfg)?);
        let floor_hw = max_transferred.max(persisted_hw.unwrap_or(0));
        if floor_hw > 0 {
            self.index.bump_high_water(&self.project, floor_hw)?;
        }
        if !is_partial
            && upserts.is_empty()
            && deletes.is_empty()
            && let Some(cursor) = cursor.as_ref()
        {
            let final_hw = self.index.high_water(&self.project)?.max(floor_hw);
            if !self.backend.is_remote()
                && final_hw > 0
                && !persisted_hw.is_some_and(|p| p >= final_hw)
            {
                let cached_max = self
                    .index
                    .list_cached_entries(&self.project)?
                    .into_iter()
                    .map(|entry| entry.task.key)
                    .filter(|k| cfg.has_prefix(&k.prefix))
                    .map(|k| k.number)
                    .chain((max_transferred > 0).then_some(max_transferred))
                    .max()
                    .unwrap_or(0);
                let effective_hw = final_hw.max(cached_max);
                if effective_hw > final_hw {
                    self.index.bump_high_water(&self.project, effective_hw)?;
                }
                self.sync_persisted_high_water_in_reconcile(
                    effective_hw,
                    cached_max,
                    persisted_hw,
                )?;
            }
            let hierarchy = self.hierarchy_for_cache(true)?;
            let needs_commit = self.index.cached_project_config(&self.project)?.as_deref()
                != Some(cfg_toml.as_str())
                || self.index.cursor(&self.project)?.as_ref() != Some(cursor)
                || self.index.cached_hierarchy(&self.project)? != hierarchy
                || !self.index.view(&self.project)?.pending_deletions.is_empty();
            if needs_commit {
                self.index.commit_delta(
                    &self.project,
                    DeltaCommit {
                        deletes: &[],
                        settled_renumbers: &[],
                        high_water: None,
                        clear_pending_deletions: &[],
                        entries: &[],
                        forget_tasks: &[],
                        upsert_tasks: &[],
                        config_toml: &cfg_toml,
                        cursor: Some(cursor),
                        hierarchy,
                    },
                )?;
            }
            self.cache_complete.store(
                self.backend.has_authoritative_snapshots(),
                std::sync::atomic::Ordering::Relaxed,
            );
            return Ok(ReconcileReport::default());
        }
        let mut high_water_warned = false;
        let mut report = ReconcileReport {
            deleted: deletes.len(),
            incomplete_scan: is_partial,
            partial_reason: partial_reason.flatten(),
            ..Default::default()
        };
        if is_partial {
            self.scan_incomplete
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }

        // §5's duplicate-key sweep, reused rather than reimplemented (the
        // snapshot path's `cache_tasks` enforces the same `tasks_unique_key`
        // constraint, and `assemble_cache`'s comment already names the
        // stakes: "letting it through kills every command in the project,
        // `ls` included"). Two upserts in the same delta can legitimately
        // share a key — independent devices minting the same next-available
        // number before syncing — so this has to run before either lands in
        // the cache. Unlike the snapshot path there is no grace period to
        // wait out: the delta already told us this happened, authoritatively,
        // so the loser is renumbered and written back immediately rather than
        // queued in `pending_renumbers`.
        let mut parsed: std::collections::BTreeMap<String, Task> = upserts
            .into_iter()
            .map(|t| (t.uid.as_str().to_string(), t))
            .collect();
        let delivered: Vec<TaskUid> = parsed.values().map(|t| t.uid.clone()).collect();
        let resolved = self.resolve_duplicates(&mut parsed, prefix, &Default::default())?;
        self.report_unsettled(&resolved);

        // Counted before anything is written, so the whole batch fits or none of
        // it runs: at the ceiling a later mint would otherwise fail with earlier
        // renumbers already persisted.
        // Exclude UIDs deleted or re-upserted in this delta so commit_delta's deferred deletes
        // and key swaps do not collide against stale pre-delta index rows.
        let deleted_uids: std::collections::BTreeSet<&str> =
            deletes.iter().map(TaskUid::as_str).collect();
        let mut colliding: Vec<String> = Vec::new();
        for (id, task) in parsed.iter() {
            let Some(existing) = self.index.find_by_key(&self.project, &task.key)? else {
                continue;
            };
            let vacated = deleted_uids.contains(existing.uid.as_str())
                || parsed
                    .get(&existing.uid)
                    .is_some_and(|other| other.key != task.key);
            if existing.uid != task.uid.as_str() && !vacated {
                colliding.push(id.clone());
            }
        }
        // `resolve_collisions`'s floor, read after resolution so the losers'
        // fresh numbers are already in it.
        let floor = self.index.high_water(&self.project)?.max(
            parsed
                .values()
                .map(|t| t.key.number)
                .max()
                .unwrap_or_default(),
        );
        let needed = colliding.len() as u64;
        let can_renumber = self.backend.capabilities().supports(Capability::Edit);
        let readonly_held =
            !can_renumber && (!colliding.is_empty() || !resolved.changes.is_empty());
        let held_back = needed > u64::from(u32::MAX - floor) || readonly_held;

        let mut renumbered_keys: Vec<TaskKey> = Vec::new();
        if held_back {
            // A held row has to leave `parsed`, not merely keep its key: this
            // arm hands `assemble_cache` an empty `previously_cached`, so the
            // resident holding the key is never a candidate and the survivor
            // would reach `cache_upsert_tasks` and abort on `tasks_unique_key`.
            // The renumbered rows go too — their files still carry the old key
            // on disk, so caching the new one would show a key the file never
            // received.
            let mut dropped: std::collections::BTreeSet<String> =
                colliding.iter().cloned().collect();
            dropped.extend(resolved.changes.iter().map(|c| c.path.clone()));
            for id in &dropped {
                if let Some(task) = parsed.remove(id) {
                    if readonly_held {
                        self.warn(readonly_duplicate_warning(&task.title));
                    } else {
                        self.warn(held_back_warning(floor, needed, &task.title));
                    }
                    report.held_from_list += 1;
                }
            }
        } else {
            let mut next = floor;
            let mut remote_exhausted = false;
            for (i, change) in resolved.changes.iter().enumerate() {
                let Some(task) = parsed.get_mut(&change.path) else {
                    continue;
                };
                match self.backend.allocate_key_number(prefix.to_string()) {
                    Ok(Some(n)) => {
                        task.key = TaskKey::new(prefix.to_string(), n);
                    }
                    Ok(None) => {}
                    Err(BackendError::KeySpaceExhausted) => {
                        let mut dropped: std::collections::BTreeSet<&str> = resolved.changes[i..]
                            .iter()
                            .map(|c| c.path.as_str())
                            .collect();
                        dropped.extend(colliding.iter().map(String::as_str));
                        self.hold_back_rows(
                            &mut parsed,
                            &dropped,
                            u32::MAX,
                            &mut report.held_from_list,
                        );
                        remote_exhausted = true;
                        break;
                    }
                    Err(err) => return Err(wrap_refresh_error(renumbered_keys, err.into())),
                }
                self.backend
                    .put(
                        task.clone(),
                        Some(change.on_disk.clone()),
                        PutOptions::default(),
                    )
                    .map_err(|err| wrap_refresh_error(renumbered_keys.clone(), err.into()))?;
                renumbered_keys.push(task.key.clone());
                self.persist_high_water_after_write(task.key.number, &mut high_water_warned);
                self.index
                    .bump_high_water(&self.project, task.key.number)
                    .map_err(|err| wrap_refresh_error(renumbered_keys.clone(), err.into()))?;
                next = next.max(task.key.number);
                report.renumbered += 1;
            }
            // A duplicate can also arrive one upsert at a time: this task's key
            // may collide with a DIFFERENT uid the cache already holds from an
            // earlier delta — `resolve_duplicates` only sees this batch, so it
            // cannot catch that. Renumber only the incoming task: it is the one
            // task in this collision we have a full, real record for (fresh from
            // the backend); the already-cached task is only a display summary,
            // not enough to safely rewrite without risking real data loss.
            if !remote_exhausted {
                for (i, id) in colliding.iter().enumerate() {
                    let Some(task) = parsed.get_mut(id) else {
                        continue;
                    };
                    let on_disk = revision(task);
                    next = match self.mint_next(prefix, next) {
                        Ok(n) => n,
                        Err(AppError::KeySpaceExhausted { exhausted, .. }) => {
                            let dropped: std::collections::BTreeSet<&str> =
                                colliding[i..].iter().map(String::as_str).collect();
                            self.hold_back_rows(
                                &mut parsed,
                                &dropped,
                                exhausted,
                                &mut report.held_from_list,
                            );
                            break;
                        }
                        Err(err) => return Err(wrap_refresh_error(renumbered_keys, err)),
                    };
                    task.renumbered_from = Some(task.key.clone());
                    task.key = TaskKey::new(prefix.to_string(), next);
                    self.backend
                        .put(task.clone(), Some(on_disk), PutOptions::default())
                        .map_err(|err| wrap_refresh_error(renumbered_keys.clone(), err.into()))?;
                    renumbered_keys.push(task.key.clone());
                    self.persist_high_water_after_write(next, &mut high_water_warned);
                    self.index
                        .bump_high_water(&self.project, next)
                        .map_err(|err| wrap_refresh_error(renumbered_keys.clone(), err.into()))?;
                    report.renumbered += 1;
                }
            }
        }

        // Outside both arms: a row the hold did not name still reaches the
        // cache, and a mark below its key hands the same number out again. A
        // refused pass is the exception — it held its cursor to retry, so it
        // must leave the mark exactly where it found it or the ceiling it
        // reported becomes permanent.
        let high_water = if resolved.refused() {
            None
        } else {
            parsed
                .values()
                .filter(|t| cfg.has_prefix(&t.key.prefix))
                .map(|t| t.key.number)
                .chain((floor_hw > 0).then_some(floor_hw))
                .max()
        };

        // Read before commit_delta mutates entries, or every upsert would already look known.
        let known: std::collections::BTreeSet<TaskUid> = self
            .index
            .view(&self.project)
            .map_err(|err| wrap_refresh_error(renumbered_keys.clone(), err.into()))?
            .entries
            .into_iter()
            .map(|e| e.uid)
            .collect();
        for t in parsed.values() {
            if known.contains(&t.uid) {
                report.updated += 1;
            } else {
                report.adopted += 1;
            }
        }
        let clear_pending_deletions: Vec<TaskUid> =
            parsed.values().map(|t| t.uid.clone()).collect();

        let entries: Vec<IndexEntry> = parsed
            .values()
            .map(|t| IndexEntry {
                uid: t.uid.clone(),
                path: t.uid.as_str().to_string(),
                revision: revision(t),
                first_seen_ms: now_ms,
            })
            .collect();

        // Through `assemble_cache`, the same final uniqueness sweep the
        // snapshot path gets, rather than a second copy of it: a row that
        // would violate a `tasks` UNIQUE constraint is dropped and reported,
        // because "letting it through kills every command in the project, `ls`
        // included". Nothing is carried in from the previous cache — a delta
        // says what changed and the rest of the cache is left standing — so
        // the `complete` flag and the observed-uid set have nothing to gate
        // and are passed at their most conservative.
        let (swept, hidden) = self
            .assemble_cache(
                false,
                parsed,
                &std::collections::BTreeSet::new(),
                &std::collections::BTreeSet::new(),
                std::iter::empty(),
            )
            .map_err(|err| wrap_refresh_error(renumbered_keys.clone(), err))?;
        report.held_from_list += hidden.len();
        for notice in hidden {
            self.warn(notice);
        }
        // `cache_upsert_tasks` only ever upserts, so a row this pass held back
        // would stay listed from an earlier pass under a key its file no
        // longer carries, while the warning says it is gone.
        let kept: std::collections::BTreeSet<&TaskUid> = swept.iter().map(|t| &t.uid).collect();
        let forget: Vec<TaskUid> = delivered
            .iter()
            .filter(|uid| !kept.contains(uid))
            .cloned()
            .collect();
        // Advancing over a pass that held rows would consume the delta: the next
        // scan returns nothing and the row is silently missing from then on.
        let next_cursor =
            if !is_partial && !held_back && !resolved.refused() && report.held_from_list == 0 {
                cursor.as_ref()
            } else {
                None
            };
        let hierarchy = self
            .hierarchy_for_cache(
                !is_partial && !held_back && !resolved.refused() && report.held_from_list == 0,
            )
            .map_err(|err| wrap_refresh_error(renumbered_keys.clone(), err))?;
        self.index
            .commit_delta(
                &self.project,
                DeltaCommit {
                    deletes: &deletes,
                    settled_renumbers: &resolved.settled,
                    high_water,
                    clear_pending_deletions: &clear_pending_deletions,
                    entries: &entries,
                    forget_tasks: &forget,
                    upsert_tasks: &swept,
                    config_toml: &cfg_toml,
                    cursor: next_cursor,
                    hierarchy,
                },
            )
            .map_err(|err| wrap_refresh_error(renumbered_keys.clone(), err.into()))?;
        if !is_partial
            && !held_back
            && !resolved.refused()
            && report.held_from_list == 0
            && !high_water_warned
        {
            let live_max = swept
                .iter()
                .filter(|t| cfg.has_prefix(&t.key.prefix))
                .map(|t| t.key.number)
                .chain((max_transferred > 0).then_some(max_transferred))
                .max()
                .unwrap_or(0);
            let final_hw = self
                .index
                .high_water(&self.project)
                .map_err(|err| wrap_refresh_error(renumbered_keys.clone(), err.into()))?
                .max(high_water.unwrap_or(0));
            self.sync_persisted_high_water_in_reconcile(final_hw, live_max, persisted_hw)
                .map_err(|err| wrap_refresh_error(renumbered_keys, err))?;
        }
        self.cache_complete.store(
            !is_partial
                && self.backend.has_authoritative_snapshots()
                && !held_back
                && !resolved.refused()
                && report.held_from_list == 0,
            std::sync::atomic::Ordering::Relaxed,
        );
        Ok(report)
    }

    /// Resolves everything that would violate a `tasks` uniqueness
    /// constraint, in `parsed`, before either cache-filling path can hand it
    /// to `cache_tasks`: one path per uid first, then one path per key.
    ///
    /// This is the single copy of that rule. `reconcile_with` and
    /// `refresh_cache` used to be two hand-maintained copies of it that
    /// disagreed — about the `complete` gate and about identity — and each
    /// disagreement was its own critical regression: a duplicate key killed
    /// every read, and a `cp -p` of any note made every mutating command
    /// exit 1 after its write had already landed.
    pub(crate) fn resolve_duplicates(
        &self,
        parsed: &mut std::collections::BTreeMap<String, Task>,
        prefix: &str,
        shown: &std::collections::BTreeMap<TaskUid, u32>,
    ) -> Result<DuplicateResolution, AppError> {
        self.resolve_duplicates_preserving(parsed, prefix, shown, |_| false)
    }

    fn resolve_duplicates_preserving(
        &self,
        parsed: &mut std::collections::BTreeMap<String, Task>,
        prefix: &str,
        shown: &std::collections::BTreeMap<TaskUid, u32>,
        keep: impl Fn(&Task) -> bool,
    ) -> Result<DuplicateResolution, AppError> {
        // One live path per uid, chosen exactly as `resolve_identity`
        // chooses: the path the index already records for that uid keeps it
        // (that is the `Update` arm), and only when the index records
        // neither does the lexicographically smallest path win (the
        // `Adopt`-then-`Copy` arms, which classify in path order). Picking
        // differently here would make a bare refresh disagree with the next
        // reconcile about which file is the copy, and the two would fight
        // over the row on alternate commands.
        let recorded: std::collections::BTreeMap<TaskUid, String> = self
            .index
            .view(&self.project)?
            .entries
            .into_iter()
            .map(|e| (e.uid, e.path))
            .collect();
        let mut by_uid: std::collections::BTreeMap<&TaskUid, Vec<&String>> =
            std::collections::BTreeMap::new();
        for (path, task) in parsed.iter() {
            by_uid.entry(&task.uid).or_default().push(path);
        }
        let mut copies: Vec<DuplicateCopy> = Vec::new();
        for (uid, paths) in by_uid {
            if paths.len() < 2 {
                continue;
            }
            let keeper = recorded
                .get(uid)
                .filter(|p| paths.contains(p))
                .cloned()
                .unwrap_or_else(|| paths[0].clone());
            for path in paths {
                if path != &keeper {
                    copies.push(DuplicateCopy {
                        path: path.clone(),
                        keeper: keeper.clone(),
                    });
                }
            }
        }
        for copy in &copies {
            parsed.remove(&copy.path);
        }

        // One task per key, over EVERY parsed task — a foreign prefix and the
        // `?-0` placeholder included. `cache_tasks` enforces uniqueness over
        // `(key_prefix, key_num)` for every row it stores, so resolution has
        // to be total over exactly that domain or it hands the index a
        // duplicate it was never taught to resolve.
        let high_water = self
            .index
            .high_water(&self.project)?
            .max(self.backend.persisted_high_water()?.unwrap_or(0));
        let outcome =
            resolve_collisions_preserving(collision_candidates(parsed), high_water, shown, keep);
        // A member of an unresolved group kept the key it came with, and the
        // number it was queued to move to can never be minted, so a standing
        // `pending_renumbers` row for it is obsolete in `settled`'s sense.
        let settled = outcome
            .unresolved
            .iter()
            .flat_map(|g| g.members.iter().map(|m| m.path.clone()))
            .collect();
        let mut out = DuplicateResolution {
            copies,
            unresolved: outcome.unresolved,
            settled,
            ..Default::default()
        };
        for r in outcome.resolutions {
            let (Some(new_key), Some(from)) = (r.new_key, r.renumbered_from) else {
                out.settled.push(r.path);
                continue;
            };
            let Some(task) = parsed.get_mut(&r.path) else {
                continue;
            };
            // Always mint under this project's own prefix. `resolve_collisions`
            // keeps the group's prefix, which is right for the ordinary case
            // and wrong for a duplicate carried in from another vault: the
            // loser needs a key this project owns and allocates against its
            // own high-water mark, not a second claim on a namespace it does
            // not control.
            let new_key = TaskKey::new(prefix.to_string(), new_key.number);
            out.changes.push(KeyChange {
                path: r.path,
                uid: task.uid.clone(),
                to: new_key.clone(),
                on_disk: revision(task),
            });
            task.key = new_key;
            task.renumbered_from = Some(from);
        }
        Ok(out)
    }

    /// Writes the resolved keys back to the files that lost them. The key
    /// itself already landed in `parsed` — and therefore in the index — in
    /// `resolve_duplicates`; only the *file* write waits, because
    /// renumbering is one of the three situations in which reconcile mutates
    /// a user file (§5).
    ///
    /// Splitting it that way is the whole point: an incomplete snapshot is
    /// not a whole-scan view, so it must not move a key on disk away from the
    /// task that legitimately owns it — but the index still has to be
    /// duplicate-free, because `tasks_unique_key` refuses to store two live
    /// tasks under one key and `cadet show` has no answer for them either.
    /// Gating the whole rule on `complete` rather than just the write is what
    /// turned an unresolvable duplicate into a hard abort on every read.
    #[allow(clippy::too_many_arguments)]
    fn apply_renumbers(
        &self,
        now_ms: i64,
        snap: &Snapshot,
        resolved: &DuplicateResolution,
        parsed: &std::collections::BTreeMap<String, Task>,
        entries: &mut [IndexEntry],
        report: &mut ReconcileReport,
        high_water_warned: &mut bool,
    ) -> Result<Vec<String>, AppError> {
        let mut rewritten = Vec::new();
        let waiting = self.index.pending_renumbers(&self.project)?;
        for path in &resolved.settled {
            if waiting.contains_key(path) {
                self.index.clear_pending_renumber(&self.project, path)?;
            }
        }
        if resolved.changes.is_empty() {
            return Ok(rewritten);
        }
        if !self.backend.capabilities().supports(Capability::Edit) {
            return Ok(rewritten);
        }
        let mut ready_changes = Vec::new();
        for change in &resolved.changes {
            let Some(task) = parsed.get(&change.path) else {
                continue;
            };
            // `put` finds the file by uid, so with a copy around it could write the wrong one.
            let files = snap.observed.iter();
            let in_one_file = files.filter(|o| o.uid.as_ref() == Some(&task.uid)).count() == 1;
            let ready = snap.complete
                && in_one_file
                && waiting.get(&change.path).is_some_and(|(rev, since)| {
                    rev == &change.on_disk && now_ms - since >= GRACE_MS
                });
            if !ready {
                // Deliberately no `bump_high_water` here: the mark only covers
                // keys that were written. `shown_keys` holds this one until then.
                report.pending_renumber += 1;
                self.index.mark_pending_renumber(
                    &self.project,
                    &change.path,
                    &change.on_disk,
                    now_ms,
                )?;
                continue;
            }
            ready_changes.push((change, task));
        }
        let ready_paths: Vec<String> = ready_changes
            .iter()
            .map(|(change, _)| change.path.clone())
            .collect();
        self.record_before_reconcile(&ready_paths);
        for (change, task) in ready_changes {
            let written = match self.backend.put(
                task.clone(),
                Some(change.on_disk.clone()),
                PutOptions::default(),
            ) {
                Ok(written) => written,
                Err(e) if is_held_write_error(&e) => {
                    let reason = held_write_reason(&e);
                    report.held_writes.push(HeldWrite {
                        path: change.path.clone(),
                        reason,
                    });
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            rewritten.push(change.path.clone());
            self.persist_high_water_after_write(change.to.number, high_water_warned);
            self.index
                .bump_high_water(&self.project, change.to.number)?;
            self.index
                .clear_pending_renumber(&self.project, &change.path)?;
            report.renumbered += 1;
            if let Some(e) = entries.iter_mut().find(|e| e.uid == task.uid) {
                e.revision = written;
            }
        }
        Ok(rewritten)
    }

    /// Everything that may enter `cache_tasks`, assembled the same way from
    /// both paths: the parsed tasks, plus the ones the scan didn't see but
    /// that are only pending deletion, with a final uniqueness sweep.
    ///
    /// `cache_tasks` keeps its hard `UNIQUE` constraints — they are what made
    /// this class of bug loud. This is where a row that would violate one is
    /// dropped and reported instead of aborting: `resolve_duplicates` is
    /// total over what the scan parsed, but a task carried in from the
    /// previous cache is not in that domain and can still collide. Losing one
    /// row from a display cache costs the user one line of output; letting it
    /// through kills every command in the project, `ls` included.
    pub(crate) fn assemble_cache<'a>(
        &self,
        complete: bool,
        parsed: std::collections::BTreeMap<String, Task>,
        observed_uids: &std::collections::BTreeSet<&str>,
        excluded_uids: &std::collections::BTreeSet<TaskUid>,
        previously_cached: impl Iterator<Item = &'a Task>,
    ) -> Result<(Vec<Task>, Vec<String>), AppError> {
        let pending_deletions = self.index.view(&self.project)?.pending_deletions;
        let carried = carry_absent_tasks(
            &pending_deletions,
            previously_cached,
            observed_uids,
            excluded_uids,
            complete,
        );
        let mut candidates = Vec::with_capacity(parsed.len() + carried.len());
        if complete {
            candidates.extend(parsed.into_values());
            candidates.extend(carried);
        } else {
            // Keep carried unreadable tasks ahead of colliding readable rows so cached data is not evicted.
            candidates.extend(carried);
            candidates.extend(parsed.into_values());
        }

        let mut uid_claims: std::collections::BTreeMap<TaskUid, usize> =
            std::collections::BTreeMap::new();
        let mut key_claims: std::collections::BTreeMap<TaskKey, usize> =
            std::collections::BTreeMap::new();
        for task in &candidates {
            *uid_claims.entry(task.uid.clone()).or_default() += 1;
            *key_claims.entry(task.key.clone()).or_default() += 1;
        }

        let mut uids: std::collections::BTreeSet<TaskUid> = std::collections::BTreeSet::new();
        let mut keys: std::collections::BTreeSet<TaskKey> = std::collections::BTreeSet::new();
        let mut out = Vec::with_capacity(candidates.len());
        let mut hidden = Vec::new();
        for task in candidates {
            if !uids.insert(task.uid.clone()) {
                hidden.push(shared_identity_warning(
                    uid_claims.get(&task.uid).copied().unwrap_or(2),
                    &task.uid,
                    &task.title,
                ));
                continue;
            }
            if !keys.insert(task.key.clone()) {
                hidden.push(duplicate_key_warning(
                    key_claims.get(&task.key).copied().unwrap_or(2),
                    &self.display_key(&task.key),
                    &task.title,
                ));
                continue;
            }
            out.push(task);
        }
        Ok((out, hidden))
    }

    /// Stamps `uid` and `key` into a file that lacks them. The only case where
    /// Cadet modifies a file it did not create, and it is purely additive (§5).
    /// All file I/O goes through the backend — `app` never touches the work tree.
    #[allow(clippy::too_many_arguments)]
    fn adopt(
        &self,
        path: &str,
        now_ms: i64,
        entries: &mut Vec<IndexEntry>,
        parsed: &mut std::collections::BTreeMap<String, Task>,
        duplicate_of: Option<&TaskUid>,
        report: &mut ReconcileReport,
        high_water_warned: &mut bool,
    ) -> Result<AdoptOutcome, AppError> {
        if !self.backend.capabilities().supports(Capability::Edit) {
            return Ok(AdoptOutcome::Held);
        }
        let cfg = self.backend.load_project()?;
        let floor = self.last_key_number_with_cfg(&cfg)?;
        let uid = TaskUid::generate();
        let now = jiff::Timestamp::from_millisecond(now_ms).unwrap_or(jiff::Timestamp::UNIX_EPOCH);

        let (task, next, wrote) = match self.backend.adopt_reserving_key(
            path.to_string(),
            uid.clone(),
            cfg.prefix.clone(),
            floor,
            now,
            duplicate_of.cloned(),
        ) {
            Ok(Some(task)) => {
                let wrote = task.uid == uid;
                if !wrote
                    && (entries.iter().any(|entry| entry.uid == task.uid)
                        || parsed.values().any(|existing| existing.uid == task.uid))
                {
                    report.held_write_adoptions += 1;
                    report.held_writes.push(HeldWrite {
                        path: path.to_string(),
                        reason: "file changed on disk during write".into(),
                    });
                    return Ok(AdoptOutcome::Held);
                }
                let next = (cfg.has_prefix(&task.key.prefix) && task.key.number > 0)
                    .then_some(task.key.number);
                (task, next, wrote)
            }
            Ok(None) => {
                // Ahead of `Backend::adopt`: §5 lets Cadet write this file only in order
                // to adopt it, and a hold must not half-perform that.
                let next = match self.mint_next(&cfg.prefix, floor) {
                    Ok(next) => next,
                    Err(AppError::KeySpaceExhausted { exhausted, .. }) => {
                        self.warn(format!(
                            "no task key number is left above {exhausted} — {path} stays unadopted \
                             until that is resolved"
                        ));
                        return Ok(AdoptOutcome::Held);
                    }
                    Err(e) => return Err(e),
                };
                let key = TaskKey::new(cfg.prefix.clone(), next);
                let task = match self.backend.adopt(
                    path.to_string(),
                    uid.clone(),
                    key,
                    now,
                    duplicate_of.cloned(),
                ) {
                    Ok(task) => task,
                    Err(e) if is_held_write_error(&e) => {
                        let reason = held_write_reason(&e);
                        report.held_write_adoptions += 1;
                        report.held_writes.push(HeldWrite {
                            path: path.to_string(),
                            reason,
                        });
                        return Ok(AdoptOutcome::Held);
                    }
                    Err(e) => return Err(e.into()),
                };
                (task, Some(next), true)
            }
            Err(BackendError::KeySpaceExhausted) => {
                self.warn(format!(
                    "no task key number is left above {} — {path} stays unadopted until that is resolved",
                    u32::MAX
                ));
                return Ok(AdoptOutcome::Held);
            }
            Err(e) if is_held_write_error(&e) => {
                let reason = held_write_reason(&e);
                report.held_write_adoptions += 1;
                report.held_writes.push(HeldWrite {
                    path: path.to_string(),
                    reason,
                });
                return Ok(AdoptOutcome::Held);
            }
            Err(e) => return Err(e.into()),
        };
        if let Some(next) = next {
            self.persist_high_water_after_write(next, high_water_warned);
            self.index.bump_high_water(&self.project, next)?;
        }

        entries.push(IndexEntry {
            uid: task.uid.clone(),
            path: path.to_string(),
            revision: revision(&task),
            first_seen_ms: now_ms,
        });
        parsed.insert(path.to_string(), task);
        Ok(if wrote {
            AdoptOutcome::Written
        } else {
            AdoptOutcome::ObservedExisting
        })
    }

    fn collect_missing_and_damaged(
        &self,
        snap: &Snapshot,
        view: &IndexView,
    ) -> Result<(Vec<MissingTask>, Vec<MissingTask>, usize, usize), AppError> {
        let cached_list = self.index.list_cached_tasks(&self.project)?;
        let cached: std::collections::HashMap<TaskUid, (TaskKey, String)> = cached_list
            .iter()
            .map(|t| (t.uid.clone(), (t.key.clone(), t.title.clone())))
            .collect();
        let mut all_known: std::collections::BTreeMap<TaskUid, (TaskKey, String, Option<String>)> =
            view.entries
                .iter()
                .map(|e| {
                    let (key, title) = cached
                        .get(&e.uid)
                        .cloned()
                        .unwrap_or_else(|| (TaskKey::new("?", 0), String::new()));
                    (e.uid.clone(), (key, title, Some(e.path.clone())))
                })
                .collect();
        for t in cached_list {
            all_known
                .entry(t.uid)
                .or_insert_with(|| (t.key, t.title, None));
        }

        let observed_uids: std::collections::BTreeSet<&TaskUid> = snap
            .observed
            .iter()
            .filter_map(|o| o.uid.as_ref())
            .collect();
        let incomplete_paths: std::collections::BTreeSet<&str> = snap
            .unreadable
            .iter()
            .chain(snap.unmaterialised.iter())
            .map(String::as_str)
            .collect();
        if let Some(filter) = &snap.path_filter {
            all_known.retain(|uid, (_, _, path)| {
                observed_uids.contains(uid) || path.as_deref().is_none_or(|p| filter.matches(p))
            });
        }
        let total = all_known.len();
        let observed_known = all_known
            .iter()
            .filter(|(u, (_, _, path))| {
                observed_uids.contains(u)
                    || path
                        .as_deref()
                        .is_some_and(|p| incomplete_paths.contains(p))
            })
            .count();
        let unreadable_uid_paths: std::collections::BTreeSet<&str> = snap
            .observed
            .iter()
            .filter(|o| o.uid.is_none())
            .map(|o| o.path.as_str())
            .collect();
        let non_task_paths: std::collections::BTreeSet<&str> =
            snap.non_tasks.iter().map(String::as_str).collect();

        let mut missing = Vec::new();
        let mut damaged = Vec::new();
        for (uid, (key, title, path)) in all_known {
            if observed_uids.contains(&uid)
                || path
                    .as_deref()
                    .is_some_and(|p| incomplete_paths.contains(p))
            {
                continue;
            }
            let is_damaged = path
                .as_deref()
                .is_some_and(|p| unreadable_uid_paths.contains(p) || non_task_paths.contains(p));
            let item = MissingTask {
                uid,
                key,
                title,
                path: path.unwrap_or_else(|| "(not yet scanned)".into()),
            };
            if is_damaged {
                damaged.push(item);
            } else {
                missing.push(item);
            }
        }
        missing.sort_by(|a, b| a.key.cmp(&b.key).then_with(|| a.path.cmp(&b.path)));
        damaged.sort_by(|a, b| a.key.cmp(&b.key).then_with(|| a.path.cmp(&b.path)));
        Ok((missing, damaged, total, observed_known))
    }

    fn scan_for_accept_missing(
        &self,
    ) -> Result<(Snapshot, IndexView, Vec<MissingTask>, usize), AppError> {
        if self.backend.has_authoritative_snapshots() || self.index.cursor(&self.project)?.is_some()
        {
            return Err(AppError::Refused(
                "this backend has no task files to accept — it tracks deletions directly".into(),
            ));
        }
        let ChangeSet::Snapshot { snapshot: snap, .. } = self.backend.scan(None)? else {
            return Err(AppError::Refused(
                "this backend has no task files to accept".into(),
            ));
        };
        let view = self.index.view(&self.project)?;
        let (missing, damaged, total, observed_known) =
            self.collect_missing_and_damaged(&snap, &view)?;
        if total > 0 && observed_known == 0 && damaged.is_empty() {
            return Err(AppError::Refused(format!(
                "none of the {total} task files is there; is the folder complete (mounted, \
                 synced)? put the files back"
            )));
        }
        if !snap.complete {
            let mut problems = Vec::new();
            if !snap.unreadable.is_empty() {
                problems.push(format!(
                    "could not read {}",
                    format_path_list(&snap.unreadable)
                ));
            }
            if !snap.unmaterialised.is_empty() {
                problems.push(format!(
                    "not downloaded yet: {}",
                    format_path_list(&snap.unmaterialised)
                ));
            }
            let detail = if problems.is_empty() {
                "the scan is incomplete".to_string()
            } else {
                problems.join("; ")
            };
            return Err(AppError::Refused(format!(
                "cannot accept missing files while the scan is incomplete ({detail}) — fix or \
                 download those files first"
            )));
        }
        if !damaged.is_empty() {
            let dpaths: Vec<String> = damaged.iter().map(|m| m.path.clone()).collect();
            return Err(AppError::Refused(format!(
                "these task files are still there, but without a readable uid: {} — repair them \
                 first",
                format_path_list(&dpaths)
            )));
        }
        Ok((snap, view, missing, total))
    }

    pub fn inspect_missing(&self) -> Result<MissingInspection, AppError> {
        let (snap, _, missing, total) = self.scan_for_accept_missing()?;
        let notes_without_uid = snap.observed.iter().filter(|o| o.uid.is_none()).count();
        Ok(MissingInspection {
            missing,
            total,
            notes_without_uid,
        })
    }

    pub fn accept_missing(
        &self,
        accepted: &std::collections::BTreeSet<TaskUid>,
        now_ms: i64,
    ) -> Result<Vec<MissingTask>, AppError> {
        self.require_capability(Capability::Delete)?;
        self.check_no_open_prefix_migration()?;
        let (_, _, missing, _) = self.scan_for_accept_missing()?;
        let current_uids: std::collections::BTreeSet<TaskUid> =
            missing.iter().map(|m| m.uid.clone()).collect();
        if current_uids != *accepted {
            return Err(AppError::Refused(
                "the missing files changed since they were listed — run `cadet doctor \
                 accept-missing` again"
                    .into(),
            ));
        }
        let cfg = self.backend.load_project()?;
        let missing_max = missing
            .iter()
            .filter(|m| cfg.has_prefix(&m.key.prefix))
            .map(|m| m.key.number)
            .max()
            .unwrap_or(0);
        let durable_hw = self.persisted_high_water_floor(&cfg)?.max(missing_max);
        if durable_hw > 0 {
            self.record_high_water(durable_hw)?;
        }
        let report = self.reconcile_with_options(now_ms, false, false, true, accepted)?;
        if report.scan_rejected.is_some() {
            return Err(AppError::Refused(
                "the folder changed while accepting missing files — run `cadet doctor \
                 accept-missing` again"
                    .into(),
            ));
        }
        let remaining_entries: std::collections::BTreeSet<TaskUid> = self
            .index
            .view(&self.project)?
            .entries
            .into_iter()
            .map(|e| e.uid)
            .collect();
        let remaining_cached: std::collections::BTreeSet<TaskUid> = self
            .index
            .list_cached_tasks(&self.project)?
            .into_iter()
            .map(|t| t.uid)
            .collect();
        let removed = missing
            .into_iter()
            .filter(|m| !remaining_entries.contains(&m.uid) && !remaining_cached.contains(&m.uid))
            .collect();
        Ok(removed)
    }
}

fn format_held_writes_warning(held: &[HeldWrite]) -> Option<String> {
    match held {
        [] => None,
        [one] => Some(format!("could not write `{}`: {}", one.path, one.reason)),
        many => {
            let paths: Vec<String> = many.iter().map(|h| h.path.clone()).collect();
            let first = &many[0].reason;
            if many.iter().all(|h| &h.reason == first) {
                Some(format!(
                    "could not write {} file(s): {} ({first})",
                    many.len(),
                    format_path_list(&paths),
                ))
            } else {
                let mut per_reason: Vec<(&str, &str)> = Vec::new();
                for h in many {
                    if !per_reason.iter().any(|(r, _)| *r == h.reason) {
                        per_reason.push((&h.reason, &h.path));
                    }
                }
                let summary: Vec<String> = per_reason
                    .into_iter()
                    .map(|(r, p)| format!("{r} (`{p}`)"))
                    .collect();
                Some(format!(
                    "could not write {} file(s): {} ({})",
                    many.len(),
                    format_path_list(&paths),
                    summary.join("; ")
                ))
            }
        }
    }
}

enum AdoptOutcome {
    Held,
    Written,
    ObservedExisting,
}

fn is_held_write_error(err: &BackendError) -> bool {
    matches!(
        err,
        BackendError::Io(_)
            | BackendError::Malformed { .. }
            | BackendError::Refused(_)
            | BackendError::RevisionMismatch
    )
}

fn strip_io_path_prefix(msg: &str) -> &str {
    for marker in ["` could not be written: ", "` could not be read: "] {
        if msg.starts_with('`')
            && let Some((_, rest)) = msg.split_once(marker)
        {
            return rest;
        }
    }
    msg
}

fn held_write_reason(err: &BackendError) -> String {
    match err {
        BackendError::Io(msg) | BackendError::Refused(msg) => strip_io_path_prefix(msg).to_string(),
        BackendError::Malformed { reason, .. } => reason.clone(),
        BackendError::RevisionMismatch => "file changed on disk during write".into(),
        other => other.to_string(),
    }
}

/// The §5 collision input: EVERY parsed task, whatever prefix its key
/// carries. Filtering to the project's own prefix left two classes the
/// resolver never saw — a key under a foreign prefix, and the `?-0`
/// placeholder a key that did not parse reads back as — while `cache_tasks`
/// still had to store both. Resolution has to be total over the same
/// `(key_prefix, key_num)` domain the index constrains, or ordinary user data
/// reaches a constraint nothing was taught to satisfy.
fn collision_candidates(parsed: &std::collections::BTreeMap<String, Task>) -> Vec<Candidate> {
    parsed
        .iter()
        .map(|(path, task)| Candidate {
            task: task.clone(),
            path: path.clone(),
        })
        .collect()
}

/// One file's key moving out of the way of a duplicate.
pub(crate) struct KeyChange {
    path: String,
    uid: TaskUid,
    to: TaskKey,
    /// The file's revision as it is on disk, captured before the new key was
    /// written into the in-memory task. Both the grace-period comparison and
    /// `put`'s optimistic check are against the on-disk state, so it has to
    /// be taken before the rewrite, not after.
    on_disk: Revision,
}

pub(crate) struct DuplicateCopy {
    path: String,
    keeper: String,
}

#[derive(Default)]
pub(crate) struct DuplicateResolution {
    /// Paths that kept the key they came with. Any `pending_renumbers` row
    /// still held for one of them is obsolete.
    settled: Vec<String>,
    changes: Vec<KeyChange>,
    copies: Vec<DuplicateCopy>,
    unresolved: Vec<UnresolvedGroup>,
}

impl DuplicateResolution {
    pub(crate) fn refused(&self) -> bool {
        !self.unresolved.is_empty()
    }

    pub(crate) fn is_clean(&self) -> bool {
        self.changes.is_empty() && self.copies.is_empty() && self.unresolved.is_empty()
    }
}

fn pending_copy_warning(copy: &str, original: &str) -> String {
    format!(
        "`{copy}` is a copy of `{original}`, so both files are the same task until Cadet gives the \
         copy a key of its own, about a minute after it last changed"
    )
}

fn duplicate_identity_warning(copy: &DuplicateCopy) -> String {
    format!(
        "{} carries the same identity as {} — it stays out of the task list until `cadet adopt` \
         gives it one of its own",
        copy.path, copy.keeper
    )
}

// Says how many numbers are actually left, not that none are: a batch can
// need more than remain while the ceiling itself is still some way off.
fn held_back_warning(floor: u32, needed: u64, title: &str) -> String {
    let left = u64::from(u32::MAX - floor);
    format!(
        "moving {needed} duplicate(s) needs more task key numbers than the {left} left above \
         {floor} — `{title}` is held back from the list until that is resolved"
    )
}

fn readonly_duplicate_warning(title: &str) -> String {
    format!(
        "`{title}` shares a task key on a read-only source and cannot be renumbered — it is held \
         back from the list until resolved on the source"
    )
}

fn shared_identity_warning(claims: usize, uid: &TaskUid, title: &str) -> String {
    format!(
        "{claims} tasks share the identity {} — `{title}` is hidden from the list until that is \
         resolved",
        uid.as_str()
    )
}

fn duplicate_key_warning(claims: usize, key: &TaskKey, title: &str) -> String {
    format!(
        "{claims} tasks claim key {key} — `{title}` is hidden from the list until that is resolved"
    )
}

// Every member of an unresolved group keeps the key it came with, so unlike
// `held_back_warning`'s site none of them is necessarily absent from the
// listing — `assemble_cache` names the one it drops. Its `floor` is
// `resolve_collisions`'s running counter rather than `apply_delta`'s mark;
// the two render one sentence and agree only because a group that does not
// fit spends nothing.
fn unresolvable_duplicate_warning(floor: u32, needed: u64, key: &TaskKey, title: &str) -> String {
    let left = u64::from(u32::MAX - floor);
    format!(
        "moving {needed} duplicate(s) off {key} needs more task key numbers than the {left} left \
         above {floor} — `{title}` keeps the duplicate key until that is resolved"
    )
}

/// Task placeholders for every uid the project's index currently has
/// recorded as mid pending-deletion grace period, for any such uid
/// `observed` (the uids a fresh scan just saw) doesn't cover. Without this,
/// a task counting down its grace period vanishes from `list()` the instant
/// *anything* replaces the cache — not only the reconcile pass that first
/// noticed its absence. Shared by `reconcile_with` (whose own outcomes loop
/// keeps `pending_deletions` current before calling this) and
/// `App::refresh_cache` in `write.rs` (which has no identity-resolution
/// pass of its own and would otherwise trust a bare scan that cannot tell
/// "gone" from "still counting down").
pub(crate) fn carry_absent_tasks<'a>(
    pending_deletions: &std::collections::BTreeMap<TaskUid, i64>,
    cached: impl Iterator<Item = &'a Task>,
    observed: &std::collections::BTreeSet<&str>,
    excluded_uids: &std::collections::BTreeSet<TaskUid>,
    complete: bool,
) -> Vec<Task> {
    cached
        .filter(|t| !observed.contains(t.uid.as_str()))
        .filter(|t| !excluded_uids.contains(&t.uid))
        .filter(|t| !complete || pending_deletions.contains_key(&t.uid))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cadet_backend_local_db::LocalDbBackend;
    use cadet_backend_markdown::MarkdownBackend;

    const CFG: &str = r#"
[project]
id = "p"
name = "P"
prefix = "P"
[workflow]
states = ["todo", "doing", "done"]
initial = "todo"
terminal = ["done"]
"#;

    fn local_db_app() -> (tempfile::TempDir, App) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.toml"), CFG).unwrap();
        let backend = LocalDbBackend::open_in_memory(dir.path().join("p.toml")).unwrap();
        let index = SqliteIndex::open_in_memory().unwrap();
        (dir, App::new(Box::new(backend), index, None, "p".into()))
    }

    #[test]
    fn an_unchanged_markdown_snapshot_preserves_its_index_entry() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("project.toml"), CFG).unwrap();
        let app = App::new(
            Box::new(MarkdownBackend::new(dir.path().to_path_buf())),
            SqliteIndex::open_in_memory().unwrap(),
            None,
            "p".into(),
        );
        app.add("stable").unwrap();
        app.reconcile(1_000).unwrap();
        let first_seen = app.index.view("p").unwrap().entries[0].first_seen_ms;

        app.reconcile(2_000).unwrap();

        assert_eq!(
            app.index.view("p").unwrap().entries[0].first_seen_ms,
            first_seen
        );
    }

    /// A task written by something other than `App` — the second writer the
    /// delta path exists for.
    fn foreign_task(number: u32, title: &str) -> Task {
        Task {
            uid: TaskUid::generate(),
            key: TaskKey::new("P", number),
            title: title.into(),
            state: "todo".into(),
            created: jiff::Timestamp::UNIX_EPOCH,
            updated: jiff::Timestamp::UNIX_EPOCH,
            due: None,
            priority: Priority::Normal,
            tags: vec![],
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
            fields: std::collections::BTreeMap::new(),
            body: String::new(),
        }
    }

    /// Review finding 1 (CRITICAL): `apply_delta` used to hand `self.index`
    /// only the delta's own upserts via `apply`, which — per its own doc
    /// comment — "replaces the project's entries wholesale". A one-task
    /// delta silently forgot every other cached task's identity, and an
    /// empty (no-op) delta forgot all of them. This has no clean public-API
    /// symptom for a delta-only backend (the snapshot-arm fallback that
    /// would surface it is itself unreachable under ordinary single-consumer
    /// operation, and reads are served from `tasks`, not `entries`), so this
    /// asserts directly on the index's own view — legitimate for an
    /// in-crate unit test, not a throwaway probe.
    #[test]
    fn a_one_task_delta_does_not_forget_another_tasks_identity() {
        let (_dir, app) = local_db_app();
        app.add("first").unwrap();
        let b = app.add("second").unwrap();
        app.reconcile(1_000).unwrap();
        assert_eq!(app.index.view("p").unwrap().entries.len(), 2);

        app.set_state(&b.key, "doing").unwrap();
        app.reconcile(2_000).unwrap();

        assert_eq!(
            app.index.view("p").unwrap().entries.len(),
            2,
            "a delta that only touches one task must not forget the other's identity"
        );

        // The sharper case: a delta with NOTHING to upsert (nothing changed)
        // still ran the old code's wholesale `apply([])`, wiping every uid.
        let r = app.reconcile(3_000).unwrap();
        assert_eq!(r.updated + r.adopted, 0, "nothing changed in this pass");
        assert_eq!(
            app.index.view("p").unwrap().entries.len(),
            2,
            "an empty delta must not wipe the project's entries"
        );
    }

    /// Review finding 1 (CRITICAL), the nineteenth instance of the signature
    /// defect. `apply_delta` minted a replacement key from `high_water + 1`
    /// while `resolve_collisions` — the codebase's other minting site — floors
    /// the same operation at `high_water.max(observed_max)` and has
    /// `renumbering_never_collides_with_a_key_already_in_the_batch` to say so.
    ///
    /// The cache holds `A: P-1` at `high_water = 1`, and one delta carries both
    /// `B` (duplicating `P-1`) and `C` (legitimately holding `P-2`, the number
    /// the unfloored counter is about to mint for `B`). Both arrive through
    /// `Backend::put`, the public trait — exactly the second writer this path
    /// exists for.
    #[test]
    fn a_delta_renumber_does_not_take_a_key_another_task_in_the_batch_holds() {
        let (_dir, app) = local_db_app();
        let a = app.add("A").unwrap();
        app.reconcile(1_000).unwrap();
        assert_eq!(a.key, TaskKey::new("P", 1));

        let b = foreign_task(1, "B duplicates A");
        let c = foreign_task(2, "C already holds P-2");
        app.backend
            .put(b.clone(), None, PutOptions::default())
            .unwrap();
        app.backend
            .put(c.clone(), None, PutOptions::default())
            .unwrap();

        app.reconcile(2_000).unwrap();

        let listed = app.list(true).unwrap();
        assert_eq!(listed.len(), 3, "all three tasks must be listed");
        let keys: std::collections::BTreeSet<String> =
            listed.iter().map(|s| s.key.to_string()).collect();
        assert_eq!(keys.len(), 3, "every listed task must hold its own key");
        let c_row = listed
            .iter()
            .find(|s| s.uid == c.uid.as_str())
            .expect("C must still be listed");
        assert_eq!(
            c_row.key,
            TaskKey::new("P", 2),
            "C never duplicated anything and must not be renumbered"
        );
    }

    /// Review finding 3. `clear_pending_deletion` is in the snapshot arm's
    /// `Update`/`Rename` outcomes with a comment giving the reason — "a task
    /// that vanishes, returns, then vanishes again is deleted immediately next
    /// scan" — and was missing from `apply_delta`. `reap_orphans` does not
    /// cover it: `apply_upsert` puts the uid back in `entries`, so the stale
    /// row has an owner and survives.
    ///
    /// A local-db project reaches the snapshot arm whenever its cursor is
    /// stale (or the index was rebuilt), which is where the record is written;
    /// the delta arm is where the task comes back. `mark_pending_deletion` is
    /// called directly here for the same reason `resolve_identity` cannot call
    /// `clear_pending_deletion` itself — arranging the two-arm sequence for
    /// real would test the arm-switching, not this.
    #[test]
    fn a_delta_upsert_clears_a_stale_pending_deletion_record() {
        let (_dir, app) = local_db_app();
        let a = app.add("A").unwrap();
        app.reconcile(1_000).unwrap();

        app.index.mark_pending_deletion("p", &a.uid, 1_000).unwrap();
        app.set_state(&a.key, "doing").unwrap();
        app.reconcile(2_000).unwrap();

        assert!(
            !app.index
                .view("p")
                .unwrap()
                .pending_deletions
                .contains_key(&a.uid),
            "a task the delta just upserted is present, so its deletion \
             grace-period record must be retired — leaving it makes the next \
             absence a same-scan deletion"
        );
    }

    /// Re-review finding 1, the twenty-first instance of the signature defect
    /// and the exact sibling of the one above. `resolve_duplicates` fills BOTH
    /// halves of a `DuplicateResolution`, and both arms call it — but only
    /// `apply_renumbers`, on the snapshot arm, clears the `pending_renumbers`
    /// row for a path that came back settled. `apply_delta` iterated
    /// `resolved.changes` and dropped `resolved.settled` on the floor, and a
    /// local-db project stops calling `apply_renumbers` at all the moment it
    /// has a cursor.
    ///
    /// `reap_orphans` cannot cover this: it returns early when `live_paths` is
    /// `None`, which is what the delta arm passes, and a settled task is live
    /// anyway so it would never be an orphan. The harm is the adoption side's
    /// verbatim: `cadet doctor` reads `pending: 1` forever, and because the
    /// grace check for that path is already long satisfied, the next duplicate
    /// to land there is renumbered with no grace period at all.
    #[test]
    fn a_delta_clears_the_pending_renumber_row_of_a_task_that_came_back_settled() {
        let (_dir, app) = local_db_app();
        let a = app.add("A").unwrap();
        app.reconcile(1_000).unwrap();

        // What the snapshot arm leaves behind for a duplicate still waiting
        // out §5's grace period. `apply_delta` keys `parsed` on the uid, so
        // that is the "path" `resolve_duplicates` reports as settled.
        app.index
            .mark_pending_renumber("p", a.uid.as_str(), &revision(&a), 1_000)
            .unwrap();
        assert_eq!(app.renumber_status().unwrap().pending, 1);

        app.set_state(&a.key, "doing").unwrap();
        app.reconcile(2_000).unwrap();

        assert_eq!(
            app.renumber_status().unwrap().pending,
            0,
            "a task the delta resolved with the key it already had is settled, \
             so its pending-renumber row must be retired — `cadet doctor` \
             reports it forever otherwise, and the next duplicate at that path \
             gets no grace period"
        );
    }
}
