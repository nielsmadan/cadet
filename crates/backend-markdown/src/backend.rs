use crate::frontmatter::{
    Frontmatter, has_ambiguous_keys, has_duplicate_uid, parse_frontmatter, render_list,
    render_string, replace_body, splice,
};
use crate::merge::merge;
use crate::probe::{Probe, probe};
use crate::slug::slugify;
use cadet_core::{
    Backend, BackendError, ChangeSet, Cursor, FieldDef, FieldType, FieldValue, Observed, Priority,
    ProjectConfig, PutOptions, Revision, Snapshot, StoredTask, Task, TaskKey, TaskText, TaskUid,
    TextMerge, canonical_due_date, revision,
};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub struct MarkdownBackend {
    root: PathBuf,
    config: OnceLock<ProjectConfig>,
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
    let unreadable = |path: &Path, e: std::io::Error| {
        BackendError::Io(format!("`{}` could not be read: {e}", path.display()))
    };
    let is_markdown = |path: &Path| path.extension().is_some_and(|e| e == "md");
    let mut out = Vec::new();
    let mut links = BTreeSet::new();
    let mut seen = HashSet::new();
    let real_root = std::fs::canonicalize(root).map_err(|e| unreadable(root, e))?;
    let mut stack = vec![(root.to_path_buf(), real_root)];
    loop {
        while let Some((dir, real_dir)) = stack.pop() {
            if !seen.insert(real_dir.clone()) {
                continue;
            }
            for entry in std::fs::read_dir(&dir).map_err(|e| unreadable(&dir, e))? {
                let entry = entry.map_err(|e| unreadable(&dir, e))?;
                if entry.file_name().to_string_lossy().starts_with('.') {
                    continue;
                }
                let path = entry.path();
                let kind = entry.file_type().map_err(|e| unreadable(&path, e))?;
                if kind.is_symlink() {
                    links.insert(path);
                } else if kind.is_dir() {
                    stack.push((path, real_dir.join(entry.file_name())));
                } else if kind.is_file()
                    && is_markdown(&path)
                    && seen.insert(real_dir.join(entry.file_name()))
                {
                    out.push(path);
                    if stop_after.is_some_and(|stop_after| out.len() > stop_after) {
                        return Ok(out);
                    }
                }
            }
        }
        let Some(link) = links.pop_first() else {
            return Ok(out);
        };
        let target = std::fs::canonicalize(&link)
            .and_then(|real| std::fs::metadata(&real).map(|found| (real, found)));
        match target {
            Ok((real, found)) if found.is_dir() => stack.push((link, real)),
            Ok((real, found)) => {
                if found.is_file() && is_markdown(&link) && seen.insert(real) {
                    out.push(link);
                }
            }
            // Listed, so that a scan reports it as unreadable and concludes nothing from it.
            Err(_) if is_markdown(&link) => out.push(link),
            Err(e) if link.is_dir() => return Err(unreadable(&link, e)),
            Err(_) => {}
        }
        if stop_after.is_some_and(|stop_after| out.len() > stop_after) {
            return Ok(out);
        }
    }
}

/// Renders a `FieldValue` to its frontmatter text form.
fn render_field_value(v: &FieldValue) -> String {
    match v {
        FieldValue::Str(s) => render_string(s),
        FieldValue::Date(s) => s.clone(),
        FieldValue::Int(i) => i.to_string(),
        FieldValue::Float(f) => f.to_string(),
        FieldValue::Bool(b) => b.to_string(),
        FieldValue::List(items) => render_list(items),
    }
}

/// Coerces a raw frontmatter scalar to the `FieldValue` variant its declared
/// `FieldType` demands. A value that does not parse as its declared type is
/// left as `FieldValue::Str` so the file stays readable and `validate_task`
/// reports the type error, rather than the read failing outright.
///
/// `FieldType::ListStr` is handled by the caller (it needs `Frontmatter`,
/// not just the raw scalar, to read a block-list form), so it is never
/// passed here.
fn coerce_field(ty: &FieldType, raw: &str) -> FieldValue {
    match ty {
        FieldType::Int => raw
            .parse::<i64>()
            .map(FieldValue::Int)
            .unwrap_or_else(|_| FieldValue::Str(raw.to_string())),
        FieldType::Float => raw
            .parse::<f64>()
            .map(FieldValue::Float)
            .unwrap_or_else(|_| FieldValue::Str(raw.to_string())),
        FieldType::Bool => raw
            .parse::<bool>()
            .map(FieldValue::Bool)
            .unwrap_or_else(|_| FieldValue::Str(raw.to_string())),
        FieldType::Date | FieldType::DateTime => FieldValue::Date(raw.to_string()),
        FieldType::Str | FieldType::Text | FieldType::Enum(_) => FieldValue::Str(raw.to_string()),
        FieldType::ListStr => FieldValue::Str(raw.to_string()),
    }
}

fn render_state(state: &str) -> String {
    if state.trim() != state || state.contains(['\n', '\r']) || state.starts_with(['\'', '"']) {
        render_string(state)
    } else {
        state.to_string()
    }
}

const SETTABLE: [&str; 6] = ["title", "state", "due", "priority", "tags", "depends_on"];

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
            ("state", Some(render_state(&t.state))),
            ("created", Some(t.created.to_string())),
            ("updated", Some(t.updated.to_string())),
            ("due", t.due.clone()),
            ("depends_on", list(&t.depends_on)),
            ("priority", Some(t.priority.as_str().to_string())),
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
        if fm.keys().any(|key| key == "owner") {
            let value = fm.raw("owner");
            if value.is_none_or(|value| {
                let value = value.trim();
                value.is_empty()
                    || value == "~"
                    || value.eq_ignore_ascii_case("null")
                    || value.starts_with(['[', '{', '|', '>'])
            }) || fm.get("owner").is_some_and(|value| value.is_empty())
            {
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
            config: OnceLock::new(),
        }
    }

    fn extract_key_from_bytes(path: &Path) -> Option<TaskKey> {
        let bytes = std::fs::read(path).ok()?;
        let lossy = String::from_utf8_lossy(&bytes);
        parse_frontmatter(&lossy)?
            .get("key")
            .and_then(TaskKey::parse)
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

    /// Cached project config: parsed from `project.toml` at most once per
    /// process, since `read_task` needs it (to coerce every custom field to
    /// its declared type) on every file read a scan touches.
    fn config(&self) -> Result<&ProjectConfig, BackendError> {
        if let Some(c) = self.config.get() {
            return Ok(c);
        }
        let cfg = self.load_project()?;
        Ok(self.config.get_or_init(|| cfg))
    }

    pub fn markdown_files(&self) -> Result<Vec<PathBuf>, BackendError> {
        let mut out = markdown_files_under(&self.root, None)?;
        out.sort();
        Ok(out)
    }

    fn relative(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .to_string_lossy()
            .to_string()
    }

    fn read_task(&self, path: &Path) -> Result<Option<Task>, BackendError> {
        Ok(self.read_task_with_status(path)?.map(|(task, _)| task))
    }

    fn read_task_with_status(&self, path: &Path) -> Result<Option<(Task, bool)>, BackendError> {
        if probe(path).map_err(|e| Self::io_path(path, e))? != Probe::Task {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(path).map_err(|e| Self::io_path(path, e))?;
        self.parse_task(path, &raw)
    }

    fn parse_task(&self, path: &Path, raw: &str) -> Result<Option<(Task, bool)>, BackendError> {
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
        let cfg = self.config()?;
        // Only a field declared in `project.toml` enters `task.fields`. A
        // key the project has not declared is not Cadet's to manage: it is
        // never read into memory, so `put`'s removal loop can never decide
        // to delete it, whatever shape it has on disk (scalar, block list,
        // or nested map). It also means a hand-added note-to-self key can
        // never trip `validate_task`'s `UnknownField`, since it never
        // becomes a field at all.
        let mut fields = BTreeMap::new();
        for def in &cfg.fields {
            let k = def.name.as_str();
            if matches!(def.ty, FieldType::ListStr) {
                if fm.keys().any(|fk| fk == k) {
                    fields.insert(k.to_string(), FieldValue::List(fm.list(k)));
                }
            } else if let Some(v) = fm.get(k) {
                fields.insert(k.to_string(), coerce_field(&def.ty, v));
            }
        }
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
                priority: match fm.get("priority") {
                    Some("high") => Priority::High,
                    Some("low") => Priority::Low,
                    _ => Priority::Normal,
                },
                tags: fm.list("tags"),
                renumbered_from: fm.get("renumbered_from").and_then(TaskKey::parse),
                possible_duplicate_of: fm.get("possible_duplicate_of").and_then(TaskUid::parse),
                depends_on: fm.dependencies(),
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
    fn path_for(&self, uid: &TaskUid) -> Result<Option<PathBuf>, BackendError> {
        self.config()?;
        for p in self.markdown_files()? {
            match self.read_task(&p) {
                Ok(Some(t)) if &t.uid == uid => return Ok(Some(p)),
                Ok(_) => {}
                Err(BackendError::Malformed { .. }) | Err(BackendError::Io(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }

    fn create(&self, task: &Task, contents: &str) -> Result<(), BackendError> {
        let base = slugify(&task.title);
        let names = [format!("{base}.md"), format!("{base}-{}.md", task.key)]
            .into_iter()
            .chain((2u32..).map(|n| format!("{base}-{}-{n}.md", task.key)));
        for name in names {
            let path = self.root.join(name);
            let created = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path);
            let mut file = match created {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(Self::io_write_path(&path, e)),
            };
            return file.write_all(contents.as_bytes()).map_err(|e| {
                let _ = std::fs::remove_file(&path);
                Self::io_write_path(&path, e)
            });
        }
        Err(Self::io("no file name is left for this task"))
    }

    /// Atomic: write to a temp file in the same directory, then rename.
    fn write_atomic(path: &Path, contents: &str) -> Result<(), BackendError> {
        let mode = std::fs::metadata(path)
            .map_err(|e| Self::io_write_path(path, e))?
            .permissions();
        let tmp = path.with_extension("md.tmp");
        let mut file = std::fs::File::create(&tmp).map_err(|e| Self::io_write_path(path, e))?;
        file.set_permissions(mode)
            .and_then(|()| file.write_all(contents.as_bytes()))
            .and_then(|()| std::fs::rename(&tmp, path))
            .map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                Self::io_write_path(path, e)
            })
    }
}

impl Backend for MarkdownBackend {
    fn unowned_task_uids(&self) -> Result<Vec<TaskUid>, BackendError> {
        let mut candidates = std::collections::BTreeMap::new();
        for path in self.markdown_files()? {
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
            match self.read_task(&path) {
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
        let mut matches = Vec::new();
        let mut unreadable = None;
        for path in self.markdown_files()? {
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
            match self.read_task(&path) {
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
        match self.path_for(&uid)? {
            Some(p) => self.read_task(&p),
            None => Ok(None),
        }
    }

    // Skips what it cannot read, for the reason `path_for` gives.
    fn find_all(&self, uids: Vec<TaskUid>) -> Result<Vec<StoredTask>, BackendError> {
        self.config()?;
        let mut found = Vec::new();
        for path in self.markdown_files()? {
            match self.read_task(&path) {
                Ok(Some(task)) if uids.contains(&task.uid) => found.push(StoredTask {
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
        let existing = self.path_for(&task.uid)?;
        let base = match &existing {
            Some(path) => std::fs::read_to_string(path).map_err(|e| Self::io_path(path, e))?,
            None => String::new(),
        };
        let current = match &existing {
            Some(path) => Some(
                self.parse_task(path, &base)?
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
            &self.config()?.fields,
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
        match existing {
            Some(path) => Self::write_atomic(&path, &out)?,
            None => self.create(&task, &out)?,
        }
        Ok(revision(&task))
    }

    fn delete(&self, uid: TaskUid, expected: Option<Revision>) -> Result<(), BackendError> {
        let path = self.path_for(&uid)?.ok_or(BackendError::NotFound)?;
        if let Some(want) = expected {
            let current = self.read_task(&path)?.ok_or(BackendError::NotFound)?;
            if revision(&current) != want {
                return Err(BackendError::RevisionMismatch);
            }
        }
        std::fs::remove_file(&path).map_err(|e| Self::io_write_path(&path, e))
    }

    fn adopt(
        &self,
        path: String,
        uid: TaskUid,
        key: TaskKey,
        now: jiff::Timestamp,
    ) -> Result<Task, BackendError> {
        let full = self.root.join(&path);
        let raw = std::fs::read_to_string(&full).map_err(|e| Self::io_path(&full, e))?;
        if has_duplicate_uid(&raw) {
            return Err(BackendError::Malformed {
                path: full.display().to_string(),
                reason: "file has more than one `uid:` line — keep one".into(),
            });
        }
        let mut edits = vec![
            ("uid", Some(uid.as_str().to_string())),
            ("key", Some(key.to_string())),
        ];
        if !parse_frontmatter(&raw).is_some_and(|fm| fm.keys().any(|k| k == "created")) {
            edits.push(("created", Some(now.to_string())));
        }
        edits.push(("updated", Some(now.to_string())));
        let spliced = splice(&raw, &edits);
        match self.parse_task(&full, &spliced)? {
            Some((task, _)) if task.uid == uid => {}
            Some(_) => {
                return Err(BackendError::Malformed {
                    path: full.display().to_string(),
                    reason: "duplicate `uid` key".into(),
                });
            }
            None => return Err(BackendError::NotFound),
        }
        Self::write_atomic(&full, &spliced)?;
        self.read_task(&full)?.ok_or(BackendError::NotFound)
    }

    fn location_of(&self, uid: TaskUid) -> Result<Option<String>, BackendError> {
        Ok(self
            .path_for(&uid)?
            .map(|p| p.to_string_lossy().into_owned()))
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
        let TaskText { uid, path, text } = original;
        // A copy can share the uid, so the file that was opened comes first.
        let opened = PathBuf::from(path);
        let path = match probe(&opened) {
            Ok(Probe::NotMaterialised) => {
                return Err(BackendError::Refused(format!(
                    "`{}` is not downloaded yet",
                    self.relative(&opened)
                )));
            }
            Ok(Probe::NotATask) => self.path_for(&uid)?.ok_or(BackendError::NotFound)?,
            Ok(Probe::Task) => match self.read_task(&opened) {
                Ok(Some(task)) if task.uid == uid => opened,
                Ok(Some(_)) | Ok(None) => self.path_for(&uid)?.ok_or(BackendError::NotFound)?,
                Err(err) => return Err(err),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(&opened) {
                    Ok(_) => return Err(Self::io_path(&opened, e)),
                    Err(meta_err) if meta_err.kind() == std::io::ErrorKind::NotFound => {
                        self.path_for(&uid)?.ok_or(BackendError::NotFound)?
                    }
                    Err(meta_err) => return Err(Self::io_path(&opened, meta_err)),
                }
            }
            Err(e) => return Err(Self::io_path(&opened, e)),
        };
        let current = std::fs::read_to_string(&path).map_err(|e| Self::io_path(&path, e))?;
        let identity = |raw: &str| {
            let task = self.parse_task(&path, raw).ok().flatten();
            task.map(|(task, _)| (task.uid, task.key))
        };
        match merge(&text, &current, &edited) {
            Ok(merged) => {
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
                if merged != current {
                    // `edit` writes through a link, like an editor that opened the file itself.
                    let file = std::fs::canonicalize(&path).map_err(Self::io)?;
                    Self::write_atomic(&file, &merged)?;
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
        // also warms the cache once, up front, so no per-file read_task call
        // below can independently fail on it.
        self.config()?;
        let mut observed = Vec::new();
        let mut tasks = BTreeMap::new();
        let mut unreadable = Vec::new();
        let mut unmaterialised = Vec::new();
        let mut unreadable_keys = Vec::new();
        let mut non_tasks = Vec::new();
        let mut complete = true;
        for p in self.markdown_files()? {
            let rel = self.relative(&p);
            // A single locked file, cloud-sync permission glitch or stray
            // ACL must not take down every read in the project — treat it
            // the same as a cloud placeholder: mark the snapshot incomplete
            // and move on, rather than aborting the whole scan.
            let probed = match probe(&p) {
                Ok(v) => v,
                Err(_) => {
                    unreadable.push(rel);
                    complete = false;
                    continue;
                }
            };
            match probed {
                Probe::NotATask => {
                    non_tasks.push(rel);
                    continue;
                }
                // A placeholder means the tree is not fully materialised: the
                // snapshot must not be used to infer deletion (§5 guard 1).
                Probe::NotMaterialised => {
                    unmaterialised.push(rel);
                    complete = false;
                    continue;
                }
                Probe::Task => {}
            }
            // A task-shaped file whose uid is missing is not an error here — it
            // is a candidate for adoption, so record it with `uid: None`.
            match self.read_task_with_status(&p) {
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
                Err(BackendError::Malformed { .. }) => match std::fs::read_to_string(&p) {
                    Ok(raw) => {
                        observed.push(Observed {
                            unsafe_dependency_target: true,
                            unidentified_dependencies: parse_frontmatter(&raw)
                                .map(|fm| fm.dependencies())
                                .unwrap_or_default(),
                            uid: None,
                            path: rel,
                            revision: Revision::from_raw(
                                blake3::hash(raw.as_bytes()).to_hex().to_string(),
                            ),
                        });
                    }
                    Err(_) => {
                        if let Some(key) = Self::extract_key_from_bytes(&p) {
                            unreadable_keys.push(key);
                        }
                        unreadable.push(rel);
                        complete = false;
                    }
                },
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
        Ok(ChangeSet::Snapshot {
            snapshot: Snapshot {
                complete,
                observed,
                unreadable,
                unmaterialised,
                unreadable_keys,
                non_tasks,
            },
            tasks,
            // A filesystem has no cursor to resume from — every scan is a
            // full scan.
            cursor: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::MarkdownBackend;
    use cadet_core::BackendError;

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

        let err = backend.read_task(&path).unwrap_err();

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
}
