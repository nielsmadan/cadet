use crate::folder::{Content, Folder, Kind};
use crate::git::{
    Contents, Files, GitError, GitNet, bytes_of, check_undo_paths, read_current, timestamp,
};
use crate::reconcile::{App, AppError};
use crate::write::{
    UndoneTask, check_restored_prefixes_files, check_restored_priorities_files,
    check_restored_states_files, key_in, undone_task,
};
use cadet_backend_markdown::parse_frontmatter;
use cadet_core::{BackendError, ChangeSet, Priority, Task, TaskKey, TaskPathFilter, TaskUid};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteUndoPreview {
    pub command_id: TaskUid,
    pub op_id: String,
    pub preview_token: String,
    pub at: jiff::Timestamp,
    pub changes: Vec<String>,
    pub keys: Vec<TaskKey>,
    pub tasks: Vec<UndoneTask>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RemoteUndoRefusal {
    #[error("remote undo is only supported for Markdown-backed projects")]
    UnsupportedStorage,
    #[error("no matching recorded change was found for this command")]
    CommandNotFound,
    #[error("that change was already undone")]
    AlreadyUndone,
    #[error("that change has no remaining effect to undo")]
    NoNetChange,
    #[error("{detail}")]
    TransferCannotUndo { detail: String },
    #[error("that change started this project's history and cannot be undone")]
    StartsHistory,
    #[error("cannot confirm that the project folder still matches its history")]
    FolderChanged,
    #[error(
        "this project's filesystem cannot identify its history folder, so changes cannot be undone"
    )]
    UnidentifiedFolder,
    #[error("an unrecorded change occurred since that change, so undoing it is not safe")]
    UnrecordedIntervening,
    #[error("cannot undo while the project scan is incomplete")]
    IncompleteScan,
    #[error("cannot undo while a task transfer is in progress for this project")]
    OpenTransfer,
    #[error("cannot undo while a prefix rename is in progress for this project")]
    OpenPrefixMigration,
    #[error("{0}")]
    InterveningEdit(String),
    #[error("{0}")]
    MovedOrCopied(String),
    #[error("{0}")]
    KeyCollision(String),
    #[error("{0}")]
    BlockedFilesystem(String),
    #[error("{0}")]
    UndeclaredState(String),
    #[error("{0}")]
    UndeclaredPriority(String),
    #[error("{0}")]
    UndeclaredPrefix(String),
    #[error("{0}")]
    Hierarchy(String),
    #[error("{0}")]
    Dependency(String),
    #[error("{0}")]
    ExcludedByFilter(String),
    #[error("the affected tasks changed after the preview was shown")]
    PreviewChanged,
    #[error("{0}")]
    Unavailable(String),
}

pub(crate) struct CommandUndoInspection {
    pub(crate) op_id: String,
    pub(crate) at: jiff::Timestamp,
    pub(crate) changes: Vec<String>,
    pub(crate) folder: Folder,
    pub(crate) restore: Contents,
    pub(crate) expected_after: Contents,
    pub(crate) current: Contents,
    pub(crate) expected_uid_paths: BTreeMap<TaskUid, BTreeSet<String>>,
    pub(crate) affected_uids: BTreeSet<TaskUid>,
}

impl CommandUndoInspection {
    pub(crate) fn files(&self) -> impl Iterator<Item = (Option<&[u8]>, Option<&[u8]>)> {
        self.restore.iter().map(|(path, next)| {
            let now = self.current.get(path);
            (bytes_of(Some(next)), bytes_of(now))
        })
    }
}

fn frontmatter_of(bytes: Option<&[u8]>) -> Option<cadet_backend_markdown::Frontmatter> {
    parse_frontmatter(std::str::from_utf8(bytes?).ok()?)
}

fn uid_of_bytes(bytes: Option<&[u8]>) -> Option<TaskUid> {
    frontmatter_of(bytes)?.get("uid").and_then(TaskUid::parse)
}

fn key_of_bytes(bytes: Option<&[u8]>) -> Option<TaskKey> {
    TaskKey::parse(frontmatter_of(bytes)?.get("key")?)
}

fn uid_of(content: Option<&Content>) -> Option<TaskUid> {
    uid_of_bytes(content.map(|c| c.bytes.as_slice()))
}

fn key_of(content: Option<&Content>) -> Option<TaskKey> {
    key_of_bytes(content.map(|c| c.bytes.as_slice()))
}

fn format_labels(labels: impl IntoIterator<Item = String>) -> String {
    let unique: BTreeSet<String> = labels.into_iter().collect();
    if unique.is_empty() {
        return "an affected task".into();
    }
    unique.into_iter().collect::<Vec<_>>().join(", ")
}

fn intervening_message(labels: impl IntoIterator<Item = String>) -> String {
    format!(
        "{} changed since that change — nothing was changed",
        format_labels(labels)
    )
}

fn map_git_setup_error(err: GitError) -> RemoteUndoRefusal {
    match err {
        GitError::FolderChanged(_) => RemoteUndoRefusal::FolderChanged,
        GitError::Unidentified(_) => RemoteUndoRefusal::UnidentifiedFolder,
        GitError::NothingToUndo | GitError::HistoryElsewhere(_) => {
            RemoteUndoRefusal::CommandNotFound
        }
        GitError::StartsHistory => RemoteUndoRefusal::StartsHistory,
        GitError::TransferCannotUndo { detail } => RemoteUndoRefusal::TransferCannotUndo { detail },
        GitError::Unopened { .. } => RemoteUndoRefusal::Unavailable(
            "the project folder cannot be opened for undo inspection".into(),
        ),
        GitError::Unavailable => {
            RemoteUndoRefusal::Unavailable("git is unavailable on the server".into())
        }
        GitError::Linked(_) => RemoteUndoRefusal::BlockedFilesystem(
            "cannot safely inspect a linked file in the project folder — nothing was changed"
                .into(),
        ),
        _ => RemoteUndoRefusal::Unavailable("the project's undo history cannot be read".into()),
    }
}

impl GitNet {
    pub(crate) fn inspect_command_undo(
        &self,
        command_id: &TaskUid,
        filter: Option<&TaskPathFilter>,
    ) -> Result<CommandUndoInspection, RemoteUndoRefusal> {
        self.check_folder().map_err(map_git_setup_error)?;
        let folder = self.open_folder().map_err(map_git_setup_error)?;
        if !self.repo_dir().join("HEAD").exists() {
            return Err(RemoteUndoRefusal::CommandNotFound);
        }
        let Some(head) = self.head().map_err(map_git_setup_error)? else {
            return Err(RemoteUndoRefusal::CommandNotFound);
        };
        let chain = self.read_commit_chain(&head).map_err(map_git_setup_error)?;

        let matched: Vec<usize> = chain
            .iter()
            .enumerate()
            .filter_map(|(idx, (_, commit))| {
                (!commit.snapshot && commit.command.as_deref() == Some(command_id.as_str()))
                    .then_some(idx)
            })
            .collect();
        let (Some(&first_idx), Some(&last_idx)) = (matched.first(), matched.last()) else {
            return Err(RemoteUndoRefusal::CommandNotFound);
        };

        if chain[first_idx + 1..]
            .iter()
            .any(|(_, commit)| commit.undoes.as_deref() == Some(command_id.as_str()))
        {
            return Err(RemoteUndoRefusal::AlreadyUndone);
        }

        for &idx in &matched {
            let commit = &chain[idx].1;
            if let Some(detail) = &commit.transfer {
                return Err(RemoteUndoRefusal::TransferCannotUndo {
                    detail: detail.clone(),
                });
            }
            if commit.parent.is_none() {
                return Err(RemoteUndoRefusal::StartsHistory);
            }
        }

        let first_parent = chain[first_idx]
            .1
            .parent
            .as_deref()
            .ok_or(RemoteUndoRefusal::StartsHistory)?;
        let diffs = self
            .diffs_range(first_parent, &head)
            .map_err(map_git_setup_error)?;

        let mut matched_blob_ids: BTreeSet<String> = BTreeSet::new();
        for &idx in &matched {
            let id = &chain[idx].0;
            let (before_i, after_i) = diffs.get(id).ok_or_else(|| {
                RemoteUndoRefusal::Unavailable("the project's undo history cannot be read".into())
            })?;
            for blob in before_i.values().chain(after_i.values()).flatten() {
                matched_blob_ids.insert(blob.id.clone());
            }
        }
        let matched_blobs = self
            .read_blobs(&matched_blob_ids)
            .map_err(map_git_setup_error)?;

        let matched_set: BTreeSet<usize> = matched.iter().copied().collect();
        let mut net_before: Files = BTreeMap::new();
        let mut net_after: Files = BTreeMap::new();
        let mut first_touched_path: BTreeMap<String, usize> = BTreeMap::new();
        let mut first_touched_uid: BTreeMap<TaskUid, usize> = BTreeMap::new();
        let mut changes = Vec::with_capacity(matched.len());

        for &idx in &matched {
            let (id, commit) = &chain[idx];
            let (before_i, after_i) = diffs.get(id).ok_or_else(|| {
                RemoteUndoRefusal::Unavailable("the project's undo history cannot be read".into())
            })?;

            for (path, old_blob) in before_i {
                let new_blob = after_i.get(path).cloned().flatten();
                let old_bytes = old_blob
                    .as_ref()
                    .and_then(|b| matched_blobs.get(&b.id))
                    .map(Vec::as_slice);
                let new_bytes = new_blob
                    .as_ref()
                    .and_then(|b| matched_blobs.get(&b.id))
                    .map(Vec::as_slice);

                if let Some(prev_after) = net_after.get(path) {
                    if prev_after != old_blob {
                        let label = key_of_bytes(new_bytes)
                            .or_else(|| key_of_bytes(old_bytes))
                            .map(|k| k.to_string())
                            .unwrap_or_else(|| "an affected task".into());
                        return Err(RemoteUndoRefusal::InterveningEdit(intervening_message([
                            label,
                        ])));
                    }
                } else {
                    net_before.insert(path.clone(), old_blob.clone());
                    first_touched_path.insert(path.clone(), idx);
                }
                net_after.insert(path.clone(), new_blob);

                for bytes in [old_bytes, new_bytes] {
                    if let Some(uid) = uid_of_bytes(bytes) {
                        first_touched_uid.entry(uid).or_insert(idx);
                    }
                }
            }
            changes.push(commit.message.clone());
        }
        changes.reverse();

        if net_before.is_empty() {
            return Err(RemoteUndoRefusal::CommandNotFound);
        }

        let changed_paths: Vec<String> = net_before
            .iter()
            .filter(|(path, before)| net_after.get(*path) != Some(*before))
            .map(|(path, _)| path.clone())
            .collect();
        if changed_paths.is_empty() {
            return Err(RemoteUndoRefusal::NoNetChange);
        }
        net_before.retain(|path, _| changed_paths.contains(path));
        net_after.retain(|path, _| changed_paths.contains(path));

        let restore = self.read_back(&net_before).map_err(map_git_setup_error)?;
        let expected_after = self.read_back(&net_after).map_err(map_git_setup_error)?;

        let mut path_labels: BTreeMap<String, String> = BTreeMap::new();
        let mut uid_labels: BTreeMap<TaskUid, String> = BTreeMap::new();
        let mut expected_uid_paths: BTreeMap<TaskUid, BTreeSet<String>> = BTreeMap::new();

        for path in net_before.keys() {
            let before_c = restore.get(path).and_then(Option::as_ref);
            let after_c = expected_after.get(path).and_then(Option::as_ref);
            let label = key_of(after_c)
                .or_else(|| key_of(before_c))
                .map(|k| k.to_string())
                .unwrap_or_else(|| "an affected task".into());
            path_labels.insert(path.clone(), label.clone());
            if let Some(uid) = uid_of(before_c) {
                uid_labels.entry(uid).or_insert_with(|| label.clone());
            }
            if let Some(uid) = uid_of(after_c) {
                uid_labels
                    .entry(uid.clone())
                    .or_insert_with(|| label.clone());
                expected_uid_paths
                    .entry(uid)
                    .or_default()
                    .insert(path.clone());
            }
        }

        if let Some(filter) = filter {
            let excluded_labels: Vec<String> = net_before
                .keys()
                .filter(|path| !filter.matches(path))
                .map(|path| {
                    path_labels
                        .get(path)
                        .cloned()
                        .unwrap_or_else(|| "an affected task".into())
                })
                .collect();
            if !excluded_labels.is_empty() {
                return Err(RemoteUndoRefusal::ExcludedByFilter(format!(
                    "cannot undo changes to {} while excluded by the project's task filters — nothing was changed",
                    format_labels(excluded_labels)
                )));
            }
        }

        // Per-path and per-UID start indices allow intra-command snapshots of newly touched files.
        let mut candidate_intervening: Vec<(usize, String)> = Vec::new();
        let mut intervening_blob_ids: BTreeSet<String> = BTreeSet::new();
        for (idx, (id, commit)) in chain.iter().enumerate().skip(first_idx + 1) {
            if matched_set.contains(&idx) || commit.parent.is_none() {
                continue;
            }
            let (m_before, m_after) = diffs.get(id).ok_or_else(|| {
                RemoteUndoRefusal::Unavailable("the project's undo history cannot be read".into())
            })?;
            let mut hit_labels = Vec::new();
            for (path, old_blob) in m_before {
                let new_blob = m_after.get(path).and_then(Option::as_ref);
                if first_touched_path
                    .get(path)
                    .is_some_and(|&start| idx > start)
                {
                    hit_labels.push(
                        path_labels
                            .get(path)
                            .cloned()
                            .unwrap_or_else(|| "an affected task".into()),
                    );
                } else {
                    for blob in old_blob.as_ref().into_iter().chain(new_blob) {
                        intervening_blob_ids.insert(blob.id.clone());
                        candidate_intervening.push((idx, blob.id.clone()));
                    }
                }
            }
            if !hit_labels.is_empty() {
                return Err(RemoteUndoRefusal::InterveningEdit(intervening_message(
                    hit_labels,
                )));
            }
        }

        if !intervening_blob_ids.is_empty() {
            let intervening_blobs = self
                .read_blobs(&intervening_blob_ids)
                .map_err(map_git_setup_error)?;
            let mut hit_labels = Vec::new();
            for (idx, blob_id) in candidate_intervening {
                let bytes = intervening_blobs.get(&blob_id).map(Vec::as_slice);
                if let Some(uid) = uid_of_bytes(bytes)
                    && first_touched_uid
                        .get(&uid)
                        .is_some_and(|&start| idx > start)
                {
                    hit_labels.push(
                        uid_labels
                            .get(&uid)
                            .cloned()
                            .unwrap_or_else(|| "an affected task".into()),
                    );
                }
            }
            if !hit_labels.is_empty() {
                return Err(RemoteUndoRefusal::InterveningEdit(intervening_message(
                    hit_labels,
                )));
            }
        }

        let pending = self.left_behind();
        let marks = self
            .placed(&pending.unrecorded, &head)
            .map_err(map_git_setup_error)?;
        let idx_by_id: HashMap<&str, usize> = chain
            .iter()
            .enumerate()
            .map(|(idx, (id, _))| (id.as_str(), idx))
            .collect();
        for mark in &marks {
            let before_command = mark
                .head
                .as_deref()
                .and_then(|place| idx_by_id.get(place).copied())
                .is_some_and(|place_idx| place_idx < first_idx);
            if !before_command {
                return Err(RemoteUndoRefusal::UnrecordedIntervening);
            }
        }

        let recorded_at_head = self
            .files_at(&head, &net_before)
            .map_err(map_git_setup_error)?;
        check_undo_paths(&folder, &net_before, &recorded_at_head).map_err(|err| match err {
            GitError::WouldOverwrite(path) => {
                let label = path_labels
                    .get(&path)
                    .cloned()
                    .unwrap_or_else(|| "an affected task".into());
                RemoteUndoRefusal::InterveningEdit(format!(
                    "undo would overwrite a newer file where {label} used to be — nothing was changed"
                ))
            }
            GitError::Blocked { path, .. } => {
                let label = path_labels
                    .get(&path)
                    .cloned()
                    .unwrap_or_else(|| "an affected task".into());
                RemoteUndoRefusal::BlockedFilesystem(format!(
                    "cannot safely restore {label} in the project folder — nothing was changed"
                ))
            }
            other => map_git_setup_error(other),
        })?;

        let current = read_current(&folder, net_before.keys()).map_err(|err| match err {
            GitError::Blocked { path, .. } => {
                let label = path_labels
                    .get(&path)
                    .cloned()
                    .unwrap_or_else(|| "an affected task".into());
                RemoteUndoRefusal::BlockedFilesystem(format!(
                    "cannot read current state of {label} — nothing was changed"
                ))
            }
            other => map_git_setup_error(other),
        })?;

        let changed_labels: Vec<String> = expected_after
            .iter()
            .filter(|(path, expected)| current.get(*path) != Some(*expected))
            .map(|(path, _)| {
                path_labels
                    .get(path)
                    .cloned()
                    .unwrap_or_else(|| "an affected task".into())
            })
            .collect();
        if !changed_labels.is_empty() {
            return Err(RemoteUndoRefusal::InterveningEdit(intervening_message(
                changed_labels,
            )));
        }

        let affected_uids: BTreeSet<TaskUid> = uid_labels.into_keys().collect();
        let (last_id, last_commit) = &chain[last_idx];
        Ok(CommandUndoInspection {
            op_id: last_id.clone(),
            at: timestamp(last_commit.at),
            changes,
            folder,
            restore,
            expected_after,
            current,
            expected_uid_paths,
            affected_uids,
        })
    }
}

fn hash_content(hasher: &mut blake3::Hasher, content: Option<&Content>) {
    match content {
        None => {
            hasher.update(&[0]);
        }
        Some(Content { kind, bytes }) => {
            let tag = match kind {
                Kind::File { executable: false } => 1,
                Kind::File { executable: true } => 2,
                Kind::Link => 3,
            };
            hasher.update(&[tag]);
            hasher.update(&(bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
        }
    }
}

fn hash_str(hasher: &mut blake3::Hasher, s: &str) {
    hasher.update(&(s.len() as u64).to_le_bytes());
    hasher.update(s.as_bytes());
}

fn compute_preview_token(
    project: &str,
    command_id: &TaskUid,
    inspection: &CommandUndoInspection,
    tasks: &[UndoneTask],
) -> String {
    let mut hasher = blake3::Hasher::new();
    hash_str(&mut hasher, "cadet-remote-undo-preview-v1");
    hash_str(&mut hasher, project);
    hash_str(&mut hasher, command_id.as_str());
    hash_str(&mut hasher, &inspection.op_id);
    hasher.update(&inspection.at.as_second().to_le_bytes());

    hasher.update(&(inspection.restore.len() as u64).to_le_bytes());
    for (path, before) in &inspection.restore {
        hash_str(&mut hasher, path);
        hash_content(&mut hasher, before.as_ref());
        hash_content(
            &mut hasher,
            inspection.expected_after.get(path).and_then(Option::as_ref),
        );
        hash_content(
            &mut hasher,
            inspection.current.get(path).and_then(Option::as_ref),
        );
    }

    hasher.update(&(tasks.len() as u64).to_le_bytes());
    for task in tasks {
        hash_str(&mut hasher, &task.key.to_string());
        hash_str(&mut hasher, &task.title);
        match &task.effect {
            crate::UndoEffect::Removed => {
                hasher.update(&[0]);
            }
            crate::UndoEffect::Restored => {
                hasher.update(&[1]);
            }
            crate::UndoEffect::Changed { values, body } => {
                hasher.update(&[2, u8::from(*body)]);
                hasher.update(&(values.len() as u64).to_le_bytes());
                for (name, value) in values {
                    hash_str(&mut hasher, name);
                    hash_str(&mut hasher, value);
                }
            }
        }
    }

    hasher.finalize().to_hex().to_string()
}

fn removed_tasks_for_undo(
    inspection: &CommandUndoInspection,
    cfg: &cadet_core::ProjectConfig,
) -> Vec<Task> {
    inspection
        .files()
        .filter_map(|(next_bytes, now_bytes)| {
            let now = frontmatter_of(now_bytes)?;
            let uid = now.get("uid").and_then(TaskUid::parse)?;
            let next_uid = uid_of_bytes(next_bytes);
            if next_uid.as_ref() == Some(&uid) {
                return None;
            }
            let key = now
                .get("key")
                .and_then(TaskKey::parse)
                .unwrap_or_else(|| TaskKey::new(cfg.prefix.clone(), 0));
            Some(Task {
                uid,
                key,
                title: now.get("title").unwrap_or_default().to_owned(),
                state: now.get("state").unwrap_or(&cfg.workflow.initial).to_owned(),
                created: jiff::Timestamp::UNIX_EPOCH,
                updated: jiff::Timestamp::UNIX_EPOCH,
                due: None,
                priority: Priority::default(),
                tags: Vec::new(),
                renumbered_from: None,
                possible_duplicate_of: None,
                depends_on: Vec::new(),
                parent: now.parent_uid(),
                fields: BTreeMap::new(),
                body: String::new(),
            })
        })
        .collect()
}

impl App {
    pub fn preview_remote_undo(
        &self,
        command_id: &TaskUid,
    ) -> Result<RemoteUndoPreview, RemoteUndoRefusal> {
        let Some(git) = &self.git else {
            return Err(RemoteUndoRefusal::UnsupportedStorage);
        };
        if let Err(err) = self.check_no_open_transfer_for_project() {
            return Err(match err {
                AppError::Refused(_) => RemoteUndoRefusal::OpenTransfer,
                _ => RemoteUndoRefusal::Unavailable(
                    "transfer state could not be verified for undo".into(),
                ),
            });
        }
        if let Err(err) = self.check_no_open_prefix_migration() {
            return Err(match err {
                AppError::Refused(_) => RemoteUndoRefusal::OpenPrefixMigration,
                _ => RemoteUndoRefusal::Unavailable(
                    "prefix migration state could not be verified for undo".into(),
                ),
            });
        }
        if self.scan_incomplete() {
            return Err(RemoteUndoRefusal::IncompleteScan);
        }

        let cfg = self.backend.load_project().map_err(|_| {
            RemoteUndoRefusal::Unavailable(
                "the project configuration could not be read for undo inspection".into(),
            )
        })?;
        let filter = cfg.task_path_filter().map_err(|_| {
            RemoteUndoRefusal::Unavailable(
                "the project configuration could not be read for undo inspection".into(),
            )
        })?;

        let inspection = git.inspect_command_undo(command_id, Some(&filter))?;

        // Unadopted files have obs.uid == None in Markdown scans, so read them through the open folder.
        let ChangeSet::Snapshot {
            snapshot, tasks, ..
        } = self.backend.scan(None).map_err(|err| match err {
            BackendError::Malformed { .. } => RemoteUndoRefusal::IncompleteScan,
            _ => RemoteUndoRefusal::Unavailable(
                "the project could not be read for undo inspection".into(),
            ),
        })?
        else {
            return Err(RemoteUndoRefusal::UnsupportedStorage);
        };
        if !snapshot.complete
            || !snapshot.unreadable.is_empty()
            || !snapshot.unmaterialised.is_empty()
        {
            return Err(RemoteUndoRefusal::IncompleteScan);
        }

        let mut live_uid_paths: BTreeMap<TaskUid, BTreeSet<String>> = BTreeMap::new();
        let mut unadopted_live_keys: Vec<(Option<TaskUid>, TaskKey)> = Vec::new();
        for obs in &snapshot.observed {
            if let Some(uid) = &obs.uid {
                live_uid_paths
                    .entry(uid.clone())
                    .or_default()
                    .insert(obs.path.clone());
                continue;
            }
            match inspection.folder.read(Path::new(&obs.path)) {
                Ok(Some(
                    content @ Content {
                        kind: Kind::File { .. },
                        ..
                    },
                )) => {
                    let uid = uid_of(Some(&content));
                    if let Some(uid) = &uid {
                        live_uid_paths
                            .entry(uid.clone())
                            .or_default()
                            .insert(obs.path.clone());
                    }
                    if let Some(key) = key_of(Some(&content)) {
                        unadopted_live_keys.push((uid, key));
                    }
                }
                Ok(Some(Content {
                    kind: Kind::Link, ..
                })) => {
                    return Err(RemoteUndoRefusal::BlockedFilesystem(
                        "cannot safely inspect a linked file in the project folder — nothing was changed"
                            .into(),
                    ));
                }
                Ok(None) | Err(_) => return Err(RemoteUndoRefusal::IncompleteScan),
            }
        }

        let mut moved_or_copied = Vec::new();
        for uid in &inspection.affected_uids {
            let expected = inspection
                .expected_uid_paths
                .get(uid)
                .cloned()
                .unwrap_or_default();
            let live = live_uid_paths.get(uid).cloned().unwrap_or_default();
            if live != expected {
                let label = inspection
                    .restore
                    .values()
                    .chain(inspection.expected_after.values())
                    .filter_map(Option::as_ref)
                    .find(|c| uid_of(Some(c)).as_ref() == Some(uid))
                    .and_then(|c| key_of(Some(c)))
                    .map(|k| k.to_string())
                    .unwrap_or_else(|| "an affected task".into());
                moved_or_copied.push(label);
            }
        }
        if !moved_or_copied.is_empty() {
            return Err(RemoteUndoRefusal::MovedOrCopied(format!(
                "{} was moved, copied, or recreated elsewhere since that change — nothing was changed",
                format_labels(moved_or_copied)
            )));
        }

        let removed_tasks = removed_tasks_for_undo(&inspection, &cfg);
        let removed_uids: BTreeSet<TaskUid> = removed_tasks.iter().map(|t| t.uid.clone()).collect();

        let mut remaining_live_keys: BTreeSet<TaskKey> = tasks
            .values()
            .filter(|t| !removed_uids.contains(&t.uid))
            .map(|t| t.key.clone())
            .collect();
        for (uid, key) in unadopted_live_keys {
            if uid.as_ref().is_none_or(|u| !removed_uids.contains(u)) {
                remaining_live_keys.insert(key);
            }
        }
        let restored_keys: Vec<TaskKey> = inspection
            .restore
            .iter()
            .filter_map(|(path, before)| {
                let after = inspection.expected_after.get(path).and_then(Option::as_ref);
                let restored_uid = uid_of(before.as_ref())?;
                if uid_of(after).as_ref() == Some(&restored_uid) {
                    return None;
                }
                key_of(before.as_ref())
            })
            .collect();
        if !restored_keys.is_empty() {
            let transfers = self.backend.list_transfers().map_err(|_| {
                RemoteUndoRefusal::Unavailable(
                    "transfer records could not be read for undo inspection".into(),
                )
            })?;
            let mut blocked_keys = remaining_live_keys;
            for record in &transfers.records {
                blocked_keys.insert(record.from_key.clone());
            }
            for (path, _) in &transfers.malformed {
                if let Some(key) = Path::new(path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(TaskKey::parse)
                {
                    blocked_keys.insert(key);
                }
            }
            for restored_key in restored_keys {
                let reserved = cfg.has_prefix(&restored_key.prefix)
                    && self
                        .index
                        .is_key_reserved(&self.project, restored_key.number)
                        .map_err(|_| {
                            RemoteUndoRefusal::Unavailable(
                                "the project index could not be read for undo inspection".into(),
                            )
                        })?;
                if blocked_keys.contains(&restored_key) || reserved {
                    return Err(RemoteUndoRefusal::KeyCollision(format!(
                        "restoring {restored_key} would collide with an existing task key — nothing was changed"
                    )));
                }
            }
        }

        check_restored_prefixes_files(inspection.files(), &cfg.prefix)
            .map_err(|err| RemoteUndoRefusal::UndeclaredPrefix(err.to_string()))?;
        check_restored_states_files(inspection.files(), &cfg.workflow.states)
            .map_err(|err| RemoteUndoRefusal::UndeclaredState(err.to_string()))?;
        check_restored_priorities_files(inspection.files(), &cfg.priorities)
            .map_err(|err| RemoteUndoRefusal::UndeclaredPriority(err.to_string()))?;

        let pre_scanned = Some((&snapshot, &tasks));
        let preloaded_peers = if !removed_tasks.is_empty() {
            self.check_deletion_dependencies_for_undo(&removed_tasks, true, pre_scanned)
                .map_err(|err| match err {
                    AppError::Dependency(msg) => RemoteUndoRefusal::Dependency(msg),
                    _ => RemoteUndoRefusal::Unavailable(
                        "project dependencies could not be verified for undo".into(),
                    ),
                })?
        } else {
            None
        };

        self.check_undo_hierarchy_files(
            inspection.files(),
            true,
            preloaded_peers.as_deref(),
            pre_scanned,
        )
        .map_err(|err| match err {
            AppError::Refused(msg) => RemoteUndoRefusal::Hierarchy(msg),
            _ => RemoteUndoRefusal::Unavailable(
                "project hierarchy could not be verified for undo".into(),
            ),
        })?;

        let waiting = self.waiting_keys().map_err(|_| {
            RemoteUndoRefusal::Unavailable(
                "the project index could not be read for undo inspection".into(),
            )
        })?;
        let mut keys: Vec<TaskKey> = inspection
            .files()
            .flat_map(|(next, now)| [now, next])
            .filter_map(frontmatter_of)
            .filter_map(|front| key_in(&front, &waiting))
            .collect();
        keys.sort();
        keys.dedup();
        let preview_tasks: Vec<UndoneTask> = inspection
            .files()
            .filter_map(|file| undone_task(file, &waiting))
            .collect();
        let preview_token =
            compute_preview_token(&self.project, command_id, &inspection, &preview_tasks);

        Ok(RemoteUndoPreview {
            command_id: command_id.clone(),
            op_id: inspection.op_id,
            preview_token,
            at: inspection.at,
            changes: inspection.changes,
            keys,
            tasks: preview_tasks,
        })
    }

    pub fn verify_remote_undo_preview(
        &self,
        command_id: &TaskUid,
        expected_op_id: &str,
        expected_preview_token: &str,
    ) -> Result<RemoteUndoPreview, RemoteUndoRefusal> {
        let preview = self.preview_remote_undo(command_id)?;
        if preview.op_id != expected_op_id || preview.preview_token != expected_preview_token {
            return Err(RemoteUndoRefusal::PreviewChanged);
        }
        Ok(preview)
    }
}
