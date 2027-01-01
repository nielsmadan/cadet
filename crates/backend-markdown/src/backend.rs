use crate::frontmatter::{
    Frontmatter, find_fences, has_ambiguous_keys, has_duplicate_key, has_duplicate_uid,
    is_readable_list_entry, is_readable_one_line_scalar, is_readable_typed_scalar, is_trivia_line,
    parse_entries, parse_frontmatter, render_list, render_string, replace_body, splice,
    split_lines, unquote_key,
};
use crate::merge::merge;
use crate::probe::{Probe, ProbeRead, probe, probe_and_read};
use crate::slug::slugify;
use cadet_core::{
    Backend, BackendError, ChangeSet, Cursor, FieldDef, FieldType, FieldValue, Observed,
    ProjectConfig, PutOptions, Revision, Snapshot, SourceCapabilities, StoredTask, Task, TaskKey,
    TaskPathFilter, TaskText, TaskUid, TextMerge, TransferExtra, TransferRecord, TransferRecords,
    canonical_due_date, coerce_scalar_field, parse_high_water_toml, render_high_water_toml,
    revision,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const HIGH_WATER_FILE: &str = "high-water.toml";
const HIGH_WATER_LOCK_WAIT_LIMIT: Duration = Duration::from_secs(5);
const HIGH_WATER_LOCK_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[cfg(test)]
type ReplaceHook = Box<dyn FnMut(&Path, &Path) + Send>;
type HighWaterLockWaitHook = Box<dyn FnMut() + Send>;

pub struct MarkdownBackend {
    root: PathBuf,
    path_cache: Mutex<HashMap<TaskUid, PathBuf>>,
    high_water_lock_timeout: Duration,
    on_high_water_lock_wait: Mutex<Option<HighWaterLockWaitHook>>,
    #[cfg(test)]
    before_replace: Mutex<Option<ReplaceHook>>,
}

fn is_valid_relative_task_path(rel: &Path) -> bool {
    !rel.is_absolute()
        && rel.extension().is_some_and(|ext| ext == "md")
        && rel.components().all(|c| match c {
            std::path::Component::Normal(seg) => !seg.to_string_lossy().starts_with('.'),
            _ => false,
        })
}

/// Every `.md` under `root`, dot entries skipped, in unspecified order —
/// `MarkdownBackend::markdown_files` sorts on top of this; this does not.
///
/// Links are followed after everything that is really there, in path order, and
/// each real folder and file is visited once: a link never makes one file look
/// like two, and the path a file is listed under does not depend on `readdir`.
///
/// `stop_after` is a trip-wire, not a cap: the walk stops once it has pushed
/// one path *past* it, so `Some(n)` returns up to `n + 1` paths and a caller
/// asks `len() > n` to mean "more than n exist". A result of `n` or fewer
/// means the trip-wire never fired, so the walk ran exactly as a `None` walk
/// would have and raised the same errors — which is what lets `project add`
/// read a small bounded count as proof the root is readable. `None` walks
/// everything.
pub fn markdown_files_under(
    root: &Path,
    stop_after: Option<usize>,
) -> Result<Vec<PathBuf>, BackendError> {
    markdown_files_under_filtered(root, &TaskPathFilter::default(), stop_after)
}

fn relative_slash(base: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(base).ok()?;
    if cfg!(windows) {
        Some(rel.to_string_lossy().replace('\\', "/"))
    } else {
        Some(rel.to_string_lossy().into_owned())
    }
}

fn cadet_tmp_name() -> String {
    format!(
        ".cadet-{}-{}.tmp",
        std::process::id(),
        TaskUid::generate().as_str()
    )
}

fn has_symlink_component(root: &Path, rel: &Path) -> bool {
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if std::fs::symlink_metadata(&cur).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return true;
        }
    }
    false
}

pub fn markdown_files_under_filtered(
    root: &Path,
    filter: &TaskPathFilter,
    stop_after: Option<usize>,
) -> Result<Vec<PathBuf>, BackendError> {
    let unreadable = |path: &Path, e: std::io::Error| {
        BackendError::Io(format!("`{}` could not be read: {e}", path.display()))
    };
    let is_markdown = |path: &Path| path.extension().is_some_and(|e| e == "md");
    let rel_of = |path: &Path| {
        relative_slash(root, path).unwrap_or_else(|| path.to_string_lossy().into_owned())
    };
    let unfiltered = filter.is_unfiltered();
    let mut out = Vec::new();
    let mut links = BTreeSet::new();
    let mut seen = HashSet::new();
    let real_root = std::fs::canonicalize(root).map_err(|e| unreadable(root, e))?;
    let in_root_file_allowed = |real: &Path| {
        unfiltered
            || relative_slash(&real_root, real).is_none_or(|real_rel| filter.matches(&real_rel))
    };
    let in_root_dir_allowed = |real: &Path| {
        unfiltered
            || relative_slash(&real_root, real)
                .is_none_or(|real_rel| real_rel.is_empty() || filter.may_descend_dir(&real_rel))
    };
    let mut stack = vec![(root.to_path_buf(), real_root.clone(), false)];
    loop {
        while let Some((dir, real_dir, via_symlink)) = stack.pop() {
            if !seen.insert(real_dir.clone()) {
                continue;
            }
            for entry in std::fs::read_dir(&dir).map_err(|e| unreadable(&dir, e))? {
                let entry = entry.map_err(|e| unreadable(&dir, e))?;
                if entry.file_name().to_string_lossy().starts_with('.') {
                    continue;
                }
                let path = entry.path();
                let rel = rel_of(&path);
                let kind = entry.file_type().map_err(|e| unreadable(&path, e))?;
                if kind.is_symlink() {
                    if filter.matches(&rel) || filter.may_descend_dir(&rel) {
                        links.insert(path);
                    }
                } else if kind.is_dir() {
                    let real_sub = real_dir.join(entry.file_name());
                    if filter.may_descend_dir(&rel)
                        && (!via_symlink || in_root_dir_allowed(&real_sub))
                    {
                        stack.push((path, real_sub, via_symlink));
                    }
                } else if kind.is_file() && is_markdown(&path) && filter.matches(&rel) {
                    let real_file = real_dir.join(entry.file_name());
                    if (!via_symlink || in_root_file_allowed(&real_file)) && seen.insert(real_file)
                    {
                        out.push(path);
                        if stop_after.is_some_and(|stop_after| out.len() > stop_after) {
                            return Ok(out);
                        }
                    }
                }
            }
        }
        let Some(link) = links.pop_first() else {
            return Ok(out);
        };
        let rel = rel_of(&link);
        let target = std::fs::canonicalize(&link)
            .and_then(|real| std::fs::metadata(&real).map(|found| (real, found)));
        match target {
            Ok((real, found)) if found.is_dir() => {
                if filter.may_descend_dir(&rel) && in_root_dir_allowed(&real) {
                    stack.push((link, real, true));
                }
            }
            Ok((real, found)) => {
                if found.is_file()
                    && is_markdown(&link)
                    && filter.matches(&rel)
                    && in_root_file_allowed(&real)
                    && seen.insert(real)
                {
                    out.push(link);
                }
            }
            // Listed, so that a scan reports it as unreadable and concludes nothing from it.
            Err(_) if is_markdown(&link) && filter.matches(&rel) => out.push(link),
            Err(e) if link.is_dir() && filter.may_descend_dir(&rel) => {
                return Err(unreadable(&link, e));
            }
            Err(_) => {}
        }
        if stop_after.is_some_and(|stop_after| out.len() > stop_after) {
            return Ok(out);
        }
    }
}

fn render_single_line_scalar(s: &str) -> String {
    if s.contains(['\n', '\r']) {
        render_string(s)
    } else {
        s.to_string()
    }
}

/// Renders a `FieldValue` to its frontmatter text form.
fn render_field_value(v: &FieldValue) -> String {
    match v {
        FieldValue::Str(s) => render_string(s),
        FieldValue::Date(s) => render_single_line_scalar(s),
        FieldValue::Int(i) => i.to_string(),
        FieldValue::Float(f) => f.to_string(),
        FieldValue::Bool(b) => b.to_string(),
        FieldValue::List(items) => render_list(items),
    }
}

fn decode_declared_field(fm: &Frontmatter, def: &FieldDef) -> Option<FieldValue> {
    let k = def.name.as_str();
    let omit_if_null = !def.required && k != "owner";
    if matches!(def.ty, FieldType::ListStr) {
        return fm.field_list(k, omit_if_null).map(FieldValue::List);
    }
    if let FieldType::Enum(allowed) = &def.ty {
        let whole = fm.field_scalar(k, false)?;
        if !whole.is_null && allowed.iter().any(|v| v == whole.text.as_ref()) {
            return Some(FieldValue::Str(whole.text.into_owned()));
        }
        let stripped = fm.field_scalar(k, true)?;
        if omit_if_null && stripped.is_null {
            return None;
        }
        return Some(FieldValue::Str(stripped.text.into_owned()));
    }
    let strip_comment = !matches!(def.ty, FieldType::Str | FieldType::Text);
    let scalar = fm.field_scalar(k, strip_comment)?;
    if omit_if_null && scalar.is_null {
        return None;
    }
    Some(coerce_scalar_field(&def.ty, &scalar.text))
}

fn render_scalar(value: &str) -> String {
    if value.trim() != value || value.contains(['\n', '\r']) || value.starts_with(['\'', '"']) {
        render_string(value)
    } else {
        value.to_string()
    }
}

const SETTABLE: [&str; 7] = [
    "title",
    "state",
    "due",
    "priority",
    "tags",
    "depends_on",
    "parent",
];

// Compares with what the file reads as, so a value Cadet cannot read is not an edit.
fn edits(
    current: Option<&Task>,
    next: &Task,
    options: &PutOptions,
    declared: &[FieldDef],
) -> Vec<(String, Option<String>)> {
    let owned = |t: &Task| {
        let list = |items: &[String]| (!items.is_empty()).then(|| render_list(items));
        [
            ("uid", Some(t.uid.as_str().to_string())),
            ("key", Some(t.key.to_string())),
            ("title", Some(render_string(&t.title))),
            ("state", Some(render_scalar(&t.state))),
            ("created", Some(t.created.to_string())),
            ("updated", Some(t.updated.to_string())),
            ("due", t.due.as_deref().map(render_single_line_scalar)),
            ("depends_on", list(&t.depends_on)),
            ("parent", t.parent.as_ref().map(|u| u.as_str().to_string())),
            ("priority", Some(render_scalar(t.priority.as_str()))),
            ("tags", list(&t.tags)),
            (
                "renumbered_from",
                t.renumbered_from.as_ref().map(TaskKey::to_string),
            ),
            (
                "possible_duplicate_of",
                t.possible_duplicate_of
                    .as_ref()
                    .map(|u| u.as_str().to_string()),
            ),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .chain(
            t.fields
                .iter()
                .map(|(k, v)| (k.clone(), Some(render_field_value(v)))),
        )
        .collect::<Vec<_>>()
    };
    let asked = |k: &str| {
        let settable = SETTABLE.contains(&k) || declared.iter().any(|d| d.name == k);
        (settable && options.set.contains(k)) || (k == "due" && options.normalize_due_spelling)
    };
    let before = current.map(owned).unwrap_or_default();
    let after = owned(next);
    let names: BTreeSet<&String> = before
        .iter()
        .map(|(k, _)| k)
        .chain(declared.iter().map(|d| &d.name).filter(|k| asked(k)))
        .collect();
    let removed: Vec<_> = names
        .into_iter()
        .filter(|k| !after.iter().any(|(kept, _)| kept == *k))
        .map(|k| (k.clone(), None))
        .collect();
    after
        .into_iter()
        .filter(|edit| asked(&edit.0) || !before.contains(edit))
        .chain(removed)
        .collect()
}

/// The `due` text `read_task` can read off `fm`, and `None` when there is no
/// scalar date there. Both paths go through here so a write carrying `due`
/// forward agrees with what the read produced. A blank `due:` is `None`, not
/// `Some("")`, which would sort ahead of every real date.
fn readable_due(fm: &Frontmatter) -> Option<&str> {
    fm.get("due").filter(|decoded| !decoded.trim().is_empty())
}

impl MarkdownBackend {
    fn ownership_present(raw: &str) -> Result<bool, BackendError> {
        let fm = parse_frontmatter(raw).ok_or(BackendError::NotFound)?;
        if has_ambiguous_keys(raw, &["uid", "key", "state", "owner"]) {
            return Err(BackendError::UnsafeOwnership(
                "duplicate or quoted identity, state or owner key".into(),
            ));
        }
        if fm.get("state").is_none() {
            return Err(BackendError::UnsafeOwnership(
                "state is not a scalar".into(),
            ));
        }
        if fm.contains_key("owner") {
            if !fm.is_non_empty_string_scalar("owner") {
                return Err(BackendError::UnsafeOwnership(
                    "owner is empty or not a string".into(),
                ));
            }
            return Ok(true);
        }
        Ok(false)
    }
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            path_cache: Mutex::new(HashMap::new()),
            high_water_lock_timeout: HIGH_WATER_LOCK_WAIT_LIMIT,
            on_high_water_lock_wait: Mutex::new(None),
            #[cfg(test)]
            before_replace: Mutex::new(None),
        }
    }

    pub fn with_high_water_lock_timeout(mut self, timeout: Duration) -> Self {
        self.high_water_lock_timeout = timeout;
        self
    }

    #[doc(hidden)]
    pub fn with_high_water_lock_wait_hook(self, hook: impl FnMut() + Send + 'static) -> Self {
        *self
            .on_high_water_lock_wait
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(hook));
        self
    }

    fn notify_high_water_lock_wait(&self) {
        if let Some(hook) = self
            .on_high_water_lock_wait
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            hook();
        }
    }

    fn extract_key_from_bytes(path: &Path) -> Option<TaskKey> {
        let bytes = std::fs::read(path).ok()?;
        let lossy = String::from_utf8_lossy(&bytes);
        parse_frontmatter(&lossy)?
            .get("key")
            .and_then(TaskKey::parse)
    }

    fn high_water_path(&self) -> PathBuf {
        self.root.join(HIGH_WATER_FILE)
    }

    fn read_high_water_file(&self) -> Result<Option<u32>, BackendError> {
        let path = self.high_water_path();
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Self::io_path(&path, e)),
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(BackendError::Io(format!(
                "`{}` must be a regular file, not a link or directory",
                path.display()
            )));
        }
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Self::io_path(&path, e)),
        };
        let value =
            parse_high_water_toml(&raw).map_err(|reason| BackendError::MalformedHighWater {
                path: path.display().to_string(),
                reason,
            })?;
        Ok(Some(value))
    }

    #[cfg(unix)]
    fn lock_high_water_dir(&self) -> Result<std::fs::File, BackendError> {
        let dir = std::fs::File::open(&self.root).map_err(|e| Self::io_path(&self.root, e))?;
        let deadline = Instant::now() + self.high_water_lock_timeout;
        let mut notified_wait = false;
        loop {
            match dir.try_lock() {
                Ok(()) => return Ok(dir),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if !notified_wait {
                        notified_wait = true;
                        self.notify_high_water_lock_wait();
                    }
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(Self::io_write_path(&self.high_water_path(), e));
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(BackendError::ProjectBusy);
            }
            std::thread::sleep(remaining.min(HIGH_WATER_LOCK_POLL_INTERVAL));
        }
    }

    #[cfg(not(unix))]
    fn lock_high_water_dir(&self) -> Result<std::sync::MutexGuard<'static, ()>, BackendError> {
        static HIGH_WATER_LOCK: Mutex<()> = Mutex::new(());
        let deadline = Instant::now() + self.high_water_lock_timeout;
        let mut notified_wait = false;
        loop {
            match HIGH_WATER_LOCK.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(std::sync::TryLockError::Poisoned(e)) => return Ok(e.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if !notified_wait {
                        notified_wait = true;
                        self.notify_high_water_lock_wait();
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(BackendError::ProjectBusy);
            }
            std::thread::sleep(remaining.min(HIGH_WATER_LOCK_POLL_INTERVAL));
        }
    }

    fn write_high_water_file_locked(&self, value: u32) -> Result<(), BackendError> {
        let path = self.high_water_path();
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
                return Err(BackendError::Io(format!(
                    "`{}` must be a regular file, not a link or directory",
                    path.display()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Self::io_path(&path, e)),
        }
        let tmp = self.root.join(cadet_tmp_name());
        let content = render_high_water_toml(value);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| Self::io_write_path(&path, e))?;
        if let Err(e) = file
            .write_all(content.as_bytes())
            .and_then(|()| file.sync_all())
        {
            drop(file);
            let _ = std::fs::remove_file(&tmp);
            return Err(Self::io_write_path(&path, e));
        }
        drop(file);
        std::fs::rename(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            Self::io_write_path(&path, e)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn adopt_with_existing(
        &self,
        full: &Path,
        target: &Path,
        raw: &str,
        cfg: &ProjectConfig,
        uid: TaskUid,
        key: TaskKey,
        now: jiff::Timestamp,
        possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Task, BackendError> {
        if possible_duplicate_of.is_some() && has_duplicate_key(raw, "possible_duplicate_of") {
            return Err(BackendError::Malformed {
                path: full.display().to_string(),
                reason: "file has more than one `possible_duplicate_of:` line — keep one".into(),
            });
        }
        let mut edits = vec![
            ("uid", Some(uid.as_str().to_string())),
            ("key", Some(key.to_string())),
        ];
        if !parse_frontmatter(raw).is_some_and(|fm| fm.keys().any(|k| k == "created")) {
            edits.push(("created", Some(now.to_string())));
        }
        edits.push(("updated", Some(now.to_string())));
        if let Some(source) = &possible_duplicate_of {
            edits.push(("possible_duplicate_of", Some(source.as_str().to_string())));
        }
        let spliced = splice(raw, &edits);
        let task = match self.parse_task_with_config(full, &spliced, cfg)? {
            Some((task, _)) if task.uid == uid => {
                if let Some(source) = &possible_duplicate_of
                    && task.possible_duplicate_of.as_ref() != Some(source)
                {
                    return Err(BackendError::Malformed {
                        path: full.display().to_string(),
                        reason: "file has more than one `possible_duplicate_of:` line — keep one"
                            .into(),
                    });
                }
                task
            }
            Some(_) => {
                return Err(BackendError::Malformed {
                    path: full.display().to_string(),
                    reason: "duplicate `uid` key".into(),
                });
            }
            None => return Err(BackendError::NotFound),
        };
        self.write_atomic_checked(full, target, raw.as_bytes(), &spliced)?;
        self.path_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(task.uid.clone(), full.to_path_buf());
        Ok(task)
    }

    fn io<E: std::fmt::Display>(e: E) -> BackendError {
        BackendError::Io(e.to_string())
    }

    fn io_path(path: &Path, e: impl std::fmt::Display) -> BackendError {
        BackendError::Io(format!("`{}` could not be read: {e}", path.display()))
    }

    fn io_write_path(path: &Path, e: impl std::fmt::Display) -> BackendError {
        BackendError::Io(format!("`{}` could not be written: {e}", path.display()))
    }

    fn load_project_with_filter(&self) -> Result<(ProjectConfig, TaskPathFilter), BackendError> {
        let cfg = self.load_project()?;
        let filter = cfg.task_path_filter().map_err(|e| {
            BackendError::malformed_project_config(&self.root.join("project.toml"), e)
        })?;
        Ok((cfg, filter))
    }

    fn markdown_files_for(&self, filter: &TaskPathFilter) -> Result<Vec<PathBuf>, BackendError> {
        let mut out = markdown_files_under_filtered(&self.root, filter, None)?;
        out.sort();
        Ok(out)
    }

    pub fn markdown_files(&self) -> Result<Vec<PathBuf>, BackendError> {
        let config_path = self.root.join("project.toml");
        let filter = match std::fs::symlink_metadata(&config_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => TaskPathFilter::default(),
            _ => self.load_project_with_filter()?.1,
        };
        self.markdown_files_for(&filter)
    }

    fn relative(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .to_string_lossy()
            .to_string()
    }

    fn matches_filter(&self, path: &Path, filter: &TaskPathFilter) -> bool {
        let Ok(rel) = path.strip_prefix(&self.root) else {
            return false;
        };
        if filter.is_unfiltered() {
            return true;
        }
        let rel_str = if cfg!(windows) {
            rel.to_string_lossy().replace('\\', "/")
        } else {
            rel.to_string_lossy().into_owned()
        };
        if !filter.matches(&rel_str) {
            return false;
        }
        if !has_symlink_component(&self.root, rel) {
            return true;
        }
        let Ok(real_root) = std::fs::canonicalize(&self.root) else {
            return false;
        };
        let Ok(real_path) = std::fs::canonicalize(path) else {
            return false;
        };
        relative_slash(&real_root, &real_path).is_none_or(|real_rel| filter.matches(&real_rel))
    }

    fn read_task_with_config(
        &self,
        path: &Path,
        cfg: &ProjectConfig,
    ) -> Result<Option<Task>, BackendError> {
        Ok(self
            .read_task_with_status_config(path, cfg)?
            .map(|(task, _)| task))
    }

    fn read_task_with_status_config(
        &self,
        path: &Path,
        cfg: &ProjectConfig,
    ) -> Result<Option<(Task, bool)>, BackendError> {
        match probe_and_read(path).map_err(|e| Self::io_path(path, e))? {
            ProbeRead::Task(raw) => self.parse_task_with_config(path, &raw, cfg),
            ProbeRead::NotATask | ProbeRead::NotMaterialised => Ok(None),
            ProbeRead::InvalidUtf8 => Err(Self::io_path(
                path,
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "stream did not contain valid UTF-8",
                ),
            )),
        }
    }

    fn parse_task_with_config(
        &self,
        path: &Path,
        raw: &str,
        cfg: &ProjectConfig,
    ) -> Result<Option<(Task, bool)>, BackendError> {
        let Some(fm) = parse_frontmatter(raw) else {
            return Ok(None);
        };
        let ts = |k: &str| {
            fm.get(k)
                .and_then(|s| s.parse::<jiff::Timestamp>().ok())
                .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
        };
        let uid =
            fm.get("uid")
                .and_then(TaskUid::parse)
                .ok_or_else(|| BackendError::Malformed {
                    path: path.display().to_string(),
                    reason: "missing or invalid uid".into(),
                })?;
        // Only a field declared in `project.toml` enters `task.fields`. A
        // key the project has not declared is not Cadet's to manage: it is
        // never read into memory, so `put`'s removal loop can never decide
        // to delete it, whatever shape it has on disk (scalar, block list,
        // or nested map). It also means a hand-added note-to-self key can
        // never trip `validate_task`'s `UnknownField`, since it never
        // becomes a field at all.
        let fields: BTreeMap<String, FieldValue> = cfg
            .fields
            .iter()
            .filter_map(|def| decode_declared_field(&fm, def).map(|v| (def.name.clone(), v)))
            .collect();
        let unsafe_dependency_target = has_ambiguous_keys(raw, &["uid", "key", "state"])
            || fm.get("state").is_none_or(str::is_empty);
        Ok(Some((
            Task {
                uid,
                key: fm
                    .get("key")
                    .and_then(TaskKey::parse)
                    .unwrap_or(TaskKey::new("?", 0)),
                title: fm.get("title").unwrap_or_default().to_string(),
                state: fm.get("state").unwrap_or("todo").to_string(),
                created: ts("created"),
                updated: ts("updated"),
                // Dates that parse reach the cache, ORDER BY, and TaskFilter in fixed-width form.
                due: readable_due(&fm)
                    .map(|raw| canonical_due_date(raw).unwrap_or_else(|_| raw.to_string())),
                priority: fm
                    .get("priority")
                    .and_then(|raw| cfg.priorities.resolve(raw))
                    .unwrap_or_else(|| cfg.priorities.default_priority()),
                tags: fm.list("tags"),
                renumbered_from: fm.get("renumbered_from").and_then(TaskKey::parse),
                possible_duplicate_of: fm.get("possible_duplicate_of").and_then(TaskUid::parse),
                depends_on: fm.dependencies(),
                parent: fm.parent_uid(),
                fields,
                body: fm.body,
            },
            unsafe_dependency_target,
        )))
    }

    /// Skips a file it cannot read, exactly as `scan` does. Aborting instead
    /// meant one `chmod 000` note, or one file whose `uid:` is missing or
    /// malformed, blocked every write in the project — `cadet add` could
    /// never succeed while such a file existed, because `put` looks the uid
    /// up through here first.
    ///
    /// `Malformed` is unambiguous: a file with no readable uid is certainly
    /// not the uid being looked for. `Io` is a genuine unknown, and skipping
    /// it can let `put` create a second file for a uid that was really
    /// there — but that file could not have been written to either, and the
    /// alternative is that a single unreadable note locks the user out of
    /// their own project.
    /// Project config errors use a different variant and abort before this
    /// loop instead of being skipped as task-file errors.
    fn locate_task_with(
        &self,
        uid: &TaskUid,
        cfg: &ProjectConfig,
        filter: &TaskPathFilter,
    ) -> Result<Option<(PathBuf, Task)>, BackendError> {
        let cached = self
            .path_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(uid)
            .cloned();
        if let Some(path) = cached {
            if self.matches_filter(&path, filter)
                && let Ok(Some(t)) = self.read_task_with_config(&path, cfg)
                && &t.uid == uid
            {
                return Ok(Some((path, t)));
            }
            self.path_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(uid);
        }
        for p in self.markdown_files_for(filter)? {
            match self.read_task_with_config(&p, cfg) {
                Ok(Some(t)) if &t.uid == uid => {
                    self.path_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(uid.clone(), p.clone());
                    return Ok(Some((p, t)));
                }
                Ok(_) => {}
                Err(BackendError::Malformed { .. }) | Err(BackendError::Io(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }

    fn locate_task(&self, uid: &TaskUid) -> Result<Option<(PathBuf, Task)>, BackendError> {
        let (cfg, filter) = self.load_project_with_filter()?;
        self.locate_task_with(uid, &cfg, &filter)
    }

    fn path_for_with(
        &self,
        uid: &TaskUid,
        cfg: &ProjectConfig,
        filter: &TaskPathFilter,
    ) -> Result<Option<PathBuf>, BackendError> {
        Ok(self
            .locate_task_with(uid, cfg, filter)?
            .map(|(path, _)| path))
    }

    fn path_for(&self, uid: &TaskUid) -> Result<Option<PathBuf>, BackendError> {
        Ok(self.locate_task(uid)?.map(|(path, _)| path))
    }

    fn check_creatable_path(name: &str, filter: &TaskPathFilter) -> Result<(), BackendError> {
        if !filter.matches(name) {
            return Err(BackendError::Refused(format!(
                "cannot create `{name}`: path does not match `[tasks]` include/exclude filters in `project.toml`"
            )));
        }
        Ok(())
    }

    fn candidate_names(task: &Task) -> impl Iterator<Item = String> {
        let base = slugify(&task.title);
        let key = task.key.clone();
        [format!("{base}.md"), format!("{base}-{key}.md")]
            .into_iter()
            .chain((2u32..).map(move |n| format!("{base}-{key}-{n}.md")))
    }

    fn check_next_free_creatable_path(
        &self,
        task: &Task,
        filter: &TaskPathFilter,
    ) -> Result<(), BackendError> {
        if filter.is_unfiltered() {
            return Ok(());
        }
        for name in Self::candidate_names(task) {
            let path = self.root.join(&name);
            match std::fs::symlink_metadata(&path) {
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Self::check_creatable_path(&name, filter);
                }
                Err(e) => return Err(Self::io_write_path(&path, e)),
            }
        }
        Err(Self::io("no file name is left for this task"))
    }

    fn create(
        &self,
        task: &Task,
        contents: &str,
        filter: &TaskPathFilter,
    ) -> Result<PathBuf, BackendError> {
        self.create_with_linker(task, contents, filter, |a, b| std::fs::hard_link(a, b))
    }

    fn create_with_linker(
        &self,
        task: &Task,
        contents: &str,
        filter: &TaskPathFilter,
        link: impl Fn(&Path, &Path) -> std::io::Result<()>,
    ) -> Result<PathBuf, BackendError> {
        self.check_next_free_creatable_path(task, filter)?;
        let tmp = self.root.join(format!(
            ".{}.{}.{}.md.tmp",
            task.key,
            std::process::id(),
            TaskUid::generate().as_str()
        ));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| Self::io_write_path(&tmp, e))?;
        if let Err(e) = file
            .write_all(contents.as_bytes())
            .and_then(|()| file.sync_all())
        {
            drop(file);
            let _ = std::fs::remove_file(&tmp);
            return Err(Self::io_write_path(&tmp, e));
        }
        drop(file);

        for name in Self::candidate_names(task) {
            let path = self.root.join(&name);
            if !filter.matches(&name) {
                match std::fs::symlink_metadata(&path) {
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        let _ = std::fs::remove_file(&tmp);
                        return Err(Self::check_creatable_path(&name, filter).unwrap_err());
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(&tmp);
                        return Err(Self::io_write_path(&path, e));
                    }
                }
            }
            match link(&tmp, &path) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&tmp);
                    return Ok(path);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) if hard_link_unsupported(&e) => {
                    let _ = std::fs::remove_file(&tmp);
                    return self.create_direct(task, contents, filter);
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(Self::io_write_path(&path, e));
                }
            }
        }
        let _ = std::fs::remove_file(&tmp);
        Err(Self::io("no file name is left for this task"))
    }

    fn create_direct(
        &self,
        task: &Task,
        contents: &str,
        filter: &TaskPathFilter,
    ) -> Result<PathBuf, BackendError> {
        for name in Self::candidate_names(task) {
            let path = self.root.join(&name);
            if !filter.matches(&name) {
                match std::fs::symlink_metadata(&path) {
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        return Err(Self::check_creatable_path(&name, filter).unwrap_err());
                    }
                    Err(e) => return Err(Self::io_write_path(&path, e)),
                }
            }
            let created = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path);
            let mut file = match created {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(Self::io_write_path(&path, e)),
            };
            if let Err(e) = file
                .write_all(contents.as_bytes())
                .and_then(|()| file.sync_all())
            {
                drop(file);
                let _ = std::fs::remove_file(&path);
                return Err(Self::io_write_path(&path, e));
            }
            return Ok(path);
        }
        Err(Self::io("no file name is left for this task"))
    }

    fn read_existing(path: &Path) -> Result<(PathBuf, String), BackendError> {
        let target = match std::fs::canonicalize(path) {
            Ok(target) => target,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return match std::fs::symlink_metadata(path) {
                    Ok(_) => Err(Self::io_path(path, e)),
                    Err(meta_err) if meta_err.kind() == std::io::ErrorKind::NotFound => {
                        Err(BackendError::RevisionMismatch)
                    }
                    Err(meta_err) => Err(Self::io_path(path, meta_err)),
                };
            }
            Err(e) => return Err(Self::io_path(path, e)),
        };
        let raw = match std::fs::read_to_string(&target) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(BackendError::RevisionMismatch);
            }
            Err(e) => return Err(Self::io_path(path, e)),
        };
        Ok((target, raw))
    }

    fn write_atomic_checked(
        &self,
        path: &Path,
        target: &Path,
        expected_bytes: &[u8],
        contents: &str,
    ) -> Result<(), BackendError> {
        let mode = match std::fs::metadata(target) {
            Ok(meta) => meta.permissions(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(BackendError::RevisionMismatch);
            }
            Err(e) => return Err(Self::io_write_path(target, e)),
        };
        let parent = target
            .parent()
            .ok_or_else(|| Self::io_write_path(target, "path has no parent directory"))?;
        let tmp = parent.join(cadet_tmp_name());
        let mut open = std::fs::OpenOptions::new();
        open.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
        let mut file = open
            .open(&tmp)
            .map_err(|e| Self::io_write_path(target, e))?;
        if let Err(e) = file
            .write_all(contents.as_bytes())
            .and_then(|()| file.sync_all())
            .and_then(|()| file.set_permissions(mode))
        {
            drop(file);
            let _ = std::fs::remove_file(&tmp);
            return Err(Self::io_write_path(target, e));
        }
        drop(file);

        #[cfg(test)]
        if let Some(hook) = self
            .before_replace
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            hook(path, target);
        }

        let res = (|| -> Result<(), BackendError> {
            let current_target = match std::fs::canonicalize(path) {
                Ok(current) => current,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(BackendError::RevisionMismatch);
                }
                Err(e) => return Err(Self::io_path(path, e)),
            };
            if current_target != target {
                return Err(BackendError::RevisionMismatch);
            }
            let current_bytes = match std::fs::read(target) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(BackendError::RevisionMismatch);
                }
                Err(e) => return Err(Self::io_path(target, e)),
            };
            if current_bytes != expected_bytes {
                return Err(BackendError::RevisionMismatch);
            }
            std::fs::rename(&tmp, target).map_err(|e| Self::io_write_path(target, e))
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res
    }

    fn validate_merged_state(
        current: &str,
        merged: &str,
        merged_fm: &Frontmatter,
        cfg: &ProjectConfig,
    ) -> Result<(), BackendError> {
        if !has_ambiguous_keys(current, &["state"]) && has_ambiguous_keys(merged, &["state"]) {
            return Err(BackendError::Refused(
                "duplicate or quoted `state` key in frontmatter".to_string(),
            ));
        }
        let current_state =
            parse_frontmatter(current).and_then(|fm| fm.get("state").map(str::to_owned));
        let declared = &cfg.workflow.states;
        match merged_fm.get("state") {
            None => {
                if current_state.is_some() {
                    return Err(BackendError::Refused(format!(
                        "state must be a single value (declared: {})",
                        declared.join(", ")
                    )));
                }
            }
            Some(state) => {
                let is_declared = declared.iter().any(|s| s == state);
                if !is_declared && current_state.as_deref() != Some(state) {
                    let message = if state.is_empty() {
                        format!("state cannot be empty (declared: {})", declared.join(", "))
                    } else {
                        format!(
                            "state `{state}` is not declared in the workflow (declared: {})",
                            declared.join(", ")
                        )
                    };
                    return Err(BackendError::Refused(message));
                }
            }
        }
        Ok(())
    }
}

impl Backend for MarkdownBackend {
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::full()
    }

    fn unowned_task_uids(&self) -> Result<Vec<TaskUid>, BackendError> {
        let (cfg, filter) = self.load_project_with_filter()?;
        let mut candidates = std::collections::BTreeMap::new();
        for path in self.markdown_files_for(&filter)? {
            match probe(&path) {
                Ok(Probe::NotMaterialised) => {
                    return Err(BackendError::UnsafeOwnership(format!(
                        "`{}` is not materialised",
                        self.relative(&path)
                    )));
                }
                Ok(_) => {}
                Err(_) => continue,
            }
            match self.read_task_with_config(&path, &cfg) {
                Ok(Some(task)) => {
                    let raw =
                        std::fs::read_to_string(&path).map_err(|e| Self::io_path(&path, e))?;
                    let unowned = matches!(Self::ownership_present(&raw), Ok(false));
                    candidates
                        .entry(task.uid)
                        .and_modify(|eligible| *eligible = false)
                        .or_insert(unowned);
                }
                Ok(None) | Err(BackendError::Malformed { .. } | BackendError::Io(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(candidates
            .into_iter()
            .filter_map(|(uid, eligible)| eligible.then_some(uid))
            .collect())
    }
    fn check_ownership(&self, uid: TaskUid) -> Result<(), BackendError> {
        let (cfg, filter) = self.load_project_with_filter()?;
        let mut matches = Vec::new();
        let mut unreadable = None;
        for path in self.markdown_files_for(&filter)? {
            match probe(&path) {
                Ok(Probe::NotMaterialised) => {
                    return Err(BackendError::UnsafeOwnership(format!(
                        "`{}` is not materialised",
                        self.relative(&path)
                    )));
                }
                Ok(_) => {}
                Err(_) => {
                    unreadable.get_or_insert(path);
                    continue;
                }
            }
            match self.read_task_with_config(&path, &cfg) {
                Ok(Some(task)) if task.uid == uid => matches.push(path),
                Ok(_) | Err(BackendError::Malformed { .. }) => {}
                Err(BackendError::Io(_)) => {
                    unreadable.get_or_insert(path);
                }
                Err(error) => return Err(error),
            }
        }
        if matches.len() != 1 {
            let reason = match (matches.is_empty(), unreadable) {
                (true, Some(path)) => format!(
                    "task UID is missing or appears in multiple files (`{}` could not be read)",
                    self.relative(&path)
                ),
                _ => "task UID is missing or appears in multiple files".into(),
            };
            return Err(BackendError::UnsafeOwnership(reason));
        }
        let raw =
            std::fs::read_to_string(&matches[0]).map_err(|e| Self::io_path(&matches[0], e))?;
        Self::ownership_present(&raw).map(|_| ())
    }
    fn load_project(&self) -> Result<ProjectConfig, BackendError> {
        let path = self.root.join("project.toml");
        let src = std::fs::read_to_string(&path).map_err(Self::io)?;
        ProjectConfig::parse(&src).map_err(|e| BackendError::malformed_project_config(&path, e))
    }

    /// Declined for exactly the reason `LocalDbBackend::save_project` gives,
    /// in the same words: a from-scratch renderer would overwrite
    /// `project.toml` wholesale, destroying the comments, unmodelled keys and
    /// section ordering `render_project_toml` in `crates/cli/src/project.rs`
    /// was written to preserve. Nothing calls this today; when something does,
    /// it should go through that renderer.
    ///
    /// `Unsupported`, not `Io`: the CLI matches on `Unsupported` to phrase a
    /// capability error, and an `Io` here would be reported to the user as a
    /// failed write that never happened.
    fn save_project(&self, _cfg: ProjectConfig) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            capability: "writing the project config".into(),
        })
    }

    fn get(&self, uid: TaskUid) -> Result<Option<Task>, BackendError> {
        Ok(self.locate_task(&uid)?.map(|(_, task)| task))
    }

    fn get_at(&self, path: String, uid: TaskUid) -> Result<Option<Task>, BackendError> {
        let (cfg, filter) = self.load_project_with_filter()?;
        let rel = Path::new(&path);
        if !is_valid_relative_task_path(rel) {
            return Ok(None);
        }
        let full = self.root.join(rel);
        if !self.matches_filter(&full, &filter) {
            return Ok(None);
        }
        match self.read_task_with_config(&full, &cfg) {
            Ok(Some(task)) if task.uid == uid => Ok(Some(task)),
            Ok(_) | Err(BackendError::Malformed { .. } | BackendError::Io(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn raw_priority(&self, uid: TaskUid) -> Result<Option<Option<String>>, BackendError> {
        let Some((path, _)) = self.locate_task(&uid)? else {
            return Ok(None);
        };
        let raw = std::fs::read_to_string(&path).map_err(|e| Self::io_path(&path, e))?;
        let priority =
            parse_frontmatter(&raw).and_then(|fm| fm.get("priority").map(str::to_string));
        Ok(Some(priority))
    }

    fn has_unrecognized_parent(&self, uid: TaskUid) -> Result<bool, BackendError> {
        let Some((path, _)) = self.locate_task(&uid)? else {
            return Ok(false);
        };
        let raw = std::fs::read_to_string(&path).map_err(|e| Self::io_path(&path, e))?;
        Ok(parse_frontmatter(&raw).is_some_and(|fm| fm.has_unrecognized_parent()))
    }

    // Skips what it cannot read, for the reason `path_for` gives.
    fn find_all(&self, uids: Vec<TaskUid>) -> Result<Vec<StoredTask>, BackendError> {
        let (cfg, filter) = self.load_project_with_filter()?;
        let wanted: std::collections::HashSet<TaskUid> = uids.into_iter().collect();
        let mut found = Vec::new();
        for path in self.markdown_files_for(&filter)? {
            match self.read_task_with_config(&path, &cfg) {
                Ok(Some(task)) if wanted.contains(&task.uid) => found.push(StoredTask {
                    path: self.relative(&path),
                    task,
                }),
                Ok(_) | Err(BackendError::Malformed { .. } | BackendError::Io(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(found)
    }

    fn put(
        &self,
        task: Task,
        expected: Option<Revision>,
        options: PutOptions,
    ) -> Result<Revision, BackendError> {
        let (cfg, filter) = self.load_project_with_filter()?;
        let existing = if options.create_new && expected.is_none() {
            None
        } else {
            self.path_for_with(&task.uid, &cfg, &filter)?
        };
        let (target, base) = match &existing {
            Some(path) => {
                let (target, base) = Self::read_existing(path)?;
                (Some(target), base)
            }
            None => (None, String::new()),
        };
        let current = match &existing {
            Some(path) => Some(
                self.parse_task_with_config(path, &base, &cfg)?
                    .ok_or(BackendError::NotFound)?,
            ),
            None => None,
        };
        // A caller holding `expected` believes the task already exists at
        // some known revision. If it is not on disk at all (e.g. it was
        // concurrently deleted), that belief is stale — resurrecting the
        // task instead of reporting the mismatch would silently discard the
        // deletion. `delete` already treats "not found" this strictly;
        // `put` must match it rather than falling through to a create.
        if let Some(want) = &expected {
            let (Some((current, unsafe_target)), Some(path)) = (&current, &existing) else {
                return Err(BackendError::RevisionMismatch);
            };
            if &revision(current) != want {
                return Err(BackendError::RevisionMismatch);
            }
            if current.state != task.state && *unsafe_target {
                return Err(BackendError::Malformed { path: path.display().to_string(), reason: "ambiguous task UID, key or state; repair it with cadet edit before moving the task".into() });
            }
        }
        let edits = edits(
            current.as_ref().map(|(task, _)| task),
            &task,
            &options,
            &cfg.fields,
        );
        let edit_refs: Vec<(&str, Option<String>)> =
            edits.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        let spliced = splice(&base, &edit_refs);
        let out = replace_body(&spliced, &task.body).ok_or_else(|| BackendError::Malformed {
            path: existing
                .as_ref()
                .map_or_else(|| task.key.to_string(), |path| path.display().to_string()),
            reason: "could not locate rendered frontmatter".into(),
        })?;
        // Once a task has a file, `put` never re-slugifies it even if the
        // title changes: an Obsidian vault (or any other note) may already
        // link to this exact filename, and Cadet has no way to find and
        // rewrite those inbound links. The slug is a cosmetic, one-time
        // filename choice at creation (spec §4); renaming later would rot
        // links Cadet never touched in the first place, so `put` always
        // writes back to `existing` when a path is already known.
        match (existing, target) {
            (Some(path), Some(target)) => {
                self.write_atomic_checked(&path, &target, base.as_bytes(), &out)?;
            }
            _ => {
                let created = self.create(&task, &out, &filter)?;
                self.path_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(task.uid.clone(), created);
            }
        }
        Ok(revision(&task))
    }

    fn delete(&self, uid: TaskUid, expected: Option<Revision>) -> Result<(), BackendError> {
        let (path, current) = self.locate_task(&uid)?.ok_or(BackendError::NotFound)?;
        if let Some(want) = expected
            && revision(&current) != want
        {
            return Err(BackendError::RevisionMismatch);
        }
        std::fs::remove_file(&path).map_err(|e| Self::io_write_path(&path, e))?;
        self.path_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&uid);
        Ok(())
    }

    fn adopt(
        &self,
        path: String,
        uid: TaskUid,
        key: TaskKey,
        now: jiff::Timestamp,
        possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Task, BackendError> {
        let (cfg, filter) = self.load_project_with_filter()?;
        let full = self.root.join(&path);
        if !self.matches_filter(&full, &filter) {
            return Err(BackendError::Refused(format!(
                "`{path}` is excluded by `[tasks]` filters in `project.toml`"
            )));
        }
        let (target, raw) = Self::read_existing(&full)?;
        if has_duplicate_uid(&raw) {
            return Err(BackendError::Malformed {
                path: full.display().to_string(),
                reason: "file has more than one `uid:` line — keep one".into(),
            });
        }
        self.adopt_with_existing(
            &full,
            &target,
            &raw,
            &cfg,
            uid,
            key,
            now,
            possible_duplicate_of,
        )
    }

    fn adopt_reserving_key(
        &self,
        path: String,
        uid: TaskUid,
        prefix: String,
        floor: u32,
        now: jiff::Timestamp,
        possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Option<Task>, BackendError> {
        let (cfg, filter) = self.load_project_with_filter()?;
        let full = self.root.join(&path);
        if !self.matches_filter(&full, &filter) {
            return Err(BackendError::Refused(format!(
                "`{path}` is excluded by `[tasks]` filters in `project.toml`"
            )));
        }
        if cfg.prefix != prefix {
            return Err(BackendError::Refused(format!(
                "project prefix changed from `{prefix}` to `{}` in `project.toml`",
                cfg.prefix
            )));
        }
        let _lock = self.lock_high_water_dir()?;
        let (cfg, filter) = self.load_project_with_filter()?;
        if !self.matches_filter(&full, &filter) {
            return Err(BackendError::Refused(format!(
                "`{path}` is excluded by `[tasks]` filters in `project.toml`"
            )));
        }
        if cfg.prefix != prefix {
            return Err(BackendError::Refused(format!(
                "project prefix changed from `{prefix}` to `{}` in `project.toml`",
                cfg.prefix
            )));
        }
        match probe(&full) {
            Ok(Probe::Task) => {}
            Ok(Probe::NotMaterialised) => {
                return Err(BackendError::Refused(format!(
                    "`{path}` is not downloaded yet"
                )));
            }
            Ok(Probe::NotATask) => return Err(BackendError::RevisionMismatch),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return match std::fs::symlink_metadata(&full) {
                    Ok(_) => Err(Self::io_path(&full, e)),
                    Err(meta_err) if meta_err.kind() == std::io::ErrorKind::NotFound => {
                        Err(BackendError::RevisionMismatch)
                    }
                    Err(meta_err) => Err(Self::io_path(&full, meta_err)),
                };
            }
            Err(e) => return Err(Self::io_path(&full, e)),
        }
        let (target, raw) = Self::read_existing(&full)?;
        if has_duplicate_uid(&raw) {
            return Err(BackendError::Malformed {
                path: full.display().to_string(),
                reason: "file has more than one `uid:` line — keep one".into(),
            });
        }
        let Some(fm) = parse_frontmatter(&raw) else {
            return Err(BackendError::RevisionMismatch);
        };
        if !fm.contains_key("state") {
            return Err(BackendError::RevisionMismatch);
        }
        let existing_uid = fm.get("uid").and_then(TaskUid::parse);
        let already_adopted = match (&possible_duplicate_of, &existing_uid) {
            (None, Some(_)) => true,
            (Some(source), Some(found)) if found != source => true,
            (Some(_), None) => return Err(BackendError::RevisionMismatch),
            _ => false,
        };
        if already_adopted {
            let Some((existing, _)) = self.parse_task_with_config(&full, &raw, &cfg)? else {
                return Err(BackendError::RevisionMismatch);
            };
            let current = self.read_high_water_file()?.unwrap_or(0);
            if cfg.has_prefix(&existing.key.prefix)
                && existing.key.number > current
                && self
                    .write_high_water_file_locked(existing.key.number)
                    .is_ok()
            {
                #[cfg(unix)]
                let _ = _lock.sync_all();
            }
            self.path_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(existing.uid.clone(), full);
            return Ok(Some(existing));
        }
        if possible_duplicate_of.is_some() && has_duplicate_key(&raw, "possible_duplicate_of") {
            return Err(BackendError::Malformed {
                path: full.display().to_string(),
                reason: "file has more than one `possible_duplicate_of:` line — keep one".into(),
            });
        }
        let current = self.read_high_water_file()?.unwrap_or(0);
        let next = current
            .max(floor)
            .checked_add(1)
            .ok_or(BackendError::KeySpaceExhausted)?;
        let key = TaskKey::new(prefix, next);
        let task = self.adopt_with_existing(
            &full,
            &target,
            &raw,
            &cfg,
            uid,
            key,
            now,
            possible_duplicate_of,
        )?;
        if self.write_high_water_file_locked(next).is_ok() {
            #[cfg(unix)]
            let _ = _lock.sync_all();
        }
        Ok(Some(task))
    }

    fn persisted_high_water(&self) -> Result<Option<u32>, BackendError> {
        self.read_high_water_file()
    }

    fn persist_high_water(&self, min_value: u32) -> Result<(), BackendError> {
        if min_value == 0 {
            let _ = self.read_high_water_file()?;
            return Ok(());
        }
        if self
            .read_high_water_file()?
            .is_some_and(|current| current >= min_value)
        {
            return Ok(());
        }
        let _lock = self.lock_high_water_dir()?;
        let current = self.read_high_water_file()?.unwrap_or(0);
        if current >= min_value {
            return Ok(());
        }
        self.write_high_water_file_locked(min_value)?;
        #[cfg(unix)]
        let _ = _lock.sync_all();
        Ok(())
    }

    fn reserve_next_key_number(&self, floor: u32) -> Result<Option<u32>, BackendError> {
        let _lock = self.lock_high_water_dir()?;
        let current = self.read_high_water_file()?.unwrap_or(0);
        let base = current.max(floor);
        let next = base.checked_add(1).ok_or(BackendError::KeySpaceExhausted)?;
        self.write_high_water_file_locked(next)?;
        #[cfg(unix)]
        let _ = _lock.sync_all();
        Ok(Some(next))
    }

    fn location_of(&self, uid: TaskUid) -> Result<Option<String>, BackendError> {
        Ok(self
            .path_for(&uid)?
            .map(|p| p.to_string_lossy().into_owned()))
    }

    fn relative_location_of(&self, uid: TaskUid) -> Result<Option<String>, BackendError> {
        Ok(self.path_for(&uid)?.map(|p| self.relative(&p)))
    }

    fn read_text(&self, uid: TaskUid) -> Result<Option<TaskText>, BackendError> {
        let Some(path) = self.path_for(&uid)? else {
            return Ok(None);
        };
        Ok(Some(TaskText {
            uid,
            text: std::fs::read_to_string(&path).map_err(Self::io)?,
            path: path.to_string_lossy().into_owned(),
        }))
    }

    fn merge_text(&self, original: TaskText, edited: String) -> Result<TextMerge, BackendError> {
        let (cfg, filter) = self.load_project_with_filter()?;
        let TaskText { uid, path, text } = original;
        // A copy can share the uid, so the file that was opened comes first.
        let opened = PathBuf::from(path);
        let path = if !self.matches_filter(&opened, &filter) {
            self.path_for_with(&uid, &cfg, &filter)?
                .ok_or(BackendError::NotFound)?
        } else {
            match probe(&opened) {
                Ok(Probe::NotMaterialised) => {
                    return Err(BackendError::Refused(format!(
                        "`{}` is not downloaded yet",
                        self.relative(&opened)
                    )));
                }
                Ok(Probe::NotATask) => self
                    .path_for_with(&uid, &cfg, &filter)?
                    .ok_or(BackendError::NotFound)?,
                Ok(Probe::Task) => match self.read_task_with_config(&opened, &cfg) {
                    Ok(Some(task)) if task.uid == uid => opened,
                    Ok(Some(_)) | Ok(None) => self
                        .path_for_with(&uid, &cfg, &filter)?
                        .ok_or(BackendError::NotFound)?,
                    Err(err) => return Err(err),
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    match std::fs::symlink_metadata(&opened) {
                        Ok(_) => return Err(Self::io_path(&opened, e)),
                        Err(meta_err) if meta_err.kind() == std::io::ErrorKind::NotFound => self
                            .path_for_with(&uid, &cfg, &filter)?
                            .ok_or(BackendError::NotFound)?,
                        Err(meta_err) => return Err(Self::io_path(&opened, meta_err)),
                    }
                }
                Err(e) => return Err(Self::io_path(&opened, e)),
            }
        };
        let (target, current) = Self::read_existing(&path)?;
        let identity = |raw: &str| {
            let task = self.parse_task_with_config(&path, raw, &cfg).ok().flatten();
            task.map(|(task, _)| (task.uid, task.key))
        };
        match merge(&text, &current, &edited) {
            Ok(merged) => {
                let Some(merged_fm) = parse_frontmatter(&merged) else {
                    return Err(BackendError::Refused(
                        "the text is no longer a task".to_string(),
                    ));
                };
                if !merged_fm.contains_key("state") {
                    return Err(BackendError::Refused(
                        "the text is no longer a task".to_string(),
                    ));
                }
                let merged_id = identity(&merged);
                if merged_id.is_none() {
                    return Err(BackendError::Refused(
                        "the text is no longer a task".to_string(),
                    ));
                }
                if merged_id.as_ref().map(|(u, _)| u) != Some(&uid) {
                    return Err(BackendError::Refused(
                        "the text is no longer the same task (its uid changed)".to_string(),
                    ));
                }
                if current != text && merged_id != identity(&current) {
                    return Ok(TextMerge::Conflict(vec!["the task's uid or key".into()]));
                }
                Self::validate_merged_state(&current, &merged, &merged_fm, &cfg)?;
                if merged != current {
                    self.write_atomic_checked(&path, &target, current.as_bytes(), &merged)?;
                }
                Ok(TextMerge::Saved {
                    path: path.to_string_lossy().into_owned(),
                })
            }
            Err(conflicts) => Ok(TextMerge::Conflict(conflicts)),
        }
    }

    fn scan(&self, _since: Option<Cursor>) -> Result<ChangeSet, BackendError> {
        // A broken or unreadable `project.toml` is a genuine failure and
        // must error out — unlike an individual task file below, there is
        // no meaningful way to "skip" the project config. Loading it here
        // once per scan avoids reparsing it per file while picking up direct
        // edits to `project.toml`.
        let (cfg, filter) = self.load_project_with_filter()?;
        let mut observed = Vec::new();
        let mut tasks = BTreeMap::new();
        let mut unreadable = Vec::new();
        let mut unmaterialised = Vec::new();
        let mut unreadable_keys = Vec::new();
        let mut non_tasks = Vec::new();
        let mut unidentified_parents = Vec::new();
        let mut complete = true;
        for p in self.markdown_files_for(&filter)? {
            let rel = self.relative(&p);
            let raw = match probe_and_read(&p) {
                Ok(ProbeRead::Task(raw)) => raw,
                Ok(ProbeRead::NotATask) => {
                    non_tasks.push(rel);
                    continue;
                }
                Ok(ProbeRead::NotMaterialised) => {
                    unmaterialised.push(rel);
                    complete = false;
                    continue;
                }
                Ok(ProbeRead::InvalidUtf8) => {
                    if let Some(key) = Self::extract_key_from_bytes(&p) {
                        unreadable_keys.push(key);
                    }
                    unreadable.push(rel);
                    complete = false;
                    continue;
                }
                Err(_) => {
                    unreadable.push(rel);
                    complete = false;
                    continue;
                }
            };
            match self.parse_task_with_config(&p, &raw, &cfg) {
                Ok(Some((t, unsafe_dependency_target))) => {
                    observed.push(Observed {
                        unsafe_dependency_target,
                        unidentified_dependencies: Vec::new(),
                        uid: Some(t.uid.clone()),
                        path: rel.clone(),
                        revision: revision(&t),
                    });
                    tasks.insert(rel, t);
                }
                Ok(None) => {}
                Err(BackendError::Malformed { .. }) => {
                    let fm = parse_frontmatter(&raw);
                    if let Some(parent) = fm.as_ref().and_then(Frontmatter::parent_uid) {
                        unidentified_parents.push((rel.clone(), parent));
                    }
                    observed.push(Observed {
                        unsafe_dependency_target: true,
                        unidentified_dependencies: fm
                            .map(|fm| fm.dependencies())
                            .unwrap_or_default(),
                        uid: None,
                        path: rel,
                        revision: Revision::from_raw(
                            blake3::hash(raw.as_bytes()).to_hex().to_string(),
                        ),
                    });
                }
                Err(BackendError::Io(_)) => {
                    if let Some(key) = Self::extract_key_from_bytes(&p) {
                        unreadable_keys.push(key);
                    }
                    unreadable.push(rel);
                    complete = false;
                }
                Err(e) => return Err(e),
            }
        }
        let mut fresh_cache: HashMap<TaskUid, Option<PathBuf>> = HashMap::new();
        for o in &observed {
            if let Some(uid) = &o.uid {
                fresh_cache
                    .entry(uid.clone())
                    .and_modify(|slot| *slot = None)
                    .or_insert_with(|| Some(self.root.join(&o.path)));
            }
        }
        {
            let mut cache = self.path_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.clear();
            for (uid, path) in fresh_cache {
                if let Some(path) = path {
                    cache.insert(uid, path);
                }
            }
        }
        Ok(ChangeSet::Snapshot {
            snapshot: Snapshot {
                complete,
                observed,
                unreadable,
                unmaterialised,
                unreadable_keys,
                non_tasks,
                unidentified_parents,
                path_filter: (!filter.is_unfiltered()).then_some(filter),
                ..Default::default()
            },
            tasks,
            // A filesystem has no cursor to resume from — every scan is a
            // full scan.
            cursor: None,
        })
    }

    fn record_transfer(&self, record: TransferRecord) -> Result<(), BackendError> {
        let dir = self.root.join("transferred");
        ensure_safe_transferred_dir(&dir, true)?;
        let filename = transfer_filename(&record.from_key);
        let target = dir.join(&filename);
        if let Ok(meta) = std::fs::symlink_metadata(&target)
            && !meta.file_type().is_file()
        {
            return Err(BackendError::Io(format!(
                "{}: transfer record path is not a regular file",
                target.display()
            )));
        }
        let tmp = dir.join(format!(
            ".{filename}.{}.{}.tmp",
            std::process::id(),
            TaskUid::generate().as_str()
        ));
        let content = record.render_toml();
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| Self::io_write_path(&tmp, e))?;
        file.write_all(content.as_bytes()).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            Self::io_write_path(&tmp, e)
        })?;
        file.sync_all().map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            Self::io_write_path(&tmp, e)
        })?;
        drop(file);
        std::fs::rename(&tmp, &target).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            Self::io_write_path(&target, e)
        })
    }

    fn remove_transfer(&self, from_key: TaskKey, uid: TaskUid) -> Result<(), BackendError> {
        let dir = self.root.join("transferred");
        if !ensure_safe_transferred_dir(&dir, false)? {
            return Ok(());
        }
        let target = dir.join(transfer_filename(&from_key));
        let meta = match std::fs::symlink_metadata(&target) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(Self::io_path(&target, e)),
        };
        if !meta.file_type().is_file() {
            return Err(BackendError::Io(format!(
                "{}: transfer record path is not a regular file",
                target.display()
            )));
        }
        let raw = match std::fs::read_to_string(&target) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(Self::io_path(&target, e)),
        };
        if let Ok(parsed) = TransferRecord::parse_toml(&raw)
            && parsed.uid == uid
        {
            match std::fs::remove_file(&target) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(Self::io_write_path(&target, e)),
            }
        }
        Ok(())
    }

    fn list_transfers(&self) -> Result<TransferRecords, BackendError> {
        let dir = self.root.join("transferred");
        if !ensure_safe_transferred_dir(&dir, false)? {
            return Ok(TransferRecords::default());
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(TransferRecords::default());
            }
            Err(e) => return Err(Self::io_path(&dir, e)),
        };
        let mut records = Vec::new();
        let mut malformed = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| Self::io_path(&dir, e))?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') {
                continue;
            }
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "toml") {
                continue;
            }
            let rel = self.relative(&path);
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(e) => {
                    malformed.push((rel, first_line(&e.to_string())));
                    continue;
                }
            };
            if !ft.is_file() {
                malformed.push((rel, "not a regular file".to_string()));
                continue;
            }
            let raw = match std::fs::read_to_string(&path) {
                Ok(raw) => raw,
                Err(e) => {
                    malformed.push((rel, first_line(&e.to_string())));
                    continue;
                }
            };
            match TransferRecord::parse_toml(&raw) {
                Ok(record) => {
                    let expected_name = transfer_filename(&record.from_key);
                    if name_str != expected_name {
                        malformed.push((
                            rel,
                            format!("filename does not match key `{}`", record.from_key),
                        ));
                    } else {
                        records.push(record);
                    }
                }
                Err(reason) => malformed.push((rel, first_line(&reason))),
            }
        }
        records.sort_by(|a, b| a.from_key.cmp(&b.from_key).then_with(|| a.uid.cmp(&b.uid)));
        malformed.sort();
        Ok(TransferRecords { records, malformed })
    }

    fn hint_path(&self, uid: TaskUid, rel_path: String) {
        let rel = Path::new(&rel_path);
        if !is_valid_relative_task_path(rel) {
            return;
        }
        self.path_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(uid, self.root.join(rel));
    }

    fn supports_raw_markdown(&self) -> bool {
        true
    }

    fn transfer_extras(&self, uid: TaskUid) -> Result<Vec<TransferExtra>, BackendError> {
        let (cfg, filter) = self.load_project_with_filter()?;
        let Some(path) = self.path_for_with(&uid, &cfg, &filter)? else {
            return Ok(Vec::new());
        };
        let text = TaskText {
            uid,
            text: std::fs::read_to_string(&path).map_err(Self::io)?,
            path: path.to_string_lossy().into_owned(),
        };
        let Some(fm) = parse_frontmatter(&text.text) else {
            return Ok(Vec::new());
        };
        let all_lines = split_lines(&text.text);
        let Some((open_idx, close_idx)) = find_fences(&all_lines) else {
            return Ok(Vec::new());
        };
        let block = &all_lines[open_idx + 1..close_idx];
        let entries = parse_entries(block);

        const BUILTIN_KEYS: [&str; 12] = [
            "uid",
            "key",
            "title",
            "state",
            "created",
            "updated",
            "due",
            "priority",
            "tags",
            "renumbered_from",
            "possible_duplicate_of",
            "depends_on",
        ];

        let mut key_counts: HashMap<String, usize> = HashMap::new();
        let mut covered = vec![false; block.len()];
        for entry in &entries {
            let canonical = unquote_key(&entry.key);
            *key_counts.entry(canonical).or_insert(0) += 1;
            for slot in &mut covered[entry.header_idx..entry.end_idx] {
                *slot = true;
            }
        }

        let mut extras = Vec::new();
        let mut reported: BTreeSet<String> = BTreeSet::new();

        for (idx, (line, _)) in block.iter().enumerate() {
            if !covered[idx] && !is_trivia_line(line) {
                extras.push(TransferExtra {
                    name: "frontmatter".to_string(),
                    value: line.trim().to_string(),
                    reason: "unparsed frontmatter line must be rewritten before moving to a database or remote target"
                        .to_string(),
                    frontmatter_key: None,
                    non_droppable: true,
                    blocks_markdown_target: false,
                });
                break;
            }
        }

        for entry in &entries {
            let canonical = unquote_key(&entry.key);
            let count = key_counts.get(&canonical).copied().unwrap_or(0);
            let is_quoted_key = entry.key != canonical;
            let continuation = &block[entry.header_idx + 1..entry.end_idx];
            let has_non_trivia_cont = continuation.iter().any(|(l, _)| !is_trivia_line(l));

            if canonical == "parent" && count == 1 && !is_quoted_key && fm.parent_uid().is_some() {
                continue;
            }

            if BUILTIN_KEYS.contains(&canonical.as_str()) {
                if count > 1 || is_quoted_key {
                    if reported.insert(canonical.clone()) {
                        extras.push(TransferExtra {
                            name: canonical.clone(),
                            value: if count > 1 {
                                "<duplicate>".to_string()
                            } else {
                                entry.key.clone()
                            },
                            reason: "duplicate or quoted built-in key in frontmatter — keep a single plain entry first"
                                .to_string(),
                            frontmatter_key: Some(canonical),
                            non_droppable: true,
                            blocks_markdown_target: true,
                        });
                    }
                    continue;
                }
                match canonical.as_str() {
                    "uid" | "key" | "title" | "state" | "due" => {
                        if has_non_trivia_cont || !is_readable_one_line_scalar(&entry.header_value)
                        {
                            extras.push(TransferExtra {
                                name: canonical,
                                value: entry.header_value.clone(),
                                reason: "must be rewritten on one line before moving to a database or remote target"
                                    .to_string(),
                                frontmatter_key: None,
                                non_droppable: true,
                                blocks_markdown_target: false,
                            });
                        }
                    }
                    "created" | "updated" => {
                        let valid_ts = !has_non_trivia_cont
                            && is_readable_one_line_scalar(&entry.header_value)
                            && fm
                                .get(&canonical)
                                .is_some_and(|s| s.parse::<jiff::Timestamp>().is_ok());
                        if !valid_ts {
                            extras.push(TransferExtra {
                                name: canonical,
                                value: entry.header_value.clone(),
                                reason: "must be rewritten as a date with time (RFC 3339 timestamp) before moving to a database or remote target"
                                    .to_string(),
                                frontmatter_key: None,
                                non_droppable: true,
                                blocks_markdown_target: false,
                            });
                        }
                    }
                    "tags" => {
                        if !is_readable_list_entry(&entry.header_value, continuation, false) {
                            extras.push(TransferExtra {
                                name: canonical,
                                value: entry.header_value.clone(),
                                reason: "must be rewritten on one line or as a block list of one-line items before moving to a database or remote target"
                                    .to_string(),
                                frontmatter_key: None,
                                non_droppable: true,
                                blocks_markdown_target: false,
                            });
                        }
                    }
                    "depends_on" => {
                        let deps = fm.dependencies();
                        let valid_deps =
                            is_readable_list_entry(&entry.header_value, continuation, true)
                                && deps.iter().all(|d| {
                                    d != "<malformed depends_on>"
                                        && cadet_core::DependencyLink::parse(d).is_some()
                                });
                        if !valid_deps {
                            extras.push(TransferExtra {
                                name: canonical,
                                value: entry.header_value.clone(),
                                reason: "must be rewritten on one line or as a block list of task UIDs before moving to a database or remote target"
                                    .to_string(),
                                frontmatter_key: None,
                                non_droppable: true,
                                blocks_markdown_target: false,
                            });
                        }
                    }
                    "priority" => {
                        let valid_prio = !has_non_trivia_cont
                            && is_readable_one_line_scalar(&entry.header_value)
                            && fm
                                .get("priority")
                                .is_some_and(|raw| cfg.priorities.resolve(raw).is_some());
                        if !valid_prio {
                            extras.push(TransferExtra {
                                name: "priority".to_string(),
                                value: fm
                                    .get("priority")
                                    .unwrap_or(&entry.header_value)
                                    .to_string(),
                                reason: format!(
                                    "non-standard or multi-line priority is normalized to {} in target",
                                    cfg.priorities.default
                                ),
                                frontmatter_key: None,
                                non_droppable: false,
                                blocks_markdown_target: false,
                            });
                        }
                    }
                    _ => {}
                }
                continue;
            }

            if !reported.insert(canonical.clone()) {
                continue;
            }

            if let Some(def) = cfg.fields.iter().find(|d| d.name == canonical) {
                if count > 1 || is_quoted_key {
                    extras.push(TransferExtra {
                        name: canonical.clone(),
                        value: "<duplicate>".to_string(),
                        reason:
                            "duplicate or quoted frontmatter key cannot be stored cleanly in target"
                                .to_string(),
                        frontmatter_key: None,
                        non_droppable: false,
                        blocks_markdown_target: false,
                    });
                    continue;
                }
                if matches!(def.ty, FieldType::ListStr) {
                    if !is_readable_list_entry(&entry.header_value, continuation, false) {
                        extras.push(TransferExtra {
                            name: canonical.clone(),
                            value: if entry.header_value.is_empty() {
                                "<block>".to_string()
                            } else {
                                entry.header_value.clone()
                            },
                            reason: "multi-line or nested list value cannot be read completely for a database or remote target"
                                .to_string(),
                            frontmatter_key: None,
                            non_droppable: false,
                            blocks_markdown_target: false,
                        });
                    }
                } else if has_non_trivia_cont
                    || !if matches!(def.ty, FieldType::Str | FieldType::Text) {
                        is_readable_one_line_scalar(&entry.header_value)
                    } else {
                        is_readable_typed_scalar(&entry.header_value)
                    }
                    || fm.get(&canonical).is_none()
                {
                    extras.push(TransferExtra {
                        name: canonical.clone(),
                        value: if entry.header_value.is_empty() {
                            "<nested>".to_string()
                        } else {
                            entry.header_value.clone()
                        },
                        reason: "multi-line or non-scalar value cannot be read completely for a database or remote target"
                            .to_string(),
                        frontmatter_key: None,
                        non_droppable: false,
                        blocks_markdown_target: false,
                    });
                }
                continue;
            }

            let value = if count > 1 {
                "<duplicate>".to_string()
            } else if !has_non_trivia_cont && !entry.header_value.is_empty() {
                entry.header_value.clone()
            } else if let Some(raw) = fm.raw(&canonical) {
                raw.to_string()
            } else {
                let list = fm.list(&canonical);
                if !list.is_empty() {
                    list.join(", ")
                } else {
                    "<nested>".to_string()
                }
            };
            extras.push(TransferExtra {
                name: canonical.clone(),
                value,
                reason: "undeclared frontmatter key cannot be stored in target".to_string(),
                frontmatter_key: Some(canonical),
                non_droppable: false,
                blocks_markdown_target: false,
            });
        }

        if frontmatter_has_comments(&text.text) {
            extras.push(TransferExtra {
                name: "frontmatter comments".to_string(),
                value: "# ...".to_string(),
                reason: "YAML frontmatter comments cannot be stored in target".to_string(),
                frontmatter_key: None,
                non_droppable: false,
                blocks_markdown_target: false,
            });
        }
        Ok(extras)
    }

    fn preview_transferred_markdown(
        &self,
        task: &Task,
        source_text: &str,
        dropped_fields: &[String],
        state_mapped: bool,
        priority_mapped: bool,
    ) -> Result<Option<Task>, BackendError> {
        let (cfg, filter) = self.load_project_with_filter()?;
        self.check_next_free_creatable_path(task, &filter)?;
        let out = render_transferred_markdown(
            task,
            source_text,
            dropped_fields,
            state_mapped,
            priority_mapped,
        );
        let parsed = self.parse_task_with_config(&self.root.join("preview.md"), &out, &cfg)?;
        Ok(parsed.map(|(t, _)| t))
    }

    fn inspect_task_uid_at_path(
        &self,
        path: &Path,
    ) -> Result<Option<Option<TaskUid>>, BackendError> {
        let cfg = self.load_project()?;
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_file() => {
                match self.read_task_with_config(path, &cfg) {
                    Ok(Some(task)) => Ok(Some(Some(task.uid))),
                    Ok(None) | Err(_) => Ok(Some(None)),
                }
            }
            Ok(_) => Ok(Some(None)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Ok(Some(None)),
        }
    }

    fn write_transferred_markdown(
        &self,
        task: Task,
        source_text: String,
        dropped_fields: Vec<String>,
        state_mapped: bool,
        priority_mapped: bool,
        expected: Option<Revision>,
        create_new: bool,
    ) -> Result<Revision, BackendError> {
        let (cfg, filter) = self.load_project_with_filter()?;
        let existing = if create_new {
            None
        } else {
            self.path_for_with(&task.uid, &cfg, &filter)?
        };
        let existing_read = match &existing {
            Some(path) => Some((path.clone(), Self::read_existing(path)?)),
            None => None,
        };
        if let Some(exp) = expected {
            match &existing_read {
                Some((path, (_, base))) => {
                    let (current, _) = self
                        .parse_task_with_config(path, base, &cfg)?
                        .ok_or(BackendError::NotFound)?;
                    if revision(&current) != exp {
                        return Err(BackendError::RevisionMismatch);
                    }
                }
                None => return Err(BackendError::RevisionMismatch),
            }
        }
        let out = render_transferred_markdown(
            &task,
            &source_text,
            &dropped_fields,
            state_mapped,
            priority_mapped,
        );
        match existing_read {
            Some((path, (target, base))) => {
                self.write_atomic_checked(&path, &target, base.as_bytes(), &out)?;
            }
            None => {
                let created = self.create(&task, &out, &filter)?;
                self.path_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(task.uid.clone(), created);
            }
        }
        Ok(revision(&task))
    }

    fn supports_prefix_rename(&self) -> bool {
        true
    }

    fn check_prefix_rename(&self, uids: Vec<TaskUid>) -> Result<(), BackendError> {
        let (cfg, filter) = self.load_project_with_filter()?;
        let mut probe_dirs = BTreeSet::new();
        probe_dirs.insert(self.root.clone());
        let project_toml = self.root.join("project.toml");
        if let Ok(target) = std::fs::canonicalize(&project_toml)
            && let Some(parent) = target.parent()
        {
            probe_dirs.insert(parent.to_path_buf());
        }
        for uid in uids {
            let path = self
                .path_for_with(&uid, &cfg, &filter)?
                .ok_or(BackendError::NotFound)?;
            let (target, raw) = Self::read_existing(&path)?;
            if has_ambiguous_keys(&raw, &["uid", "key"]) {
                return Err(BackendError::Malformed {
                    path: path.display().to_string(),
                    reason: "duplicate or quoted `uid` or `key` in frontmatter".into(),
                });
            }
            if let Some(parent) = target.parent() {
                probe_dirs.insert(parent.to_path_buf());
            }
        }
        for dir in probe_dirs {
            let probe = dir.join(format!(
                ".cadet-prefix-probe-{}-{}.tmp",
                std::process::id(),
                TaskUid::generate().as_str()
            ));
            let mut open = std::fs::OpenOptions::new();
            open.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
            open.open(&probe)
                .map_err(|e| Self::io_write_path(&dir, e))?;
            let _ = std::fs::remove_file(&probe);
        }
        Ok(())
    }

    fn rename_key_prefix(
        &self,
        uids: Vec<TaskUid>,
        from_prefix: String,
        to_prefix: String,
    ) -> Result<usize, BackendError> {
        let (cfg, filter) = self.load_project_with_filter()?;
        let mut migrated = 0usize;
        for uid in uids {
            let path = self
                .path_for_with(&uid, &cfg, &filter)?
                .ok_or(BackendError::NotFound)?;
            let (target, raw) = Self::read_existing(&path)?;
            let (task, _) = self
                .parse_task_with_config(&path, &raw, &cfg)?
                .ok_or(BackendError::NotFound)?;
            if task.uid != uid {
                return Err(BackendError::RevisionMismatch);
            }
            if task.key.prefix == to_prefix {
                continue;
            }
            if task.key.prefix != from_prefix {
                return Err(BackendError::Refused(format!(
                    "task {} has unexpected prefix `{}` (expected `{from_prefix}`)",
                    task.key, task.key.prefix
                )));
            }
            if has_ambiguous_keys(&raw, &["uid", "key"]) {
                return Err(BackendError::Malformed {
                    path: path.display().to_string(),
                    reason: "duplicate or quoted `uid` or `key` in frontmatter".into(),
                });
            }
            let new_key = TaskKey::new(to_prefix.clone(), task.key.number);
            let spliced = splice(&raw, &[("key", Some(new_key.to_string()))]);
            match self.parse_task_with_config(&path, &spliced, &cfg)? {
                Some((parsed, _)) if parsed.uid == uid && parsed.key == new_key => {}
                _ => {
                    return Err(BackendError::Malformed {
                        path: path.display().to_string(),
                        reason: format!("could not update key to {new_key}"),
                    });
                }
            }
            self.write_atomic_checked(&path, &target, raw.as_bytes(), &spliced)?;
            migrated += 1;
        }
        Ok(migrated)
    }
}

fn render_transferred_markdown(
    task: &Task,
    source_text: &str,
    dropped_fields: &[String],
    state_mapped: bool,
    priority_mapped: bool,
) -> String {
    let mut owned_edits: Vec<(String, Option<String>)> = vec![
        ("key".to_string(), Some(task.key.to_string())),
        ("updated".to_string(), Some(task.updated.to_string())),
    ];
    if state_mapped {
        owned_edits.push(("state".to_string(), Some(render_scalar(&task.state))));
    }
    if priority_mapped {
        owned_edits.push((
            "priority".to_string(),
            Some(render_scalar(task.priority.as_str())),
        ));
    }
    for name in dropped_fields {
        owned_edits.push((name.clone(), None));
    }
    if let Some(fm) = parse_frontmatter(source_text) {
        if fm.keys().any(|k| k == "renumbered_from") {
            owned_edits.push(("renumbered_from".to_string(), None));
        }
        if fm.keys().any(|k| k == "possible_duplicate_of") {
            owned_edits.push(("possible_duplicate_of".to_string(), None));
        }
    }
    let edit_refs: Vec<(&str, Option<String>)> = owned_edits
        .iter()
        .map(|(k, v)| (k.as_str(), v.clone()))
        .collect();
    splice(source_text, &edit_refs)
}

fn hard_link_unsupported(e: &std::io::Error) -> bool {
    // ENOTSUP/EOPNOTSUPP map to ErrorKind::Unsupported; Linux FAT/exFAT also returns EPERM (1)
    // after the temp file in the same directory already succeeded.
    e.kind() == std::io::ErrorKind::Unsupported || (cfg!(unix) && e.raw_os_error() == Some(1))
}

fn ensure_safe_transferred_dir(dir: &Path, create: bool) -> Result<bool, BackendError> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(BackendError::Io(format!(
                    "{}: `transferred` must be a regular directory, not a link or file",
                    dir.display()
                )));
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if create {
                std::fs::create_dir(dir).map_err(|e| {
                    BackendError::Io(format!("cannot write {}: {e}", dir.display()))
                })?;
                Ok(true)
            } else {
                Ok(false)
            }
        }
        Err(e) => Err(BackendError::Io(format!(
            "cannot read {}: {e}",
            dir.display()
        ))),
    }
}

fn frontmatter_has_comments(raw: &str) -> bool {
    let lines = split_lines(raw);
    let Some((open, close)) = find_fences(&lines) else {
        return false;
    };
    for (line, _) in &lines[open + 1..close] {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            return true;
        }
        let mut in_single = false;
        let mut in_double = false;
        let mut escaped = false;
        let mut prev_ws = false;
        for ch in line.chars() {
            if in_double {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_double = false;
                }
                prev_ws = false;
                continue;
            }
            if in_single {
                if ch == '\'' {
                    in_single = false;
                }
                prev_ws = false;
                continue;
            }
            match ch {
                '"' => {
                    in_double = true;
                    prev_ws = false;
                }
                '\'' => {
                    in_single = true;
                    prev_ws = false;
                }
                '#' if prev_ws => return true,
                _ => prev_ws = ch.is_whitespace(),
            }
        }
    }
    false
}

fn first_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string()
}

fn transfer_filename(key: &TaskKey) -> String {
    let safe = !key.prefix.is_empty()
        && key.prefix != "."
        && key.prefix != ".."
        && key
            .prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if safe {
        format!("{}-{}.toml", key.prefix, key.number)
    } else {
        let hex: String = key
            .prefix
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("hex-{hex}-{}.toml", key.number)
    }
}

#[cfg(test)]
mod tests {
    use super::MarkdownBackend;
    use cadet_core::BackendError;

    #[test]
    fn temporary_sibling_names_fit_the_cadet_tmp_convention() {
        let name = super::cadet_tmp_name();
        assert!(name.starts_with(&format!(".cadet-{}-", std::process::id())));
        assert!(name.ends_with(".tmp"));
        assert_ne!(name, super::cadet_tmp_name());
    }

    #[test]
    fn malformed_task_file_error_names_task_file_with_absolute_path() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("bad.md");
        std::fs::write(
            &path,
            "---\nuid: not-a-ulid\nstate: todo\ntitle: Bad\n---\nbody\n",
        )
        .unwrap();
        let backend = MarkdownBackend::new(d.path().to_path_buf());
        let cfg = cadet_core::ProjectConfig::parse(
            "[project]\nid = \"t\"\nname = \"T\"\nprefix = \"T\"\n[workflow]\nstates = [\"todo\"]\ninitial = \"todo\"\n",
        )
        .unwrap();

        let err = backend.read_task_with_config(&path, &cfg).unwrap_err();

        let rendered = err.to_string();
        assert_eq!(
            rendered,
            format!(
                "malformed task file at {}: missing or invalid uid",
                path.display()
            )
        );
        assert!(!rendered.contains("project config"), "{rendered}");
        assert!(matches!(err, BackendError::Malformed { .. }));
    }

    fn sample_task(key_num: u32, title: &str) -> cadet_core::Task {
        cadet_core::Task {
            uid: cadet_core::TaskUid::generate(),
            key: cadet_core::TaskKey::new("EX", key_num),
            title: title.to_string(),
            state: "todo".to_string(),
            created: jiff::Timestamp::UNIX_EPOCH,
            updated: jiff::Timestamp::UNIX_EPOCH,
            due: None,
            priority: cadet_core::Priority::Normal,
            tags: Vec::new(),
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
            fields: std::collections::BTreeMap::new(),
            body: String::new(),
        }
    }

    #[test]
    fn create_falls_back_to_create_new_when_hard_link_is_unsupported() {
        let d = tempfile::tempdir().unwrap();
        let backend = MarkdownBackend::new(d.path().to_path_buf());

        // Pre-create the slug file to verify fallback never overwrites an existing file.
        let existing = d.path().join("on-exfat.md");
        std::fs::write(&existing, "pre-existing contents").unwrap();

        let t1 = sample_task(1, "on exfat");
        let filter = cadet_core::TaskPathFilter::default();
        let created = backend
            .create_with_linker(&t1, "new task 1", &filter, |_, _| {
                Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
            })
            .unwrap();
        assert_eq!(created, d.path().join("on-exfat-EX-1.md"));
        assert_eq!(
            std::fs::read_to_string(&existing).unwrap(),
            "pre-existing contents"
        );
        assert_eq!(std::fs::read_to_string(&created).unwrap(), "new task 1");

        // Also cover Linux FAT/exFAT EPERM (raw os error 1).
        #[cfg(unix)]
        {
            let t2 = sample_task(2, "on fat");
            let created2 = backend
                .create_with_linker(&t2, "new task 2", &filter, |_, _| {
                    Err(std::io::Error::from_raw_os_error(1))
                })
                .unwrap();
            assert_eq!(created2, d.path().join("on-fat.md"));
            assert_eq!(std::fs::read_to_string(&created2).unwrap(), "new task 2");
        }

        // No temporary files left behind.
        let leftover_tmp: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover_tmp.is_empty(), "{leftover_tmp:?}");
    }

    #[test]
    fn create_does_not_fall_back_on_unrelated_hard_link_error() {
        let d = tempfile::tempdir().unwrap();
        let backend = MarkdownBackend::new(d.path().to_path_buf());
        let t = sample_task(1, "io failure");
        let err = backend
            .create_with_linker(
                &t,
                "content",
                &cadet_core::TaskPathFilter::default(),
                |_, _| Err(std::io::Error::other("simulated disk error")),
            )
            .unwrap_err();
        assert!(err.to_string().contains("simulated disk error"), "{err}");
        assert!(!d.path().join("io-failure.md").exists());
        let leftover_tmp: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover_tmp.is_empty(), "{leftover_tmp:?}");
    }

    fn write_project_toml(root: &std::path::Path) {
        std::fs::write(
            root.join("project.toml"),
            "[project]\nid = \"t\"\nname = \"Test\"\nprefix = \"EX\"\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
        )
        .unwrap();
    }

    fn tmp_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().ends_with(".tmp"))
            })
            .collect()
    }

    impl MarkdownBackend {
        fn set_before_replace(
            &self,
            hook: impl FnMut(&std::path::Path, &std::path::Path) + Send + 'static,
        ) {
            *self
                .before_replace
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(hook));
        }

        fn clear_before_replace(&self) {
            *self
                .before_replace
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    #[test]
    fn intervening_external_edit_or_delete_refuses_replacement_and_cleans_temp_files() {
        use cadet_core::{Backend, PutOptions, TaskKey, TaskUid, revision};

        let d = tempfile::tempdir().unwrap();
        let proj = d.path().join("proj");
        std::fs::create_dir(&proj).unwrap();
        write_project_toml(&proj);
        let b = MarkdownBackend::new(proj.clone());

        let mut t = sample_task(1, "Alpha");
        b.put(t.clone(), None, PutOptions::default()).unwrap();
        let path = proj.join("alpha.md");

        b.set_before_replace(|_, target| {
            let cur = std::fs::read_to_string(target).unwrap();
            std::fs::write(target, format!("{cur}external edit\n")).unwrap();
        });
        t.state = "doing".into();
        let err = b.put(t.clone(), None, PutOptions::default()).unwrap_err();
        b.clear_before_replace();
        assert!(matches!(err, BackendError::RevisionMismatch), "{err:?}");
        let disk = std::fs::read_to_string(&path).unwrap();
        assert!(disk.contains("state: todo"), "{disk}");
        assert!(disk.ends_with("external edit\n"), "{disk}");
        assert!(tmp_files(&proj).is_empty());

        let original = b.read_text(t.uid.clone()).unwrap().unwrap();
        let edited = format!("{}my draft edit\n", original.text);
        b.set_before_replace(|_, target| {
            let cur = std::fs::read_to_string(target).unwrap();
            std::fs::write(target, format!("{cur}concurrent save\n")).unwrap();
        });
        let err = b.merge_text(original, edited).unwrap_err();
        b.clear_before_replace();
        assert!(matches!(err, BackendError::RevisionMismatch), "{err:?}");
        let disk = std::fs::read_to_string(&path).unwrap();
        assert!(disk.ends_with("concurrent save\n"), "{disk}");
        assert!(!disk.contains("my draft edit"), "{disk}");
        assert!(tmp_files(&proj).is_empty());

        let loose = proj.join("loose.md");
        std::fs::write(&loose, "---\ntitle: Loose\nstate: todo\n---\nbody\n").unwrap();
        b.set_before_replace(|_, target| {
            let cur = std::fs::read_to_string(target).unwrap();
            std::fs::write(target, format!("{cur}saved meanwhile\n")).unwrap();
        });
        let err = b
            .adopt(
                "loose.md".into(),
                TaskUid::generate(),
                TaskKey::new("EX", 2),
                jiff::Timestamp::UNIX_EPOCH,
                None,
            )
            .unwrap_err();
        b.clear_before_replace();
        assert!(matches!(err, BackendError::RevisionMismatch), "{err:?}");
        let loose_disk = std::fs::read_to_string(&loose).unwrap();
        assert!(!loose_disk.contains("uid:"), "{loose_disk}");
        assert!(loose_disk.ends_with("saved meanwhile\n"), "{loose_disk}");
        assert!(tmp_files(&proj).is_empty());

        let source_uid = t.uid.clone();
        let copy = proj.join("copy.md");
        let copy_raw = format!(
            "---\nuid: {}\nkey: EX-1\ntitle: Copy\nstate: todo\n---\nbody\n",
            source_uid.as_str()
        );
        std::fs::write(&copy, &copy_raw).unwrap();
        b.set_before_replace(|_, target| {
            let cur = std::fs::read_to_string(target).unwrap();
            std::fs::write(target, format!("{cur}copy race\n")).unwrap();
        });
        let err = b
            .adopt(
                "copy.md".into(),
                TaskUid::generate(),
                TaskKey::new("EX", 3),
                jiff::Timestamp::UNIX_EPOCH,
                Some(source_uid.clone()),
            )
            .unwrap_err();
        b.clear_before_replace();
        assert!(matches!(err, BackendError::RevisionMismatch), "{err:?}");
        let copy_disk = std::fs::read_to_string(&copy).unwrap();
        assert!(copy_disk.contains(&format!("uid: {}", source_uid.as_str())));
        assert!(!copy_disk.contains("possible_duplicate_of:"));
        assert!(copy_disk.ends_with("copy race\n"), "{copy_disk}");
        assert!(tmp_files(&proj).is_empty());

        let current = b.get(t.uid.clone()).unwrap().unwrap();
        let cur_rev = revision(&current);
        let source_text = std::fs::read_to_string(&path).unwrap();
        let mut transferred = current.clone();
        transferred.key = TaskKey::new("EX", 9);
        b.set_before_replace(|_, target| {
            let cur = std::fs::read_to_string(target).unwrap();
            std::fs::write(target, format!("{cur}transfer race\n")).unwrap();
        });
        let err = b
            .write_transferred_markdown(
                transferred,
                source_text,
                Vec::new(),
                false,
                false,
                Some(cur_rev),
                false,
            )
            .unwrap_err();
        b.clear_before_replace();
        assert!(matches!(err, BackendError::RevisionMismatch), "{err:?}");
        let disk = std::fs::read_to_string(&path).unwrap();
        assert!(disk.contains("key: EX-1"), "{disk}");
        assert!(disk.ends_with("transfer race\n"), "{disk}");
        assert!(tmp_files(&proj).is_empty());

        b.set_before_replace(|_, target| {
            std::fs::remove_file(target).unwrap();
        });
        let err = b.put(t.clone(), None, PutOptions::default()).unwrap_err();
        b.clear_before_replace();
        assert!(matches!(err, BackendError::RevisionMismatch), "{err:?}");
        assert!(!path.exists());
        assert!(tmp_files(&proj).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_writes_preserve_links_modes_and_refuse_intervening_retargets() {
        use cadet_core::{Backend, PutOptions, TaskKey, TaskUid, TextMerge, revision};
        use std::os::unix::fs::{PermissionsExt, symlink};

        let d = tempfile::tempdir().unwrap();
        let proj = d.path().join("proj");
        let outside = d.path().join("outside");
        let outside_sub = d.path().join("outside-sub");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&outside_sub).unwrap();
        write_project_toml(&proj);
        let b = MarkdownBackend::new(proj.clone());

        let mut t = sample_task(1, "Linked");
        b.put(t.clone(), None, PutOptions::default()).unwrap();
        let link = proj.join("linked.md");
        let target = outside.join("real.txt");
        std::fs::rename(&link, &target).unwrap();
        symlink("../outside/real.txt", &link).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();

        t.state = "doing".into();
        b.put(t.clone(), None, PutOptions::default()).unwrap();
        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            std::path::Path::new("../outside/real.txt")
        );
        assert!(
            std::fs::read_to_string(&target)
                .unwrap()
                .contains("state: doing")
        );
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert!(tmp_files(&proj).is_empty());
        assert!(tmp_files(&outside).is_empty());

        let orig = b.read_text(t.uid.clone()).unwrap().unwrap();
        let res = b
            .merge_text(orig.clone(), format!("{}added line\n", orig.text))
            .unwrap();
        assert!(matches!(res, TextMerge::Saved { .. }), "{res:?}");
        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert!(
            std::fs::read_to_string(&target)
                .unwrap()
                .ends_with("added line\n")
        );
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );

        let loaded = b.get(t.uid.clone()).unwrap().unwrap();
        let rev = revision(&loaded);
        let src_text = std::fs::read_to_string(&target).unwrap();
        let mut transferred = loaded.clone();
        transferred.key = TaskKey::new("EX", 5);
        b.write_transferred_markdown(
            transferred,
            src_text,
            Vec::new(),
            false,
            false,
            Some(rev),
            false,
        )
        .unwrap();
        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert!(
            std::fs::read_to_string(&target)
                .unwrap()
                .contains("key: EX-5")
        );
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );

        let chain_target = outside.join("chain-real.md");
        let chain_mid = outside.join("chain-mid.md");
        let chain_link = proj.join("chain.md");
        std::fs::write(
            &chain_target,
            "---\ntitle: Chained\nstate: todo\n---\nbody\n",
        )
        .unwrap();
        std::fs::set_permissions(&chain_target, std::fs::Permissions::from_mode(0o444)).unwrap();
        symlink(&chain_target, &chain_mid).unwrap();
        symlink(&chain_mid, &chain_link).unwrap();
        let adopted_uid = TaskUid::generate();
        let adopted = b
            .adopt(
                "chain.md".into(),
                adopted_uid.clone(),
                TaskKey::new("EX", 2),
                jiff::Timestamp::UNIX_EPOCH,
                None,
            )
            .unwrap();
        assert_eq!(adopted.uid, adopted_uid);
        assert!(chain_link.symlink_metadata().unwrap().is_symlink());
        assert!(chain_mid.symlink_metadata().unwrap().is_symlink());
        assert!(
            std::fs::read_to_string(&chain_target)
                .unwrap()
                .contains(&format!("uid: {}", adopted_uid.as_str()))
        );
        assert_eq!(
            std::fs::metadata(&chain_target)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o444
        );
        std::fs::set_permissions(&chain_target, std::fs::Permissions::from_mode(0o644)).unwrap();

        let sub_target = outside_sub.join("in-sub.md");
        std::fs::write(&sub_target, "---\ntitle: In sub\nstate: todo\n---\nbody\n").unwrap();
        symlink(&outside_sub, proj.join("sub")).unwrap();
        let sub_uid = TaskUid::generate();
        b.adopt(
            "sub/in-sub.md".into(),
            sub_uid.clone(),
            TaskKey::new("EX", 3),
            jiff::Timestamp::UNIX_EPOCH,
            None,
        )
        .unwrap();
        assert!(proj.join("sub").symlink_metadata().unwrap().is_symlink());
        assert!(
            std::fs::read_to_string(&sub_target)
                .unwrap()
                .contains(&format!("uid: {}", sub_uid.as_str()))
        );

        let decoy = outside.join("decoy.txt");
        let before_target = std::fs::read(&target).unwrap();
        std::fs::write(&decoy, &before_target).unwrap();
        let decoy_clone = decoy.clone();
        b.set_before_replace(move |link_path, _| {
            std::fs::remove_file(link_path).unwrap();
            symlink(&decoy_clone, link_path).unwrap();
        });
        let mut t2 = b.get(t.uid.clone()).unwrap().unwrap();
        t2.state = "done".into();
        let err = b.put(t2, None, PutOptions::default()).unwrap_err();
        b.clear_before_replace();
        assert!(matches!(err, BackendError::RevisionMismatch), "{err:?}");
        assert_eq!(std::fs::read(&target).unwrap(), before_target);
        assert_eq!(std::fs::read(&decoy).unwrap(), before_target);
        assert!(tmp_files(&proj).is_empty());
        assert!(tmp_files(&outside).is_empty());

        let target_for_hook = target.clone();
        b.set_before_replace(move |_, _| {
            std::fs::set_permissions(&target_for_hook, std::fs::Permissions::from_mode(0o000))
                .unwrap();
        });
        std::fs::remove_file(&link).unwrap();
        symlink("../outside/real.txt", &link).unwrap();
        let mut t3 = b.get(t.uid.clone()).unwrap().unwrap();
        t3.state = "done".into();
        let err = b.put(t3, None, PutOptions::default()).unwrap_err();
        b.clear_before_replace();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(matches!(err, BackendError::Io(_)), "{err:?}");
        assert!(
            err.to_string().contains("real.txt"),
            "expected target path in error: {err}"
        );
        assert!(tmp_files(&outside).is_empty());

        let regular_task = sample_task(4, "Swapped");
        b.put(regular_task.clone(), None, PutOptions::default())
            .unwrap();
        let regular_path = proj.join("swapped.md");
        let regular_bytes = std::fs::read(&regular_path).unwrap();
        let swap_target = outside.join("swap-target.md");
        std::fs::write(&swap_target, &regular_bytes).unwrap();
        let swap_target_clone = swap_target.clone();
        b.set_before_replace(move |orig_path, _| {
            std::fs::remove_file(orig_path).unwrap();
            symlink(&swap_target_clone, orig_path).unwrap();
        });
        let mut swapped = b.get(regular_task.uid.clone()).unwrap().unwrap();
        swapped.state = "doing".into();
        let err = b.put(swapped, None, PutOptions::default()).unwrap_err();
        b.clear_before_replace();
        assert!(matches!(err, BackendError::RevisionMismatch), "{err:?}");
        assert!(regular_path.symlink_metadata().unwrap().is_symlink());
        assert_eq!(std::fs::read(&swap_target).unwrap(), regular_bytes);
        assert!(tmp_files(&proj).is_empty());
        assert!(tmp_files(&outside).is_empty());

        let broken = proj.join("broken.md");
        symlink(outside.join("does-not-exist.md"), &broken).unwrap();
        let err = b
            .adopt(
                "broken.md".into(),
                TaskUid::generate(),
                TaskKey::new("EX", 99),
                jiff::Timestamp::UNIX_EPOCH,
                None,
            )
            .unwrap_err();
        assert!(matches!(err, BackendError::Io(_)), "{err:?}");
        assert!(err.to_string().contains("broken.md"), "{err}");
    }

    #[test]
    fn merge_text_validates_newly_invalid_states_and_allows_already_undeclared_states() {
        use cadet_core::{Backend, PutOptions, TextMerge};

        let d = tempfile::tempdir().unwrap();
        write_project_toml(d.path());
        let b = MarkdownBackend::new(d.path().to_path_buf());

        let t = sample_task(1, "StateCheck");
        b.put(t.clone(), None, PutOptions::default()).unwrap();
        let original = b.read_text(t.uid.clone()).unwrap().unwrap();
        let path = std::path::PathBuf::from(&original.path);
        let disk_before = std::fs::read(&path).unwrap();

        let err = b
            .merge_text(
                original.clone(),
                original.text.replace("state: todo", "state: nonsense"),
            )
            .unwrap_err();
        assert!(
            matches!(&err, BackendError::Refused(msg) if msg.contains("nonsense") && msg.contains("todo, doing, done")),
            "{err:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), disk_before);

        let err = b
            .merge_text(original.clone(), original.text.replace("state: todo\n", ""))
            .unwrap_err();
        assert!(
            matches!(&err, BackendError::Refused(msg) if msg.contains("no longer a task")),
            "{err:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), disk_before);

        let err = b
            .merge_text(
                original.clone(),
                original.text.replace("state: todo", "state:"),
            )
            .unwrap_err();
        assert!(
            matches!(&err, BackendError::Refused(msg) if msg.contains("empty")),
            "{err:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), disk_before);

        let err = b
            .merge_text(
                original.clone(),
                original
                    .text
                    .replace("state: todo", "state:\n  - todo\n  - doing"),
            )
            .unwrap_err();
        assert!(
            matches!(&err, BackendError::Refused(msg) if msg.contains("single value")),
            "{err:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), disk_before);

        let err = b
            .merge_text(
                original.clone(),
                original
                    .text
                    .replace("state: todo", "state: todo\nstate: todo"),
            )
            .unwrap_err();
        assert!(
            matches!(&err, BackendError::Refused(msg) if msg.contains("duplicate or quoted")),
            "{err:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), disk_before);

        let err = b
            .merge_text(
                original.clone(),
                original
                    .text
                    .replace("state: todo", "state: todo\n\"state\": doing"),
            )
            .unwrap_err();
        assert!(
            matches!(&err, BackendError::Refused(msg) if msg.contains("duplicate or quoted")),
            "{err:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), disk_before);

        let err = b
            .merge_text(
                original.clone(),
                original.text.replace("state: todo", "\"state\": todo"),
            )
            .unwrap_err();
        assert!(
            matches!(&err, BackendError::Refused(msg) if msg.contains("no longer a task")),
            "{err:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), disk_before);

        let disk_legacy = original.text.replace("state: todo", "state: legacy");
        std::fs::write(&path, &disk_legacy).unwrap();
        let res = b
            .merge_text(original.clone(), format!("{}body note\n", original.text))
            .unwrap();
        assert!(matches!(res, TextMerge::Saved { .. }), "{res:?}");
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("state: legacy\n"), "{after}");
        assert!(after.ends_with("body note\n"), "{after}");

        let legacy_orig = b.read_text(t.uid.clone()).unwrap().unwrap();
        let res = b
            .merge_text(
                legacy_orig.clone(),
                format!("{}second note\n", legacy_orig.text),
            )
            .unwrap();
        assert!(matches!(res, TextMerge::Saved { .. }), "{res:?}");
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .ends_with("second note\n")
        );

        let legacy_orig = b.read_text(t.uid.clone()).unwrap().unwrap();
        let before_refusal = std::fs::read(&path).unwrap();
        let err = b
            .merge_text(
                legacy_orig.clone(),
                legacy_orig.text.replace("state: legacy", "state: bogus"),
            )
            .unwrap_err();
        assert!(
            matches!(&err, BackendError::Refused(msg) if msg.contains("bogus")),
            "{err:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before_refusal);

        let res = b
            .merge_text(
                legacy_orig.clone(),
                legacy_orig.text.replace("state: legacy", "state: doing"),
            )
            .unwrap();
        assert!(matches!(res, TextMerge::Saved { .. }), "{res:?}");
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("state: doing\n")
        );
    }
}
