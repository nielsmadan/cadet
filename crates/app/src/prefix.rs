use crate::reconcile::{App, AppError};
use cadet_core::{
    BackendError, Capability, ChangeSet, ProjectConfig, TaskKey, TaskUid, validate_prefix,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use toml_edit::{Array, DocumentMut, Item, TableLike, Value};

const MIGRATION_VERSION: u8 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrefixMigrationStage {
    Started,
    TasksMigrated,
    ConfigUpdated,
}

impl PrefixMigrationStage {
    pub fn label(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::TasksMigrated => "tasks migrated",
            Self::ConfigUpdated => "config updated",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefixRenameStopPoint {
    AfterJournalStarted,
    AfterTasksPartial(usize),
    AfterTasksMigrated,
    AfterConfigUpdated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigratedTaskRef {
    pub uid: String,
    pub number: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenPrefixMigration {
    pub version: u8,
    pub project: String,
    pub from_prefix: String,
    pub to_prefix: String,
    #[serde(default)]
    pub old_aliases: Vec<String>,
    #[serde(default)]
    pub new_aliases: Vec<String>,
    #[serde(default)]
    pub targets: Vec<MigratedTaskRef>,
    pub old_config_toml: String,
    pub new_config_toml: String,
    pub stage: PrefixMigrationStage,
    #[serde(default)]
    pub is_undo: bool,
    #[serde(default)]
    pub rolling_back: bool,
    #[serde(default)]
    pub pre_max_number: u32,
    pub created_at: String,
}

impl OpenPrefixMigration {
    pub fn resume_command(&self) -> String {
        if self.is_undo || self.rolling_back {
            return self.undo_command();
        }
        format!(
            "cadet project prefix rename {} {}",
            crate::shell_quote_arg(&self.to_prefix),
            crate::shell_quote_arg(&self.project),
        )
    }

    pub fn undo_command(&self) -> String {
        format!(
            "cadet project prefix undo {}",
            crate::shell_quote_arg(&self.project),
        )
    }

    pub fn kind_label(&self) -> &'static str {
        if self.is_undo {
            "prefix rename undo"
        } else if self.rolling_back {
            "prefix rename rollback"
        } else {
            "prefix rename"
        }
    }

    pub fn recovery_hint(&self) -> String {
        if self.is_undo || self.rolling_back {
            format!("finish with `{}`", self.undo_command())
        } else {
            format!(
                "finish with `{}` or roll back with `{}`",
                self.resume_command(),
                self.undo_command(),
            )
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletedPrefixRename {
    pub version: u8,
    pub project: String,
    pub from_prefix: String,
    pub to_prefix: String,
    #[serde(default)]
    pub old_aliases: Vec<String>,
    #[serde(default)]
    pub new_aliases: Vec<String>,
    #[serde(default)]
    pub targets: Vec<MigratedTaskRef>,
    pub old_config_toml: String,
    pub new_config_toml: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
    pub completed_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectPrefixJournal {
    pub version: u8,
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<OpenPrefixMigration>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<CompletedPrefixRename>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixRenameReport {
    pub from_prefix: String,
    pub to_prefix: String,
    pub migrated: usize,
    pub resumed: bool,
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixUndoReport {
    pub from_prefix: String,
    pub to_prefix: String,
    pub migrated: usize,
    pub rolled_back_interrupted: bool,
    pub aliases: Vec<String>,
}

pub fn journal_path(migrations_dir: &Path, project: &str) -> PathBuf {
    let hash = blake3::hash(project.as_bytes()).to_hex();
    migrations_dir.join(format!("{hash}.json"))
}

fn ensure_safe_migrations_dir(dir: &Path, create: bool) -> Result<bool, AppError> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(BackendError::Io(format!(
                    "`{}` must be a regular directory, not a link or file",
                    dir.display()
                ))
                .into());
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !create {
                return Ok(false);
            }
            std::fs::create_dir_all(dir).map_err(|e| {
                BackendError::Io(format!(
                    "cannot create prefix migration directory `{}`: {e}",
                    dir.display()
                ))
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
            Ok(true)
        }
        Err(e) => Err(BackendError::Io(format!(
            "cannot inspect prefix migration directory `{}`: {e}",
            dir.display()
        ))
        .into()),
    }
}

fn validate_journal(journal: &ProjectPrefixJournal, expected_project: &str) -> Result<(), String> {
    if journal.version != MIGRATION_VERSION {
        return Err(format!(
            "unsupported prefix migration journal version {} (expected {MIGRATION_VERSION})",
            journal.version
        ));
    }
    if journal.project != expected_project {
        return Err(format!(
            "journal project `{}` does not match `{expected_project}`",
            journal.project
        ));
    }
    if let Some(active) = &journal.active {
        if active.version != MIGRATION_VERSION {
            return Err(format!(
                "unsupported active migration version {}",
                active.version
            ));
        }
        if active.project != expected_project {
            return Err(format!(
                "active migration project `{}` does not match `{expected_project}`",
                active.project
            ));
        }
        validate_prefix(&active.from_prefix).map_err(|e| e.to_string())?;
        validate_prefix(&active.to_prefix).map_err(|e| e.to_string())?;
        if active.from_prefix == active.to_prefix {
            return Err("active migration from_prefix and to_prefix must differ".into());
        }
        if active.is_undo && active.rolling_back {
            return Err("active migration cannot be both undo and rollback".into());
        }
        for alias in active.old_aliases.iter().chain(&active.new_aliases) {
            validate_prefix(alias).map_err(|e| e.to_string())?;
        }
        for target in &active.targets {
            if TaskUid::parse(&target.uid).is_none() {
                return Err(format!("invalid target uid `{}`", target.uid));
            }
        }
    }
    for entry in &journal.history {
        if entry.version != MIGRATION_VERSION {
            return Err(format!(
                "unsupported completed rename version {}",
                entry.version
            ));
        }
        if entry.project != expected_project {
            return Err(format!(
                "completed rename project `{}` does not match `{expected_project}`",
                entry.project
            ));
        }
        validate_prefix(&entry.from_prefix).map_err(|e| e.to_string())?;
        validate_prefix(&entry.to_prefix).map_err(|e| e.to_string())?;
        if entry.from_prefix == entry.to_prefix {
            return Err("completed rename from_prefix and to_prefix must differ".into());
        }
        for alias in entry.old_aliases.iter().chain(&entry.new_aliases) {
            validate_prefix(alias).map_err(|e| e.to_string())?;
        }
        for target in &entry.targets {
            if TaskUid::parse(&target.uid).is_none() {
                return Err(format!("invalid target uid `{}`", target.uid));
            }
        }
    }
    Ok(())
}

pub fn load_prefix_journal(
    migrations_dir: &Path,
    project: &str,
) -> Result<Option<ProjectPrefixJournal>, AppError> {
    if !ensure_safe_migrations_dir(migrations_dir, false)? {
        return Ok(None);
    }
    let path = journal_path(migrations_dir, project);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(BackendError::Io(format!(
                "cannot read prefix migration journal `{}`: {e}",
                path.display()
            ))
            .into());
        }
    };
    if !meta.file_type().is_file() {
        return Err(BackendError::Io(format!(
            "malformed prefix migration journal `{}`: not a regular file",
            path.display()
        ))
        .into());
    }
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(BackendError::Io(format!(
                "cannot read prefix migration journal `{}`: {e}",
                path.display()
            ))
            .into());
        }
    };
    let parsed: ProjectPrefixJournal = serde_json::from_str(&raw).map_err(|e| {
        BackendError::Io(format!(
            "malformed prefix migration journal `{}`: {e}",
            path.display()
        ))
    })?;
    if let Err(reason) = validate_journal(&parsed, project) {
        return Err(BackendError::Io(format!(
            "malformed prefix migration journal `{}`: {reason}",
            path.display()
        ))
        .into());
    }
    Ok(Some(parsed))
}

pub fn save_prefix_journal(
    migrations_dir: &Path,
    journal: &ProjectPrefixJournal,
) -> Result<(), AppError> {
    use std::io::Write;
    ensure_safe_migrations_dir(migrations_dir, true)?;
    let target = journal_path(migrations_dir, &journal.project);
    let stem = target
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("prefix");
    let tmp = migrations_dir.join(format!(
        ".{stem}.{}.{}.json.tmp",
        std::process::id(),
        TaskUid::generate().as_str()
    ));
    let bytes = serde_json::to_vec_pretty(journal)
        .map_err(|e| BackendError::Io(format!("cannot encode prefix migration journal: {e}")))?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp).map_err(|e| {
        BackendError::Io(format!(
            "cannot write prefix migration journal `{}`: {e}",
            tmp.display()
        ))
    })?;
    if let Err(e) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(BackendError::Io(format!(
            "cannot write prefix migration journal `{}`: {e}",
            tmp.display()
        ))
        .into());
    }
    drop(file);
    std::fs::rename(&tmp, &target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        BackendError::Io(format!(
            "cannot commit prefix migration journal `{}`: {e}",
            target.display()
        ))
    })?;
    Ok(())
}

pub fn render_prefix_config_toml(
    current_toml: &str,
    new_prefix: &str,
    new_aliases: &[String],
) -> Result<String, AppError> {
    let mut doc: DocumentMut = current_toml
        .parse()
        .map_err(|e| AppError::Refused(format!("project config is not valid TOML: {e}")))?;
    let project = doc
        .get_mut("project")
        .and_then(|item| item.as_table_like_mut())
        .ok_or_else(|| AppError::Refused("project config has no [project] table".into()))?;
    set_toml_string(project, "prefix", new_prefix);
    if new_aliases.is_empty() {
        project.remove("prefix_aliases");
    } else {
        let arr: Array = new_aliases.iter().map(String::as_str).collect();
        project.insert("prefix_aliases", Item::Value(Value::Array(arr)));
    }
    let rendered = doc.to_string();
    ProjectConfig::parse(&rendered)?;
    Ok(rendered)
}

fn set_toml_string(table: &mut dyn TableLike, key: &str, text: &str) {
    let mut value = Value::from(text);
    match table.get_mut(key) {
        Some(item) if item.as_str() == Some(text) => {}
        Some(item) => {
            if let Some(now) = item.as_value() {
                *value.decor_mut() = now.decor().clone();
            }
            *item = Item::Value(value);
        }
        None => {
            table.insert(key, Item::Value(value));
        }
    }
}

fn next_aliases(current_prefix: &str, current_aliases: &[String], to_prefix: &str) -> Vec<String> {
    let mut aliases = current_aliases.to_vec();
    aliases.retain(|a| a != to_prefix);
    if !aliases.iter().any(|a| a == current_prefix) {
        aliases.push(current_prefix.to_string());
    }
    aliases
}

fn format_prefix_state(prefix: &str, aliases: &[String]) -> String {
    if aliases.is_empty() {
        format!("prefix = \"{prefix}\" (no aliases)")
    } else {
        let joined = aliases
            .iter()
            .map(|a| format!("\"{a}\""))
            .collect::<Vec<_>>()
            .join(", ");
        format!("prefix = \"{prefix}\", prefix_aliases = [{joined}]")
    }
}

fn matches_prefix_state(cfg: &ProjectConfig, prefix: &str, aliases: &[String]) -> bool {
    cfg.prefix == prefix && cfg.prefix_aliases == aliases
}

fn validate_active_config(
    active: &OpenPrefixMigration,
    current_cfg: &ProjectConfig,
) -> Result<(), AppError> {
    let matches_from = matches_prefix_state(current_cfg, &active.from_prefix, &active.old_aliases);
    let matches_to = matches_prefix_state(current_cfg, &active.to_prefix, &active.new_aliases);
    let (valid, expected) = match (active.rolling_back, active.stage) {
        (false, PrefixMigrationStage::Started) => (
            matches_from,
            format_prefix_state(&active.from_prefix, &active.old_aliases),
        ),
        (true, PrefixMigrationStage::Started) | (_, PrefixMigrationStage::TasksMigrated) => (
            matches_from || matches_to,
            format!(
                "{} or {}",
                format_prefix_state(&active.from_prefix, &active.old_aliases),
                format_prefix_state(&active.to_prefix, &active.new_aliases),
            ),
        ),
        (_, PrefixMigrationStage::ConfigUpdated) => (
            matches_to,
            format_prefix_state(&active.to_prefix, &active.new_aliases),
        ),
    };
    if !valid {
        return Err(AppError::Refused(format!(
            "cannot recover {} for project `{}`: project.toml has {} instead of expected {} — restore `[project]` `prefix` and `prefix_aliases` in project.toml, then {}",
            active.kind_label(),
            active.project,
            format_prefix_state(&current_cfg.prefix, &current_cfg.prefix_aliases),
            expected,
            active.recovery_hint(),
        )));
    }
    Ok(())
}

fn verify_migrated_targets(
    active: &OpenPrefixMigration,
    expected_prefix: &str,
    tasks: &std::collections::BTreeMap<String, cadet_core::Task>,
) -> Result<(), AppError> {
    let target_uids: BTreeSet<TaskUid> = active
        .targets
        .iter()
        .filter_map(|t| TaskUid::parse(&t.uid))
        .collect();
    let mut mismatched: Vec<String> = tasks
        .values()
        .filter(|t| target_uids.contains(&t.uid) && t.key.prefix != expected_prefix)
        .map(|t| t.key.to_string())
        .collect();
    if mismatched.is_empty() {
        return Ok(());
    }
    mismatched.sort();
    Err(AppError::Refused(format!(
        "cannot finish {} for project `{}`: task(s) {} do not have expected prefix `{expected_prefix}` — repair those task key(s), then {}",
        active.kind_label(),
        active.project,
        mismatched.join(", "),
        active.recovery_hint(),
    )))
}

pub fn check_no_open_prefix_migration_in(
    migrations_dir: &Path,
    project: &str,
) -> Result<(), AppError> {
    if let Some(active) = load_prefix_journal(migrations_dir, project)?.and_then(|j| j.active) {
        return Err(AppError::Refused(format!(
            "project `{project}` has an interrupted {} (`{}` -> `{}`) — {}",
            active.kind_label(),
            active.from_prefix,
            active.to_prefix,
            active.recovery_hint(),
        )));
    }
    Ok(())
}

impl App {
    pub fn open_prefix_migration(&self) -> Result<Option<OpenPrefixMigration>, AppError> {
        let Some(dir) = &self.migrations_dir else {
            return Ok(None);
        };
        Ok(load_prefix_journal(dir, &self.project)?.and_then(|j| j.active))
    }

    pub fn last_completed_prefix_rename(&self) -> Result<Option<CompletedPrefixRename>, AppError> {
        let Some(dir) = &self.migrations_dir else {
            return Ok(None);
        };
        Ok(load_prefix_journal(dir, &self.project)?.and_then(|mut j| j.history.pop()))
    }

    pub fn check_no_open_prefix_migration(&self) -> Result<(), AppError> {
        let Some(dir) = &self.migrations_dir else {
            return Ok(());
        };
        check_no_open_prefix_migration_in(dir, &self.project)
    }

    pub(crate) fn pop_completed_prefix_rename_for_git_commit(&self, commit_id: &str) {
        let Some(dir) = &self.migrations_dir else {
            return;
        };
        let mut journal = match load_prefix_journal(dir, &self.project) {
            Ok(Some(journal)) => journal,
            Ok(None) => return,
            Err(err) => {
                self.warn(format!(
                    "undo completed, but could not read prefix migration journal: {err}"
                ));
                return;
            }
        };
        if journal
            .history
            .last()
            .and_then(|entry| entry.git_commit.as_deref())
            .is_some_and(|recorded| recorded == commit_id || recorded.starts_with(commit_id))
        {
            journal.history.pop();
            if let Err(err) = save_prefix_journal(dir, &journal) {
                self.warn(format!(
                    "undo completed, but could not update prefix migration journal: {err}"
                ));
            }
        }
    }

    pub fn rename_prefix(
        &self,
        to_prefix: &str,
        config_path: Option<&Path>,
        read_config: impl Fn() -> Result<String, AppError>,
        write_config: impl Fn(&str) -> Result<(), AppError>,
        now_ms: i64,
    ) -> Result<PrefixRenameReport, AppError> {
        self.rename_prefix_with_stop(
            to_prefix,
            config_path,
            read_config,
            write_config,
            now_ms,
            None,
        )
    }

    pub fn rename_prefix_with_stop(
        &self,
        to_prefix: &str,
        config_path: Option<&Path>,
        read_config: impl Fn() -> Result<String, AppError>,
        write_config: impl Fn(&str) -> Result<(), AppError>,
        now_ms: i64,
        stop: Option<PrefixRenameStopPoint>,
    ) -> Result<PrefixRenameReport, AppError> {
        if !self.backend.supports_prefix_rename()
            || !self.backend.capabilities().supports(Capability::Edit)
        {
            return Err(BackendError::Unsupported {
                capability: "renaming a project's prefix".into(),
            }
            .into());
        }
        self.check_no_open_transfer_for_project()?;
        let to_prefix = validate_prefix(to_prefix)?;
        let migrations_dir = self.migrations_dir.as_deref().ok_or_else(|| {
            BackendError::Io("project has no migrations directory configured".into())
        })?;
        let mut journal =
            load_prefix_journal(migrations_dir, &self.project)?.unwrap_or_else(|| {
                ProjectPrefixJournal {
                    version: MIGRATION_VERSION,
                    project: self.project.clone(),
                    active: None,
                    history: Vec::new(),
                }
            });

        let (mut active, resumed, pre_max_number) = if let Some(existing) = journal.active.clone() {
            if existing.is_undo || existing.rolling_back {
                return Err(AppError::Refused(format!(
                    "project `{}` has an interrupted {} (`{}` -> `{}`) — finish with `{}`",
                    self.project,
                    existing.kind_label(),
                    existing.from_prefix,
                    existing.to_prefix,
                    existing.undo_command(),
                )));
            }
            if existing.to_prefix != to_prefix {
                return Err(AppError::Refused(format!(
                    "project `{}` has an interrupted prefix rename (`{}` -> `{}`) — finish with `{}` or roll back with `{}`",
                    self.project,
                    existing.from_prefix,
                    existing.to_prefix,
                    existing.resume_command(),
                    existing.undo_command(),
                )));
            }
            let current_toml = read_config()?;
            let current_cfg = ProjectConfig::parse(&current_toml)?;
            validate_active_config(&existing, &current_cfg)?;
            if existing.stage != PrefixMigrationStage::Started {
                let ChangeSet::Snapshot {
                    snapshot, tasks, ..
                } = self.backend.scan(None)?
                else {
                    return Err(AppError::Refused(
                        "cannot recover prefix rename without a complete project snapshot".into(),
                    ));
                };
                if !snapshot.complete {
                    return Err(AppError::Refused(
                        "the project snapshot is incomplete — fix unreadable or unmaterialised files before resuming".into(),
                    ));
                }
                verify_migrated_targets(&existing, &existing.to_prefix, &tasks)?;
            }
            let current_floor = self.last_key_number_with_cfg(&current_cfg).unwrap_or(0);
            let max_num = existing
                .pre_max_number
                .max(existing.targets.iter().map(|t| t.number).max().unwrap_or(0))
                .max(current_floor);
            if max_num > 0 {
                self.record_high_water(max_num)?;
            }
            (existing, true, max_num)
        } else {
            let config_toml = read_config()?;
            let cfg = ProjectConfig::parse(&config_toml)?;
            if cfg.prefix == to_prefix {
                return Err(AppError::Refused(format!(
                    "project prefix is already `{to_prefix}`"
                )));
            }
            let report = self.reconcile_with_config(now_ms, Some(&cfg))?;
            if report.scan_rejected.is_some() {
                return Err(AppError::Refused(
                    "the scan was rejected, so the project prefix cannot be renamed — fix the unreadable or missing file(s) named above and run this again".into(),
                ));
            }
            if report.incomplete_scan {
                return Err(AppError::Refused(
                    "the project has unreadable or unmaterialised files, so the prefix cannot be renamed safely".into(),
                ));
            }
            if report.held_from_list > 0 {
                return Err(AppError::Refused(format!(
                    "{} task(s) are held back from the list — resolve duplicate key(s) first and run this again",
                    report.held_from_list
                )));
            }
            if report.pending_renumber > 0 {
                return Err(AppError::Refused(format!(
                    "{} task(s) have pending duplicate-key renumbers — settle them before renaming the prefix",
                    report.pending_renumber
                )));
            }
            if report.pending_deletion > 0 {
                return Err(AppError::Refused(format!(
                    "{} task(s) are missing and waiting out the deletion grace period — restore them or run `cadet doctor accept-missing` before renaming the prefix",
                    report.pending_deletion
                )));
            }

            let ChangeSet::Snapshot {
                snapshot, tasks, ..
            } = self.backend.scan(None)?
            else {
                return Err(AppError::Refused(
                    "cannot rename prefix without a complete project snapshot".into(),
                ));
            };
            if !snapshot.complete {
                return Err(AppError::Refused(
                    "the project snapshot is incomplete — fix unreadable or unmaterialised files before renaming the prefix".into(),
                ));
            }
            let mut seen_uids = BTreeSet::new();
            for obs in &snapshot.observed {
                if let Some(uid) = &obs.uid
                    && !seen_uids.insert(uid.clone())
                {
                    return Err(AppError::Refused(format!(
                        "duplicate task copy detected for uid {} — resolve copies (e.g. with `cadet adopt`) before renaming the prefix",
                        uid.as_str()
                    )));
                }
            }
            let mut seen_keys = BTreeSet::new();
            for task in tasks.values() {
                if !seen_keys.insert(task.key.clone()) {
                    return Err(AppError::Refused(format!(
                        "duplicate task key {} detected — resolve collisions before renaming the prefix",
                        task.key
                    )));
                }
            }

            let mut target_tasks: Vec<(TaskUid, u32)> = tasks
                .values()
                .filter(|t| t.key.prefix == cfg.prefix)
                .map(|t| (t.uid.clone(), t.key.number))
                .collect();
            target_tasks.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

            let target_numbers: BTreeSet<u32> = target_tasks.iter().map(|(_, n)| *n).collect();
            for task in tasks.values() {
                if task.key.prefix == to_prefix && target_numbers.contains(&task.key.number) {
                    return Err(AppError::Refused(format!(
                        "key collision: `{to_prefix}-{}` already exists in this project — nothing was changed",
                        task.key.number
                    )));
                }
            }
            let transfers = self.backend.list_transfers()?;
            if let Some((path, reason)) = transfers.malformed.first() {
                return Err(AppError::Refused(format!(
                    "malformed transfer record `{path}` ({reason}) — repair it before renaming the prefix"
                )));
            }
            for rec in &transfers.records {
                if rec.from_key.prefix == to_prefix && target_numbers.contains(&rec.from_key.number)
                {
                    return Err(AppError::Refused(format!(
                        "key collision: `{}` is already a transfer record to `{}/{}` — nothing was changed",
                        rec.from_key, rec.to_project, rec.to_key
                    )));
                }
            }

            let target_uids: Vec<TaskUid> =
                target_tasks.iter().map(|(uid, _)| uid.clone()).collect();
            self.backend.check_prefix_rename(target_uids)?;

            let new_aliases = next_aliases(&cfg.prefix, &cfg.prefix_aliases, &to_prefix);
            let new_config_toml =
                render_prefix_config_toml(&config_toml, &to_prefix, &new_aliases)?;
            let pre_max = self
                .last_key_number_with_cfg(&cfg)?
                .max(target_tasks.iter().map(|(_, n)| *n).max().unwrap_or(0));
            if pre_max > 0 {
                self.record_high_water(pre_max)?;
            }
            let active = OpenPrefixMigration {
                version: MIGRATION_VERSION,
                project: self.project.clone(),
                from_prefix: cfg.prefix.clone(),
                to_prefix: to_prefix.clone(),
                old_aliases: cfg.prefix_aliases.clone(),
                new_aliases,
                targets: target_tasks
                    .into_iter()
                    .map(|(uid, number)| MigratedTaskRef {
                        uid: uid.as_str().to_string(),
                        number,
                    })
                    .collect(),
                old_config_toml: config_toml,
                new_config_toml,
                stage: PrefixMigrationStage::Started,
                is_undo: false,
                rolling_back: false,
                pre_max_number: pre_max,
                created_at: jiff::Timestamp::now().to_string(),
            };
            journal.active = Some(active.clone());
            save_prefix_journal(migrations_dir, &journal)?;
            if stop == Some(PrefixRenameStopPoint::AfterJournalStarted) {
                return Err(AppError::Refused(
                    "prefix rename interrupted after journal start (test stop point)".into(),
                ));
            }
            (active, false, pre_max)
        };

        let target_uids: Vec<TaskUid> = active
            .targets
            .iter()
            .filter_map(|t| TaskUid::parse(&t.uid))
            .collect();
        let what = format!(
            "rename prefix {} -> {} ({} task(s))",
            active.from_prefix,
            active.to_prefix,
            active.targets.len()
        );
        // Resumed renames cannot snapshot the pre-migration bytes, so only fresh renames record a GitNet undo commit.
        let write = (!resumed)
            .then(|| self.begin_write(&what, self.prefix_git_paths(config_path, &target_uids)));

        if active.stage == PrefixMigrationStage::Started {
            if let Some(PrefixRenameStopPoint::AfterTasksPartial(limit)) = stop {
                let partial = target_uids.iter().take(limit).cloned().collect();
                let _ = self.backend.rename_key_prefix(
                    partial,
                    active.from_prefix.clone(),
                    active.to_prefix.clone(),
                )?;
                return Err(AppError::Refused(
                    "prefix rename interrupted mid-migration (test stop point)".into(),
                ));
            }
            self.backend.rename_key_prefix(
                target_uids.clone(),
                active.from_prefix.clone(),
                active.to_prefix.clone(),
            )?;
            if resumed {
                let ChangeSet::Snapshot {
                    snapshot, tasks, ..
                } = self.backend.scan(None)?
                else {
                    return Err(AppError::Refused(
                        "cannot recover prefix rename without a complete project snapshot".into(),
                    ));
                };
                if !snapshot.complete {
                    return Err(AppError::Refused(
                        "the project snapshot is incomplete — fix unreadable or unmaterialised files before resuming".into(),
                    ));
                }
                verify_migrated_targets(&active, &active.to_prefix, &tasks)?;
            }
            active.stage = PrefixMigrationStage::TasksMigrated;
            journal.active = Some(active.clone());
            save_prefix_journal(migrations_dir, &journal)?;
            if stop == Some(PrefixRenameStopPoint::AfterTasksMigrated) {
                return Err(AppError::Refused(
                    "prefix rename interrupted after migrating tasks (test stop point)".into(),
                ));
            }
        }

        if active.stage == PrefixMigrationStage::TasksMigrated {
            let current_toml = read_config()?;
            let current_cfg = ProjectConfig::parse(&current_toml)?;
            validate_active_config(&active, &current_cfg)?;
            if !matches_prefix_state(&current_cfg, &active.to_prefix, &active.new_aliases) {
                let to_write = render_prefix_config_toml(
                    &current_toml,
                    &active.to_prefix,
                    &active.new_aliases,
                )?;
                write_config(&to_write)?;
            }
            active.stage = PrefixMigrationStage::ConfigUpdated;
            journal.active = Some(active.clone());
            save_prefix_journal(migrations_dir, &journal)?;
            if stop == Some(PrefixRenameStopPoint::AfterConfigUpdated) {
                return Err(AppError::Refused(
                    "prefix rename interrupted after updating config (test stop point)".into(),
                ));
            }
        }

        let git_commit = if let Some(write) = write {
            let post_paths = self.prefix_git_paths(config_path, &target_uids);
            write.record(&what, post_paths, None);
            match self.last_write() {
                Some(crate::LastWrite::Recorded(id)) => Some(id),
                _ => None,
            }
        } else {
            None
        };

        let completed = CompletedPrefixRename {
            version: MIGRATION_VERSION,
            project: self.project.clone(),
            from_prefix: active.from_prefix.clone(),
            to_prefix: active.to_prefix.clone(),
            old_aliases: active.old_aliases.clone(),
            new_aliases: active.new_aliases.clone(),
            targets: active.targets.clone(),
            old_config_toml: active.old_config_toml.clone(),
            new_config_toml: active.new_config_toml.clone(),
            git_commit,
            completed_at: jiff::Timestamp::now().to_string(),
        };
        journal.active = None;
        journal.history.push(completed);
        save_prefix_journal(migrations_dir, &journal)?;

        if pre_max_number > 0
            && let Err(err) = self.record_high_water(pre_max_number)
        {
            self.warn(format!(
                "prefix renamed, but the high-water mark could not be saved: {err}"
            ));
        }
        if let Err(err) = self.reconcile(now_ms) {
            self.warn(format!(
                "prefix renamed, but the task list could not be refreshed: {err}"
            ));
        }
        Ok(PrefixRenameReport {
            from_prefix: active.from_prefix,
            to_prefix: active.to_prefix,
            migrated: active.targets.len(),
            resumed,
            aliases: active.new_aliases,
        })
    }

    pub fn undo_prefix_rename(
        &self,
        config_path: Option<&Path>,
        read_config: impl Fn() -> Result<String, AppError>,
        write_config: impl Fn(&str) -> Result<(), AppError>,
        now_ms: i64,
    ) -> Result<PrefixUndoReport, AppError> {
        self.undo_prefix_rename_with_stop(config_path, read_config, write_config, now_ms, None)
    }

    pub fn undo_prefix_rename_with_stop(
        &self,
        config_path: Option<&Path>,
        read_config: impl Fn() -> Result<String, AppError>,
        write_config: impl Fn(&str) -> Result<(), AppError>,
        now_ms: i64,
        stop: Option<PrefixRenameStopPoint>,
    ) -> Result<PrefixUndoReport, AppError> {
        if !self.backend.supports_prefix_rename()
            || !self.backend.capabilities().supports(Capability::Edit)
        {
            return Err(BackendError::Unsupported {
                capability: "undoing a project prefix rename".into(),
            }
            .into());
        }
        self.check_no_open_transfer_for_project()?;
        let migrations_dir = self.migrations_dir.as_deref().ok_or_else(|| {
            BackendError::Io("project has no migrations directory configured".into())
        })?;
        let mut journal = load_prefix_journal(migrations_dir, &self.project)?.ok_or_else(|| {
            AppError::Refused(format!(
                "project `{}` has no prefix rename to undo",
                self.project
            ))
        })?;

        if let Some(existing) = journal.active.clone() {
            let current_toml = read_config()?;
            let current_cfg = ProjectConfig::parse(&current_toml)?;
            validate_active_config(&existing, &current_cfg)?;

            let ChangeSet::Snapshot {
                snapshot, tasks, ..
            } = self.backend.scan(None)?
            else {
                return Err(AppError::Refused(
                    "cannot recover prefix rename without a complete project snapshot".into(),
                ));
            };
            if !snapshot.complete {
                return Err(AppError::Refused(
                    "the project snapshot is incomplete — fix unreadable or unmaterialised files before rolling back".into(),
                ));
            }
            let existing_uids: BTreeSet<TaskUid> = tasks.values().map(|t| t.uid.clone()).collect();
            let revert_uids: Vec<TaskUid> = existing
                .targets
                .iter()
                .filter_map(|t| TaskUid::parse(&t.uid))
                .filter(|uid| existing_uids.contains(uid))
                .collect();
            let will_migrate_tasks = (!existing.is_undo && !existing.rolling_back)
                || existing.stage == PrefixMigrationStage::Started;
            if will_migrate_tasks {
                self.backend.check_prefix_rename(revert_uids.clone())?;
            } else {
                verify_migrated_targets(&existing, &existing.to_prefix, &tasks)?;
            }
            let pre_max = existing
                .pre_max_number
                .max(existing.targets.iter().map(|t| t.number).max().unwrap_or(0))
                .max(self.last_key_number_with_cfg(&current_cfg)?);
            if pre_max > 0 {
                self.record_high_water(pre_max)?;
            }

            let mut active = if existing.is_undo || existing.rolling_back {
                existing
            } else {
                let flipped = OpenPrefixMigration {
                    version: MIGRATION_VERSION,
                    project: self.project.clone(),
                    from_prefix: existing.to_prefix.clone(),
                    to_prefix: existing.from_prefix.clone(),
                    old_aliases: existing.new_aliases.clone(),
                    new_aliases: existing.old_aliases.clone(),
                    targets: existing.targets.clone(),
                    old_config_toml: existing.new_config_toml.clone(),
                    new_config_toml: existing.old_config_toml.clone(),
                    stage: PrefixMigrationStage::Started,
                    is_undo: false,
                    rolling_back: true,
                    pre_max_number: pre_max,
                    created_at: existing.created_at.clone(),
                };
                journal.active = Some(flipped.clone());
                save_prefix_journal(migrations_dir, &journal)?;
                if stop == Some(PrefixRenameStopPoint::AfterJournalStarted) {
                    return Err(AppError::Refused(
                        "prefix rename rollback interrupted after journal start (test stop point)"
                            .into(),
                    ));
                }
                flipped
            };

            let mut migrated = 0usize;
            if active.stage == PrefixMigrationStage::Started {
                if let Some(PrefixRenameStopPoint::AfterTasksPartial(limit)) = stop {
                    let partial = revert_uids.iter().take(limit).cloned().collect();
                    let _ = self.backend.rename_key_prefix(
                        partial,
                        active.from_prefix.clone(),
                        active.to_prefix.clone(),
                    )?;
                    return Err(AppError::Refused(
                        "prefix rename rollback interrupted mid-migration (test stop point)".into(),
                    ));
                }
                migrated = self.backend.rename_key_prefix(
                    revert_uids,
                    active.from_prefix.clone(),
                    active.to_prefix.clone(),
                )?;
                let ChangeSet::Snapshot {
                    snapshot, tasks, ..
                } = self.backend.scan(None)?
                else {
                    return Err(AppError::Refused(
                        "cannot recover prefix rename without a complete project snapshot".into(),
                    ));
                };
                if !snapshot.complete {
                    return Err(AppError::Refused(
                        "the project snapshot is incomplete — fix unreadable or unmaterialised files before rolling back".into(),
                    ));
                }
                verify_migrated_targets(&active, &active.to_prefix, &tasks)?;
                active.stage = PrefixMigrationStage::TasksMigrated;
                journal.active = Some(active.clone());
                save_prefix_journal(migrations_dir, &journal)?;
                if stop == Some(PrefixRenameStopPoint::AfterTasksMigrated) {
                    return Err(AppError::Refused(
                        "prefix rename rollback interrupted after migrating tasks (test stop point)"
                            .into(),
                    ));
                }
            }

            if active.stage == PrefixMigrationStage::TasksMigrated {
                let current_toml = read_config()?;
                let current_cfg = ProjectConfig::parse(&current_toml)?;
                validate_active_config(&active, &current_cfg)?;
                if !matches_prefix_state(&current_cfg, &active.to_prefix, &active.new_aliases) {
                    let restored = render_prefix_config_toml(
                        &current_toml,
                        &active.to_prefix,
                        &active.new_aliases,
                    )?;
                    write_config(&restored)?;
                }
                active.stage = PrefixMigrationStage::ConfigUpdated;
                journal.active = Some(active.clone());
                save_prefix_journal(migrations_dir, &journal)?;
                if stop == Some(PrefixRenameStopPoint::AfterConfigUpdated) {
                    return Err(AppError::Refused(
                        "prefix rename rollback interrupted after updating config (test stop point)"
                            .into(),
                    ));
                }
            }

            let final_toml = read_config()?;
            let final_cfg = ProjectConfig::parse(&final_toml)?;
            validate_active_config(&active, &final_cfg)?;

            if active.is_undo
                && journal.history.last().is_some_and(|last| {
                    last.from_prefix == active.to_prefix && last.to_prefix == active.from_prefix
                })
            {
                journal.history.pop();
            }
            let rolled_back_interrupted = active.rolling_back;
            journal.active = None;
            save_prefix_journal(migrations_dir, &journal)?;
            if let Err(err) = self.reconcile(now_ms) {
                let action = if rolled_back_interrupted {
                    "prefix rename rolled back"
                } else {
                    "prefix rename undone"
                };
                self.warn(format!(
                    "{action}, but the task list could not be refreshed: {err}"
                ));
            }
            return Ok(PrefixUndoReport {
                from_prefix: active.from_prefix,
                to_prefix: active.to_prefix,
                migrated,
                rolled_back_interrupted,
                aliases: active.new_aliases,
            });
        }

        let Some(last) = journal.history.last().cloned() else {
            return Err(AppError::Refused(format!(
                "project `{}` has no prefix rename to undo",
                self.project
            )));
        };

        let current_toml = read_config()?;
        let current_cfg = ProjectConfig::parse(&current_toml)?;
        if current_cfg.prefix != last.to_prefix {
            return Err(AppError::Refused(format!(
                "cannot undo prefix rename `{}` -> `{}`: current prefix is `{}`",
                last.from_prefix, last.to_prefix, current_cfg.prefix
            )));
        }

        let ChangeSet::Snapshot {
            snapshot, tasks, ..
        } = self.backend.scan(None)?
        else {
            return Err(AppError::Refused(
                "cannot undo prefix rename without a complete project snapshot".into(),
            ));
        };
        if !snapshot.complete {
            return Err(AppError::Refused(
                "the project snapshot is incomplete — fix unreadable or unmaterialised files before undoing".into(),
            ));
        }
        let mut seen_uids = BTreeSet::new();
        for obs in &snapshot.observed {
            if let Some(uid) = &obs.uid
                && !seen_uids.insert(uid.clone())
            {
                return Err(AppError::Refused(format!(
                    "duplicate task copy detected for uid {} — resolve copies before undoing the prefix rename",
                    uid.as_str()
                )));
            }
        }
        let target_uids: BTreeSet<TaskUid> = last
            .targets
            .iter()
            .filter_map(|t| TaskUid::parse(&t.uid))
            .collect();
        for task in tasks.values() {
            if task.key.prefix == last.to_prefix && !target_uids.contains(&task.uid) {
                return Err(AppError::Refused(format!(
                    "cannot undo prefix rename `{}` -> `{}`: task {} was created after the rename — remove or undo it first, or run `cadet project prefix rename {} {}` to migrate all tasks to `{}` while keeping `{}` as an alias",
                    last.from_prefix,
                    last.to_prefix,
                    task.key,
                    crate::shell_quote_arg(&last.from_prefix),
                    crate::shell_quote_arg(&self.project),
                    last.from_prefix,
                    last.to_prefix,
                )));
            }
        }
        let surviving: Vec<(TaskUid, u32)> = tasks
            .values()
            .filter(|t| target_uids.contains(&t.uid) && t.key.prefix == last.to_prefix)
            .map(|t| (t.uid.clone(), t.key.number))
            .collect();
        let surviving_numbers: BTreeSet<u32> = surviving.iter().map(|(_, n)| *n).collect();
        for task in tasks.values() {
            if task.key.prefix == last.from_prefix
                && !target_uids.contains(&task.uid)
                && surviving_numbers.contains(&task.key.number)
            {
                return Err(AppError::Refused(format!(
                    "cannot undo prefix rename: key `{}-{}` already exists in this project",
                    last.from_prefix, task.key.number
                )));
            }
        }
        let transfers = self.backend.list_transfers()?;
        if let Some((path, reason)) = transfers.malformed.first() {
            return Err(AppError::Refused(format!(
                "malformed transfer record `{path}` ({reason}) — repair it before undoing"
            )));
        }
        if !last.old_aliases.contains(&last.to_prefix)
            && let Some(rec) = transfers
                .records
                .iter()
                .find(|r| r.from_key.prefix == last.to_prefix)
        {
            return Err(AppError::Refused(format!(
                "cannot undo prefix rename `{}` -> `{}`: transfer record `{}` exists under `{}` — run `cadet project prefix rename {} {}` to keep `{}` as an alias",
                last.from_prefix,
                last.to_prefix,
                rec.from_key,
                last.to_prefix,
                crate::shell_quote_arg(&last.from_prefix),
                crate::shell_quote_arg(&self.project),
                last.to_prefix,
            )));
        }

        let pre_undo_max = self
            .last_key_number_with_cfg(&current_cfg)?
            .max(surviving.iter().map(|(_, n)| *n).max().unwrap_or(0));
        if pre_undo_max > 0 {
            self.record_high_water(pre_undo_max)?;
        }

        if let Some(commit_id) = last.git_commit.as_deref()
            && self.git.is_some()
            && let Ok(next) = self.next_undo(false)
            && (next.id == commit_id || next.id.starts_with(commit_id))
            && self.plan_undo(false, false).is_ok()
        {
            self.undo_change(Some(commit_id), false)?;
            if let Err(err) = self.reconcile_after_undo(now_ms) {
                self.warn(format!(
                    "prefix rename undone, but the task list could not be refreshed: {err}"
                ));
            }
            return Ok(PrefixUndoReport {
                from_prefix: last.to_prefix,
                to_prefix: last.from_prefix,
                migrated: surviving.len(),
                rolled_back_interrupted: false,
                aliases: last.old_aliases,
            });
        }

        let mut revert_uids: Vec<TaskUid> = surviving.iter().map(|(uid, _)| uid.clone()).collect();
        revert_uids.sort();
        self.backend.check_prefix_rename(revert_uids.clone())?;
        let restored_toml =
            render_prefix_config_toml(&current_toml, &last.from_prefix, &last.old_aliases)?;
        let mut active_undo = OpenPrefixMigration {
            version: MIGRATION_VERSION,
            project: self.project.clone(),
            from_prefix: last.to_prefix.clone(),
            to_prefix: last.from_prefix.clone(),
            old_aliases: current_cfg.prefix_aliases.clone(),
            new_aliases: last.old_aliases.clone(),
            targets: surviving
                .iter()
                .map(|(uid, number)| MigratedTaskRef {
                    uid: uid.as_str().to_string(),
                    number: *number,
                })
                .collect(),
            old_config_toml: current_toml,
            new_config_toml: restored_toml.clone(),
            stage: PrefixMigrationStage::Started,
            is_undo: true,
            rolling_back: false,
            pre_max_number: pre_undo_max,
            created_at: jiff::Timestamp::now().to_string(),
        };
        journal.active = Some(active_undo.clone());
        save_prefix_journal(migrations_dir, &journal)?;

        let git_paths = self.prefix_git_paths(config_path, &revert_uids);
        let what = format!(
            "undo prefix rename {} -> {} ({} task(s))",
            last.from_prefix,
            last.to_prefix,
            revert_uids.len()
        );
        let write = self.begin_write(&what, git_paths);
        let migrated = self.backend.rename_key_prefix(
            revert_uids.clone(),
            last.to_prefix.clone(),
            last.from_prefix.clone(),
        )?;
        active_undo.stage = PrefixMigrationStage::TasksMigrated;
        journal.active = Some(active_undo.clone());
        save_prefix_journal(migrations_dir, &journal)?;

        write_config(&restored_toml)?;
        active_undo.stage = PrefixMigrationStage::ConfigUpdated;
        journal.active = Some(active_undo);
        save_prefix_journal(migrations_dir, &journal)?;

        let post_paths = self.prefix_git_paths(config_path, &revert_uids);
        write.record(&what, post_paths, None);

        journal.active = None;
        journal.history.pop();
        save_prefix_journal(migrations_dir, &journal)?;
        if let Err(err) = self.reconcile(now_ms) {
            self.warn(format!(
                "prefix rename undone, but the task list could not be refreshed: {err}"
            ));
        }
        Ok(PrefixUndoReport {
            from_prefix: last.to_prefix,
            to_prefix: last.from_prefix,
            migrated,
            rolled_back_interrupted: false,
            aliases: last.old_aliases,
        })
    }

    fn prefix_git_paths(
        &self,
        config_path: Option<&Path>,
        uids: &[TaskUid],
    ) -> Result<Vec<String>, crate::GitError> {
        if self.git.is_none() {
            return Ok(Vec::new());
        }
        let mut paths = Vec::with_capacity(uids.len() + 1);
        if let Some(cfg_path) = config_path {
            paths.push(cfg_path.display().to_string());
        }
        for uid in uids {
            paths.extend(self.location(uid)?);
        }
        Ok(paths)
    }

    pub fn resolve_key_alias(&self, key: &TaskKey) -> Result<Option<TaskKey>, AppError> {
        let cfg = self.backend.load_project()?;
        Ok(cfg.resolve_alias_key(key))
    }

    pub fn resolve_cached_key_alias(&self, key: &TaskKey) -> Result<Option<TaskKey>, AppError> {
        let cfg = match self.load_cached_project() {
            Ok(cfg) => cfg,
            Err(AppError::NoCachedProject(_)) => return Ok(None),
            Err(err) => return Err(err),
        };
        Ok(cfg.resolve_alias_key(key))
    }

    pub(crate) fn canonicalize_key(&self, key: &TaskKey) -> Result<TaskKey, AppError> {
        if self.has_key(key)? {
            return Ok(key.clone());
        }
        if let Some(canonical) = self.resolve_key_alias(key)?
            && self.has_key(&canonical)?
        {
            return Ok(canonical);
        }
        Ok(key.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::GitNet;
    use cadet_backend_local_db::LocalDbBackend;
    use cadet_backend_markdown::MarkdownBackend;
    use cadet_core::{Backend, Priority, Task, TransferRecord};
    use cadet_store_sqlite::SqliteIndex;
    use std::collections::BTreeMap;

    fn base_toml(prefix: &str) -> String {
        format!(
            "# project header\n[project]\nid = \"demo\"\nname = \"Demo\"\nprefix = \"{prefix}\"\n\n[workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
        )
    }

    fn seed_task(backend: &dyn Backend, prefix: &str, number: u32, title: &str) -> Task {
        let now = jiff::Timestamp::now();
        let task = Task {
            uid: TaskUid::generate(),
            key: TaskKey::new(prefix, number),
            title: title.into(),
            state: "todo".into(),
            created: now,
            updated: now,
            due: None,
            priority: Priority::Normal,
            tags: vec![],
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: vec![],
            parent: None,
            fields: BTreeMap::new(),
            body: format!("body for {title}\n"),
        };
        backend.put(task.clone(), None, Default::default()).unwrap();
        task
    }

    struct MdFixture {
        _dir: tempfile::TempDir,
        store: PathBuf,
        migrations: PathBuf,
        index_path: PathBuf,
        repos: PathBuf,
    }

    impl MdFixture {
        fn new(prefix: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = dir.path().join("project");
            let migrations = dir.path().join("migrations");
            let repos = dir.path().join("repos");
            let index_path = dir.path().join("index.db");
            std::fs::create_dir_all(&store).unwrap();
            let store = std::fs::canonicalize(&store).unwrap();
            std::fs::write(store.join("project.toml"), base_toml(prefix)).unwrap();
            Self {
                _dir: dir,
                store,
                migrations,
                index_path,
                repos,
            }
        }

        fn open(&self) -> App {
            let index = SqliteIndex::open(&self.index_path).unwrap();
            let git = GitNet::for_folder(&self.repos, "demo", &self.store, &self.store).unwrap();
            App::new(
                Box::new(MarkdownBackend::new(self.store.clone())),
                index,
                Some(git),
                "demo".into(),
            )
            .with_migrations_dir(self.migrations.clone())
        }

        fn config_path(&self) -> PathBuf {
            self.store.join("project.toml")
        }

        fn read_cfg(&self) -> Result<String, AppError> {
            std::fs::read_to_string(self.config_path())
                .map_err(|e| BackendError::Io(e.to_string()).into())
        }

        fn write_cfg(&self, body: &str) -> Result<(), AppError> {
            std::fs::write(self.config_path(), body)
                .map_err(|e| BackendError::Io(e.to_string()).into())
        }
    }

    struct DbFixture {
        _dir: tempfile::TempDir,
        db_path: PathBuf,
        cfg_path: PathBuf,
        migrations: PathBuf,
        index_path: PathBuf,
    }

    impl DbFixture {
        fn new(prefix: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("demo.db");
            let cfg_path = dir.path().join("demo.toml");
            let migrations = dir.path().join("migrations");
            let index_path = dir.path().join("index.db");
            std::fs::write(&cfg_path, base_toml(prefix)).unwrap();
            let _ = LocalDbBackend::open(&db_path).unwrap();
            Self {
                _dir: dir,
                db_path,
                cfg_path,
                migrations,
                index_path,
            }
        }

        fn open(&self) -> App {
            let index = SqliteIndex::open(&self.index_path).unwrap();
            let backend = LocalDbBackend::open(&self.db_path).unwrap();
            App::new(Box::new(backend), index, None, "demo".into())
                .with_migrations_dir(self.migrations.clone())
        }

        fn read_cfg(&self) -> Result<String, AppError> {
            std::fs::read_to_string(&self.cfg_path)
                .map_err(|e| BackendError::Io(e.to_string()).into())
        }

        fn write_cfg(&self, body: &str) -> Result<(), AppError> {
            std::fs::write(&self.cfg_path, body).map_err(|e| BackendError::Io(e.to_string()).into())
        }
    }

    #[test]
    fn markdown_rename_preserves_formatting_updated_and_supports_git_undo() {
        let fix = MdFixture::new("OLD");
        let app = fix.open();
        let t1 = seed_task(&*app.backend, "OLD", 1, "First");
        let t2 = seed_task(&*app.backend, "OLD", 2, "Second");
        app.reconcile(1000).unwrap();

        let file1 = fix.store.join("first.md");
        let original = format!(
            "---\n# keep comment\nuid: {}\nkey: OLD-1\ntitle: \"First\"\nstate: todo\ncreated: {}\nupdated: {}\ncustom_note: keep me\n---\n\nbody one\n",
            t1.uid.as_str(),
            t1.created,
            t1.updated,
        );
        std::fs::write(&file1, &original).unwrap();
        app.reconcile(2000).unwrap();

        let report = app
            .rename_prefix(
                "NEW",
                Some(&fix.config_path()),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                3000,
            )
            .unwrap();
        assert_eq!(report.from_prefix, "OLD");
        assert_eq!(report.to_prefix, "NEW");
        assert_eq!(report.migrated, 2);
        assert!(!report.resumed);
        assert_eq!(report.aliases, vec!["OLD".to_string()]);

        let after_file1 = std::fs::read_to_string(&file1).unwrap();
        assert_eq!(after_file1, original.replace("key: OLD-1", "key: NEW-1"));
        assert!(fix.read_cfg().unwrap().contains("# project header"));
        assert_eq!(app.get_by_key(&TaskKey::new("OLD", 1)).unwrap().uid, t1.uid);
        assert_eq!(app.get_by_key(&TaskKey::new("NEW", 2)).unwrap().uid, t2.uid);

        let undone = app.undo_change(None, false).unwrap();
        assert!(
            undone
                .changes
                .iter()
                .any(|c| c.contains("rename prefix OLD -> NEW")),
            "{:?}",
            undone.changes
        );
        app.reconcile_after_undo(4000).unwrap();
        assert_eq!(app.load_project().unwrap().prefix, "OLD");
        assert!(app.load_project().unwrap().prefix_aliases.is_empty());
        assert_eq!(std::fs::read_to_string(&file1).unwrap(), original);
        assert!(app.last_completed_prefix_rename().unwrap().is_none());
    }

    #[test]
    fn recovery_resume_and_rollback_at_every_stop_point() {
        for stop in [
            PrefixRenameStopPoint::AfterJournalStarted,
            PrefixRenameStopPoint::AfterTasksPartial(1),
            PrefixRenameStopPoint::AfterTasksMigrated,
            PrefixRenameStopPoint::AfterConfigUpdated,
        ] {
            let fix = MdFixture::new("OLD");
            let app = fix.open();
            let t1 = seed_task(&*app.backend, "OLD", 1, "Alpha");
            let t2 = seed_task(&*app.backend, "OLD", 2, "Beta");
            app.reconcile(1000).unwrap();

            let err = app
                .rename_prefix_with_stop(
                    "NEW",
                    Some(&fix.config_path()),
                    || fix.read_cfg(),
                    |b| fix.write_cfg(b),
                    2000,
                    Some(stop),
                )
                .unwrap_err();
            assert!(
                err.to_string().contains("test stop point"),
                "{stop:?}: {err}"
            );
            assert!(app.open_prefix_migration().unwrap().is_some());

            let blocked = app.add("Blocked");
            assert!(
                blocked
                    .unwrap_err()
                    .to_string()
                    .contains("interrupted prefix rename"),
                "{stop:?}"
            );

            let resumed = app
                .rename_prefix(
                    "NEW",
                    Some(&fix.config_path()),
                    || fix.read_cfg(),
                    |b| fix.write_cfg(b),
                    3000,
                )
                .unwrap();
            assert!(resumed.resumed, "{stop:?}");
            assert!(app.open_prefix_migration().unwrap().is_none());
            assert_eq!(app.load_project().unwrap().prefix, "NEW");
            assert_eq!(app.get_by_key(&TaskKey::new("OLD", 1)).unwrap().uid, t1.uid);
            assert_eq!(app.get_by_key(&TaskKey::new("NEW", 2)).unwrap().uid, t2.uid);

            let fix_rb = MdFixture::new("OLD");
            let app_rb = fix_rb.open();
            let r1 = seed_task(&*app_rb.backend, "OLD", 1, "Alpha");
            let r2 = seed_task(&*app_rb.backend, "OLD", 2, "Beta");
            app_rb.reconcile(1000).unwrap();
            let _ = app_rb
                .rename_prefix_with_stop(
                    "NEW",
                    Some(&fix_rb.config_path()),
                    || fix_rb.read_cfg(),
                    |b| fix_rb.write_cfg(b),
                    2000,
                    Some(stop),
                )
                .unwrap_err();
            let undo = app_rb
                .undo_prefix_rename(
                    Some(&fix_rb.config_path()),
                    || fix_rb.read_cfg(),
                    |b| fix_rb.write_cfg(b),
                    3000,
                )
                .unwrap();
            assert!(undo.rolled_back_interrupted, "{stop:?}");
            assert!(app_rb.open_prefix_migration().unwrap().is_none());
            assert_eq!(app_rb.load_project().unwrap().prefix, "OLD");
            assert!(app_rb.load_project().unwrap().prefix_aliases.is_empty());
            assert_eq!(
                app_rb.get_by_key(&TaskKey::new("OLD", 1)).unwrap().uid,
                r1.uid
            );
            assert_eq!(
                app_rb.get_by_key(&TaskKey::new("OLD", 2)).unwrap().uid,
                r2.uid
            );
            assert!(
                app_rb.next_undo(false).is_err(),
                "{stop:?}: rollback must not leave an undoable commit"
            );
        }
    }

    #[test]
    fn local_db_multi_hop_rename_undo_edit_and_new_task_guard() {
        let fix = DbFixture::new("AAA");
        let app = fix.open();
        let t1 = seed_task(&*app.backend, "AAA", 1, "One");
        app.reconcile(1000).unwrap();

        app.rename_prefix("BBB", None, || fix.read_cfg(), |b| fix.write_cfg(b), 2000)
            .unwrap();
        app.rename_prefix("CCC", None, || fix.read_cfg(), |b| fix.write_cfg(b), 3000)
            .unwrap();
        assert_eq!(app.load_project().unwrap().prefix, "CCC");
        assert_eq!(
            app.load_project().unwrap().prefix_aliases,
            vec!["AAA".to_string(), "BBB".to_string()]
        );
        assert_eq!(app.get_by_key(&TaskKey::new("AAA", 1)).unwrap().uid, t1.uid);
        assert_eq!(app.get_by_key(&TaskKey::new("BBB", 1)).unwrap().uid, t1.uid);

        app.update(
            &TaskKey::new("AAA", 1),
            crate::TaskChanges {
                title: Some("Edited".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let added = app.add("New task").unwrap();
        assert_eq!(added.key, TaskKey::new("CCC", 2));
        let err = app
            .undo_prefix_rename(None, || fix.read_cfg(), |b| fix.write_cfg(b), 4000)
            .unwrap_err();
        assert!(err.to_string().contains("CCC-2"), "{err}");

        app.delete(&added.key).unwrap();
        let u1 = app
            .undo_prefix_rename(None, || fix.read_cfg(), |b| fix.write_cfg(b), 5000)
            .unwrap();
        assert_eq!(u1.to_prefix, "BBB");
        assert_eq!(
            app.get_by_key(&TaskKey::new("BBB", 1)).unwrap().title,
            "Edited"
        );
        let u2 = app
            .undo_prefix_rename(None, || fix.read_cfg(), |b| fix.write_cfg(b), 6000)
            .unwrap();
        assert_eq!(u2.to_prefix, "AAA");
        assert!(app.load_project().unwrap().prefix_aliases.is_empty());
        assert_eq!(
            app.get_by_key(&TaskKey::new("AAA", 1)).unwrap().title,
            "Edited"
        );
    }

    #[test]
    fn refuses_collisions_and_index_rebuild_preserves_high_water() {
        let fix = MdFixture::new("OLD");
        let app = fix.open();
        let _t1 = seed_task(&*app.backend, "OLD", 1, "One");
        let _t2 = seed_task(&*app.backend, "OLD", 5, "Five");
        app.backend
            .record_transfer(TransferRecord {
                from_key: TaskKey::new("OLD", 9),
                uid: TaskUid::generate(),
                to_project: "other".into(),
                to_key: TaskKey::new("OTH", 1),
                transferred_at: jiff::Timestamp::now(),
            })
            .unwrap();
        app.reconcile(1000).unwrap();

        app.backend
            .record_transfer(TransferRecord {
                from_key: TaskKey::new("CLASH", 1),
                uid: TaskUid::generate(),
                to_project: "other".into(),
                to_key: TaskKey::new("OTH", 2),
                transferred_at: jiff::Timestamp::now(),
            })
            .unwrap();
        let err = app
            .rename_prefix(
                "CLASH",
                Some(&fix.config_path()),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                2000,
            )
            .unwrap_err();
        assert!(err.to_string().contains("CLASH-1"), "{err}");
        assert_eq!(app.load_project().unwrap().prefix, "OLD");

        app.rename_prefix(
            "NEW",
            Some(&fix.config_path()),
            || fix.read_cfg(),
            |b| fix.write_cfg(b),
            3000,
        )
        .unwrap();
        drop(app);
        std::fs::remove_file(&fix.index_path).unwrap();

        let rebuilt = fix.open();
        rebuilt.reconcile(4000).unwrap();
        assert_eq!(
            rebuilt.get_by_key(&TaskKey::new("OLD", 5)).unwrap().key,
            TaskKey::new("NEW", 5)
        );
        let next = rebuilt.add("After rebuild").unwrap();
        assert_eq!(next.key, TaskKey::new("NEW", 10));
    }

    #[test]
    fn recovers_interrupted_completed_rename_undo() {
        let fix = MdFixture::new("OLD");
        let app = fix.open();
        let t1 = seed_task(&*app.backend, "OLD", 1, "Alpha");
        let t2 = seed_task(&*app.backend, "OLD", 2, "Beta");
        app.reconcile(1000).unwrap();

        app.rename_prefix(
            "NEW",
            Some(&fix.config_path()),
            || fix.read_cfg(),
            |b| fix.write_cfg(b),
            2000,
        )
        .unwrap();

        let current_toml = fix.read_cfg().unwrap();
        let restored_toml = render_prefix_config_toml(&current_toml, "OLD", &[]).unwrap();
        let mut journal = load_prefix_journal(&fix.migrations, "demo")
            .unwrap()
            .unwrap();
        app.backend
            .rename_key_prefix(vec![t1.uid.clone()], "NEW".into(), "OLD".into())
            .unwrap();
        journal.active = Some(OpenPrefixMigration {
            version: MIGRATION_VERSION,
            project: "demo".into(),
            from_prefix: "NEW".into(),
            to_prefix: "OLD".into(),
            old_aliases: vec!["OLD".into()],
            new_aliases: vec![],
            targets: vec![
                MigratedTaskRef {
                    uid: t1.uid.as_str().to_string(),
                    number: 1,
                },
                MigratedTaskRef {
                    uid: t2.uid.as_str().to_string(),
                    number: 2,
                },
            ],
            old_config_toml: current_toml,
            new_config_toml: restored_toml,
            stage: PrefixMigrationStage::Started,
            is_undo: true,
            rolling_back: false,
            pre_max_number: 2,
            created_at: jiff::Timestamp::now().to_string(),
        });
        save_prefix_journal(&fix.migrations, &journal).unwrap();

        let err = app.add("Blocked").unwrap_err().to_string();
        assert!(err.contains("interrupted prefix rename undo"), "{err}");
        assert!(!err.contains("roll back with"), "{err}");

        let report = app
            .undo_prefix_rename(
                Some(&fix.config_path()),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                3000,
            )
            .unwrap();
        assert!(!report.rolled_back_interrupted);
        assert_eq!(report.to_prefix, "OLD");
        assert!(app.open_prefix_migration().unwrap().is_none());
        assert!(app.last_completed_prefix_rename().unwrap().is_none());
        assert_eq!(app.load_project().unwrap().prefix, "OLD");
        assert_eq!(app.get_by_key(&TaskKey::new("OLD", 1)).unwrap().uid, t1.uid);
        assert_eq!(app.get_by_key(&TaskKey::new("OLD", 2)).unwrap().uid, t2.uid);
    }

    #[test]
    fn recovery_preserves_deleted_and_transferred_high_water_across_index_delete() {
        for (highest_mode, stop_point, resume) in [
            ("deleted", PrefixRenameStopPoint::AfterJournalStarted, true),
            (
                "deleted",
                PrefixRenameStopPoint::AfterTasksPartial(1),
                false,
            ),
            ("deleted", PrefixRenameStopPoint::AfterConfigUpdated, true),
            (
                "transferred",
                PrefixRenameStopPoint::AfterJournalStarted,
                false,
            ),
            (
                "transferred",
                PrefixRenameStopPoint::AfterTasksMigrated,
                true,
            ),
        ] {
            let fix = MdFixture::new("OLD");
            let app = fix.open();
            let t1 = app.add("Surviving").unwrap();
            let t2 = app.add("Highest").unwrap();
            if highest_mode == "deleted" {
                app.delete(&t2.key).unwrap();
            } else {
                app.backend
                    .record_transfer(TransferRecord {
                        from_key: t2.key.clone(),
                        uid: t2.uid.clone(),
                        to_project: "other".into(),
                        to_key: TaskKey::new("OTH", 1),
                        transferred_at: jiff::Timestamp::now(),
                    })
                    .unwrap();
                app.delete(&t2.key).unwrap();
                let _ = std::fs::remove_file(fix.store.join("high-water.toml"));
            }

            let err = app
                .rename_prefix_with_stop(
                    "NEW",
                    Some(&fix.config_path()),
                    || fix.read_cfg(),
                    |b| fix.write_cfg(b),
                    1000,
                    Some(stop_point),
                )
                .unwrap_err();
            assert!(
                err.to_string().contains("interrupted"),
                "{highest_mode}/{stop_point:?}: {err}"
            );
            assert_eq!(
                app.backend.persisted_high_water().unwrap(),
                Some(2),
                "pre-rename max must be persisted before interruption ({highest_mode}/{stop_point:?})"
            );

            drop(app);
            for suffix in ["index.db", "index.db-wal", "index.db-shm"] {
                let _ = std::fs::remove_file(fix._dir.path().join(suffix));
            }

            let recovered = fix.open();
            let expected_prefix = if resume {
                let rep = recovered
                    .rename_prefix(
                        "NEW",
                        Some(&fix.config_path()),
                        || fix.read_cfg(),
                        |b| fix.write_cfg(b),
                        2000,
                    )
                    .unwrap();
                assert!(rep.resumed);
                "NEW"
            } else {
                let rep = recovered
                    .undo_prefix_rename(
                        Some(&fix.config_path()),
                        || fix.read_cfg(),
                        |b| fix.write_cfg(b),
                        2000,
                    )
                    .unwrap();
                assert!(rep.rolled_back_interrupted);
                "OLD"
            };

            assert_eq!(
                recovered
                    .get_by_key(&TaskKey::new(expected_prefix, 1))
                    .unwrap()
                    .uid,
                t1.uid
            );
            let minted = recovered.add("After recovery").unwrap();
            assert_eq!(
                minted.key,
                TaskKey::new(expected_prefix, 3),
                "{highest_mode}/{stop_point:?}/resume={resume}"
            );
            assert!(recovered.get_by_key(&TaskKey::new("OLD", 2)).is_err());
            assert!(recovered.get_by_key(&TaskKey::new("NEW", 2)).is_err());
        }

        let db_fix = DbFixture::new("OLD");
        let app = db_fix.open();
        let t1 = app.add("Keep").unwrap();
        let t2 = app.add("Delete me").unwrap();
        app.delete(&t2.key).unwrap();
        let err = app
            .rename_prefix_with_stop(
                "NEW",
                Some(&db_fix.cfg_path),
                || db_fix.read_cfg(),
                |b| db_fix.write_cfg(b),
                1000,
                Some(PrefixRenameStopPoint::AfterJournalStarted),
            )
            .unwrap_err();
        assert!(err.to_string().contains("interrupted"), "{err}");
        assert_eq!(app.backend.persisted_high_water().unwrap(), Some(2));
        drop(app);
        for suffix in ["index.db", "index.db-wal", "index.db-shm"] {
            let _ = std::fs::remove_file(db_fix._dir.path().join(suffix));
        }
        let recovered = db_fix.open();
        let rep = recovered
            .rename_prefix(
                "NEW",
                Some(&db_fix.cfg_path),
                || db_fix.read_cfg(),
                |b| db_fix.write_cfg(b),
                2000,
            )
            .unwrap();
        assert!(rep.resumed);
        assert_eq!(
            recovered.get_by_key(&TaskKey::new("NEW", 1)).unwrap().uid,
            t1.uid
        );
        let minted = recovered.add("After db recovery").unwrap();
        assert_eq!(minted.key, TaskKey::new("NEW", 3));
        assert!(recovered.get_by_key(&TaskKey::new("OLD", 2)).is_err());
        assert!(recovered.get_by_key(&TaskKey::new("NEW", 2)).is_err());
    }

    #[test]
    fn add_with_uid_refuses_during_interrupted_rename_and_succeeds_after_recovery() {
        for resume in [true, false] {
            let fix = MdFixture::new("OLD");
            let app = fix.open();
            let t1 = app.add("Existing").unwrap();
            let err = app
                .rename_prefix_with_stop(
                    "NEW",
                    Some(&fix.config_path()),
                    || fix.read_cfg(),
                    |b| fix.write_cfg(b),
                    1000,
                    Some(PrefixRenameStopPoint::AfterTasksPartial(1)),
                )
                .unwrap_err();
            assert!(err.to_string().contains("interrupted"), "{err}");

            let queued_uid = TaskUid::generate();
            let draft = crate::TaskDraft {
                title: "Queued creation".into(),
                ..Default::default()
            };
            let add_err = app
                .add_with_uid(draft.clone(), queued_uid.clone())
                .unwrap_err()
                .to_string();
            assert!(add_err.contains("interrupted prefix rename"), "{add_err}");
            assert!(app.backend.get(queued_uid.clone()).unwrap().is_none());

            let expected_prefix = if resume {
                let rep = app
                    .rename_prefix(
                        "NEW",
                        Some(&fix.config_path()),
                        || fix.read_cfg(),
                        |b| fix.write_cfg(b),
                        2000,
                    )
                    .unwrap();
                assert!(rep.resumed);
                "NEW"
            } else {
                let rep = app
                    .undo_prefix_rename(
                        Some(&fix.config_path()),
                        || fix.read_cfg(),
                        |b| fix.write_cfg(b),
                        2000,
                    )
                    .unwrap();
                assert!(rep.rolled_back_interrupted);
                "OLD"
            };

            let outcome = app.add_with_uid(draft, queued_uid.clone()).unwrap();
            assert_eq!(outcome.task.uid, queued_uid);
            assert_eq!(outcome.task.key, TaskKey::new(expected_prefix, 2));
            assert_eq!(
                app.get_by_key(&TaskKey::new(expected_prefix, 1))
                    .unwrap()
                    .uid,
                t1.uid
            );
            assert_eq!(
                app.get_by_key(&TaskKey::new(expected_prefix, 2))
                    .unwrap()
                    .uid,
                queued_uid
            );
        }

        let db_fix = DbFixture::new("OLD");
        let app = db_fix.open();
        let t1 = app.add("Existing db").unwrap();
        let err = app
            .rename_prefix_with_stop(
                "NEW",
                Some(&db_fix.cfg_path),
                || db_fix.read_cfg(),
                |b| db_fix.write_cfg(b),
                1000,
                Some(PrefixRenameStopPoint::AfterJournalStarted),
            )
            .unwrap_err();
        assert!(err.to_string().contains("interrupted"), "{err}");

        let queued_uid = TaskUid::generate();
        let draft = crate::TaskDraft {
            title: "Queued db creation".into(),
            ..Default::default()
        };
        let add_err = app
            .add_with_uid(draft.clone(), queued_uid.clone())
            .unwrap_err()
            .to_string();
        assert!(add_err.contains("interrupted prefix rename"), "{add_err}");
        assert!(app.backend.get(queued_uid.clone()).unwrap().is_none());

        let rep = app
            .rename_prefix(
                "NEW",
                Some(&db_fix.cfg_path),
                || db_fix.read_cfg(),
                |b| db_fix.write_cfg(b),
                2000,
            )
            .unwrap();
        assert!(rep.resumed);
        let outcome = app.add_with_uid(draft, queued_uid.clone()).unwrap();
        assert_eq!(outcome.task.uid, queued_uid);
        assert_eq!(outcome.task.key, TaskKey::new("NEW", 2));
        assert_eq!(app.get_by_key(&TaskKey::new("NEW", 1)).unwrap().uid, t1.uid);
    }

    #[test]
    fn shared_read_and_refresh_cache_backfill_high_transferred_old_key_when_durable_mark_missing() {
        let fix = MdFixture::new("OLD");
        let app = fix.open();
        let t1 = app.add("Surviving").unwrap();
        app.reconcile(1_000).unwrap();

        app.rename_prefix(
            "NEW",
            Some(&fix.config_path()),
            || fix.read_cfg(),
            |b| fix.write_cfg(b),
            1_500,
        )
        .unwrap();
        assert_eq!(app.index.high_water("demo").unwrap(), 1);
        assert_eq!(app.backend.persisted_high_water().unwrap(), Some(1));
        assert!(app.reconcile_read_only().unwrap());

        let moved_uid = TaskUid::generate();
        app.backend
            .record_transfer(TransferRecord {
                from_key: TaskKey::new("OLD", 9),
                uid: moved_uid,
                to_project: "other".into(),
                to_key: TaskKey::new("OTH", 1),
                transferred_at: jiff::Timestamp::now(),
            })
            .unwrap();
        assert!(app.index.high_water("demo").unwrap() < 9);
        assert_eq!(app.backend.persisted_high_water().unwrap(), Some(1));

        assert!(
            !app.reconcile_read_only().unwrap(),
            "shared read must fall back when restored transferred OLD-9 exceeds index and durable mark 1"
        );

        app.update(
            &TaskKey::new("NEW", 1),
            crate::TaskChanges {
                title: Some("Surviving edited".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            !app.reconcile_read_only().unwrap(),
            "refresh_cache must not mark snapshot clean while durable high-water 1 lags transferred OLD-9"
        );

        app.reconcile(2_000).unwrap();
        assert_eq!(app.index.high_water("demo").unwrap(), 9);
        assert_eq!(app.backend.persisted_high_water().unwrap(), Some(9));
        assert!(app.reconcile_read_only().unwrap());

        drop(app);
        std::fs::remove_file(fix.store.join("high-water.toml")).unwrap();
        for suffix in ["index.db", "index.db-wal", "index.db-shm"] {
            let _ = std::fs::remove_file(fix._dir.path().join(suffix));
        }

        let rebuilt = fix.open();
        assert_eq!(rebuilt.index.high_water("demo").unwrap(), 0);
        assert_eq!(rebuilt.backend.persisted_high_water().unwrap(), None);
        assert!(
            !rebuilt.reconcile_read_only().unwrap(),
            "shared read must fall back to rebuild missing durable high-water and index from transferred OLD-9"
        );

        rebuilt.reconcile(3_000).unwrap();
        assert_eq!(rebuilt.index.high_water("demo").unwrap(), 9);
        assert_eq!(rebuilt.backend.persisted_high_water().unwrap(), Some(9));
        assert!(rebuilt.reconcile_read_only().unwrap());

        let next = rebuilt.add("After backfill").unwrap();
        assert_eq!(next.key, TaskKey::new("NEW", 10));
        assert_eq!(
            rebuilt.get_by_key(&TaskKey::new("OLD", 1)).unwrap().uid,
            t1.uid
        );
    }

    #[test]
    fn two_terminal_done_confirmation_deduplicates_aliases_across_rename_and_refuses_reassignment()
    {
        let fix = MdFixture::new("OLD");
        fix.write_cfg(
            "[project]\nid = \"demo\"\nname = \"Demo\"\nprefix = \"OLD\"\n\n\
             [workflow]\nstates = [\"open\", \"shipped\", \"wontfix\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"wontfix\"]\n",
        )
        .unwrap();
        let app = fix.open();
        app.reconcile(1_000).unwrap();

        let t1 = app.add("Alpha").unwrap();
        let t2 = app.add("Beta").unwrap();
        let t3 = app.add("Charlie").unwrap();

        app.rename_prefix(
            "NEW",
            Some(&fix.config_path()),
            || fix.read_cfg(),
            |b| fix.write_cfg(b),
            1_500,
        )
        .unwrap();

        let err = app
            .complete_tasks(&[TaskKey::new("OLD", 1), TaskKey::new("NEW", 1)], true)
            .err()
            .unwrap();
        assert!(matches!(
            err,
            AppError::MultipleTerminalStates { ref states, .. }
                if states == &["shipped", "wontfix"]
        ));

        let pinned = app
            .resolve_task_uids(&[TaskKey::new("OLD", 1), TaskKey::new("NEW", 1)])
            .unwrap();
        assert_eq!(pinned, vec![(TaskKey::new("NEW", 1), t1.uid.clone())]);

        let git = app.git.as_ref().unwrap();
        app.rename_prefix(
            "FINAL",
            Some(&fix.config_path()),
            || fix.read_cfg(),
            |b| fix.write_cfg(b),
            2_000,
        )
        .unwrap();
        let head_before = git.head().unwrap().unwrap();

        let report = app
            .complete_tasks_to_expected_with_force(&pinned, "shipped", true, false)
            .unwrap();
        assert_eq!(report.tasks.len(), 1);
        assert_eq!(report.tasks[0].uid, t1.uid);
        assert_eq!(report.tasks[0].key, TaskKey::new("FINAL", 1));
        assert_eq!(report.tasks[0].state, "shipped");

        let head_after = git.head().unwrap().unwrap();
        let commit = git.read_commit(&head_after).unwrap();
        assert_eq!(commit.parent.as_deref(), Some(head_before.as_str()));
        assert_eq!(commit.message, "FINAL-1 -> shipped");

        let reloaded = app.get_by_uid(&t1.uid).unwrap().unwrap();
        assert_eq!(reloaded.key, TaskKey::new("FINAL", 1));
        assert_eq!(reloaded.state, "shipped");
        assert_eq!(app.get_by_key(&TaskKey::new("OLD", 1)).unwrap().uid, t1.uid);
        assert_eq!(app.get_by_key(&TaskKey::new("NEW", 1)).unwrap().uid, t1.uid);
        assert_eq!(app.get_by_uid(&t2.uid).unwrap().unwrap().state, "open");
        assert_eq!(app.get_by_uid(&t3.uid).unwrap().unwrap().state, "open");

        let stale = app
            .resolve_task_uids(&[TaskKey::new("OLD", 2), TaskKey::new("NEW", 2)])
            .unwrap();
        assert_eq!(stale, vec![(TaskKey::new("FINAL", 2), t2.uid.clone())]);

        let mut swapped = 0usize;
        for entry in std::fs::read_dir(&fix.store).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let raw = std::fs::read_to_string(&path).unwrap();
            let next = if raw.contains("key: FINAL-2\n") {
                swapped += 1;
                raw.replacen("key: FINAL-2\n", "key: FINAL-3\n", 1)
            } else if raw.contains("key: FINAL-3\n") {
                swapped += 1;
                raw.replacen("key: FINAL-3\n", "key: FINAL-2\n", 1)
            } else {
                continue;
            };
            std::fs::write(&path, next).unwrap();
        }
        assert_eq!(swapped, 2);
        app.reconcile(3_000).unwrap();

        let alias_stale = [(TaskKey::new("OLD", 2), t2.uid.clone())];
        for (expected, shown_key) in [
            (stale.as_slice(), "FINAL-2"),
            (alias_stale.as_slice(), "OLD-2"),
        ] {
            for force in [false, true] {
                let err = app
                    .complete_tasks_to_expected_with_force(expected, "wontfix", true, force)
                    .err()
                    .unwrap();
                assert!(
                    matches!(err, AppError::Refused(ref msg) if msg.contains(shown_key) && msg.contains("reassigned") && msg.contains("retry")),
                    "expected={shown_key} force={force}: {err}"
                );
            }
        }
        assert_eq!(app.get_by_uid(&t2.uid).unwrap().unwrap().state, "open");
        assert_eq!(app.get_by_uid(&t3.uid).unwrap().unwrap().state, "open");
    }

    #[test]
    fn empty_local_db_prefix_rename_and_undo_refresh_cached_config() {
        let fix = DbFixture::new("OLD");
        let app = fix.open();
        app.reconcile(1_000).unwrap();
        assert_eq!(app.load_cached_project().unwrap().prefix, "OLD");

        let rep = app
            .rename_prefix(
                "NEW",
                Some(&fix.cfg_path),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                2_000,
            )
            .unwrap();
        assert_eq!(rep.migrated, 0);
        let cached = app.load_cached_project().unwrap();
        assert_eq!(cached.prefix, "NEW");
        assert_eq!(cached.prefix_aliases, vec!["OLD"]);

        let undo = app
            .undo_prefix_rename(
                Some(&fix.cfg_path),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                3_000,
            )
            .unwrap();
        assert_eq!(undo.migrated, 0);
        let cached_after = app.load_cached_project().unwrap();
        assert_eq!(cached_after.prefix, "OLD");
        assert!(cached_after.prefix_aliases.is_empty());
    }

    #[test]
    fn remote_undo_preview_refuses_open_prefix_migration_and_pre_rename_restored_prefix() {
        let fix = MdFixture::new("OLD");
        let app = fix.open();
        app.reconcile(1_000).unwrap();

        let t1 = app.add("Delete before rename").unwrap();
        let t2 = app.add("Keep across rename").unwrap();
        let cmd_id = TaskUid::generate();
        app.delete_tasks(&[t1], Some(&cmd_id)).unwrap();

        app.rename_prefix(
            "NEW",
            Some(&fix.config_path()),
            || fix.read_cfg(),
            |b| fix.write_cfg(b),
            2_000,
        )
        .unwrap();
        assert_eq!(
            app.get_by_uid(&t2.uid).unwrap().unwrap().key,
            TaskKey::new("NEW", 2)
        );

        let err = app.preview_remote_undo(&cmd_id).unwrap_err();
        assert!(
            matches!(err, crate::RemoteUndoRefusal::UndeclaredPrefix(ref msg) if msg.contains("OLD")),
            "{err:?}"
        );

        let interrupted = app
            .rename_prefix_with_stop(
                "FIN",
                Some(&fix.config_path()),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                3_000,
                Some(PrefixRenameStopPoint::AfterJournalStarted),
            )
            .unwrap_err();
        assert!(
            interrupted.to_string().contains("interrupted"),
            "{interrupted}"
        );

        assert_eq!(
            app.preview_remote_undo(&cmd_id).unwrap_err(),
            crate::RemoteUndoRefusal::OpenPrefixMigration
        );
    }

    fn seed_two_task_md(prefix: &str) -> (MdFixture, App, Task, Task) {
        let fix = MdFixture::new(prefix);
        let app = fix.open();
        app.reconcile(1_000).unwrap();
        let t1 = app.add("One").unwrap();
        let t2 = app.add("Two").unwrap();
        (fix, app, t1, t2)
    }

    fn stop_forward_rename(
        fix: &MdFixture,
        app: &App,
        to: &str,
        now_ms: i64,
        stop: PrefixRenameStopPoint,
    ) {
        let err = app
            .rename_prefix_with_stop(
                to,
                Some(&fix.config_path()),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                now_ms,
                Some(stop),
            )
            .unwrap_err();
        assert!(err.to_string().contains("interrupted"), "{stop:?}: {err}");
    }

    #[test]
    fn tasks_migrated_conflicting_prefix_edit_refuses_resume_and_rollback_without_overwriting() {
        let (fix, app, _, _) = seed_two_task_md("OLD");
        stop_forward_rename(
            &fix,
            &app,
            "NEW",
            1_500,
            PrefixRenameStopPoint::AfterTasksMigrated,
        );

        let edited_conflict = fix
            .read_cfg()
            .unwrap()
            .replace("name = \"Demo\"", "name = \"Demo Custom\"")
            .replace("prefix = \"OLD\"", "prefix = \"OTHER\"");
        fix.write_cfg(&edited_conflict).unwrap();

        let resume_err = app
            .rename_prefix(
                "NEW",
                Some(&fix.config_path()),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                1_600,
            )
            .unwrap_err()
            .to_string();
        assert!(resume_err.contains("OTHER"), "{resume_err}");
        assert!(resume_err.contains("project.toml"), "{resume_err}");
        assert!(app.open_prefix_migration().unwrap().is_some());
        assert_eq!(fix.read_cfg().unwrap(), edited_conflict);

        let rollback_err = app
            .undo_prefix_rename(
                Some(&fix.config_path()),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                1_650,
            )
            .unwrap_err()
            .to_string();
        assert!(rollback_err.contains("OTHER"), "{rollback_err}");
        assert!(app.open_prefix_migration().unwrap().is_some());
        assert_eq!(fix.read_cfg().unwrap(), edited_conflict);
    }

    #[test]
    fn tasks_migrated_conflicting_alias_edit_refuses_resume_without_overwriting() {
        let (fix, app, _, _) = seed_two_task_md("OLD");
        stop_forward_rename(
            &fix,
            &app,
            "NEW",
            1_500,
            PrefixRenameStopPoint::AfterTasksMigrated,
        );

        let alias_conflict = fix.read_cfg().unwrap().replace(
            "prefix = \"OLD\"",
            "prefix = \"OLD\"\nprefix_aliases = [\"EXTRA\"]",
        );
        fix.write_cfg(&alias_conflict).unwrap();

        let alias_err = app
            .rename_prefix(
                "NEW",
                Some(&fix.config_path()),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                1_700,
            )
            .unwrap_err()
            .to_string();
        assert!(alias_err.contains("EXTRA"), "{alias_err}");
        assert!(app.open_prefix_migration().unwrap().is_some());
        assert_eq!(fix.read_cfg().unwrap(), alias_conflict);
    }

    #[test]
    fn tasks_migrated_resume_preserves_unrelated_toml_edits() {
        let (fix, app, t1, t2) = seed_two_task_md("OLD");
        stop_forward_rename(
            &fix,
            &app,
            "NEW",
            1_500,
            PrefixRenameStopPoint::AfterTasksMigrated,
        );

        let unrelated = fix
            .read_cfg()
            .unwrap()
            .replace("name = \"Demo\"", "name = \"Demo Custom\"");
        fix.write_cfg(&unrelated).unwrap();

        let rep = app
            .rename_prefix(
                "NEW",
                Some(&fix.config_path()),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                1_800,
            )
            .unwrap();
        assert!(rep.resumed);
        assert!(app.open_prefix_migration().unwrap().is_none());
        let cfg = app.load_project().unwrap();
        assert_eq!(cfg.prefix, "NEW");
        assert_eq!(cfg.prefix_aliases, vec!["OLD"]);
        assert_eq!(cfg.name, "Demo Custom");
        assert_eq!(app.get_by_key(&TaskKey::new("NEW", 1)).unwrap().uid, t1.uid);
        assert_eq!(app.get_by_key(&TaskKey::new("NEW", 2)).unwrap().uid, t2.uid);
    }

    #[test]
    fn config_updated_conflicting_prefix_edit_refuses_resume_and_rollback_without_closing() {
        let (fix, app, _, _) = seed_two_task_md("OLD");
        stop_forward_rename(
            &fix,
            &app,
            "NEW",
            1_500,
            PrefixRenameStopPoint::AfterConfigUpdated,
        );

        let edited_after_cfg = fix
            .read_cfg()
            .unwrap()
            .replace("name = \"Demo\"", "name = \"Demo V2\"")
            .replace("prefix = \"NEW\"", "prefix = \"ROGUE\"");
        fix.write_cfg(&edited_after_cfg).unwrap();

        let close_err = app
            .rename_prefix(
                "NEW",
                Some(&fix.config_path()),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                1_600,
            )
            .unwrap_err()
            .to_string();
        assert!(close_err.contains("ROGUE"), "{close_err}");
        assert!(app.open_prefix_migration().unwrap().is_some());
        assert_eq!(fix.read_cfg().unwrap(), edited_after_cfg);

        let rb_err = app
            .undo_prefix_rename(
                Some(&fix.config_path()),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                1_650,
            )
            .unwrap_err()
            .to_string();
        assert!(rb_err.contains("ROGUE"), "{rb_err}");
        assert!(app.open_prefix_migration().unwrap().is_some());
        assert_eq!(fix.read_cfg().unwrap(), edited_after_cfg);
    }

    #[test]
    fn config_updated_resume_preserves_unrelated_toml_edits() {
        let (fix, app, t1, t2) = seed_two_task_md("OLD");
        stop_forward_rename(
            &fix,
            &app,
            "NEW",
            1_500,
            PrefixRenameStopPoint::AfterConfigUpdated,
        );

        let unrelated = fix
            .read_cfg()
            .unwrap()
            .replace("name = \"Demo\"", "name = \"Demo V2\"");
        fix.write_cfg(&unrelated).unwrap();

        let rep = app
            .rename_prefix(
                "NEW",
                Some(&fix.config_path()),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                1_700,
            )
            .unwrap();
        assert!(rep.resumed);
        assert!(app.open_prefix_migration().unwrap().is_none());
        let cfg = app.load_project().unwrap();
        assert_eq!(cfg.prefix, "NEW");
        assert_eq!(cfg.prefix_aliases, vec!["OLD"]);
        assert_eq!(cfg.name, "Demo V2");
        assert_eq!(app.get_by_key(&TaskKey::new("NEW", 1)).unwrap().uid, t1.uid);
        assert_eq!(app.get_by_key(&TaskKey::new("NEW", 2)).unwrap().uid, t2.uid);
    }

    #[test]
    fn config_updated_rollback_preserves_unrelated_toml_edits() {
        let (fix, app, t1, t2) = seed_two_task_md("OLD");
        stop_forward_rename(
            &fix,
            &app,
            "NEW",
            1_500,
            PrefixRenameStopPoint::AfterConfigUpdated,
        );

        let unrelated = fix
            .read_cfg()
            .unwrap()
            .replace("name = \"Demo\"", "name = \"Demo V3\"");
        fix.write_cfg(&unrelated).unwrap();

        let rb = app
            .undo_prefix_rename(
                Some(&fix.config_path()),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                1_700,
            )
            .unwrap();
        assert!(rb.rolled_back_interrupted);
        assert_eq!(rb.to_prefix, "OLD");
        assert!(app.open_prefix_migration().unwrap().is_none());
        let cfg = app.load_project().unwrap();
        assert_eq!(cfg.prefix, "OLD");
        assert!(cfg.prefix_aliases.is_empty());
        assert_eq!(cfg.name, "Demo V3");
        assert_eq!(app.get_by_key(&TaskKey::new("OLD", 1)).unwrap().uid, t1.uid);
        assert_eq!(app.get_by_key(&TaskKey::new("OLD", 2)).unwrap().uid, t2.uid);
    }

    fn assert_interrupted_rollback_recovery(
        forward_stop: PrefixRenameStopPoint,
        rollback_stop: PrefixRenameStopPoint,
    ) {
        let (fix, app, t1, t2) = seed_two_task_md("V1");
        app.rename_prefix(
            "OLD",
            Some(&fix.config_path()),
            || fix.read_cfg(),
            |b| fix.write_cfg(b),
            1_500,
        )
        .unwrap();

        stop_forward_rename(&fix, &app, "NEW", 2_000, forward_stop);

        let rb_err = app
            .undo_prefix_rename_with_stop(
                Some(&fix.config_path()),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                2_500,
                Some(rollback_stop),
            )
            .unwrap_err();
        assert!(
            rb_err.to_string().contains("interrupted"),
            "{forward_stop:?}/{rollback_stop:?}: {rb_err}"
        );
        drop(app);

        let reopened = fix.open();
        let open = reopened
            .open_prefix_migration()
            .unwrap()
            .expect("rollback journal must remain open after reopen");
        assert!(open.rolling_back, "{forward_stop:?}/{rollback_stop:?}");
        assert!(!open.is_undo, "{forward_stop:?}/{rollback_stop:?}");
        assert_eq!(open.from_prefix, "NEW");
        assert_eq!(open.to_prefix, "OLD");
        assert_eq!(open.kind_label(), "prefix rename rollback");
        assert!(open.recovery_hint().contains("prefix undo"));
        assert!(!open.recovery_hint().contains("prefix rename "));

        let resume_blocked = reopened
            .rename_prefix(
                "NEW",
                Some(&fix.config_path()),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                2_600,
            )
            .unwrap_err()
            .to_string();
        assert!(
            resume_blocked.contains("prefix rename rollback"),
            "{forward_stop:?}/{rollback_stop:?}: {resume_blocked}"
        );
        assert!(
            reopened.open_prefix_migration().unwrap().is_some(),
            "{forward_stop:?}/{rollback_stop:?}"
        );

        let finished = reopened
            .undo_prefix_rename(
                Some(&fix.config_path()),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                3_000,
            )
            .unwrap();
        assert!(finished.rolled_back_interrupted);
        assert_eq!(finished.to_prefix, "OLD");
        assert_eq!(finished.aliases, vec!["V1"]);
        assert!(reopened.open_prefix_migration().unwrap().is_none());
        drop(reopened);

        let verified = fix.open();
        verified.reconcile(3_100).unwrap();
        let cfg = verified.load_project().unwrap();
        assert_eq!(cfg.prefix, "OLD");
        assert_eq!(cfg.prefix_aliases, vec!["V1"]);
        assert_eq!(
            verified.get_by_uid(&t1.uid).unwrap().unwrap().key,
            TaskKey::new("OLD", 1)
        );
        assert_eq!(
            verified.get_by_uid(&t2.uid).unwrap().unwrap().key,
            TaskKey::new("OLD", 2)
        );

        let prior = verified
            .last_completed_prefix_rename()
            .unwrap()
            .expect("prior completed rename V1 -> OLD must be preserved");
        assert_eq!(prior.from_prefix, "V1");
        assert_eq!(prior.to_prefix, "OLD");

        let undone_prior = verified
            .undo_prefix_rename(
                Some(&fix.config_path()),
                || fix.read_cfg(),
                |b| fix.write_cfg(b),
                3_500,
            )
            .unwrap();
        assert!(!undone_prior.rolled_back_interrupted);
        assert_eq!(undone_prior.to_prefix, "V1");
        assert!(undone_prior.aliases.is_empty());
        assert_eq!(
            verified.get_by_uid(&t1.uid).unwrap().unwrap().key,
            TaskKey::new("V1", 1)
        );
        assert_eq!(
            verified.get_by_uid(&t2.uid).unwrap().unwrap().key,
            TaskKey::new("V1", 2)
        );
    }

    #[test]
    fn interrupted_rollback_from_tasks_migrated_after_journal_started() {
        assert_interrupted_rollback_recovery(
            PrefixRenameStopPoint::AfterTasksMigrated,
            PrefixRenameStopPoint::AfterJournalStarted,
        );
    }

    #[test]
    fn interrupted_rollback_from_tasks_migrated_after_partial_tasks() {
        assert_interrupted_rollback_recovery(
            PrefixRenameStopPoint::AfterTasksMigrated,
            PrefixRenameStopPoint::AfterTasksPartial(1),
        );
    }

    #[test]
    fn interrupted_rollback_from_tasks_migrated_after_tasks_migrated() {
        assert_interrupted_rollback_recovery(
            PrefixRenameStopPoint::AfterTasksMigrated,
            PrefixRenameStopPoint::AfterTasksMigrated,
        );
    }

    #[test]
    fn interrupted_rollback_from_tasks_migrated_after_config_updated() {
        assert_interrupted_rollback_recovery(
            PrefixRenameStopPoint::AfterTasksMigrated,
            PrefixRenameStopPoint::AfterConfigUpdated,
        );
    }

    #[test]
    fn interrupted_rollback_from_config_updated_after_journal_started() {
        assert_interrupted_rollback_recovery(
            PrefixRenameStopPoint::AfterConfigUpdated,
            PrefixRenameStopPoint::AfterJournalStarted,
        );
    }

    #[test]
    fn interrupted_rollback_from_config_updated_after_partial_tasks() {
        assert_interrupted_rollback_recovery(
            PrefixRenameStopPoint::AfterConfigUpdated,
            PrefixRenameStopPoint::AfterTasksPartial(1),
        );
    }

    #[test]
    fn interrupted_rollback_from_config_updated_after_tasks_migrated() {
        assert_interrupted_rollback_recovery(
            PrefixRenameStopPoint::AfterConfigUpdated,
            PrefixRenameStopPoint::AfterTasksMigrated,
        );
    }

    #[test]
    fn interrupted_rollback_from_config_updated_after_config_updated() {
        assert_interrupted_rollback_recovery(
            PrefixRenameStopPoint::AfterConfigUpdated,
            PrefixRenameStopPoint::AfterConfigUpdated,
        );
    }
}
