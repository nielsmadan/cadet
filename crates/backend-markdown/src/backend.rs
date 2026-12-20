use crate::frontmatter::{
    Frontmatter, has_ambiguous_keys, parse_frontmatter, render_list, render_string, replace_body,
    splice,
};
use crate::probe::{Probe, probe};
use crate::slug::slugify;
use cadet_core::{
    Backend, BackendError, ChangeSet, Cursor, FieldType, FieldValue, Observed, Priority,
    ProjectConfig, PutOptions, Revision, Snapshot, Task, TaskKey, TaskUid, canonical_due_date,
    revision,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub struct MarkdownBackend {
    root: PathBuf,
    config: OnceLock<ProjectConfig>,
}

/// Every `.md` under `root`, dot entries skipped, in unspecified order —
/// `MarkdownBackend::markdown_files` sorts on top of this; this does not.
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
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)
            .map_err(|e| BackendError::Io(format!("`{}` could not be read: {e}", dir.display())))?
        {
            let entry = entry.map_err(|e| {
                BackendError::Io(format!("`{}` could not be read: {e}", dir.display()))
            })?;
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "md") {
                out.push(path);
                if stop_after.is_some_and(|stop_after| out.len() > stop_after) {
                    return Ok(out);
                }
            }
        }
    }
    Ok(out)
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

    fn io<E: std::fmt::Display>(e: E) -> BackendError {
        BackendError::Io(e.to_string())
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

    fn read_task(&self, path: &Path) -> Result<Option<Task>, BackendError> {
        Ok(self.read_task_with_status(path)?.map(|(task, _)| task))
    }

    fn read_task_with_status(&self, path: &Path) -> Result<Option<(Task, bool)>, BackendError> {
        if probe(path).map_err(Self::io)? != Probe::Task {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(path).map_err(Self::io)?;
        let Some(fm) = parse_frontmatter(&raw) else {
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
        let unsafe_dependency_target = has_ambiguous_keys(&raw, &["uid", "key", "state"])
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

    /// Atomic: write to a temp file in the same directory, then rename.
    fn write_atomic(path: &Path, contents: &str) -> Result<(), BackendError> {
        let tmp = path.with_extension("md.tmp");
        std::fs::write(&tmp, contents).map_err(Self::io)?;
        std::fs::rename(&tmp, path).map_err(Self::io)?;
        Ok(())
    }
}

impl Backend for MarkdownBackend {
    fn unowned_task_uids(&self) -> Result<Vec<TaskUid>, BackendError> {
        let mut candidates = std::collections::BTreeMap::new();
        for path in self.markdown_files()? {
            if probe(&path).map_err(Self::io)? == Probe::NotMaterialised {
                return Err(BackendError::UnsafeOwnership(
                    "a Markdown file is not materialised".into(),
                ));
            }
            match self.read_task(&path) {
                Ok(Some(task)) => {
                    let raw = std::fs::read_to_string(&path).map_err(Self::io)?;
                    let unowned = matches!(Self::ownership_present(&raw), Ok(false));
                    candidates
                        .entry(task.uid)
                        .and_modify(|eligible| *eligible = false)
                        .or_insert(unowned);
                }
                Ok(None) | Err(BackendError::Malformed { .. }) => {}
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
        for path in self.markdown_files()? {
            if probe(&path).map_err(Self::io)? == Probe::NotMaterialised {
                return Err(BackendError::UnsafeOwnership(
                    "a Markdown file is not materialised".into(),
                ));
            }
            match self.read_task(&path) {
                Ok(Some(task)) if task.uid == uid => matches.push(path),
                Ok(_) | Err(BackendError::Malformed { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        if matches.len() != 1 {
            return Err(BackendError::UnsafeOwnership(
                "task UID is missing or appears in multiple files".into(),
            ));
        }
        let raw = std::fs::read_to_string(&matches[0]).map_err(Self::io)?;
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

    fn put(
        &self,
        task: Task,
        expected: Option<Revision>,
        options: PutOptions,
    ) -> Result<Revision, BackendError> {
        let existing = self.path_for(&task.uid)?;
        // A caller holding `expected` believes the task already exists at
        // some known revision. If it is not on disk at all (e.g. it was
        // concurrently deleted), that belief is stale — resurrecting the
        // task instead of reporting the mismatch would silently discard the
        // deletion. `delete` already treats "not found" this strictly;
        // `put` must match it rather than falling through to a create.
        match (&expected, &existing) {
            (Some(want), Some(path)) => {
                let (current, unsafe_target) = self
                    .read_task_with_status(path)?
                    .ok_or(BackendError::NotFound)?;
                if &revision(&current) != want {
                    return Err(BackendError::RevisionMismatch);
                }
                if current.state != task.state && unsafe_target {
                    return Err(BackendError::Malformed { path: path.display().to_string(), reason: "ambiguous task UID, key or state; repair it with cadet edit before moving the task".into() });
                }
            }
            (Some(_), None) => return Err(BackendError::RevisionMismatch),
            (None, _) => {}
        }
        // Once a task has a file, `put` never re-slugifies it even if the
        // title changes: an Obsidian vault (or any other note) may already
        // link to this exact filename, and Cadet has no way to find and
        // rewrite those inbound links. The slug is a cosmetic, one-time
        // filename choice at creation (spec §4); renaming later would rot
        // links Cadet never touched in the first place, so `put` always
        // writes back to `existing` when a path is already known.
        let path = match existing {
            Some(p) => p,
            None => {
                // Slugs are NOT unique. An entirely non-Latin title slugifies to
                // `untitled`, so two Japanese-titled tasks would land on the same
                // filename and the second `put` would overwrite the first — silent
                // data loss. Two ordinary titles can collide the same way.
                let base = slugify(&task.title);
                let mut candidate = self.root.join(format!("{base}.md"));
                if candidate.exists() {
                    candidate = self.root.join(format!("{base}-{}.md", task.key));
                }
                candidate
            }
        };
        let base = std::fs::read_to_string(&path).unwrap_or_default();
        let fm = parse_frontmatter(&base);
        // The outer `Option` is whether `due` is edited at all; the inner one
        // is `splice`'s "write this" / "remove the key". Emitting `("due",
        // None)` makes `splice` delete the header line and every indented
        // continuation under it, so omit the entry rather than clear a `due`
        // that only failed to parse.
        let due_edit = if options.normalize_due_spelling {
            Some(task.due.clone())
        } else {
            match fm.as_ref() {
                Some(fm) if fm.keys().any(|k| k == "due") && readable_due(fm).is_none() => None,
                // Decide equivalence from decoded text, but write raw text to preserve quoted dates.
                Some(fm) => Some(match (&task.due, readable_due(fm), fm.raw("due")) {
                    (Some(due), Some(decoded), Some(raw))
                        if canonical_due_date(decoded).ok().as_deref() == Some(due.as_str()) =>
                    {
                        Some(raw.to_string())
                    }
                    _ => task.due.clone(),
                }),
                None => Some(task.due.clone()),
            }
        };
        let mut edits: Vec<(String, Option<String>)> = vec![
            ("uid".to_string(), Some(task.uid.as_str().to_string())),
            ("key".to_string(), Some(task.key.to_string())),
            ("title".to_string(), Some(render_string(&task.title))),
            (
                "state".to_string(),
                Some(
                    if task.state.trim() != task.state
                        || task.state.contains(['\n', '\r'])
                        || task.state.starts_with(['\'', '"'])
                    {
                        render_string(&task.state)
                    } else {
                        task.state.clone()
                    },
                ),
            ),
            ("created".to_string(), Some(task.created.to_string())),
            ("updated".to_string(), Some(task.updated.to_string())),
        ];
        edits.extend(due_edit.map(|v| ("due".to_string(), v)));
        if fm.as_ref().map(|fm| fm.dependencies()).unwrap_or_default() != task.depends_on {
            edits.push((
                "depends_on".to_string(),
                (!task.depends_on.is_empty()).then(|| render_list(&task.depends_on)),
            ));
        }
        edits.extend([
            (
                "priority".to_string(),
                Some(
                    match task.priority {
                        Priority::High => "high",
                        Priority::Normal => "normal",
                        Priority::Low => "low",
                    }
                    .to_string(),
                ),
            ),
            (
                "tags".to_string(),
                if task.tags.is_empty() {
                    None
                } else {
                    Some(render_list(&task.tags))
                },
            ),
            (
                "renumbered_from".to_string(),
                task.renumbered_from.as_ref().map(TaskKey::to_string),
            ),
            (
                "possible_duplicate_of".to_string(),
                task.possible_duplicate_of
                    .as_ref()
                    .map(|u| u.as_str().to_string()),
            ),
        ]);
        // A *declared* custom-field key that is on disk but absent from
        // `task.fields` must be removed, or deleting a field in memory
        // would never delete it on disk (`splice` only touches keys it is
        // told about). An undeclared key is never Cadet's to delete,
        // whatever its shape — `read_task` never reads it into
        // `task.fields` in the first place (see the comment there), so it
        // must never be a candidate for removal here either.
        let cfg = self.config()?;
        if let Some(fm) = fm.as_ref() {
            for def in &cfg.fields {
                let k = def.name.as_str();
                if task.fields.contains_key(k) {
                    continue;
                }
                // Only a value `read_task` could actually have read is a
                // candidate for removal. A declared field whose on-disk shape
                // does not match its declared type (a scalar written as a
                // block list, say) never reaches `task.fields`, so it is
                // indistinguishable here from one the caller deleted — and
                // deleting it would be silent data loss on an ordinary state
                // change. Preserve it untouched, exactly like an undeclared
                // key.
                let readable = if matches!(def.ty, FieldType::ListStr) {
                    fm.keys().any(|fk| fk == k)
                } else {
                    fm.get(k).is_some()
                };
                if readable {
                    edits.push((k.to_string(), None));
                }
            }
        }
        for (name, value) in &task.fields {
            edits.push((name.clone(), Some(render_field_value(value))));
        }
        let edit_refs: Vec<(&str, Option<String>)> =
            edits.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        let spliced = splice(&base, &edit_refs);
        let out = replace_body(&spliced, &task.body).ok_or_else(|| BackendError::Malformed {
            path: path.display().to_string(),
            reason: "could not locate rendered frontmatter".into(),
        })?;
        Self::write_atomic(&path, &out)?;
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
        std::fs::remove_file(path).map_err(Self::io)
    }

    fn adopt(
        &self,
        path: String,
        uid: TaskUid,
        key: TaskKey,
        now: jiff::Timestamp,
    ) -> Result<Task, BackendError> {
        let full = self.root.join(&path);
        let raw = std::fs::read_to_string(&full).map_err(Self::io)?;
        let created = parse_frontmatter(&raw)
            .and_then(|fm| fm.get("created").map(str::to_string))
            .unwrap_or_else(|| now.to_string());
        let spliced = splice(
            &raw,
            &[
                ("uid", Some(uid.as_str().to_string())),
                ("key", Some(key.to_string())),
                ("created", Some(created)),
                ("updated", Some(now.to_string())),
            ],
        );
        Self::write_atomic(&full, &spliced)?;
        self.read_task(&full)?.ok_or(BackendError::NotFound)
    }

    fn location_of(&self, uid: TaskUid) -> Result<Option<String>, BackendError> {
        Ok(self
            .path_for(&uid)?
            .map(|p| p.to_string_lossy().into_owned()))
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
        let mut complete = true;
        for p in self.markdown_files()? {
            let rel = p
                .strip_prefix(&self.root)
                .unwrap_or(&p)
                .to_string_lossy()
                .to_string();
            // A single locked file, cloud-sync permission glitch or stray
            // ACL must not take down every read in the project — treat it
            // the same as a cloud placeholder: mark the snapshot incomplete
            // and move on, rather than aborting the whole scan.
            let probed = match probe(&p) {
                Ok(v) => v,
                Err(_) => {
                    complete = false;
                    continue;
                }
            };
            match probed {
                Probe::NotATask => continue,
                // A placeholder means the tree is not fully materialised: the
                // snapshot must not be used to infer deletion (§5 guard 1).
                Probe::NotMaterialised => {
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
                        complete = false;
                    }
                },
                Err(BackendError::Io(_)) => {
                    complete = false;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(ChangeSet::Snapshot {
            snapshot: Snapshot { complete, observed },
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
