use crate::reconcile::{App, AppError};
use crate::serve::same_transferred_task_ignoring_key;
use crate::write::{validate_blocked_entry, validate_due};
use cadet_core::*;
use cadet_store_sqlite::TaskSummary;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const INTENT_VERSION: u8 = 1;
const MAX_TRANSFER_HOPS: usize = 32;
const LOCAL_TRANSFER_CHUNK_SIZE: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferStage {
    Started,
    Reserved,
    Written,
    SourceRemoved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferStopPoint {
    AfterStarted,
    AfterReserved,
    AfterTargetWrite,
    AfterWritten,
    AfterForwardingRecord,
    AfterSourceDelete,
    AfterSourceRemoved,
    MidChunkTarget(usize),
    MidChunkSource(usize),
    FailAtTargetIndex(usize),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum SerializedFieldValue {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Date(String),
    List(Vec<String>),
}

impl From<&FieldValue> for SerializedFieldValue {
    fn from(v: &FieldValue) -> Self {
        match v {
            FieldValue::Str(s) => Self::Str(s.clone()),
            FieldValue::Int(i) => Self::Int(*i),
            FieldValue::Float(f) => Self::Float(*f),
            FieldValue::Bool(b) => Self::Bool(*b),
            FieldValue::Date(s) => Self::Date(s.clone()),
            FieldValue::List(items) => Self::List(items.clone()),
        }
    }
}

impl From<&SerializedFieldValue> for FieldValue {
    fn from(v: &SerializedFieldValue) -> Self {
        match v {
            SerializedFieldValue::Str(s) => Self::Str(s.clone()),
            SerializedFieldValue::Int(i) => Self::Int(*i),
            SerializedFieldValue::Float(f) => Self::Float(*f),
            SerializedFieldValue::Bool(b) => Self::Bool(*b),
            SerializedFieldValue::Date(s) => Self::Date(s.clone()),
            SerializedFieldValue::List(items) => Self::List(items.clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SerializedTask {
    pub uid: String,
    pub key: String,
    pub title: String,
    pub state: String,
    pub created: String,
    pub updated: String,
    pub due: Option<String>,
    pub priority: String,
    pub tags: Vec<String>,
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub fields: BTreeMap<String, SerializedFieldValue>,
    pub body: String,
}

impl SerializedTask {
    pub fn from_task(task: &Task) -> Self {
        Self {
            uid: task.uid.as_str().to_string(),
            key: task.key.to_string(),
            title: task.title.clone(),
            state: task.state.clone(),
            created: task.created.to_string(),
            updated: task.updated.to_string(),
            due: task.due.clone(),
            priority: task.priority.as_str().to_string(),
            tags: task.tags.clone(),
            depends_on: task.depends_on.clone(),
            parent: task.parent.as_ref().map(|u| u.as_str().to_string()),
            fields: task
                .fields
                .iter()
                .map(|(k, v)| (k.clone(), SerializedFieldValue::from(v)))
                .collect(),
            body: task.body.clone(),
        }
    }

    pub fn to_task(&self) -> Result<Task, AppError> {
        let uid = TaskUid::parse(&self.uid).ok_or_else(|| {
            AppError::Refused(format!("invalid uid in transfer intent: {}", self.uid))
        })?;
        let key = TaskKey::parse(&self.key).ok_or_else(|| {
            AppError::Refused(format!("invalid key in transfer intent: {}", self.key))
        })?;
        let created = self.created.parse().map_err(|e| {
            AppError::Refused(format!("invalid created timestamp in transfer intent: {e}"))
        })?;
        let updated = self.updated.parse().map_err(|e| {
            AppError::Refused(format!("invalid updated timestamp in transfer intent: {e}"))
        })?;
        validate_priority_name(&self.priority).map_err(|_| {
            AppError::Refused(format!(
                "invalid priority in transfer intent: `{}`",
                self.priority
            ))
        })?;
        let priority = Priority::from(self.priority.as_str());
        let parent = self
            .parent
            .as_deref()
            .map(|p| {
                TaskUid::parse(p).ok_or_else(|| {
                    AppError::Refused(format!("invalid parent uid in transfer intent: {p}"))
                })
            })
            .transpose()?;
        let fields = self
            .fields
            .iter()
            .map(|(k, v)| (k.clone(), FieldValue::from(v)))
            .collect();
        Ok(Task {
            uid,
            key,
            title: self.title.clone(),
            state: self.state.clone(),
            created,
            updated,
            due: self.due.clone(),
            priority,
            tags: self.tags.clone(),
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: self.depends_on.clone(),
            parent,
            fields,
            body: self.body.clone(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenTransfer {
    pub version: u8,
    pub uid: String,
    pub source_project: String,
    pub source_key: String,
    pub source_revision: String,
    pub target_project: String,
    pub target_is_remote: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved_key: Option<String>,
    pub target_key: Option<String>,
    pub target_written_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_written_text_hash: Option<String>,
    #[serde(default)]
    pub target_committed: bool,
    #[serde(default)]
    pub source_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_text_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_text: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped_frontmatter_keys: Vec<String>,
    pub stage: TransferStage,
    pub state_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority_override: Option<String>,
    pub drop_fields: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub with_sub_tasks: bool,
    pub dropped_fields: Vec<String>,
    pub state_mapped_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority_mapped_from: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub batch_uids: Vec<String>,
    pub target_task: Option<SerializedTask>,
    pub created_at: String,
}

pub fn text_hash(raw: &str) -> String {
    blake3::hash(raw.as_bytes()).to_hex().to_string()
}

pub fn shell_quote_arg(s: &str) -> String {
    if !s.is_empty()
        && s.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '@' | '+' | ',')
        })
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

impl OpenTransfer {
    pub fn resume_command(&self) -> String {
        let mut cmd = format!(
            "cadet --project {} transfer {} --to {}",
            shell_quote_arg(&self.source_project),
            shell_quote_arg(&self.source_key),
            shell_quote_arg(&self.target_project),
        );
        if let Some(state) = &self.state_override {
            cmd.push_str(&format!(" --state {}", shell_quote_arg(state)));
        }
        if let Some(priority) = &self.priority_override {
            cmd.push_str(&format!(" --priority {}", shell_quote_arg(priority)));
        }
        if self.drop_fields {
            cmd.push_str(" --drop-fields");
        }
        if self.with_sub_tasks {
            cmd.push_str(" --with-sub-tasks");
        }
        cmd
    }

    pub fn cancel_command(&self) -> String {
        format!(
            "cadet --project {} transfer --cancel {}",
            shell_quote_arg(&self.source_project),
            shell_quote_arg(&self.source_key),
        )
    }

    pub fn cancel_leave_copy_command(&self) -> String {
        format!(
            "cadet --project {} transfer --cancel --leave-copy {}",
            shell_quote_arg(&self.source_project),
            shell_quote_arg(&self.source_key),
        )
    }
}

pub fn intent_path(transfers_dir: &Path, uid: &TaskUid) -> PathBuf {
    transfers_dir.join(format!("{}.json", uid.as_str()))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BatchItemRef {
    pub uid: String,
    pub source_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenTransferBatch {
    pub version: u8,
    pub id: String,
    pub source_project: String,
    pub target_project: String,
    pub with_sub_tasks: bool,
    #[serde(default)]
    pub root_keys: Vec<String>,
    pub items: Vec<BatchItemRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority_override: Option<String>,
    #[serde(default)]
    pub drop_fields: bool,
    pub created_at: String,
}

impl OpenTransferBatch {
    pub fn primary_key(&self) -> &str {
        self.root_keys
            .first()
            .map(String::as_str)
            .or_else(|| self.items.first().map(|i| i.source_key.as_str()))
            .unwrap_or("")
    }

    pub fn matches_key(&self, source_project: &str, key: &str) -> bool {
        self.source_project == source_project
            && (self.root_keys.iter().any(|k| k == key)
                || self.items.iter().any(|i| i.source_key == key))
    }

    pub fn matches_uid(&self, source_project: &str, uid: &str) -> bool {
        self.source_project == source_project && self.items.iter().any(|i| i.uid == uid)
    }

    pub fn resume_command(&self) -> String {
        let mut cmd = format!(
            "cadet --project {} transfer {} --to {}",
            shell_quote_arg(&self.source_project),
            shell_quote_arg(self.primary_key()),
            shell_quote_arg(&self.target_project),
        );
        if let Some(state) = &self.state_override {
            cmd.push_str(&format!(" --state {}", shell_quote_arg(state)));
        }
        if let Some(priority) = &self.priority_override {
            cmd.push_str(&format!(" --priority {}", shell_quote_arg(priority)));
        }
        if self.drop_fields {
            cmd.push_str(" --drop-fields");
        }
        if self.with_sub_tasks {
            cmd.push_str(" --with-sub-tasks");
        }
        cmd
    }

    pub fn cancel_command(&self) -> String {
        format!(
            "cadet --project {} transfer --cancel {}",
            shell_quote_arg(&self.source_project),
            shell_quote_arg(self.primary_key()),
        )
    }
}

fn batches_dir(transfers_dir: &Path) -> PathBuf {
    transfers_dir.join("batches")
}

fn batch_path(transfers_dir: &Path, id: &str) -> PathBuf {
    batches_dir(transfers_dir).join(format!("{id}.json"))
}

pub type LoadedOpenTransferBatches = (Vec<OpenTransferBatch>, Vec<(String, String)>);

pub fn format_malformed_batch_error(action: &str, path: &str, reason: &str) -> String {
    format!(
        "cannot {action}: transfer batch `{path}` is unreadable ({reason}) — if no sub-task transfer is in progress, delete `{path}` to clear this blocker (tasks already moved stay in their destination)"
    )
}

pub fn malformed_batch_concerns_project(path: &str, project_id: &str) -> bool {
    if !std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file()) {
        return true;
    }
    let Ok(raw) = std::fs::read_to_string(path) else {
        return true;
    };
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return true;
    };
    let src = map.get("source_project").and_then(|v| v.as_str());
    let dst = map.get("target_project").and_then(|v| v.as_str());
    match (src, dst) {
        (Some(s), Some(d)) if !s.is_empty() && !d.is_empty() => s == project_id || d == project_id,
        _ => true,
    }
}

type JsonDirEntries = (Vec<(PathBuf, String)>, Vec<(String, String)>);

fn read_json_dir(dir: &Path, dir_label: &str) -> Result<JsonDirEntries, AppError> {
    if !ensure_safe_transfers_dir(dir, false)? {
        return Ok((Vec::new(), Vec::new()));
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(e) => {
            return Err(BackendError::Io(format!(
                "cannot read {dir_label} `{}`: {e}",
                dir.display()
            ))
            .into());
        }
    };
    let mut files = Vec::new();
    let mut malformed = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(BackendError::Io(format!(
                    "cannot read {dir_label} `{}`: {e}",
                    dir.display()
                ))
                .into());
            }
        };
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                malformed.push((path.display().to_string(), first_line(&e.to_string())));
                continue;
            }
        };
        if !ft.is_file() {
            malformed.push((path.display().to_string(), "not a regular file".to_string()));
            continue;
        }
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                malformed.push((path.display().to_string(), first_line(&e.to_string())));
                continue;
            }
        };
        files.push((path, raw));
    }
    Ok((files, malformed))
}

fn write_json_atomic<T: serde::Serialize>(
    dir: &Path,
    target: &Path,
    stem: &str,
    label: &str,
    value: &T,
) -> Result<(), AppError> {
    use std::io::Write;
    let tmp = dir.join(format!(
        ".{stem}.{}.{}.json.tmp",
        std::process::id(),
        TaskUid::generate().as_str()
    ));
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| BackendError::Io(format!("cannot encode {label}: {e}")))?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&tmp)
        .map_err(|e| BackendError::Io(format!("cannot write {label} `{}`: {e}", tmp.display())))?;
    if let Err(e) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(
            BackendError::Io(format!("cannot write {label} `{}`: {e}", tmp.display())).into(),
        );
    }
    drop(file);
    std::fs::rename(&tmp, target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        BackendError::Io(format!("cannot commit {label} `{}`: {e}", target.display()))
    })?;
    Ok(())
}

pub fn load_all_open_transfer_batches(
    transfers_dir: &Path,
) -> Result<Vec<OpenTransferBatch>, AppError> {
    Ok(load_open_transfer_batches(transfers_dir)?.0)
}

pub fn load_open_transfer_batches(
    transfers_dir: &Path,
) -> Result<LoadedOpenTransferBatches, AppError> {
    if !ensure_safe_transfers_dir(transfers_dir, false)? {
        return Ok((Vec::new(), Vec::new()));
    }
    let dir = batches_dir(transfers_dir);
    let (files, mut malformed) = read_json_dir(&dir, "transfer batch directory")?;
    let mut batches = Vec::new();
    for (path, raw) in files {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let parsed: OpenTransferBatch = match serde_json::from_str(&raw) {
            Ok(b) => b,
            Err(e) => {
                malformed.push((path.display().to_string(), first_line(&e.to_string())));
                continue;
            }
        };
        if parsed.version != INTENT_VERSION {
            malformed.push((
                path.display().to_string(),
                format!("unsupported transfer batch version {}", parsed.version),
            ));
            continue;
        }
        if TaskUid::parse(&parsed.id).is_none() || parsed.id != stem {
            malformed.push((
                path.display().to_string(),
                format!("batch id `{}` does not match file name `{stem}`", parsed.id),
            ));
            continue;
        }
        batches.push(parsed);
    }
    batches.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    malformed.sort();
    Ok((batches, malformed))
}

pub fn save_open_transfer_batch(
    transfers_dir: &Path,
    batch: &OpenTransferBatch,
) -> Result<(), AppError> {
    ensure_safe_transfers_dir(transfers_dir, true)?;
    let dir = batches_dir(transfers_dir);
    ensure_safe_transfers_dir(&dir, true)?;
    let uid = TaskUid::parse(&batch.id)
        .ok_or_else(|| AppError::Refused(format!("invalid batch id `{}`", batch.id)))?;
    let target = batch_path(transfers_dir, uid.as_str());
    write_json_atomic(&dir, &target, uid.as_str(), "transfer batch", batch)
}

pub fn remove_open_transfer_batch(transfers_dir: &Path, batch_id: &str) -> Result<(), AppError> {
    let uid = TaskUid::parse(batch_id)
        .ok_or_else(|| AppError::Refused(format!("invalid batch id `{batch_id}`")))?;
    if !ensure_safe_transfers_dir(transfers_dir, false)? {
        return Ok(());
    }
    let dir = batches_dir(transfers_dir);
    if !ensure_safe_transfers_dir(&dir, false)? {
        return Ok(());
    }
    let path = batch_path(transfers_dir, uid.as_str());
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(BackendError::Io(format!(
            "cannot remove transfer batch `{}`: {e}",
            path.display()
        ))
        .into()),
    }
}

fn ensure_safe_transfers_dir(transfers_dir: &Path, create: bool) -> Result<bool, AppError> {
    match std::fs::symlink_metadata(transfers_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(BackendError::Io(format!(
                    "`{}` must be a regular directory, not a link or file",
                    transfers_dir.display()
                ))
                .into());
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !create {
                return Ok(false);
            }
            std::fs::create_dir_all(transfers_dir).map_err(|e| {
                BackendError::Io(format!(
                    "cannot create transfer directory `{}`: {e}",
                    transfers_dir.display()
                ))
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(transfers_dir, std::fs::Permissions::from_mode(0o700));
            }
            Ok(true)
        }
        Err(e) => Err(BackendError::Io(format!(
            "cannot inspect transfer directory `{}`: {e}",
            transfers_dir.display()
        ))
        .into()),
    }
}

fn lock_transfer_fallback(transfers_dir: &Path) -> Result<Box<dyn std::any::Any>, AppError> {
    ensure_safe_transfers_dir(transfers_dir, true)?;
    let lock_path = transfers_dir.join(".lock");
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let file = opts.open(&lock_path).map_err(|e| {
        BackendError::Io(format!(
            "cannot open transfer lock `{}`: {e}",
            lock_path.display()
        ))
    })?;
    let meta = file.metadata().map_err(|e| {
        BackendError::Io(format!(
            "cannot stat transfer lock `{}`: {e}",
            lock_path.display()
        ))
    })?;
    if !meta.file_type().is_file() {
        return Err(BackendError::Io(format!(
            "transfer lock `{}` must be a regular file",
            lock_path.display()
        ))
        .into());
    }
    file.lock().map_err(|e| {
        BackendError::Io(format!(
            "cannot lock transfer `{}`: {e}",
            lock_path.display()
        ))
    })?;
    Ok(Box::new(file))
}

fn validate_loaded_intent(intent: &OpenTransfer, expected_uid: Option<&str>) -> Result<(), String> {
    if intent.version != INTENT_VERSION {
        return Err(format!(
            "unsupported transfer intent version {} (expected {INTENT_VERSION})",
            intent.version
        ));
    }
    let parsed_uid =
        TaskUid::parse(&intent.uid).ok_or_else(|| format!("invalid uid `{}`", intent.uid))?;
    if let Some(stem) = expected_uid
        && parsed_uid.as_str() != stem
    {
        return Err(format!(
            "uid `{}` does not match filename `{stem}.json`",
            intent.uid
        ));
    }
    if let Some(reserved_key) = &intent.reserved_key
        && TaskKey::parse(reserved_key).is_none()
    {
        return Err(format!("invalid reserved_key `{reserved_key}`"));
    }
    if let Some(target_task) = &intent.target_task {
        if target_task.uid != intent.uid {
            return Err(format!(
                "target_task.uid `{}` does not match intent uid `{}`",
                target_task.uid, intent.uid
            ));
        }
        if let Some(target_key) = &intent.target_key
            && target_task.key != *target_key
        {
            return Err(format!(
                "target_task.key `{}` does not match intent target_key `{target_key}`",
                target_task.key
            ));
        }
    }
    Ok(())
}

pub fn load_open_transfer(
    transfers_dir: &Path,
    uid: &TaskUid,
) -> Result<Option<OpenTransfer>, AppError> {
    if !ensure_safe_transfers_dir(transfers_dir, false)? {
        return Ok(None);
    }
    let path = intent_path(transfers_dir, uid);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(BackendError::Io(format!(
                "cannot read transfer intent `{}`: {e}",
                path.display()
            ))
            .into());
        }
    };
    if !meta.file_type().is_file() {
        return Err(BackendError::Io(format!(
            "malformed transfer intent `{}`: not a regular file",
            path.display()
        ))
        .into());
    }
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(BackendError::Io(format!(
                "cannot read transfer intent `{}`: {e}",
                path.display()
            ))
            .into());
        }
    };
    let parsed: OpenTransfer = serde_json::from_str(&raw).map_err(|e| {
        BackendError::Io(format!(
            "malformed transfer intent `{}`: {e}",
            path.display()
        ))
    })?;
    if let Err(reason) = validate_loaded_intent(&parsed, Some(uid.as_str())) {
        return Err(BackendError::Io(format!(
            "malformed transfer intent `{}`: {reason}",
            path.display()
        ))
        .into());
    }
    Ok(Some(parsed))
}

pub type LoadedOpenTransfers = (Vec<OpenTransfer>, Vec<(String, String)>);

pub fn load_all_open_transfers(transfers_dir: &Path) -> Result<LoadedOpenTransfers, AppError> {
    let (files, mut malformed) = read_json_dir(transfers_dir, "transfer directory")?;
    let mut intents = Vec::new();
    for (path, raw) in files {
        let stem = path.file_stem().and_then(|s| s.to_str());
        match serde_json::from_str::<OpenTransfer>(&raw) {
            Ok(intent) => match validate_loaded_intent(&intent, stem) {
                Ok(()) => intents.push(intent),
                Err(reason) => malformed.push((path.display().to_string(), reason)),
            },
            Err(e) => malformed.push((path.display().to_string(), first_line(&e.to_string()))),
        }
    }
    intents.sort_by(|a, b| {
        a.source_project
            .cmp(&b.source_project)
            .then_with(|| a.source_key.cmp(&b.source_key))
            .then_with(|| a.uid.cmp(&b.uid))
    });
    malformed.sort();
    Ok((intents, malformed))
}

pub fn save_open_transfer(transfers_dir: &Path, intent: &OpenTransfer) -> Result<(), AppError> {
    ensure_safe_transfers_dir(transfers_dir, true)?;
    let uid = TaskUid::parse(&intent.uid)
        .ok_or_else(|| AppError::Refused(format!("invalid uid `{}`", intent.uid)))?;
    let target = intent_path(transfers_dir, &uid);
    write_json_atomic(
        transfers_dir,
        &target,
        uid.as_str(),
        "transfer intent",
        intent,
    )
}

pub fn remove_open_transfer(transfers_dir: &Path, uid: &TaskUid) -> Result<(), AppError> {
    let path = intent_path(transfers_dir, uid);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(BackendError::Io(format!(
            "cannot remove transfer intent `{}`: {e}",
            path.display()
        ))
        .into()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldMismatch {
    pub name: String,
    pub value: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct AlreadyMoved {
    pub to_project: String,
    pub to_key: TaskKey,
}

#[derive(Debug, Clone)]
pub struct TaskPlan {
    pub uid: TaskUid,
    pub from_key: TaskKey,
    pub source_revision: Revision,
    pub source_task: Task,
    pub source_text: Option<String>,
    pub source_text_hash: Option<String>,
    pub source_path: Option<String>,
    pub dropped_frontmatter_keys: Vec<String>,
    pub title: String,
    pub source_state: String,
    pub target_state: String,
    pub state_mapped: bool,
    pub state_error: Option<String>,
    pub source_priority: Priority,
    pub target_priority: Priority,
    pub priority_mapped: bool,
    pub priority_error: Option<String>,
    pub owner: Option<String>,
    pub compatible_fields: BTreeMap<String, FieldValue>,
    pub dropped_fields: Vec<FieldMismatch>,
    pub field_errors: Vec<FieldMismatch>,
    pub frontmatter_errors: Vec<FieldMismatch>,
    pub missing_required_fields: Vec<String>,
    pub due_error: Option<String>,
    pub validation_error: Option<String>,
    pub resuming: Option<OpenTransfer>,
    pub already_moved: Option<AlreadyMoved>,
}

impl TaskPlan {
    pub fn has_blockers(&self) -> bool {
        self.state_error.is_some()
            || self.priority_error.is_some()
            || !self.field_errors.is_empty()
            || !self.frontmatter_errors.is_empty()
            || !self.missing_required_fields.is_empty()
            || self.due_error.is_some()
            || self.validation_error.is_some()
    }
}

#[derive(Debug, Clone)]
pub struct TransferPlan {
    pub from_project: String,
    pub to_project: String,
    pub target_is_remote: bool,
    pub items: Vec<TaskPlan>,
}

impl TransferPlan {
    pub fn has_blockers(&self) -> bool {
        self.items.iter().any(TaskPlan::has_blockers)
    }
}

#[derive(Debug, Clone, Default)]
pub struct TransferOptions {
    pub state_override: Option<String>,
    pub priority_override: Option<String>,
    pub drop_fields: bool,
    pub with_sub_tasks: bool,
    pub stop_after: Option<TransferStopPoint>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferredItem {
    pub uid: TaskUid,
    pub from_key: TaskKey,
    pub to_key: TaskKey,
    pub title: String,
    pub state: String,
    pub state_from: Option<String>,
    pub priority: Priority,
    pub priority_from: Option<String>,
    pub owner: Option<String>,
    pub dropped_fields: Vec<String>,
    pub already_moved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferFailure {
    pub from_key: TaskKey,
    pub uid: TaskUid,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferExecutionReport {
    pub from_project: String,
    pub to_project: String,
    pub moved: Vec<TransferredItem>,
    pub failed: Option<TransferFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferHop {
    pub project: String,
    pub key: TaskKey,
}

#[derive(Debug, Clone)]
pub enum TransferDestination {
    Live {
        project: String,
        key: TaskKey,
        task: Box<Task>,
    },
    Remote {
        project: String,
        key: TaskKey,
    },
    Hidden,
    DeletedAt {
        project: String,
        key: TaskKey,
    },
    Unreadable {
        project: String,
        key: TaskKey,
        reason: String,
    },
    RecordedOnly {
        project: String,
        key: TaskKey,
    },
}

#[derive(Debug, Clone)]
pub struct ResolvedTransfer {
    pub from_project: String,
    pub from_key: TaskKey,
    pub uid: TaskUid,
    pub hops: Vec<TransferHop>,
    pub destination: TransferDestination,
    pub from_standalone_remote: bool,
}

impl ResolvedTransfer {
    pub fn last_known(&self) -> Option<(&str, &TaskKey)> {
        match &self.destination {
            TransferDestination::Live { project, key, .. }
            | TransferDestination::Remote { project, key }
            | TransferDestination::DeletedAt { project, key }
            | TransferDestination::Unreadable { project, key, .. }
            | TransferDestination::RecordedOnly { project, key } => Some((project.as_str(), key)),
            TransferDestination::Hidden => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelResult {
    pub uid: TaskUid,
    pub source_key: TaskKey,
    pub target_project: String,
    pub target_key: Option<TaskKey>,
    pub removed_target_copy: bool,
    pub left_target_copy: bool,
}

#[derive(Debug, Clone)]
pub enum SourceRemovalOutcome {
    Removed,
    AlreadyRemoved,
    SourceChanged(Box<Task>),
}

enum RemoteWriteOutcome {
    Existing(Box<Task>),
    Put { revision: Revision },
}

#[derive(Debug)]
pub struct TargetBatchResult {
    pub intents: Vec<OpenTransfer>,
    pub failed: Option<TransferFailure>,
}

#[derive(Debug)]
pub struct SourceBatchResult {
    pub outcomes: Vec<Option<SourceRemovalOutcome>>,
    pub failed: Option<TransferFailure>,
}

fn same_field_type(src: &FieldType, dst: &FieldType) -> bool {
    std::mem::discriminant(src) == std::mem::discriminant(dst)
}

fn validate_single_field(def: &FieldDef, value: &FieldValue) -> Result<(), String> {
    match (&def.ty, value) {
        (FieldType::Str | FieldType::Text, FieldValue::Str(_)) => Ok(()),
        (FieldType::Int, FieldValue::Int(_)) => Ok(()),
        (FieldType::Float, FieldValue::Float(f)) if f.is_finite() => Ok(()),
        (FieldType::Float, FieldValue::Int(_)) => Ok(()),
        (FieldType::Bool, FieldValue::Bool(_)) => Ok(()),
        (FieldType::Date, FieldValue::Date(s)) => s
            .parse::<jiff::civil::Date>()
            .map(|_| ())
            .map_err(|_| format!("`{s}` is not a valid date")),
        (FieldType::DateTime, FieldValue::Date(s)) => s
            .parse::<jiff::Timestamp>()
            .map(|_| ())
            .map_err(|_| format!("`{s}` is not a valid datetime")),
        (FieldType::ListStr, FieldValue::List(_)) => Ok(()),
        (FieldType::Enum(allowed), FieldValue::Str(s)) => {
            if allowed.contains(s) {
                Ok(())
            } else {
                Err(format!(
                    "value `{s}` is not allowed in target (allowed: {})",
                    allowed.join(", ")
                ))
            }
        }
        _ => Err(format!("type does not match target field `{}`", def.name)),
    }
}

fn field_type_label(ty: &FieldType) -> &'static str {
    match ty {
        FieldType::Str => "str",
        FieldType::Text => "text",
        FieldType::Int => "int",
        FieldType::Float => "float",
        FieldType::Bool => "bool",
        FieldType::Date => "date",
        FieldType::DateTime => "datetime",
        FieldType::Enum(_) => "enum",
        FieldType::ListStr => "list<string>",
    }
}

pub fn check_task_compatibility(
    task: &Task,
    src_cfg: &ProjectConfig,
    dst_cfg: &ProjectConfig,
    state_override: Option<&str>,
    drop_fields: bool,
) -> TaskPlan {
    check_task_compatibility_with_extras(
        task,
        src_cfg,
        dst_cfg,
        state_override,
        drop_fields,
        &[],
        false,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn check_task_compatibility_with_extras(
    task: &Task,
    src_cfg: &ProjectConfig,
    dst_cfg: &ProjectConfig,
    state_override: Option<&str>,
    drop_fields: bool,
    source_extras: &[TransferExtra],
    target_supports_raw_markdown: bool,
    source_text: Option<String>,
) -> TaskPlan {
    check_task_compatibility_with_priority(
        task,
        src_cfg,
        dst_cfg,
        state_override,
        None,
        drop_fields,
        source_extras,
        target_supports_raw_markdown,
        source_text,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn check_task_compatibility_with_priority(
    task: &Task,
    src_cfg: &ProjectConfig,
    dst_cfg: &ProjectConfig,
    state_override: Option<&str>,
    priority_override: Option<&str>,
    drop_fields: bool,
    source_extras: &[TransferExtra],
    target_supports_raw_markdown: bool,
    source_text: Option<String>,
) -> TaskPlan {
    let mut compatible_fields = BTreeMap::new();
    let mut dropped_fields = Vec::new();
    let mut field_errors = Vec::new();
    let mut frontmatter_errors = Vec::new();
    let mut dropped_frontmatter_keys = Vec::new();

    for (name, value) in &task.fields {
        let rendered = crate::render_field_value(value);
        let src_def = src_cfg.fields.iter().find(|d| &d.name == name);
        let dst_def = dst_cfg.fields.iter().find(|d| &d.name == name);
        let mismatch_reason = match (src_def, dst_def) {
            (_, None) => Some("not declared in target project".to_string()),
            (Some(s), Some(d)) if !same_field_type(&s.ty, &d.ty) => Some(format!(
                "type `{}` in source differs from `{}` in target",
                field_type_label(&s.ty),
                field_type_label(&d.ty)
            )),
            (_, Some(d)) => validate_single_field(d, value).err(),
        };
        if let Some(reason) = mismatch_reason {
            let mismatch = FieldMismatch {
                name: name.clone(),
                value: rendered,
                reason,
            };
            if drop_fields {
                dropped_fields.push(mismatch);
                dropped_frontmatter_keys.push(name.clone());
            } else {
                field_errors.push(mismatch);
            }
        } else {
            compatible_fields.insert(name.clone(), value.clone());
        }
    }

    let source_text_hash = source_text.as_deref().map(text_hash);
    let preserve_raw_markdown = target_supports_raw_markdown && source_text.is_some();
    for extra in source_extras {
        if extra.non_droppable {
            if extra.blocks_markdown_target || !preserve_raw_markdown {
                frontmatter_errors.push(FieldMismatch {
                    name: extra.name.clone(),
                    value: extra.value.clone(),
                    reason: extra.reason.clone(),
                });
            }
            continue;
        }
        if preserve_raw_markdown {
            if let Some(fm_key) = &extra.frontmatter_key
                && dst_cfg.fields.iter().any(|d| d.name == *fm_key)
            {
                let mismatch = FieldMismatch {
                    name: extra.name.clone(),
                    value: extra.value.clone(),
                    reason: format!(
                        "unmanaged value in source collides with declared field `{fm_key}` in target"
                    ),
                };
                if drop_fields {
                    dropped_fields.push(mismatch);
                    if !dropped_frontmatter_keys.contains(fm_key) {
                        dropped_frontmatter_keys.push(fm_key.clone());
                    }
                } else {
                    field_errors.push(mismatch);
                }
            }
            continue;
        }
        compatible_fields.remove(&extra.name);
        let mismatch = FieldMismatch {
            name: extra.name.clone(),
            value: extra.value.clone(),
            reason: extra.reason.clone(),
        };
        if drop_fields {
            if !dropped_fields.iter().any(|m| m.name == mismatch.name) {
                dropped_fields.push(mismatch);
            }
        } else if !field_errors.iter().any(|m| m.name == mismatch.name) {
            field_errors.push(mismatch);
        }
    }

    let missing_required_fields: Vec<String> = dst_cfg
        .fields
        .iter()
        .filter(|def| def.required && !compatible_fields.contains_key(&def.name))
        .map(|def| def.name.clone())
        .collect();

    let due_error = validate_due(&task.due).err().map(|e| e.to_string());

    let source_state_declared = dst_cfg.workflow.states.contains(&task.state);
    let source_state_blocked_ok =
        validate_blocked_entry(dst_cfg, None, &task.state, &compatible_fields).is_ok();

    let (target_state, state_mapped, state_error) = if source_state_declared
        && source_state_blocked_ok
    {
        (task.state.clone(), false, None)
    } else if let Some(override_state) = state_override {
        if !dst_cfg.workflow.states.iter().any(|s| s == override_state) {
            (
                override_state.to_string(),
                true,
                Some(format!(
                    "state `{override_state}` is not declared in target project"
                )),
            )
        } else if let Err(e) =
            validate_blocked_entry(dst_cfg, None, override_state, &compatible_fields)
        {
            (override_state.to_string(), true, Some(e.to_string()))
        } else {
            (override_state.to_string(), true, None)
        }
    } else if !source_state_declared {
        (
            task.state.clone(),
            false,
            Some(format!(
                "state `{}` is not declared in target project (pass `--state <state>`)",
                task.state
            )),
        )
    } else {
        (
                task.state.clone(),
                false,
                Some(
                    "state `blocked` requires a nonblank `hold_reason` in target project (pass `--state <state>`)"
                        .to_string(),
                ),
            )
    };

    let (target_priority, priority_mapped, priority_error) = if let Some(resolved) =
        dst_cfg.priorities.resolve(task.priority.as_str())
    {
        let mapped = resolved != task.priority;
        (resolved, mapped, None)
    } else if let Some(override_prio) = priority_override {
        match dst_cfg.priorities.resolve(override_prio) {
            Some(resolved) => (resolved, true, None),
            None => (
                Priority::from(override_prio),
                true,
                Some(format!(
                    "priority `{override_prio}` is not declared in target project (target priorities: {})",
                    dst_cfg.priorities.values.join(", ")
                )),
            ),
        }
    } else {
        (
            task.priority.clone(),
            false,
            Some(format!(
                "priority `{}` is not declared in target project (target priorities: {}; pass `--priority <priority>`)",
                task.priority,
                dst_cfg.priorities.values.join(", ")
            )),
        )
    };

    let preview_state = if state_error.is_none() {
        target_state.clone()
    } else {
        dst_cfg.workflow.initial.clone()
    };
    let preview_priority = if priority_error.is_none() {
        target_priority.clone()
    } else {
        dst_cfg.priorities.default_priority()
    };
    let preview_task = build_target_task(
        task,
        TaskKey::new(dst_cfg.prefix.clone(), 1),
        preview_state,
        preview_priority,
        compatible_fields.clone(),
        task.updated,
    );
    let validation_error = match validate_task(&preview_task, dst_cfg) {
        Ok(()) => None,
        Err(CoreError::FieldType { ref field, .. }) if missing_required_fields.contains(field) => {
            None
        }
        Err(err) => Some(err.to_string()),
    };

    let owner = match task.fields.get("owner") {
        Some(FieldValue::Str(s)) if !s.trim().is_empty() => Some(s.clone()),
        _ => None,
    };

    TaskPlan {
        uid: task.uid.clone(),
        from_key: task.key.clone(),
        source_revision: revision(task),
        source_task: task.clone(),
        source_text: if preserve_raw_markdown {
            source_text
        } else {
            None
        },
        source_text_hash,
        source_path: None,
        dropped_frontmatter_keys,
        title: task.title.clone(),
        source_state: task.state.clone(),
        target_state,
        state_mapped,
        state_error,
        source_priority: task.priority.clone(),
        target_priority,
        priority_mapped,
        priority_error,
        owner,
        compatible_fields,
        dropped_fields,
        field_errors,
        frontmatter_errors,
        missing_required_fields,
        due_error,
        validation_error,
        resuming: None,
        already_moved: None,
    }
}

pub fn build_target_task(
    source_task: &Task,
    target_key: TaskKey,
    target_state: String,
    target_priority: Priority,
    compatible_fields: BTreeMap<String, FieldValue>,
    now: jiff::Timestamp,
) -> Task {
    Task {
        uid: source_task.uid.clone(),
        key: target_key,
        title: source_task.title.clone(),
        state: target_state,
        created: source_task.created,
        updated: now,
        due: source_task.due.clone(),
        priority: target_priority,
        tags: source_task.tags.clone(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: source_task.depends_on.clone(),
        parent: source_task.parent.clone(),
        fields: compatible_fields,
        body: source_task.body.clone(),
    }
}

// Prerequisites come before dependents so writing one-by-one never references an unwritten task.
pub fn topological_order(plans: &[TaskPlan]) -> Vec<usize> {
    let uid_to_idx: BTreeMap<&str, usize> = plans
        .iter()
        .enumerate()
        .map(|(i, p)| (p.uid.as_str(), i))
        .collect();
    let n = plans.len();
    let mut in_degree = vec![0usize; n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, plan) in plans.iter().enumerate() {
        let mut seen = BTreeSet::new();
        for dep in &plan.source_task.depends_on {
            if let Some(uid) = TaskUid::parse(dep)
                && let Some(&prereq_idx) = uid_to_idx.get(uid.as_str())
                && prereq_idx != i
                && seen.insert(prereq_idx)
            {
                dependents[prereq_idx].push(i);
                in_degree[i] += 1;
            }
        }
        if let Some(parent_uid) = &plan.source_task.parent
            && let Some(&parent_idx) = uid_to_idx.get(parent_uid.as_str())
            && parent_idx != i
            && seen.insert(parent_idx)
        {
            dependents[parent_idx].push(i);
            in_degree[i] += 1;
        }
    }
    let mut ready: BTreeSet<usize> = (0..n).filter(|&i| in_degree[i] == 0).collect();
    let mut order = Vec::with_capacity(n);
    while let Some(idx) = ready.pop_first() {
        order.push(idx);
        for &dep in &dependents[idx] {
            in_degree[dep] -= 1;
            if in_degree[dep] == 0 {
                ready.insert(dep);
            }
        }
    }
    if order.len() < n {
        let placed: BTreeSet<usize> = order.iter().copied().collect();
        for i in 0..n {
            if !placed.contains(&i) {
                order.push(i);
            }
        }
    }
    order
}

fn format_key_list(keys: &[TaskKey]) -> String {
    keys.iter()
        .map(TaskKey::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn reverse_transfer_notice(
    side: &str,
    from_project: &str,
    to_project: &str,
    to_keys: &[TaskKey],
) -> String {
    reverse_transfer_notice_with_remote(side, from_project, to_project, to_keys, false)
}

pub fn reverse_transfer_notice_with_remote(
    side: &str,
    from_project: &str,
    to_project: &str,
    to_keys: &[TaskKey],
    target_is_remote: bool,
) -> String {
    let keys_arg: String = to_keys
        .iter()
        .map(|key| {
            if side == "source" && target_is_remote {
                format!("{to_project}/{key}")
            } else {
                key.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let quoted_to = shell_quote_arg(to_project);
    let quoted_from = shell_quote_arg(from_project);
    match side {
        "source" if target_is_remote => format!(
            "the last change transferred task(s) to `{to_project}` and cannot be undone here — remove or move {keys_arg} manually if needed"
        ),
        "source" => format!(
            "the last change transferred task(s) to `{to_project}` and cannot be undone here — run `cadet --project {quoted_to} transfer {keys_arg} --to {quoted_from}` to move them back"
        ),
        _ => format!(
            "the last change received task(s) transferred from `{from_project}` and cannot be undone here — run `cadet --project {quoted_to} transfer {keys_arg} --to {quoted_from}` to move them back"
        ),
    }
}

pub trait TransferRunner {
    fn transfers_dir(&self) -> &Path;
    fn with_source<T>(&self, f: impl FnOnce(&App) -> Result<T, AppError>) -> Result<T, AppError>;
    fn with_target<T>(&self, f: impl FnOnce(&App) -> Result<T, AppError>) -> Result<T, AppError>;
    fn target_config(&self) -> Option<&ProjectConfig> {
        None
    }
    fn display_target_key<'a>(&self, key: &'a TaskKey) -> std::borrow::Cow<'a, TaskKey> {
        std::borrow::Cow::Borrowed(key)
    }
    fn lock_transfer(&self) -> Result<Box<dyn std::any::Any>, AppError> {
        lock_transfer_fallback(self.transfers_dir())
    }
}

pub fn execute_transfer_plan(
    runner: &impl TransferRunner,
    plan: &TransferPlan,
    options: &TransferOptions,
    mut on_done: impl FnMut(&TransferredItem),
) -> TransferExecutionReport {
    let transfers_dir = runner.transfers_dir();
    let batch_uids: Vec<String> = if plan.target_is_remote || options.with_sub_tasks {
        plan.items
            .iter()
            .map(|item| item.uid.as_str().to_string())
            .collect()
    } else {
        Vec::new()
    };
    let active_batch_id: Option<String> = if options.with_sub_tasks && !plan.items.is_empty() {
        let save_res = (|| -> Result<String, AppError> {
            runner.with_source(|app| {
                app.require_capability(Capability::TransferOut)?;
                app.check_no_open_prefix_migration()
            })?;
            runner.with_target(|app| {
                app.require_capability(Capability::TransferIn)?;
                app.check_no_open_prefix_migration()
            })?;
            let _lock = runner.lock_transfer()?;
            let existing = load_all_open_transfer_batches(transfers_dir)?;
            let plan_uid_set: BTreeSet<&str> = plan.items.iter().map(|i| i.uid.as_str()).collect();
            let overlapping: Vec<OpenTransferBatch> = existing
                .into_iter()
                .filter(|b| {
                    b.source_project == plan.from_project
                        && b.items
                            .iter()
                            .any(|it| plan_uid_set.contains(it.uid.as_str()))
                })
                .collect();
            if overlapping.len() > 1 {
                return Err(AppError::Refused(
                    "this transfer overlaps multiple unfinished transfer batches — resume or cancel each batch separately".into(),
                ));
            }
            let (id, root_keys, created_at, mut merged_items) = match overlapping.into_iter().next()
            {
                Some(prev) => {
                    if prev.target_project != plan.to_project {
                        return Err(AppError::Refused(format!(
                            "{} has an unfinished transfer to `{}` — finish it with `{}` (or cancel with `{}`)",
                            prev.primary_key(),
                            prev.target_project,
                            prev.resume_command(),
                            prev.cancel_command(),
                        )));
                    }
                    (prev.id, prev.root_keys, prev.created_at, prev.items)
                }
                None => (
                    TaskUid::generate().as_str().to_string(),
                    vec![plan.items[0].from_key.to_string()],
                    jiff::Timestamp::now().to_string(),
                    Vec::new(),
                ),
            };
            let mut seen_batch_uids: BTreeSet<String> =
                merged_items.iter().map(|i| i.uid.clone()).collect();
            for i in &plan.items {
                if seen_batch_uids.insert(i.uid.as_str().to_string()) {
                    merged_items.push(BatchItemRef {
                        uid: i.uid.as_str().to_string(),
                        source_key: i.from_key.to_string(),
                    });
                }
            }
            let batch = OpenTransferBatch {
                version: INTENT_VERSION,
                id: id.clone(),
                source_project: plan.from_project.clone(),
                target_project: plan.to_project.clone(),
                with_sub_tasks: true,
                root_keys,
                items: merged_items,
                state_override: options.state_override.clone(),
                priority_override: options.priority_override.clone(),
                drop_fields: options.drop_fields,
                created_at,
            };
            save_open_transfer_batch(transfers_dir, &batch)?;
            Ok(id)
        })();
        match save_res {
            Ok(id) => Some(id),
            Err(err) => {
                return TransferExecutionReport {
                    from_project: plan.from_project.clone(),
                    to_project: plan.to_project.clone(),
                    moved: Vec::new(),
                    failed: Some(TransferFailure {
                        from_key: plan.items[0].from_key.clone(),
                        uid: plan.items[0].uid.clone(),
                        error: err.to_string(),
                    }),
                };
            }
        }
    } else {
        None
    };
    let mut moved = Vec::new();
    let mut failed = None;

    let single_task_stop = matches!(
        options.stop_after,
        Some(
            TransferStopPoint::AfterStarted
                | TransferStopPoint::AfterReserved
                | TransferStopPoint::AfterTargetWrite
                | TransferStopPoint::AfterWritten
                | TransferStopPoint::AfterForwardingRecord
                | TransferStopPoint::AfterSourceDelete
                | TransferStopPoint::AfterSourceRemoved
        )
    );
    let chunk_size = if single_task_stop || plan.target_is_remote {
        1
    } else {
        LOCAL_TRANSFER_CHUNK_SIZE
    };

    let check_batch_active = |failed: &mut Option<TransferFailure>, first: &TaskPlan| -> bool {
        let Some(batch_id) = active_batch_id.as_deref() else {
            return true;
        };
        let Ok(_lock) = runner.lock_transfer() else {
            return true;
        };
        if !batch_path(transfers_dir, batch_id).exists() {
            *failed = Some(TransferFailure {
                from_key: first.from_key.clone(),
                uid: first.uid.clone(),
                error: "transfer batch was cancelled while in progress".into(),
            });
            return false;
        }
        true
    };

    let mut pending_chunk: Vec<&TaskPlan> = Vec::new();
    for item in &plan.items {
        if let Some(done) = &item.already_moved {
            if !pending_chunk.is_empty() {
                if !check_batch_active(&mut failed, pending_chunk[0])
                    || !run_local_chunk(
                        runner,
                        transfers_dir,
                        plan,
                        &pending_chunk,
                        &batch_uids,
                        options,
                        &mut on_done,
                        &mut moved,
                        &mut failed,
                    )
                {
                    return TransferExecutionReport {
                        from_project: plan.from_project.clone(),
                        to_project: plan.to_project.clone(),
                        moved,
                        failed,
                    };
                }
                pending_chunk.clear();
            }
            let entry = TransferredItem {
                uid: item.uid.clone(),
                from_key: item.from_key.clone(),
                to_key: done.to_key.clone(),
                title: item.title.clone(),
                state: item.target_state.clone(),
                state_from: None,
                priority: item.target_priority.clone(),
                priority_from: None,
                owner: item.owner.clone(),
                dropped_fields: Vec::new(),
                already_moved: true,
            };
            on_done(&entry);
            moved.push(entry);
            continue;
        }

        pending_chunk.push(item);
        if pending_chunk.len() >= chunk_size {
            if !check_batch_active(&mut failed, pending_chunk[0])
                || !run_local_chunk(
                    runner,
                    transfers_dir,
                    plan,
                    &pending_chunk,
                    &batch_uids,
                    options,
                    &mut on_done,
                    &mut moved,
                    &mut failed,
                )
            {
                return TransferExecutionReport {
                    from_project: plan.from_project.clone(),
                    to_project: plan.to_project.clone(),
                    moved,
                    failed,
                };
            }
            pending_chunk.clear();
        }
    }

    if !pending_chunk.is_empty() && check_batch_active(&mut failed, pending_chunk[0]) {
        let _ = run_local_chunk(
            runner,
            transfers_dir,
            plan,
            &pending_chunk,
            &batch_uids,
            options,
            &mut on_done,
            &mut moved,
            &mut failed,
        );
    }

    if failed.is_none()
        && let Some(batch_id) = active_batch_id
    {
        let cleanup_res = runner
            .lock_transfer()
            .and_then(|_lock| remove_open_transfer_batch(transfers_dir, &batch_id));
        if let Err(err) = cleanup_res {
            failed = Some(TransferFailure {
                from_key: plan.items[0].from_key.clone(),
                uid: plan.items[0].uid.clone(),
                error: format!(
                    "all tasks moved, but failed to remove transfer batch `{batch_id}`: {err}"
                ),
            });
        }
    }

    TransferExecutionReport {
        from_project: plan.from_project.clone(),
        to_project: plan.to_project.clone(),
        moved,
        failed,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_local_chunk(
    runner: &impl TransferRunner,
    transfers_dir: &Path,
    plan: &TransferPlan,
    chunk: &[&TaskPlan],
    batch_uids: &[String],
    options: &TransferOptions,
    on_done: &mut impl FnMut(&TransferredItem),
    moved: &mut Vec<TransferredItem>,
    failed: &mut Option<TransferFailure>,
) -> bool {
    if chunk.len() == 1 {
        let item = chunk[0];
        return match execute_one_local(runner, transfers_dir, plan, item, batch_uids, options) {
            Ok(done) => {
                on_done(&done);
                moved.push(done);
                true
            }
            Err(err) => {
                *failed = Some(TransferFailure {
                    from_key: item.from_key.clone(),
                    uid: item.uid.clone(),
                    error: err.to_string(),
                });
                false
            }
        };
    }

    let _transfer_lock = match runner.lock_transfer() {
        Ok(guard) => guard,
        Err(err) => {
            *failed = Some(TransferFailure {
                from_key: chunk[0].from_key.clone(),
                uid: chunk[0].uid.clone(),
                error: err.to_string(),
            });
            return false;
        }
    };

    let fresh_items: Vec<&TaskPlan> = chunk
        .iter()
        .copied()
        .filter(|item| match load_open_transfer(transfers_dir, &item.uid) {
            Ok(None) => item.resuming.is_none(),
            _ => false,
        })
        .collect();
    if !fresh_items.is_empty() {
        let missing = runner.with_source(|source_app| {
            source_app.require_capability(Capability::TransferOut)?;
            source_app.check_no_open_prefix_migration()?;
            for item in &fresh_items {
                source_app.seed_path_hint(&item.uid);
                match source_app.backend.get(item.uid.clone())? {
                    Some(current) if current.key == item.from_key => {}
                    Some(other) => {
                        return Err(AppError::Refused(format!(
                            "expected {} in `{}`, but found {} for the same UID — refusing to continue",
                            item.from_key, plan.from_project, other.key
                        )));
                    }
                    None => return Ok(Some((*item).clone())),
                }
            }
            Ok(None)
        });
        match missing {
            Ok(Some(item)) => {
                *failed = Some(TransferFailure {
                    from_key: item.from_key.clone(),
                    uid: item.uid.clone(),
                    error: format!(
                        "{} is no longer in `{}` — run again to check its current state",
                        item.from_key, plan.from_project
                    ),
                });
                return false;
            }
            Ok(None) => {}
            Err(err) => {
                *failed = Some(TransferFailure {
                    from_key: chunk[0].from_key.clone(),
                    uid: chunk[0].uid.clone(),
                    error: err.to_string(),
                });
                return false;
            }
        }
    } else if let Err(err) = runner.with_source(|source_app| {
        source_app.require_capability(Capability::TransferOut)?;
        source_app.check_no_open_prefix_migration()
    }) {
        *failed = Some(TransferFailure {
            from_key: chunk[0].from_key.clone(),
            uid: chunk[0].uid.clone(),
            error: err.to_string(),
        });
        return false;
    }

    let now = jiff::Timestamp::now();
    let target_res = runner.with_target(|target_app| {
        target_app.write_transfer_target_batch(transfers_dir, plan, chunk, batch_uids, options, now)
    });
    let mut target_batch = match target_res {
        Ok(res) => res,
        Err(err) => {
            *failed = Some(TransferFailure {
                from_key: chunk[0].from_key.clone(),
                uid: chunk[0].uid.clone(),
                error: err.to_string(),
            });
            return false;
        }
    };

    let done_count = target_batch.intents.len();
    let done_chunk = &chunk[..done_count];
    let mut source_failed: Option<TransferFailure> = None;

    if !done_chunk.is_empty() {
        let source_res = runner.with_source(|source_app| {
            source_app.remove_transfer_source_batch(
                transfers_dir,
                &plan.from_project,
                &plan.to_project,
                done_chunk,
                &mut target_batch.intents,
                options,
                now,
            )
        });
        let source_batch = match source_res {
            Ok(batch) => batch,
            Err(err) => {
                *failed = Some(TransferFailure {
                    from_key: done_chunk[0].from_key.clone(),
                    uid: done_chunk[0].uid.clone(),
                    error: err.to_string(),
                });
                return false;
            }
        };
        source_failed = source_batch.failed;

        let mut source_changed_items: Vec<&TaskPlan> = Vec::new();
        let mut finalize_failed: Option<TransferFailure> = None;

        // Finalize every already-removed item before retrying SourceChanged items so a retry
        // failure can never leave completed siblings with stale intents or unreported output.
        for ((item, intent), outcome) in done_chunk
            .iter()
            .zip(target_batch.intents)
            .zip(source_batch.outcomes)
        {
            let Some(outcome) = outcome else {
                continue;
            };
            match outcome {
                SourceRemovalOutcome::Removed | SourceRemovalOutcome::AlreadyRemoved => {
                    if let Err(err) = remove_open_transfer(transfers_dir, &item.uid) {
                        if finalize_failed.is_none() {
                            finalize_failed = Some(TransferFailure {
                                from_key: item.from_key.clone(),
                                uid: item.uid.clone(),
                                error: err.to_string(),
                            });
                        }
                        continue;
                    }
                    let target_task = match intent.target_task.as_ref().map(SerializedTask::to_task)
                    {
                        Some(Ok(t)) => t,
                        Some(Err(err)) => {
                            if finalize_failed.is_none() {
                                finalize_failed = Some(TransferFailure {
                                    from_key: item.from_key.clone(),
                                    uid: item.uid.clone(),
                                    error: err.to_string(),
                                });
                            }
                            continue;
                        }
                        None => {
                            if finalize_failed.is_none() {
                                finalize_failed = Some(TransferFailure {
                                    from_key: item.from_key.clone(),
                                    uid: item.uid.clone(),
                                    error: "transfer intent is missing target_task".into(),
                                });
                            }
                            continue;
                        }
                    };
                    let owner = match target_task.fields.get("owner") {
                        Some(FieldValue::Str(s)) if !s.trim().is_empty() => Some(s.clone()),
                        _ => None,
                    };
                    let done = TransferredItem {
                        uid: item.uid.clone(),
                        from_key: item.from_key.clone(),
                        to_key: target_task.key,
                        title: target_task.title,
                        state: target_task.state,
                        state_from: intent.state_mapped_from,
                        priority: target_task.priority,
                        priority_from: intent.priority_mapped_from,
                        owner,
                        dropped_fields: intent.dropped_fields,
                        already_moved: false,
                    };
                    on_done(&done);
                    moved.push(done);
                }
                SourceRemovalOutcome::SourceChanged(_) => {
                    source_changed_items.push(item);
                }
            }
        }

        if let Some(err) = finalize_failed {
            *failed = Some(err);
            return false;
        }

        for item in source_changed_items {
            match execute_one_local_locked(runner, transfers_dir, plan, item, batch_uids, options) {
                Ok(done) => {
                    on_done(&done);
                    moved.push(done);
                }
                Err(err) => {
                    *failed = Some(TransferFailure {
                        from_key: item.from_key.clone(),
                        uid: item.uid.clone(),
                        error: err.to_string(),
                    });
                    return false;
                }
            }
        }
    }

    if let Some(err) = source_failed.or(target_batch.failed) {
        *failed = Some(err);
        return false;
    }
    true
}

fn check_stop(options: &TransferOptions, point: TransferStopPoint) -> Result<(), AppError> {
    if options.stop_after == Some(point) {
        return Err(AppError::Refused(format!(
            "transfer stopped at test checkpoint `{point:?}`"
        )));
    }
    Ok(())
}

fn execute_one_local(
    runner: &impl TransferRunner,
    transfers_dir: &Path,
    plan: &TransferPlan,
    item: &TaskPlan,
    batch_uids: &[String],
    options: &TransferOptions,
) -> Result<TransferredItem, AppError> {
    let _transfer_lock = runner.lock_transfer()?;
    execute_one_local_locked(runner, transfers_dir, plan, item, batch_uids, options)
}

pub fn check_resume_state_option(
    existing: &OpenTransfer,
    requested_state: Option<&str>,
) -> Result<(), String> {
    let Some(requested) = requested_state else {
        return Ok(());
    };
    if existing.state_override.as_deref() == Some(requested) {
        return Ok(());
    }
    let resume = existing.resume_command();
    if existing.stage == TransferStage::SourceRemoved {
        return Err(format!(
            "{} already has an unfinished transfer to `{}` whose state cannot be changed with `--state` — finish with `{resume}`",
            existing.source_key, existing.target_project
        ));
    }
    let cancel = existing.cancel_command();
    let note_state = match existing.state_override.as_deref() {
        Some(prev) => format!("`--state {prev}`"),
        None => "no `--state`".to_string(),
    };
    Err(format!(
        "{} already has an unfinished transfer to `{}` started with {note_state}, not `--state {requested}` — finish it as started with `{resume}` or cancel first with `{cancel}`",
        existing.source_key, existing.target_project
    ))
}

pub fn check_resume_priority_option(
    existing: &OpenTransfer,
    requested_priority: Option<&str>,
) -> Result<(), String> {
    let Some(requested) = requested_priority else {
        return Ok(());
    };
    if existing
        .priority_override
        .as_deref()
        .is_some_and(|prev| Priorities::eq_name(prev, requested))
    {
        return Ok(());
    }
    let resume = existing.resume_command();
    if existing.stage == TransferStage::SourceRemoved {
        return Err(format!(
            "{} already has an unfinished transfer to `{}` whose priority cannot be changed with `--priority` — finish with `{resume}`",
            existing.source_key, existing.target_project
        ));
    }
    let cancel = existing.cancel_command();
    let note_prio = match existing.priority_override.as_deref() {
        Some(prev) => format!("`--priority {prev}`"),
        None => "no `--priority`".to_string(),
    };
    Err(format!(
        "{} already has an unfinished transfer to `{}` started with {note_prio}, not `--priority {requested}` — finish it as started with `{resume}` or cancel first with `{cancel}`",
        existing.source_key, existing.target_project
    ))
}

pub fn check_resume_with_sub_tasks_option(
    existing: &OpenTransfer,
    requested_with_sub_tasks: bool,
) -> Result<(), String> {
    if existing.with_sub_tasks == requested_with_sub_tasks {
        return Ok(());
    }
    let resume = existing.resume_command();
    if existing.stage == TransferStage::SourceRemoved {
        return Err(format!(
            "{} already has an unfinished transfer to `{}` whose `--with-sub-tasks` option cannot be changed — finish with `{resume}`",
            existing.source_key, existing.target_project
        ));
    }
    let cancel = existing.cancel_command();
    let started = if existing.with_sub_tasks {
        "`--with-sub-tasks`"
    } else {
        "no `--with-sub-tasks`"
    };
    let requested = if requested_with_sub_tasks {
        "`--with-sub-tasks`"
    } else {
        "no `--with-sub-tasks`"
    };
    Err(format!(
        "{} already has an unfinished transfer to `{}` started with {started}, not {requested} — finish it as started with `{resume}` or cancel first with `{cancel}`",
        existing.source_key, existing.target_project
    ))
}

fn execute_one_local_locked(
    runner: &impl TransferRunner,
    transfers_dir: &Path,
    plan: &TransferPlan,
    item: &TaskPlan,
    batch_uids: &[String],
    options: &TransferOptions,
) -> Result<TransferredItem, AppError> {
    let now = jiff::Timestamp::now();
    let (mut intent, is_resume) = match load_open_transfer(transfers_dir, &item.uid)? {
        Some(mut existing) => {
            if existing.source_project != plan.from_project
                || existing.target_project != plan.to_project
            {
                return Err(AppError::Refused(format!(
                    "{} has an unfinished transfer to `{}` — finish it with `{}`",
                    existing.source_key,
                    existing.target_project,
                    existing.resume_command()
                )));
            }
            check_resume_state_option(&existing, options.state_override.as_deref())
                .map_err(AppError::Refused)?;
            check_resume_priority_option(&existing, options.priority_override.as_deref())
                .map_err(AppError::Refused)?;
            check_resume_with_sub_tasks_option(&existing, options.with_sub_tasks)
                .map_err(AppError::Refused)?;
            let mut changed = false;
            if options.drop_fields && !existing.drop_fields {
                existing.drop_fields = true;
                changed = true;
            }
            if existing.batch_uids != batch_uids {
                existing.batch_uids = batch_uids.to_vec();
                changed = true;
            }
            runner.with_source(|source_app| {
                source_app.require_capability(Capability::TransferOut)?;
                source_app.check_no_open_prefix_migration()
            })?;
            if changed {
                if matches!(
                    existing.stage,
                    TransferStage::Started | TransferStage::Reserved
                ) || (existing.stage == TransferStage::Written && !plan.target_is_remote)
                {
                    runner.with_target(|target_app| {
                        target_app.require_capability(Capability::TransferIn)?;
                        target_app.check_no_open_prefix_migration()
                    })?;
                }
                save_open_transfer(transfers_dir, &existing)?;
            }
            (existing, true)
        }
        None => {
            if item.resuming.is_some() {
                return Err(AppError::Refused(format!(
                    "unfinished transfer for {} was finished or cancelled by another command — run again to check its current state",
                    item.from_key
                )));
            }
            let still_in_source = runner.with_source(|source_app| {
                source_app.require_capability(Capability::TransferOut)?;
                source_app.check_no_open_prefix_migration()?;
                source_app.seed_path_hint(&item.uid);
                match source_app.backend.get(item.uid.clone())? {
                    Some(current) if current.key == item.from_key => Ok(true),
                    Some(other) => Err(AppError::Refused(format!(
                        "expected {} in `{}`, but found {} for the same UID — refusing to continue",
                        item.from_key, plan.from_project, other.key
                    ))),
                    None => Ok(false),
                }
            })?;
            if !still_in_source {
                return Err(AppError::Refused(format!(
                    "{} is no longer in `{}` — run again to check its current state",
                    item.from_key, plan.from_project
                )));
            }
            runner.with_target(|target_app| {
                target_app.require_capability(Capability::TransferIn)?;
                target_app.check_no_open_prefix_migration()?;
                if !item.target_priority.is_legacy()
                    && !target_app.backend.supports_custom_priorities()?
                {
                    return Err(BackendError::Refused(
                        UNSUPPORTED_CUSTOM_PRIORITIES_MESSAGE.into(),
                    )
                    .into());
                }
                if item.source_task.parent.is_some() && !target_app.backend.supports_parent()? {
                    return Err(BackendError::Refused(UNSUPPORTED_PARENT_MESSAGE.into()).into());
                }
                if item.source_text.is_some() {
                    let dst_cfg = target_app.load_project()?;
                    target_app
                        .verify_markdown_transfer_plan(item, &dst_cfg)
                        .map_err(AppError::Refused)?;
                }
                Ok(())
            })?;
            let fresh = OpenTransfer {
                version: INTENT_VERSION,
                uid: item.uid.as_str().to_string(),
                source_project: plan.from_project.clone(),
                source_key: item.from_key.to_string(),
                source_revision: item.source_revision.as_str().to_string(),
                target_project: plan.to_project.clone(),
                target_is_remote: plan.target_is_remote,
                reserved_key: None,
                target_key: None,
                target_written_revision: None,
                target_written_text_hash: None,
                target_committed: false,
                source_path: item.source_path.clone(),
                source_text_hash: item.source_text_hash.clone(),
                source_text: item.source_text.clone(),
                dropped_frontmatter_keys: item.dropped_frontmatter_keys.clone(),
                stage: TransferStage::Started,
                state_override: options.state_override.clone(),
                priority_override: options.priority_override.clone(),
                drop_fields: options.drop_fields,
                with_sub_tasks: options.with_sub_tasks,
                dropped_fields: item.dropped_fields.iter().map(|m| m.name.clone()).collect(),
                state_mapped_from: item.state_mapped.then(|| item.source_state.clone()),
                priority_mapped_from: item
                    .priority_mapped
                    .then(|| item.source_priority.as_str().to_string()),
                batch_uids: batch_uids.to_vec(),
                target_task: None,
                created_at: now.to_string(),
            };
            save_open_transfer(transfers_dir, &fresh)?;
            check_stop(options, TransferStopPoint::AfterStarted)?;
            (fresh, false)
        }
    };

    if intent.stage == TransferStage::Started {
        let target_key = runner.with_target(|target_app| {
            if !item.target_priority.is_legacy()
                && !target_app.backend.supports_custom_priorities()?
            {
                return Err(
                    BackendError::Refused(UNSUPPORTED_CUSTOM_PRIORITIES_MESSAGE.into()).into(),
                );
            }
            if item.source_task.parent.is_some() && !target_app.backend.supports_parent()? {
                return Err(BackendError::Refused(UNSUPPORTED_PARENT_MESSAGE.into()).into());
            }
            if let Some(cfg) = runner.target_config() {
                target_app.reserve_transfer_key_with_cfg(cfg)
            } else {
                target_app.reserve_transfer_key()
            }
        })?;
        let target_task = build_target_task(
            &item.source_task,
            target_key.clone(),
            item.target_state.clone(),
            item.target_priority.clone(),
            item.compatible_fields.clone(),
            now,
        );
        intent.source_revision = item.source_revision.as_str().to_string();
        intent.source_text_hash = item.source_text_hash.clone();
        intent.source_text = item.source_text.clone();
        intent.dropped_frontmatter_keys = item.dropped_frontmatter_keys.clone();
        intent.dropped_fields = item.dropped_fields.iter().map(|m| m.name.clone()).collect();
        intent.reserved_key = Some(target_key.to_string());
        intent.target_key = Some(target_key.to_string());
        intent.target_task = Some(SerializedTask::from_task(&target_task));
        intent.stage = TransferStage::Reserved;
        save_open_transfer(transfers_dir, &intent)?;
        check_stop(options, TransferStopPoint::AfterReserved)?;
    }

    let target_key_str = intent
        .target_key
        .clone()
        .ok_or_else(|| AppError::Refused("transfer intent is missing target_key".into()))?;
    let mut target_key = TaskKey::parse(&target_key_str).ok_or_else(|| {
        AppError::Refused(format!("invalid target_key in intent: {target_key_str}"))
    })?;
    let mut target_task = intent
        .target_task
        .as_ref()
        .ok_or_else(|| AppError::Refused("transfer intent is missing target_task".into()))?
        .to_task()?;

    let reserved_key = intent.reserved_key.as_deref().and_then(TaskKey::parse);
    let mut remote_verified_this_run = false;
    if intent.stage == TransferStage::Reserved {
        if plan.target_is_remote {
            let planned_rev = revision(&target_task);
            let cancel_cmd = intent.cancel_command();
            let cancel_leave_copy = intent.cancel_leave_copy_command();
            let put_outcome = runner.with_target(|target_app| {
                target_app.write_remote_transfer_target(
                    &target_task,
                    runner.target_config(),
                    &plan.from_project,
                    &item.from_key,
                    reserved_key.as_ref(),
                    &cancel_leave_copy,
                    is_resume,
                )
            })?;
            check_stop(options, TransferStopPoint::AfterTargetWrite)?;
            match put_outcome {
                RemoteWriteOutcome::Existing(existing) => {
                    target_key = existing.key.clone();
                    target_task = *existing;
                    intent.target_key = Some(target_key.to_string());
                    intent.target_task = Some(SerializedTask::from_task(&target_task));
                    // Keep the planned revision so a source change still detects a server edit as "both changed".
                    intent.target_written_revision = Some(planned_rev.as_str().to_string());
                    remote_verified_this_run = true;
                }
                RemoteWriteOutcome::Put { revision: put_rev } => {
                    let verified = runner.with_target(|target_app| {
                        target_app.verify_remote_copy_before_source_delete(
                            &item.uid,
                            runner.target_config(),
                            &target_task,
                            true,
                            reserved_key.as_ref(),
                            &plan.from_project,
                            &item.from_key,
                            &cancel_cmd,
                            &cancel_leave_copy,
                        )
                    })?;
                    let same_as_planned =
                        crate::serve::same_transferred_task_ignoring_key(&verified, &target_task);
                    target_key = verified.key.clone();
                    target_task = verified;
                    intent.target_key = Some(target_key.to_string());
                    intent.target_task = Some(SerializedTask::from_task(&target_task));
                    intent.target_written_revision = Some(if same_as_planned {
                        put_rev.as_str().to_string()
                    } else {
                        planned_rev.as_str().to_string()
                    });
                    remote_verified_this_run = true;
                }
            }
            intent.stage = TransferStage::Written;
            intent.target_committed = true;
            save_open_transfer(transfers_dir, &intent)?;
            check_stop(options, TransferStopPoint::AfterWritten)?;
        } else {
            let planned_rev = revision(&target_task);
            let target_notice = reverse_transfer_notice(
                "target",
                &plan.from_project,
                &plan.to_project,
                std::slice::from_ref(&target_key),
            );
            let cancel_cmd = intent.cancel_command();
            let (stored, written_rev, written_text_hash) = runner.with_target(|target_app| {
                target_app.write_transfer_target(
                    &target_task,
                    intent.source_text.as_deref(),
                    &intent.dropped_frontmatter_keys,
                    intent.state_mapped_from.is_some(),
                    intent.priority_mapped_from.is_some(),
                    intent.source_path.as_deref(),
                    &plan.from_project,
                    &item.from_key,
                    &cancel_cmd,
                    is_resume,
                    &target_notice,
                )
            })?;
            check_stop(options, TransferStopPoint::AfterTargetWrite)?;
            target_key = stored.key.clone();
            intent.target_key = Some(target_key.to_string());
            if let Some(rev) = written_rev {
                target_task = stored.clone();
                intent.target_task = Some(SerializedTask::from_task(&stored));
                intent.target_written_revision = Some(rev.as_str().to_string());
                intent.target_written_text_hash = written_text_hash;
            } else {
                target_task.key = stored.key.clone();
                if let Some(saved) = &mut intent.target_task {
                    saved.key = stored.key.to_string();
                }
                if intent.target_written_revision.is_none() {
                    intent.target_written_revision = Some(planned_rev.as_str().to_string());
                }
                if intent.target_written_text_hash.is_none() {
                    intent.target_written_text_hash = written_text_hash;
                }
            }
            intent.stage = TransferStage::Written;
            intent.target_committed = true;
            save_open_transfer(transfers_dir, &intent)?;
            check_stop(options, TransferStopPoint::AfterWritten)?;
        }
    } else if intent.stage == TransferStage::Written && !plan.target_is_remote {
        let target_notice = reverse_transfer_notice(
            "target",
            &plan.from_project,
            &plan.to_project,
            std::slice::from_ref(&target_key),
        );
        let cancel_cmd = intent.cancel_command();
        runner.with_target(|target_app| {
            target_app.ensure_transfer_target_committed(
                &target_task,
                &plan.from_project,
                &item.from_key,
                intent.source_path.as_deref(),
                &cancel_cmd,
                &target_notice,
            )
        })?;
        if !intent.target_committed {
            intent.target_committed = true;
            save_open_transfer(transfers_dir, &intent)?;
        }
    }

    if intent.stage == TransferStage::Written {
        if plan.target_is_remote && !remote_verified_this_run {
            let cancel_cmd = intent.cancel_command();
            let cancel_leave_copy = intent.cancel_leave_copy_command();
            let verified = runner.with_target(|target_app| {
                target_app.verify_remote_copy_before_source_delete(
                    &item.uid,
                    runner.target_config(),
                    &target_task,
                    false,
                    reserved_key.as_ref(),
                    &plan.from_project,
                    &item.from_key,
                    &cancel_cmd,
                    &cancel_leave_copy,
                )
            })?;
            let key_changed = verified.key != target_key;
            target_key = verified.key.clone();
            target_task = verified;
            if key_changed || intent.target_key.as_deref() != Some(target_key.to_string().as_str())
            {
                intent.target_key = Some(target_key.to_string());
                intent.target_task = Some(SerializedTask::from_task(&target_task));
                save_open_transfer(transfers_dir, &intent)?;
            }
        }
        let mut expected_source_rev = Revision::from_raw(intent.source_revision.clone());
        let mut source_notice = reverse_transfer_notice_with_remote(
            "source",
            &plan.from_project,
            &plan.to_project,
            std::slice::from_ref(&target_key),
            plan.target_is_remote,
        );
        let mut record = TransferRecord {
            from_key: item.from_key.clone(),
            uid: item.uid.clone(),
            to_project: plan.to_project.clone(),
            to_key: target_key.clone(),
            transferred_at: now,
        };

        let stop_after_fwd = options.stop_after == Some(TransferStopPoint::AfterForwardingRecord);
        let outcome = runner.with_source(|source_app| {
            source_app.remove_transfer_source(
                transfers_dir,
                &mut intent,
                batch_uids,
                &record,
                &expected_source_rev,
                &source_notice,
                stop_after_fwd,
            )
        })?;

        match outcome {
            SourceRemovalOutcome::Removed | SourceRemovalOutcome::AlreadyRemoved => {}
            SourceRemovalOutcome::SourceChanged(changed_source) => {
                // Only carry source edits over while the target copy is untouched; otherwise keep both.
                let expected_target_rev = intent
                    .target_written_revision
                    .as_deref()
                    .map(|s| Revision::from_raw(s.to_string()))
                    .unwrap_or_else(|| revision(&target_task));
                let (src_cfg, changed_source_text, changed_source_extras) =
                    runner.with_source(|source_app| {
                        if intent.target_is_remote {
                            let batch_set: BTreeSet<TaskUid> = batch_uids
                                .iter()
                                .filter_map(|u| TaskUid::parse(u))
                                .collect();
                            source_app.check_cross_machine_links(
                                &[changed_source.as_ref()],
                                &plan.to_project,
                                &batch_set,
                                None,
                            )?;
                        }
                        let cfg = source_app.load_project()?;
                        source_app.seed_path_hint(&item.uid);
                        let text = source_app.read_task_text(&item.uid)?;
                        let extras = source_app.transfer_extras(&item.uid)?;
                        Ok((cfg, text, extras))
                    })?;
                let (dst_cfg, target_supports_raw, current_target, current_target_text) = runner
                    .with_target(|target_app| {
                        let cfg = target_app.load_project()?;
                        let supports_raw = target_app.supports_raw_markdown();
                        target_app.seed_path_hint(&item.uid);
                        let cur = target_app.backend.get(item.uid.clone())?;
                        let cur_text = if let Some(ref existing) = cur {
                            target_app.ensure_target_key_fits(
                                existing,
                                &cfg,
                                intent.source_path.as_deref(),
                                "update transferred copy",
                            )?;
                            target_app.read_task_text(&item.uid)?
                        } else {
                            None
                        };
                        Ok((cfg, supports_raw, cur, cur_text))
                    })?;
                let Some(current_target) = current_target else {
                    return Err(AppError::Refused(format!(
                        "{} changed in `{}` and its copy in `{}` is missing — source was not deleted",
                        item.from_key, plan.from_project, plan.to_project
                    )));
                };
                let recomputed = check_task_compatibility_with_priority(
                    &changed_source,
                    &src_cfg,
                    &dst_cfg,
                    intent.state_override.as_deref(),
                    intent.priority_override.as_deref(),
                    intent.drop_fields,
                    &changed_source_extras,
                    target_supports_raw,
                    changed_source_text,
                );
                let target_text_changed =
                    intent
                        .target_written_text_hash
                        .as_deref()
                        .is_some_and(|exp| {
                            current_target_text.as_deref().map(text_hash).as_deref() != Some(exp)
                        });
                let updated_target = (!recomputed.has_blockers()).then(|| {
                    build_target_task(
                        &changed_source,
                        current_target.key.clone(),
                        recomputed.target_state.clone(),
                        recomputed.target_priority.clone(),
                        recomputed.compatible_fields.clone(),
                        jiff::Timestamp::now(),
                    )
                });
                let already_applied_remote = intent.target_is_remote
                    && !target_text_changed
                    && reserved_key
                        .as_ref()
                        .is_some_and(|rk| *rk == current_target.key)
                    && updated_target.as_ref().is_some_and(|upd| {
                        let mut probe = upd.clone();
                        probe.updated = current_target.updated;
                        crate::serve::same_transferred_task_ignoring_key(&current_target, &probe)
                    });
                if !already_applied_remote
                    && (revision(&current_target) != expected_target_rev || target_text_changed)
                {
                    return Err(AppError::Refused(format!(
                        "both `{}/{}` and `{}/{}` changed while transfer was open — nothing was deleted; resolve the difference manually and remove one copy",
                        plan.from_project,
                        item.from_key,
                        plan.to_project,
                        runner.display_target_key(&current_target.key)
                    )));
                }
                if recomputed.has_blockers() {
                    let mut reasons: Vec<String> = Vec::new();
                    if let Some(err) = &recomputed.state_error {
                        reasons.push(err.clone());
                    }
                    if let Some(err) = &recomputed.priority_error {
                        reasons.push(err.clone());
                    }
                    if let Some(err) = &recomputed.due_error {
                        reasons.push(err.clone());
                    }
                    if let Some(err) = &recomputed.validation_error {
                        reasons.push(err.clone());
                    }
                    for m in &recomputed.field_errors {
                        reasons.push(format!("`{}` ({})", m.name, m.reason));
                    }
                    for m in &recomputed.frontmatter_errors {
                        reasons.push(format!("`{}` ({})", m.name, m.reason));
                    }
                    for req in &recomputed.missing_required_fields {
                        reasons.push(format!("missing required field `{req}`"));
                    }
                    let detail = if reasons.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", reasons.join("; "))
                    };
                    return Err(AppError::Refused(format!(
                        "{} changed in `{}` and no longer fits `{}`{detail} — source was not deleted",
                        item.from_key, plan.from_project, plan.to_project
                    )));
                }
                let updated_target = updated_target.expect("checked non-blocking above");
                let (stored, stored_text_hash) = if already_applied_remote {
                    (current_target, None)
                } else {
                    let target_notice = reverse_transfer_notice(
                        "target",
                        &plan.from_project,
                        &plan.to_project,
                        std::slice::from_ref(&current_target.key),
                    );
                    let transfer_from = intent
                        .target_is_remote
                        .then(|| format!("{}/{}", plan.from_project, item.from_key));
                    runner.with_target(|target_app| {
                        target_app.update_transfer_target(
                            &updated_target,
                            &expected_target_rev,
                            intent.target_written_text_hash.as_deref(),
                            recomputed.source_text.as_deref(),
                            &recomputed.dropped_frontmatter_keys,
                            recomputed.state_mapped,
                            recomputed.priority_mapped,
                            transfer_from.as_deref(),
                            &target_notice,
                        )
                    })?
                };
                let new_source_rev = revision(&changed_source);
                target_key = stored.key.clone();
                target_task = stored.clone();
                record.to_key = target_key.clone();
                source_notice = reverse_transfer_notice_with_remote(
                    "source",
                    &plan.from_project,
                    &plan.to_project,
                    std::slice::from_ref(&target_key),
                    plan.target_is_remote,
                );
                intent.source_revision = new_source_rev.as_str().to_string();
                intent.source_text_hash = recomputed.source_text_hash;
                intent.source_text = recomputed.source_text;
                intent.dropped_frontmatter_keys = recomputed.dropped_frontmatter_keys;
                intent.target_key = Some(target_key.to_string());
                intent.target_written_revision = Some(revision(&stored).as_str().to_string());
                intent.target_written_text_hash = stored_text_hash;
                intent.target_task = Some(SerializedTask::from_task(&stored));
                intent.dropped_fields = recomputed
                    .dropped_fields
                    .iter()
                    .map(|m| m.name.clone())
                    .collect();
                intent.state_mapped_from = recomputed
                    .state_mapped
                    .then(|| recomputed.source_state.clone());
                intent.priority_mapped_from = recomputed
                    .priority_mapped
                    .then(|| recomputed.source_priority.as_str().to_string());
                save_open_transfer(transfers_dir, &intent)?;

                expected_source_rev = new_source_rev;
                let retry_outcome = runner.with_source(|source_app| {
                    source_app.remove_transfer_source(
                        transfers_dir,
                        &mut intent,
                        batch_uids,
                        &record,
                        &expected_source_rev,
                        &source_notice,
                        false,
                    )
                })?;
                if let SourceRemovalOutcome::SourceChanged(_) = retry_outcome {
                    return Err(AppError::Refused(format!(
                        "{} changed again in `{}` before it could be removed — run `{}` again",
                        item.from_key,
                        plan.from_project,
                        intent.resume_command()
                    )));
                }
            }
        }

        check_stop(options, TransferStopPoint::AfterSourceDelete)?;
        intent.stage = TransferStage::SourceRemoved;
        save_open_transfer(transfers_dir, &intent)?;
        check_stop(options, TransferStopPoint::AfterSourceRemoved)?;
    } else if intent.stage == TransferStage::SourceRemoved {
        let source_notice = reverse_transfer_notice_with_remote(
            "source",
            &plan.from_project,
            &plan.to_project,
            std::slice::from_ref(&target_key),
            plan.target_is_remote,
        );
        let record = TransferRecord {
            from_key: item.from_key.clone(),
            uid: item.uid.clone(),
            to_project: plan.to_project.clone(),
            to_key: target_key.clone(),
            transferred_at: now,
        };
        runner.with_source(|source_app| {
            source_app.ensure_transfer_source_committed(
                &record,
                intent.source_path.as_deref(),
                &source_notice,
            )
        })?;
    }

    remove_open_transfer(transfers_dir, &item.uid)?;

    let owner = match target_task.fields.get("owner") {
        Some(FieldValue::Str(s)) if !s.trim().is_empty() => Some(s.clone()),
        _ => None,
    };

    Ok(TransferredItem {
        uid: item.uid.clone(),
        from_key: item.from_key.clone(),
        to_key: target_key,
        title: target_task.title,
        state: target_task.state,
        state_from: intent.state_mapped_from,
        priority: target_task.priority,
        priority_from: intent.priority_mapped_from,
        owner,
        dropped_fields: intent.dropped_fields,
        already_moved: false,
    })
}

pub fn cancel_open_transfer(
    runner: &impl TransferRunner,
    intent: &OpenTransfer,
) -> Result<CancelResult, AppError> {
    cancel_open_transfer_with_options(runner, intent, false)
}

pub fn cancel_open_transfer_with_options(
    runner: &impl TransferRunner,
    intent: &OpenTransfer,
    leave_copy: bool,
) -> Result<CancelResult, AppError> {
    let uid = TaskUid::parse(&intent.uid)
        .ok_or_else(|| AppError::Refused(format!("invalid uid `{}` in intent", intent.uid)))?;
    let _transfer_lock = runner.lock_transfer()?;
    let intent = load_open_transfer(runner.transfers_dir(), &uid)?.ok_or_else(|| {
        AppError::Refused(format!(
            "cannot cancel {}: transfer already finished or was cancelled",
            intent.source_key
        ))
    })?;
    let source_key = TaskKey::parse(&intent.source_key).ok_or_else(|| {
        AppError::Refused(format!(
            "invalid source_key `{}` in intent",
            intent.source_key
        ))
    })?;
    if intent.stage == TransferStage::SourceRemoved {
        return Err(AppError::Refused(format!(
            "cannot cancel {}: the source task was already removed; run `{}` to finish closing it",
            intent.source_key,
            intent.resume_command()
        )));
    }
    if intent.stage == TransferStage::Started {
        remove_open_transfer(runner.transfers_dir(), &uid)?;
        return Ok(CancelResult {
            uid,
            source_key,
            target_project: intent.target_project,
            target_key: None,
            removed_target_copy: false,
            left_target_copy: false,
        });
    }
    let source_present = runner.with_source(|source_app| {
        source_app.require_capability(Capability::TransferOut)?;
        source_app.seed_path_hint(&uid);
        match source_app.backend.get(uid.clone())? {
            Some(current) if current.key == source_key => return Ok(true),
            Some(other) => {
                return Err(AppError::Refused(format!(
                    "cannot cancel {}: expected {} in `{}`, but found {} for the same UID",
                    intent.source_key, source_key, intent.source_project, other.key
                )));
            }
            None => {}
        }
        if source_app.source_path_still_holds_or_unreadable(intent.source_path.as_deref(), &uid) {
            let p = intent.source_path.as_deref().unwrap_or("");
            return Err(AppError::Refused(format!(
                "cannot cancel {}: source file `{p}` still exists on disk (it may have conflict markers or unreadable metadata) — repair it before cancelling",
                intent.source_key
            )));
        }
        source_app.ensure_no_unreadable_files("cancel transfer")?;
        Ok(false)
    })?;
    if !source_present {
        return Err(AppError::Refused(format!(
            "cannot cancel {}: the task is no longer in `{}`; run `{}` to finish",
            intent.source_key,
            intent.source_project,
            intent.resume_command()
        )));
    }

    let target_key = intent.target_key.as_deref().and_then(TaskKey::parse);
    let mut removed_target_copy = false;
    let mut left_target_copy = false;
    if matches!(
        intent.stage,
        TransferStage::Reserved | TransferStage::Written
    ) {
        if leave_copy {
            left_target_copy = true;
        } else {
            let reserved_key = if intent.target_is_remote {
                let Some(rk) = intent.reserved_key.as_deref().and_then(TaskKey::parse) else {
                    return Err(AppError::Refused(format!(
                        "cannot cancel {}: target copy in `{}` may come from another move — finish with `{}` or close without touching the target with `{}`",
                        intent.source_key,
                        intent.target_project,
                        intent.resume_command(),
                        intent.cancel_leave_copy_command()
                    )));
                };
                if intent.stage == TransferStage::Written
                    && target_key.as_ref().is_some_and(|tk| *tk != rk)
                {
                    let actual = target_key.as_ref().expect("checked is_some");
                    return Err(AppError::Refused(format!(
                        "cannot cancel {}: target copy `{}/{}` may come from another move (this transfer reserved {}) — finish with `{}` or close without touching the target with `{}`",
                        intent.source_key,
                        intent.target_project,
                        runner.display_target_key(actual),
                        runner.display_target_key(&rk),
                        intent.resume_command(),
                        intent.cancel_leave_copy_command()
                    )));
                }
                Some(rk)
            } else {
                None
            };
            let expected_target_rev = intent
                .target_written_revision
                .as_deref()
                .map(|s| Revision::from_raw(s.to_string()))
                .or_else(|| {
                    intent
                        .target_task
                        .as_ref()
                        .and_then(|t| t.to_task().ok())
                        .map(|t| revision(&t))
                });
            let cancel_notice = format!(
                "cancelled transfer of {} from `{}` and cannot be undone here",
                intent.source_key, intent.source_project
            );
            let target_res = runner.with_target(|target_app| {
                target_app.cancel_transfer_target(
                    &uid,
                    expected_target_rev.as_ref(),
                    reserved_key.as_ref(),
                    intent.target_written_text_hash.as_deref(),
                    intent.source_path.as_deref(),
                    &cancel_notice,
                )
            });
            removed_target_copy = match target_res {
                Ok(removed) => removed,
                Err(AppError::Backend(BackendError::Refused(reason))) => {
                    return Err(AppError::Refused(format!(
                        "cannot cancel {}: target copy in `{}` may come from another move ({reason}) — finish with `{}` or close without touching the target with `{}`",
                        intent.source_key,
                        intent.target_project,
                        intent.resume_command(),
                        intent.cancel_leave_copy_command()
                    )));
                }
                Err(err) => {
                    return Err(AppError::Refused(format!(
                        "{err} (if `{}` is gone or unreachable, run `{}` to close the transfer and keep the source)",
                        intent.target_project,
                        intent.cancel_leave_copy_command()
                    )));
                }
            };
        }
    }

    runner.with_source(|source_app| {
        source_app.require_capability(Capability::TransferOut)?;
        Ok(source_app
            .backend
            .remove_transfer(source_key.clone(), uid.clone())?)
    })?;

    remove_open_transfer(runner.transfers_dir(), &uid)?;
    Ok(CancelResult {
        uid,
        source_key,
        target_project: intent.target_project,
        target_key,
        removed_target_copy,
        left_target_copy,
    })
}

impl App {
    pub fn load_project_fresh_for_transfer(&self) -> Result<(ProjectConfig, bool), AppError> {
        Ok(self.backend.load_project_fresh_for_transfer()?)
    }

    pub fn supports_raw_markdown(&self) -> bool {
        self.backend.supports_raw_markdown()
    }

    pub fn read_task_text(&self, uid: &TaskUid) -> Result<Option<String>, AppError> {
        if !self.backend.supports_raw_markdown() {
            return Ok(None);
        }
        Ok(self.backend.read_text(uid.clone())?.map(|t| t.text))
    }

    pub fn transfer_extras(&self, uid: &TaskUid) -> Result<Vec<TransferExtra>, AppError> {
        Ok(self.backend.transfer_extras(uid.clone())?)
    }

    pub fn task_location_path(&self, uid: &TaskUid) -> Result<Option<String>, AppError> {
        Ok(self.backend.location_of(uid.clone())?)
    }

    pub fn verify_markdown_transfer_plan(
        &self,
        plan: &TaskPlan,
        dst_cfg: &ProjectConfig,
    ) -> Result<(), String> {
        if !self.backend.supports_raw_markdown() {
            return Ok(());
        }
        let Some(raw) = plan.source_text.as_deref() else {
            return Ok(());
        };
        let preview_task = build_target_task(
            &plan.source_task,
            TaskKey::new(dst_cfg.prefix.clone(), 1),
            plan.target_state.clone(),
            plan.target_priority.clone(),
            plan.compatible_fields.clone(),
            plan.source_task.updated,
        );
        let parsed = self
            .backend
            .preview_transferred_markdown(
                &preview_task,
                raw,
                &plan.dropped_frontmatter_keys,
                plan.state_mapped,
                plan.priority_mapped,
            )
            .map_err(|e| format!("cannot splice Markdown for {}: {e}", plan.from_key))?;
        let Some(parsed) = parsed else {
            return Err(format!(
                "spliced Markdown for {} could not be parsed back as a task",
                plan.from_key
            ));
        };
        if parsed.key != preview_task.key
            || parsed.state != preview_task.state
            || revision(&parsed) != revision(&preview_task)
        {
            return Err(format!(
                "spliced Markdown for {} would not match the planned task (check for duplicate or malformed frontmatter keys)",
                plan.from_key
            ));
        }
        Ok(())
    }

    fn source_path_still_holds_or_unreadable(
        &self,
        source_path: Option<&str>,
        uid: &TaskUid,
    ) -> bool {
        let Some(p) = source_path else {
            return false;
        };
        match self.backend.inspect_task_uid_at_path(Path::new(p)) {
            Ok(None) => false,
            Ok(Some(Some(found_uid))) => found_uid == *uid,
            Ok(Some(None)) | Err(_) => true,
        }
    }

    fn ensure_target_key_fits(
        &self,
        existing: &Task,
        cfg: &ProjectConfig,
        source_path: Option<&str>,
        action: &str,
    ) -> Result<(), AppError> {
        if existing.key.prefix != cfg.prefix {
            let shown = self.display_key(&existing.key);
            if shown.as_ref() != &existing.key {
                return Err(AppError::Refused(format!(
                    "cannot {action}: task {shown} in `{}` has an old prefix on the server",
                    self.project
                )));
            }
            return Err(AppError::Refused(format!(
                "cannot {action}: found task {} in `{}` (expected prefix `{}`) — refusing to treat it as the target copy",
                existing.key, self.project, cfg.prefix
            )));
        }
        if let Some(src_path) = source_path
            && let Ok(Some(target_path)) = self.backend.location_of(existing.uid.clone())
            && same_canonical_path(src_path, &target_path)
        {
            return Err(AppError::Refused(format!(
                "cannot {action}: target lookup for {} resolved to the source file `{src_path}` — refusing to continue",
                existing.key
            )));
        }
        Ok(())
    }

    fn source_text_changed(&self, uid: &TaskUid, intent: &OpenTransfer) -> Result<bool, AppError> {
        let expected = intent
            .source_text_hash
            .as_deref()
            .map(str::to_owned)
            .or_else(|| intent.source_text.as_deref().map(text_hash));
        let Some(expected) = expected else {
            return Ok(false);
        };
        let current = self.read_task_text(uid)?;
        Ok(current.as_deref().map(text_hash).as_deref() != Some(expected.as_str()))
    }

    pub fn list_transfers(&self) -> Result<TransferRecords, AppError> {
        Ok(self.backend.list_transfers()?)
    }

    pub fn max_transferred_key_number(&self, prefix: &str) -> Result<u32, AppError> {
        self.max_transferred_key_number_matching(|p| p == prefix)
    }

    pub(crate) fn max_transferred_key_number_for_config(
        &self,
        cfg: &ProjectConfig,
    ) -> Result<u32, AppError> {
        self.max_transferred_key_number_matching(|p| cfg.has_prefix(p))
    }

    fn max_transferred_key_number_matching(
        &self,
        matches_prefix: impl Fn(&str) -> bool,
    ) -> Result<u32, AppError> {
        let transfers = self.backend.list_transfers()?;
        let valid_max = transfers
            .records
            .into_iter()
            .filter(|r| matches_prefix(&r.from_key.prefix))
            .map(|r| r.from_key.number)
            .max()
            .unwrap_or(0);
        let damaged_max = transfers
            .malformed
            .into_iter()
            .filter_map(|(path, _)| {
                Path::new(&path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(TaskKey::parse)
            })
            .filter(|k| matches_prefix(&k.prefix))
            .map(|k| k.number)
            .max()
            .unwrap_or(0);
        Ok(valid_max.max(damaged_max))
    }

    pub(crate) fn max_open_transfer_target_key_number_for_config(
        &self,
        cfg: &ProjectConfig,
    ) -> Result<u32, AppError> {
        let Some(dir) = &self.transfers_dir else {
            return Ok(0);
        };
        let (all, _) = load_all_open_transfers(dir)?;
        Ok(all
            .into_iter()
            .filter(|t| t.target_project == self.project)
            .filter_map(|t| t.target_key.as_deref().and_then(TaskKey::parse))
            .filter(|k| cfg.has_prefix(&k.prefix))
            .map(|k| k.number)
            .max()
            .unwrap_or(0))
    }

    pub fn open_transfers_for_project(&self) -> Result<LoadedOpenTransfers, AppError> {
        let Some(dir) = &self.transfers_dir else {
            return Ok((Vec::new(), Vec::new()));
        };
        let (all, malformed) = load_all_open_transfers(dir)?;
        let matching = all
            .into_iter()
            .filter(|t| t.source_project == self.project || t.target_project == self.project)
            .collect();
        Ok((matching, malformed))
    }

    pub fn open_transfer_batches_for_project(&self) -> Result<LoadedOpenTransferBatches, AppError> {
        let Some(dir) = &self.transfers_dir else {
            return Ok((Vec::new(), Vec::new()));
        };
        let (all, malformed) = load_open_transfer_batches(dir)?;
        let matching = all
            .into_iter()
            .filter(|b| b.source_project == self.project || b.target_project == self.project)
            .collect();
        let matching_malformed = malformed
            .into_iter()
            .filter(|(path, _)| malformed_batch_concerns_project(path, &self.project))
            .collect();
        Ok((matching, matching_malformed))
    }

    pub(crate) fn check_no_open_transfer(&self, uid: &TaskUid) -> Result<(), AppError> {
        let Some(dir) = &self.transfers_dir else {
            return Ok(());
        };
        let refuse_if_open = |target_project: &str, full: String| -> Result<(), AppError> {
            let target_served = self
                .foreign_reader
                .as_ref()
                .is_none_or(|reader| reader.is_project_served(target_project));
            if !target_served {
                return Err(AppError::TransferCheckFailed {
                    client_message:
                        "this task has an unfinished transfer — finish or cancel it on the machine that stores it"
                            .into(),
                    log_detail: full,
                });
            }
            Err(AppError::Refused(full))
        };
        if let Some(intent) = load_open_transfer(dir, uid)? {
            if intent.source_project == self.project {
                let full = format!(
                    "{} has an unfinished transfer to `{}` — finish it with `{}` (or cancel with `{}`)",
                    intent.source_key,
                    intent.target_project,
                    intent.resume_command(),
                    intent.cancel_command(),
                );
                return refuse_if_open(&intent.target_project, full);
            }
            return Ok(());
        }
        for batch in load_all_open_transfer_batches(dir)? {
            if batch.matches_uid(&self.project, uid.as_str()) {
                let full = format!(
                    "{} is part of an unfinished transfer to `{}` — finish it with `{}` (or cancel with `{}`)",
                    batch.primary_key(),
                    batch.target_project,
                    batch.resume_command(),
                    batch.cancel_command(),
                );
                return refuse_if_open(&batch.target_project, full);
            }
        }
        Ok(())
    }

    pub(crate) fn check_no_open_transfer_for_project(&self) -> Result<(), AppError> {
        let (open, malformed) = self.open_transfers_for_project()?;
        if let Some((path, reason)) = malformed.first() {
            return Err(AppError::Refused(format!(
                "cannot undo while transfer intent `{path}` is unreadable ({reason})"
            )));
        }
        if let Some(intent) = open.first() {
            return Err(AppError::Refused(format!(
                "cannot undo while {} has an unfinished transfer to `{}` — finish it with `{}`",
                intent.source_key,
                intent.target_project,
                intent.resume_command(),
            )));
        }
        let (batches, malformed_batches) = self.open_transfer_batches_for_project()?;
        if let Some((path, reason)) = malformed_batches.first() {
            return Err(AppError::Refused(format_malformed_batch_error(
                "undo", path, reason,
            )));
        }
        if let Some(batch) = batches.first() {
            return Err(AppError::Refused(format!(
                "cannot undo while {} has an unfinished transfer to `{}` — finish it with `{}`",
                batch.primary_key(),
                batch.target_project,
                batch.resume_command(),
            )));
        }
        Ok(())
    }

    pub fn seed_path_hint(&self, uid: &TaskUid) {
        if let Ok(Some(path)) = self.index.entry_path(&self.project, uid) {
            self.backend.hint_path(uid.clone(), path);
        }
    }

    fn relative_entry_path(&self, uid: &TaskUid) -> Result<String, AppError> {
        if let Some(rel) = self.backend.relative_location_of(uid.clone())? {
            return Ok(rel);
        }
        if let Some(git) = &self.git
            && let Some(loc) = self.backend.location_of(uid.clone())?
        {
            let p = Path::new(&loc);
            if let Ok(rel) = p.strip_prefix(git.work_tree()) {
                return Ok(rel.to_string_lossy().to_string());
            }
            return Ok(loc);
        }
        Ok(uid.as_str().to_string())
    }

    fn upsert_index_task(&self, task: &Task, cfg_toml: &str) -> Result<(), AppError> {
        let rel_path = self.relative_entry_path(&task.uid)?;
        let entry = IndexEntry {
            uid: task.uid.clone(),
            path: rel_path,
            revision: revision(task),
            first_seen_ms: jiff::Timestamp::now().as_millisecond(),
        };
        self.index.apply_upsert(&self.project, &[entry])?;
        self.index
            .cache_upsert_tasks(&self.project, std::slice::from_ref(task))?;
        self.index.cache_project_config(&self.project, cfg_toml)?;
        Ok(())
    }

    pub fn reserve_transfer_key(&self) -> Result<TaskKey, AppError> {
        self.require_capability(Capability::TransferIn)?;
        let cfg = self.backend.load_project()?;
        self.reserve_transfer_key_with_cfg(&cfg)
    }

    pub fn reserve_transfer_key_with_cfg(&self, cfg: &ProjectConfig) -> Result<TaskKey, AppError> {
        self.require_capability(Capability::TransferIn)?;
        self.check_no_open_prefix_migration()?;
        let next = if self.backend.is_remote() {
            self.mint_next(&cfg.prefix, 0)?
        } else {
            self.reserve_next_key(&cfg.prefix, self.last_key_number_with_cfg(cfg)?)?
        };
        Ok(TaskKey::new(cfg.prefix.clone(), next))
    }

    #[allow(clippy::too_many_arguments)]
    fn write_remote_transfer_target(
        &self,
        task: &Task,
        cached_cfg: Option<&ProjectConfig>,
        from_project: &str,
        from_key: &TaskKey,
        reserved_key: Option<&TaskKey>,
        cancel_leave_copy_cmd: &str,
        is_resume: bool,
    ) -> Result<RemoteWriteOutcome, AppError> {
        self.require_capability(Capability::TransferIn)?;
        let loaded_cfg;
        let cfg = match cached_cfg {
            Some(c) => c,
            None => {
                loaded_cfg = self.backend.load_project()?;
                &loaded_cfg
            }
        };
        if is_resume && let Some(existing) = self.backend.get(task.uid.clone())? {
            self.ensure_target_key_fits(&existing, cfg, None, "resume transfer")?;
            let is_provably_ours = reserved_key.is_some_and(|rk| *rk == existing.key);
            let same_content = same_transferred_task_ignoring_key(&existing, task);
            if is_provably_ours {
                if !same_content && existing.updated == task.updated {
                    return Err(AppError::Refused(format!(
                        "written copy {}/{} does not match the planned transfer for {from_project}/{from_key} — source was not deleted; close this transfer with `{cancel_leave_copy_cmd}`",
                        self.project,
                        self.display_key(&existing.key)
                    )));
                }
                return Ok(RemoteWriteOutcome::Existing(Box::new(existing)));
            }
            if same_content {
                return Ok(RemoteWriteOutcome::Existing(Box::new(existing)));
            }
            return Err(AppError::Refused(format!(
                "{}/{} already holds this task with different content — nothing was deleted; inspect both copies or close this transfer with `{cancel_leave_copy_cmd}`",
                self.project,
                self.display_key(&existing.key)
            )));
        }
        validate_due(&task.due)?;
        validate_task(task, cfg)?;
        validate_blocked_entry(cfg, None, &task.state, &task.fields)?;
        let rev = self.backend.put(
            task.clone(),
            None,
            PutOptions {
                normalize_due_spelling: true,
                transfer_from: Some(format!("{from_project}/{from_key}")),
                ..Default::default()
            },
        )?;
        Ok(RemoteWriteOutcome::Put { revision: rev })
    }

    #[allow(clippy::too_many_arguments)]
    fn verify_remote_copy_before_source_delete(
        &self,
        uid: &TaskUid,
        cached_cfg: Option<&ProjectConfig>,
        planned_task: &Task,
        just_put: bool,
        reserved_key: Option<&TaskKey>,
        from_project: &str,
        from_key: &TaskKey,
        cancel_cmd: &str,
        cancel_leave_copy_cmd: &str,
    ) -> Result<Task, AppError> {
        let loaded_cfg;
        let cfg = match cached_cfg {
            Some(c) => c,
            None => {
                loaded_cfg = self.backend.load_project()?;
                &loaded_cfg
            }
        };
        let Some(existing) = self.backend.get(uid.clone())? else {
            return Err(AppError::Refused(format!(
                "{from_key} has an open transfer to `{}` ({}), but its copy in `{}` is missing — source was not deleted; cancel with `{cancel_cmd}`",
                self.project,
                self.display_key(&planned_task.key),
                self.project
            )));
        };
        self.ensure_target_key_fits(&existing, cfg, None, "finish transfer")?;
        let is_provably_ours = reserved_key.is_some_and(|rk| *rk == existing.key);
        let same_content = same_transferred_task_ignoring_key(&existing, planned_task);
        if !same_content {
            if is_provably_ours {
                if just_put && existing.updated == planned_task.updated {
                    return Err(AppError::Refused(format!(
                        "written copy {}/{} does not match the planned transfer for {from_project}/{from_key} — source was not deleted; close this transfer with `{cancel_leave_copy_cmd}`",
                        self.project,
                        self.display_key(&existing.key)
                    )));
                }
            } else {
                return Err(AppError::Refused(format!(
                    "{}/{} already holds this task with different content — nothing was deleted; inspect both copies or close this transfer with `{cancel_leave_copy_cmd}`",
                    self.project,
                    self.display_key(&existing.key)
                )));
            }
        }
        let _ = self
            .index
            .bump_high_water(&self.project, existing.key.number);
        let _ = self.upsert_index_task(&existing, &cfg.render_toml());
        self.clear_cached_dependency_snapshot();
        Ok(existing)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn write_transfer_target(
        &self,
        task: &Task,
        source_text: Option<&str>,
        dropped_frontmatter_keys: &[String],
        state_mapped: bool,
        priority_mapped: bool,
        source_path: Option<&str>,
        from_project: &str,
        from_key: &TaskKey,
        cancel_cmd: &str,
        is_resume: bool,
        transfer_notice: &str,
    ) -> Result<(Task, Option<Revision>, Option<String>), AppError> {
        self.require_capability(Capability::TransferIn)?;
        self.check_no_open_prefix_migration()?;
        let cfg = self.backend.load_project()?;
        let cfg_toml = cfg.render_toml();
        let planned_rev = revision(task);
        if is_resume {
            self.seed_path_hint(&task.uid);
            if let Some(existing) = self.backend.get(task.uid.clone())? {
                self.ensure_target_key_fits(&existing, &cfg, source_path, "resume transfer")?;
                if revision(&existing) != planned_rev {
                    return Err(AppError::Refused(format!(
                        "existing copy {}/{} does not match the planned transfer for {from_project}/{from_key} (it may be cut off or edited) — source was not deleted; inspect both copies or cancel with `{cancel_cmd}`",
                        self.project, existing.key
                    )));
                }
                let existing_text_hash = self.read_task_text(&existing.uid)?.map(|t| text_hash(&t));
                self.record_high_water(existing.key.number)?;
                self.commit_target_if_untracked(
                    &existing,
                    &format!("transfer in {}: {}", existing.key, existing.title),
                    transfer_notice,
                );
                let _ = self.upsert_index_task(&existing, &cfg_toml);
                return Ok((existing, None, existing_text_hash));
            }
            self.ensure_no_unreadable_files("resume transfer")?;
        } else if self.target_holds_uid_on_disk(&task.uid)? {
            return Err(AppError::Refused(format!(
                "task `{}` is already in `{}` — check `{}` before trying again",
                task.uid.as_str(),
                self.project,
                self.project
            )));
        }
        validate_due(&task.due)?;
        validate_task(task, &cfg)?;
        validate_blocked_entry(&cfg, None, &task.state, &task.fields)?;
        self.record_high_water(task.key.number)?;
        let message = format!("transfer in {}: {}", task.key, task.title);
        let write = self.begin_create(&message, &task.uid);
        if self.backend.supports_raw_markdown()
            && let Some(raw) = source_text
        {
            self.backend.write_transferred_markdown(
                task.clone(),
                raw.to_string(),
                dropped_frontmatter_keys.to_vec(),
                state_mapped,
                priority_mapped,
                None,
                !is_resume,
            )?;
        } else {
            self.backend.put(
                task.clone(),
                None,
                PutOptions {
                    normalize_due_spelling: true,
                    create_new: !is_resume,
                    ..Default::default()
                },
            )?;
        }
        let stored = self
            .backend
            .get(task.uid.clone())?
            .ok_or(BackendError::NotFound)?;
        self.ensure_target_key_fits(&stored, &cfg, source_path, "finish transfer")?;
        let stored_rev = revision(&stored);
        if stored_rev != planned_rev {
            return Err(AppError::Refused(format!(
                "written copy {}/{} does not match the planned transfer for {from_project}/{from_key} — source was not deleted",
                self.project, stored.key
            )));
        }
        let written_text_hash = self.read_task_text(&stored.uid)?.map(|t| text_hash(&t));
        write.record_transfer(&message, self.location(&task.uid), None, transfer_notice);
        if let Err(e) = self.upsert_index_task(&stored, &cfg_toml) {
            self.warn(format!(
                "{} was transferred in, but the task list could not be updated: {e}",
                stored.key
            ));
        }
        Ok((stored, Some(stored_rev), written_text_hash))
    }

    fn untracked_target_paths(&self, uid: &TaskUid) -> Result<Vec<String>, crate::git::GitError> {
        let Some(git) = &self.git else {
            return Ok(Vec::new());
        };
        let paths = self.location(uid)?;
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let tracked: BTreeSet<String> = git.tracked_in_head(&paths)?.into_iter().collect();
        Ok(paths.into_iter().filter(|p| !tracked.contains(p)).collect())
    }

    fn commit_target_if_untracked(&self, task: &Task, message: &str, transfer_notice: &str) {
        if self.git.is_none() {
            return;
        }
        match self.untracked_target_paths(&task.uid) {
            Ok(untracked) if untracked.is_empty() => {}
            Ok(untracked) => {
                let write = self.begin_create(message, &task.uid);
                write.record_transfer(message, Ok(untracked), None, transfer_notice);
            }
            Err(e) => {
                self.warn_unrecorded("transfer target write", &e.to_string());
            }
        }
    }

    pub fn ensure_transfer_target_committed(
        &self,
        task: &Task,
        from_project: &str,
        from_key: &TaskKey,
        source_path: Option<&str>,
        cancel_cmd: &str,
        transfer_notice: &str,
    ) -> Result<(), AppError> {
        self.require_capability(Capability::TransferIn)?;
        self.check_no_open_prefix_migration()?;
        let cfg = self.backend.load_project()?;
        let cfg_toml = cfg.render_toml();
        self.seed_path_hint(&task.uid);
        let Some(existing) = self.backend.get(task.uid.clone())? else {
            return Err(AppError::Refused(format!(
                "{from_key} has an open transfer to `{}` ({}), but its copy in `{}` is missing — source was not deleted; cancel with `{cancel_cmd}`",
                self.project, task.key, self.project
            )));
        };
        self.ensure_target_key_fits(&existing, &cfg, source_path, "resume transfer")?;
        self.record_high_water(existing.key.number)?;
        self.commit_target_if_untracked(
            &existing,
            &format!("transfer in {} from {from_project}", existing.key),
            transfer_notice,
        );
        let _ = self.upsert_index_task(&existing, &cfg_toml);
        self.clear_cached_dependency_snapshot();
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_transfer_target(
        &self,
        task: &Task,
        expected_rev: &Revision,
        expected_text_hash: Option<&str>,
        source_text: Option<&str>,
        dropped_frontmatter_keys: &[String],
        state_mapped: bool,
        priority_mapped: bool,
        transfer_from: Option<&str>,
        transfer_notice: &str,
    ) -> Result<(Task, Option<String>), AppError> {
        self.require_capability(Capability::TransferIn)?;
        self.check_no_open_prefix_migration()?;
        let cfg = self.backend.load_project()?;
        let cfg_toml = cfg.render_toml();
        self.seed_path_hint(&task.uid);
        if let Some(exp_hash) = expected_text_hash {
            let current_raw = self.read_task_text(&task.uid)?;
            if current_raw.as_deref().map(text_hash).as_deref() != Some(exp_hash) {
                return Err(AppError::Refused(format!(
                    "{}/{} changed while transfer was open — nothing was overwritten",
                    self.project,
                    self.display_key(&task.key)
                )));
            }
        }
        validate_due(&task.due)?;
        validate_task(task, &cfg)?;
        validate_blocked_entry(&cfg, None, &task.state, &task.fields)?;
        let message = format!("transfer update {}: {}", task.key, task.title);
        let write = self.begin_write(&message, self.location(&task.uid));
        if self.backend.supports_raw_markdown()
            && let Some(raw) = source_text
        {
            self.backend.write_transferred_markdown(
                task.clone(),
                raw.to_string(),
                dropped_frontmatter_keys.to_vec(),
                state_mapped,
                priority_mapped,
                Some(expected_rev.clone()),
                false,
            )?;
        } else {
            self.backend.put(
                task.clone(),
                Some(expected_rev.clone()),
                PutOptions {
                    normalize_due_spelling: true,
                    transfer_from: transfer_from.map(ToString::to_string),
                    ..Default::default()
                },
            )?;
        }
        let stored = self
            .backend
            .get(task.uid.clone())?
            .ok_or(BackendError::NotFound)?;
        let stored_text_hash = self.read_task_text(&stored.uid)?.map(|t| text_hash(&t));
        write.record_transfer(&message, self.location(&task.uid), None, transfer_notice);
        if let Err(e) = self.upsert_index_task(&stored, &cfg_toml) {
            self.warn(format!(
                "{} was updated, but the task list could not be updated: {e}",
                self.display_key(&stored.key)
            ));
        }
        Ok((stored, stored_text_hash))
    }

    pub fn ensure_transfer_source_committed(
        &self,
        record: &TransferRecord,
        source_path: Option<&str>,
        transfer_notice: &str,
    ) -> Result<(), AppError> {
        self.require_capability(Capability::TransferOut)?;
        self.check_no_open_prefix_migration()?;
        let cfg = self.backend.load_project()?;
        self.backend.record_transfer(record.clone())?;
        if cfg.has_prefix(&record.from_key.prefix) {
            self.record_high_water(record.from_key.number)?;
        }
        let _ = self.index.forget(&self.project, &record.uid);
        if let (Some(git), Some(path)) = (&self.git, source_path) {
            match git.tracked_in_head(&[path.to_string()]) {
                Ok(tracked) => {
                    if !tracked.is_empty() && tracked.iter().all(|p| !Path::new(p).exists()) {
                        let message = format!(
                            "transfer {} -> {}/{}",
                            record.from_key, record.to_project, record.to_key
                        );
                        let write = self.begin_transfer_write(&message, Ok(Vec::new()));
                        write.record_transfer(&message, Ok(tracked), None, transfer_notice);
                    }
                }
                Err(e) => {
                    self.warn_unrecorded("transfer source removal", &e.to_string());
                }
            }
        }
        self.clear_cached_dependency_snapshot();
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn remove_transfer_source(
        &self,
        transfers_dir: &Path,
        intent: &mut OpenTransfer,
        current_batch_uids: &[String],
        record: &TransferRecord,
        expected_rev: &Revision,
        transfer_notice: &str,
        stop_after_forwarding: bool,
    ) -> Result<SourceRemovalOutcome, AppError> {
        self.require_capability(Capability::TransferOut)?;
        self.check_no_open_prefix_migration()?;
        self.seed_path_hint(&record.uid);
        let current = self.backend.get(record.uid.clone())?;
        let Some(current) = current else {
            if self
                .source_path_still_holds_or_unreadable(intent.source_path.as_deref(), &record.uid)
            {
                let p = intent.source_path.as_deref().unwrap_or("");
                return Err(AppError::Refused(format!(
                    "cannot finish removing {}: source file `{p}` still exists on disk (it may have conflict markers or unreadable metadata) — repair or remove it before finishing",
                    record.from_key
                )));
            }
            self.ensure_no_unreadable_files(&format!("finish removing {}", record.from_key))?;
            self.ensure_transfer_source_committed(
                record,
                intent.source_path.as_deref(),
                transfer_notice,
            )?;
            return Ok(SourceRemovalOutcome::AlreadyRemoved);
        };
        if current.key != record.from_key {
            return Err(AppError::Refused(format!(
                "cannot remove {}: expected {} in `{}`, but found {} for the same UID — refusing to delete it",
                record.from_key, record.from_key, self.project, current.key
            )));
        }
        if revision(&current) != *expected_rev || self.source_text_changed(&record.uid, intent)? {
            return Ok(SourceRemovalOutcome::SourceChanged(Box::new(current)));
        }
        if intent.target_is_remote {
            let batch_set: BTreeSet<TaskUid> = current_batch_uids
                .iter()
                .filter_map(|u| TaskUid::parse(u))
                .collect();
            self.check_cross_machine_links(&[&current], &record.to_project, &batch_set, None)?;
        }
        let path = self.location(&record.uid);
        if let Ok(paths) = &path
            && let Some(first) = paths.first()
            && intent.source_path.as_deref() != Some(first.as_str())
        {
            intent.source_path = Some(first.clone());
            save_open_transfer(transfers_dir, intent)?;
        }
        let begin_paths = path
            .as_ref()
            .cloned()
            .map_err(|e| crate::git::GitError::NoFile(e.to_string()));
        let message = format!(
            "transfer {} -> {}/{}",
            record.from_key, record.to_project, record.to_key
        );
        let cfg = self.backend.load_project()?;
        let write = self.begin_write(&message, begin_paths);
        self.backend.record_transfer(record.clone())?;
        if cfg.has_prefix(&record.from_key.prefix) {
            self.record_high_water(record.from_key.number)?;
        }
        if stop_after_forwarding {
            drop(write);
            return Err(AppError::Refused(
                "transfer stopped at test checkpoint `AfterForwardingRecord`".into(),
            ));
        }
        let delete = || -> Result<(), AppError> {
            Ok(self
                .backend
                .delete(record.uid.clone(), Some(expected_rev.clone()))?)
        };
        let forgot = if self.backend.has_authoritative_snapshots() {
            delete()?;
            self.index.forget(&self.project, &record.uid)
        } else {
            self.index.forget_with(&self.project, &record.uid, delete)?
        };
        if let Err(e) = forgot {
            self.warn(format!(
                "{} was transferred out, but the task list could not be updated: {e}",
                record.from_key
            ));
        }
        let removed = path.and_then(|paths| match paths.iter().find(|p| Path::new(p).exists()) {
            Some(p) => Err(crate::git::GitError::NoFile(format!("{p} is still there"))),
            None => Ok(paths),
        });
        write.record_transfer(&message, removed, None, transfer_notice);
        self.clear_cached_dependency_snapshot();
        Ok(SourceRemovalOutcome::Removed)
    }

    pub fn write_transfer_target_batch(
        &self,
        transfers_dir: &Path,
        plan: &TransferPlan,
        chunk: &[&TaskPlan],
        batch_uids: &[String],
        options: &TransferOptions,
        now: jiff::Timestamp,
    ) -> Result<TargetBatchResult, AppError> {
        self.require_capability(Capability::TransferIn)?;
        self.check_no_open_prefix_migration()?;
        let cfg = self.backend.load_project()?;
        let cfg_toml = cfg.render_toml();
        let mut last_num = self.last_key_number_with_cfg(&cfg)?;

        let mut completed_intents: Vec<OpenTransfer> = Vec::with_capacity(chunk.len());
        let mut written_paths: Vec<String> = Vec::new();
        let mut location_error: Option<crate::git::GitError> = None;
        let mut commit_target_keys: Vec<TaskKey> = Vec::new();
        let mut written_entries: Vec<IndexEntry> = Vec::new();
        let mut written_tasks: Vec<Task> = Vec::new();
        let mut write: Option<crate::write::OpenWrite<'_>> = None;
        let mut newly_written_count: usize = 0;
        let mut batch_failed: Option<TransferFailure> = None;

        for (idx, item) in chunk.iter().enumerate() {
            if options.stop_after == Some(TransferStopPoint::FailAtTargetIndex(idx)) {
                batch_failed = Some(TransferFailure {
                    from_key: item.from_key.clone(),
                    uid: item.uid.clone(),
                    error: format!("simulated target failure at chunk index {idx}"),
                });
                break;
            }

            let existing_intent = match load_open_transfer(transfers_dir, &item.uid) {
                Ok(found) => found,
                Err(err) => {
                    batch_failed = Some(TransferFailure {
                        from_key: item.from_key.clone(),
                        uid: item.uid.clone(),
                        error: err.to_string(),
                    });
                    break;
                }
            };
            let is_resume = existing_intent.is_some();

            let mut intent = match existing_intent {
                Some(mut existing) => {
                    if existing.source_project != plan.from_project
                        || existing.target_project != plan.to_project
                    {
                        batch_failed = Some(TransferFailure {
                            from_key: item.from_key.clone(),
                            uid: item.uid.clone(),
                            error: format!(
                                "{} has an unfinished transfer to `{}` — finish it with `{}`",
                                existing.source_key,
                                existing.target_project,
                                existing.resume_command()
                            ),
                        });
                        break;
                    }
                    if let Err(reason) =
                        check_resume_state_option(&existing, options.state_override.as_deref())
                    {
                        batch_failed = Some(TransferFailure {
                            from_key: item.from_key.clone(),
                            uid: item.uid.clone(),
                            error: reason,
                        });
                        break;
                    }
                    if let Err(reason) = check_resume_priority_option(
                        &existing,
                        options.priority_override.as_deref(),
                    ) {
                        batch_failed = Some(TransferFailure {
                            from_key: item.from_key.clone(),
                            uid: item.uid.clone(),
                            error: reason,
                        });
                        break;
                    }
                    if let Err(reason) =
                        check_resume_with_sub_tasks_option(&existing, options.with_sub_tasks)
                    {
                        batch_failed = Some(TransferFailure {
                            from_key: item.from_key.clone(),
                            uid: item.uid.clone(),
                            error: reason,
                        });
                        break;
                    }
                    if options.drop_fields && !existing.drop_fields {
                        existing.drop_fields = true;
                        if let Err(err) = save_open_transfer(transfers_dir, &existing) {
                            batch_failed = Some(TransferFailure {
                                from_key: item.from_key.clone(),
                                uid: item.uid.clone(),
                                error: err.to_string(),
                            });
                            break;
                        }
                    }
                    existing
                }
                None => {
                    if item.resuming.is_some() {
                        batch_failed = Some(TransferFailure {
                            from_key: item.from_key.clone(),
                            uid: item.uid.clone(),
                            error: format!(
                                "unfinished transfer for {} was finished or cancelled by another command — run again to check its current state",
                                item.from_key
                            ),
                        });
                        break;
                    }
                    if !item.target_priority.is_legacy() {
                        match self.backend.supports_custom_priorities() {
                            Ok(true) => {}
                            Ok(false) => {
                                batch_failed = Some(TransferFailure {
                                    from_key: item.from_key.clone(),
                                    uid: item.uid.clone(),
                                    error: UNSUPPORTED_CUSTOM_PRIORITIES_MESSAGE.into(),
                                });
                                break;
                            }
                            Err(err) => {
                                batch_failed = Some(TransferFailure {
                                    from_key: item.from_key.clone(),
                                    uid: item.uid.clone(),
                                    error: err.to_string(),
                                });
                                break;
                            }
                        }
                    }
                    if item.source_task.parent.is_some() {
                        match self.backend.supports_parent() {
                            Ok(true) => {}
                            Ok(false) => {
                                batch_failed = Some(TransferFailure {
                                    from_key: item.from_key.clone(),
                                    uid: item.uid.clone(),
                                    error: UNSUPPORTED_PARENT_MESSAGE.into(),
                                });
                                break;
                            }
                            Err(err) => {
                                batch_failed = Some(TransferFailure {
                                    from_key: item.from_key.clone(),
                                    uid: item.uid.clone(),
                                    error: err.to_string(),
                                });
                                break;
                            }
                        }
                    }
                    if item.source_text.is_some()
                        && let Err(reason) = self.verify_markdown_transfer_plan(item, &cfg)
                    {
                        batch_failed = Some(TransferFailure {
                            from_key: item.from_key.clone(),
                            uid: item.uid.clone(),
                            error: reason,
                        });
                        break;
                    }
                    let fresh = OpenTransfer {
                        version: INTENT_VERSION,
                        uid: item.uid.as_str().to_string(),
                        source_project: plan.from_project.clone(),
                        source_key: item.from_key.to_string(),
                        source_revision: item.source_revision.as_str().to_string(),
                        target_project: plan.to_project.clone(),
                        target_is_remote: plan.target_is_remote,
                        reserved_key: None,
                        target_key: None,
                        target_written_revision: None,
                        target_written_text_hash: None,
                        target_committed: false,
                        source_path: item.source_path.clone(),
                        source_text_hash: item.source_text_hash.clone(),
                        source_text: item.source_text.clone(),
                        dropped_frontmatter_keys: item.dropped_frontmatter_keys.clone(),
                        stage: TransferStage::Started,
                        state_override: options.state_override.clone(),
                        priority_override: options.priority_override.clone(),
                        drop_fields: options.drop_fields,
                        with_sub_tasks: options.with_sub_tasks,
                        dropped_fields: item
                            .dropped_fields
                            .iter()
                            .map(|m| m.name.clone())
                            .collect(),
                        state_mapped_from: item.state_mapped.then(|| item.source_state.clone()),
                        priority_mapped_from: item
                            .priority_mapped
                            .then(|| item.source_priority.as_str().to_string()),
                        batch_uids: batch_uids.to_vec(),
                        target_task: None,
                        created_at: now.to_string(),
                    };
                    if let Err(err) = save_open_transfer(transfers_dir, &fresh) {
                        batch_failed = Some(TransferFailure {
                            from_key: item.from_key.clone(),
                            uid: item.uid.clone(),
                            error: err.to_string(),
                        });
                        break;
                    }
                    fresh
                }
            };

            let step_res = (|| -> Result<bool, AppError> {
                if intent.stage == TransferStage::Started {
                    let next = self.reserve_next_key(&cfg.prefix, last_num)?;
                    last_num = next;
                    let target_key = TaskKey::new(cfg.prefix.clone(), next);
                    let target_task = build_target_task(
                        &item.source_task,
                        target_key.clone(),
                        item.target_state.clone(),
                        item.target_priority.clone(),
                        item.compatible_fields.clone(),
                        now,
                    );
                    intent.reserved_key = Some(target_key.to_string());
                    intent.target_key = Some(target_key.to_string());
                    intent.target_task = Some(SerializedTask::from_task(&target_task));
                    intent.stage = TransferStage::Reserved;
                    save_open_transfer(transfers_dir, &intent)?;
                }

                if intent.stage == TransferStage::Reserved {
                    let task = intent
                        .target_task
                        .as_ref()
                        .ok_or_else(|| {
                            AppError::Refused("transfer intent is missing target_task".into())
                        })?
                        .to_task()?;
                    let planned_rev = revision(&task);
                    if is_resume {
                        self.seed_path_hint(&task.uid);
                        if let Some(existing) = self.backend.get(task.uid.clone())? {
                            self.ensure_target_key_fits(
                                &existing,
                                &cfg,
                                intent.source_path.as_deref(),
                                "resume transfer",
                            )?;
                            if revision(&existing) != planned_rev {
                                return Err(AppError::Refused(format!(
                                    "existing copy {}/{} does not match the planned transfer for {}/{} (it may be cut off or edited) — source was not deleted; inspect both copies or cancel with `{}`",
                                    self.project,
                                    existing.key,
                                    plan.from_project,
                                    item.from_key,
                                    intent.cancel_command()
                                )));
                            }
                            self.record_high_water(existing.key.number)?;
                            match self.untracked_target_paths(&existing.uid) {
                                Ok(untracked) if !untracked.is_empty() => {
                                    let _ = write.get_or_insert_with(|| {
                                        self.begin_create("transfer in chunk", &existing.uid)
                                    });
                                    written_paths.extend(untracked);
                                    commit_target_keys.push(existing.key.clone());
                                }
                                Ok(_) => {}
                                Err(err) => {
                                    if location_error.is_none() {
                                        location_error = Some(err);
                                    }
                                }
                            }
                            let rel_path = self.relative_entry_path(&existing.uid)?;
                            written_entries.push(IndexEntry {
                                uid: existing.uid.clone(),
                                path: rel_path,
                                revision: revision(&existing),
                                first_seen_ms: now.as_millisecond(),
                            });
                            intent.target_key = Some(existing.key.to_string());
                            if let Some(saved) = &mut intent.target_task {
                                saved.key = existing.key.to_string();
                            }
                            if intent.target_written_revision.is_none() {
                                intent.target_written_revision =
                                    Some(planned_rev.as_str().to_string());
                            }
                            if intent.target_written_text_hash.is_none() {
                                intent.target_written_text_hash =
                                    self.read_task_text(&existing.uid)?.map(|t| text_hash(&t));
                            }
                            intent.stage = TransferStage::Written;
                            save_open_transfer(transfers_dir, &intent)?;
                            written_tasks.push(existing);
                            return Ok(true);
                        }
                        self.ensure_no_unreadable_files("resume transfer")?;
                    } else if self.target_holds_uid_on_disk(&task.uid)? {
                        return Err(AppError::Refused(format!(
                            "task `{}` is already in `{}` — check `{}` before trying again",
                            task.uid.as_str(),
                            self.project,
                            self.project
                        )));
                    }
                    validate_due(&task.due)?;
                    validate_task(&task, &cfg)?;
                    validate_blocked_entry(&cfg, None, &task.state, &task.fields)?;
                    let _ = write
                        .get_or_insert_with(|| self.begin_create("transfer in chunk", &task.uid));
                    if self.backend.supports_raw_markdown()
                        && let Some(raw) = intent.source_text.as_deref()
                    {
                        self.backend.write_transferred_markdown(
                            task.clone(),
                            raw.to_string(),
                            intent.dropped_frontmatter_keys.clone(),
                            intent.state_mapped_from.is_some(),
                            intent.priority_mapped_from.is_some(),
                            None,
                            !is_resume,
                        )?;
                    } else {
                        self.backend.put(
                            task.clone(),
                            None,
                            PutOptions {
                                normalize_due_spelling: true,
                                create_new: !is_resume,
                                ..Default::default()
                            },
                        )?;
                    }
                    let stored = self
                        .backend
                        .get(task.uid.clone())?
                        .ok_or(BackendError::NotFound)?;
                    self.ensure_target_key_fits(
                        &stored,
                        &cfg,
                        intent.source_path.as_deref(),
                        "finish transfer",
                    )?;
                    let stored_rev = revision(&stored);
                    if stored_rev != planned_rev {
                        return Err(AppError::Refused(format!(
                            "written copy {}/{} does not match the planned transfer for {}/{} — source was not deleted",
                            self.project, stored.key, plan.from_project, item.from_key
                        )));
                    }
                    match self.location(&stored.uid) {
                        Ok(paths) => written_paths.extend(paths),
                        Err(err) => {
                            if location_error.is_none() {
                                location_error = Some(err);
                            }
                        }
                    }
                    commit_target_keys.push(stored.key.clone());
                    let rel_path = self.relative_entry_path(&stored.uid)?;
                    written_entries.push(IndexEntry {
                        uid: stored.uid.clone(),
                        path: rel_path,
                        revision: stored_rev.clone(),
                        first_seen_ms: now.as_millisecond(),
                    });
                    intent.target_key = Some(stored.key.to_string());
                    intent.target_task = Some(SerializedTask::from_task(&stored));
                    intent.target_written_revision = Some(stored_rev.as_str().to_string());
                    intent.target_written_text_hash =
                        self.read_task_text(&stored.uid)?.map(|t| text_hash(&t));
                    intent.stage = TransferStage::Written;
                    save_open_transfer(transfers_dir, &intent)?;
                    written_tasks.push(stored);
                    return Ok(true);
                }

                if intent.stage == TransferStage::Written {
                    self.seed_path_hint(&item.uid);
                    let Some(existing) = self.backend.get(item.uid.clone())? else {
                        let target_key_display = intent.target_key.as_deref().unwrap_or("?");
                        return Err(AppError::Refused(format!(
                            "{} has an open transfer to `{}` ({target_key_display}), but its copy in `{}` is missing — source was not deleted; cancel with `{}`",
                            item.from_key,
                            self.project,
                            self.project,
                            intent.cancel_command()
                        )));
                    };
                    self.ensure_target_key_fits(
                        &existing,
                        &cfg,
                        intent.source_path.as_deref(),
                        "resume transfer",
                    )?;
                    self.record_high_water(existing.key.number)?;
                    match self.untracked_target_paths(&existing.uid) {
                        Ok(untracked) if !untracked.is_empty() => {
                            let _ = write.get_or_insert_with(|| {
                                self.begin_create("transfer in chunk", &existing.uid)
                            });
                            written_paths.extend(untracked);
                            commit_target_keys.push(existing.key.clone());
                        }
                        Ok(_) => {}
                        Err(err) => {
                            if location_error.is_none() {
                                location_error = Some(err);
                            }
                        }
                    }
                    let rel_path = self.relative_entry_path(&existing.uid)?;
                    written_entries.push(IndexEntry {
                        uid: existing.uid.clone(),
                        path: rel_path,
                        revision: revision(&existing),
                        first_seen_ms: now.as_millisecond(),
                    });
                    written_tasks.push(existing);
                }
                Ok(false)
            })();

            match step_res {
                Ok(wrote_new) => {
                    if wrote_new {
                        newly_written_count += 1;
                    }
                    completed_intents.push(intent);
                    if let Some(TransferStopPoint::MidChunkTarget(stop_at)) = options.stop_after
                        && newly_written_count == stop_at
                    {
                        return Err(AppError::Refused(format!(
                            "transfer stopped at test checkpoint `MidChunkTarget({stop_at})`"
                        )));
                    }
                }
                Err(err) => {
                    batch_failed = Some(TransferFailure {
                        from_key: item.from_key.clone(),
                        uid: item.uid.clone(),
                        error: err.to_string(),
                    });
                    break;
                }
            }
        }

        if let Some(open_write) = write {
            if let Some(err) = location_error {
                open_write.record_transfer("transfer in chunk", Err(err), None, "");
            } else if !written_paths.is_empty() {
                let message = format!(
                    "transfer in {} from {}",
                    format_key_list(&commit_target_keys),
                    plan.from_project
                );
                let notice = reverse_transfer_notice(
                    "target",
                    &plan.from_project,
                    &plan.to_project,
                    &commit_target_keys,
                );
                open_write.record_transfer(&message, Ok(written_paths), None, &notice);
            }
        } else if let Some(err) = location_error {
            self.warn_unrecorded("transfer target write", &err.to_string());
        }
        for intent in &mut completed_intents {
            if intent.stage == TransferStage::Written {
                intent.target_committed = true;
            }
        }
        if !written_entries.is_empty()
            && let Err(e) = (|| -> Result<(), AppError> {
                self.index.apply_upsert(&self.project, &written_entries)?;
                self.index
                    .cache_upsert_tasks(&self.project, &written_tasks)?;
                self.index.cache_project_config(&self.project, &cfg_toml)?;
                Ok(())
            })()
        {
            self.warn(format!(
                "tasks were transferred in, but the task list could not be updated: {e}"
            ));
        }
        self.clear_cached_dependency_snapshot();
        Ok(TargetBatchResult {
            intents: completed_intents,
            failed: batch_failed,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn remove_transfer_source_batch(
        &self,
        transfers_dir: &Path,
        from_project: &str,
        to_project: &str,
        chunk: &[&TaskPlan],
        intents: &mut [OpenTransfer],
        options: &TransferOptions,
        now: jiff::Timestamp,
    ) -> Result<SourceBatchResult, AppError> {
        self.require_capability(Capability::TransferOut)?;
        self.check_no_open_prefix_migration()?;
        let cfg = self.backend.load_project()?;
        let mut outcomes: Vec<Option<SourceRemovalOutcome>> = vec![None; chunk.len()];
        struct ReadyRemoval {
            idx: usize,
            record: TransferRecord,
            expected_rev: Revision,
            path: Result<Vec<String>, crate::git::GitError>,
        }
        let mut ready: Vec<ReadyRemoval> = Vec::new();
        let mut already_deleted_candidates: Vec<(TaskKey, TaskKey, String)> = Vec::new();
        let mut source_failed: Option<TransferFailure> = None;

        for (idx, (item, intent)) in chunk.iter().zip(intents.iter_mut()).enumerate() {
            let target_key_str = intent
                .target_key
                .as_deref()
                .ok_or_else(|| AppError::Refused("transfer intent is missing target_key".into()))?;
            let target_key = TaskKey::parse(target_key_str).ok_or_else(|| {
                AppError::Refused(format!("invalid target_key `{target_key_str}`"))
            })?;
            let record = TransferRecord {
                from_key: item.from_key.clone(),
                uid: item.uid.clone(),
                to_project: to_project.to_string(),
                to_key: target_key.clone(),
                transferred_at: now,
            };
            if intent.stage == TransferStage::SourceRemoved {
                self.backend.record_transfer(record.clone())?;
                if cfg.has_prefix(&record.from_key.prefix) {
                    self.record_high_water(record.from_key.number)?;
                }
                let _ = self.index.forget(&self.project, &record.uid);
                if let Some(p) = &intent.source_path {
                    already_deleted_candidates.push((record.from_key, target_key, p.clone()));
                }
                outcomes[idx] = Some(SourceRemovalOutcome::AlreadyRemoved);
                continue;
            }
            let expected_rev = Revision::from_raw(intent.source_revision.clone());
            self.seed_path_hint(&record.uid);
            match self.backend.get(record.uid.clone())? {
                None => {
                    if self.source_path_still_holds_or_unreadable(
                        intent.source_path.as_deref(),
                        &record.uid,
                    ) {
                        let p = intent.source_path.as_deref().unwrap_or("");
                        source_failed = Some(TransferFailure {
                            from_key: record.from_key.clone(),
                            uid: record.uid,
                            error: format!(
                                "cannot finish removing {}: source file `{p}` still exists on disk (it may have conflict markers or unreadable metadata) — repair or remove it before finishing",
                                record.from_key
                            ),
                        });
                        break;
                    }
                    if let Err(err) = self
                        .ensure_no_unreadable_files(&format!("finish removing {}", record.from_key))
                    {
                        source_failed = Some(TransferFailure {
                            from_key: record.from_key,
                            uid: record.uid,
                            error: err.to_string(),
                        });
                        break;
                    }
                    self.backend.record_transfer(record.clone())?;
                    if cfg.has_prefix(&record.from_key.prefix) {
                        self.record_high_water(record.from_key.number)?;
                    }
                    let _ = self.index.forget(&self.project, &record.uid);
                    if let Some(p) = &intent.source_path {
                        already_deleted_candidates.push((record.from_key, target_key, p.clone()));
                    }
                    outcomes[idx] = Some(SourceRemovalOutcome::AlreadyRemoved);
                }
                Some(current) if current.key != record.from_key => {
                    source_failed = Some(TransferFailure {
                        from_key: record.from_key.clone(),
                        uid: record.uid,
                        error: format!(
                            "cannot remove {}: expected {} in `{}`, but found {} for the same UID — refusing to delete it",
                            record.from_key, record.from_key, self.project, current.key
                        ),
                    });
                    break;
                }
                Some(current)
                    if revision(&current) != expected_rev
                        || self.source_text_changed(&record.uid, intent)? =>
                {
                    outcomes[idx] = Some(SourceRemovalOutcome::SourceChanged(Box::new(current)));
                }
                Some(_) => {
                    let path = self.location(&record.uid);
                    if let Ok(paths) = &path
                        && let Some(first) = paths.first()
                        && intent.source_path.as_deref() != Some(first.as_str())
                    {
                        intent.source_path = Some(first.clone());
                        save_open_transfer(transfers_dir, intent)?;
                    }
                    ready.push(ReadyRemoval {
                        idx,
                        record,
                        expected_rev,
                        path,
                    });
                }
            }
        }

        let candidate_paths: Vec<String> = already_deleted_candidates
            .iter()
            .map(|(_, _, p)| p.clone())
            .collect();
        let tracked_deleted_set: BTreeSet<String> = match &self.git {
            Some(g) if !candidate_paths.is_empty() => match g.tracked_in_head(&candidate_paths) {
                Ok(paths) => paths
                    .into_iter()
                    .filter(|p| !Path::new(p).exists())
                    .collect(),
                Err(e) => {
                    self.warn_unrecorded("transfer source removal", &e.to_string());
                    BTreeSet::new()
                }
            },
            _ => BTreeSet::new(),
        };

        if !ready.is_empty() || !tracked_deleted_set.is_empty() {
            let snapshot_paths: Result<Vec<String>, crate::git::GitError> = ready
                .iter()
                .map(|r| {
                    r.path
                        .as_ref()
                        .cloned()
                        .map_err(|e| crate::git::GitError::NoFile(e.to_string()))
                })
                .collect::<Result<Vec<_>, _>>()
                .map(|lists| lists.concat());
            let max_from_num = ready
                .iter()
                .filter(|r| cfg.has_prefix(&r.record.from_key.prefix))
                .map(|r| r.record.from_key.number)
                .max()
                .unwrap_or(0);
            if max_from_num > 0 {
                self.record_high_water(max_from_num)?;
            }
            let write = self.begin_transfer_write("transfer out chunk", snapshot_paths);
            let mut removed_paths: Vec<String> = Vec::new();
            let mut commit_source_keys: Vec<TaskKey> = Vec::new();
            let mut commit_target_keys: Vec<TaskKey> = Vec::new();
            let mut deleted_count: usize = 0;

            for (from_key, to_key, path) in already_deleted_candidates {
                if tracked_deleted_set.contains(&path) {
                    removed_paths.push(path);
                    commit_source_keys.push(from_key);
                    commit_target_keys.push(to_key);
                }
            }

            for ReadyRemoval {
                idx,
                record,
                expected_rev,
                path,
            } in ready
            {
                if self.source_text_changed(&record.uid, &intents[idx])?
                    && let Some(current) = self.backend.get(record.uid.clone())?
                {
                    outcomes[idx] = Some(SourceRemovalOutcome::SourceChanged(Box::new(current)));
                    continue;
                }
                let step = (|| -> Result<(), AppError> {
                    self.backend.record_transfer(record.clone())?;
                    let delete = || -> Result<(), AppError> {
                        Ok(self
                            .backend
                            .delete(record.uid.clone(), Some(expected_rev.clone()))?)
                    };
                    let forgot = if self.backend.has_authoritative_snapshots() {
                        delete()?;
                        self.index.forget(&self.project, &record.uid)
                    } else {
                        self.index.forget_with(&self.project, &record.uid, delete)?
                    };
                    if let Err(e) = forgot {
                        self.warn(format!(
                            "{} was transferred out, but the task list could not be updated: {e}",
                            record.from_key
                        ));
                    }
                    Ok(())
                })();
                match step {
                    Ok(()) => {
                        if let Ok(paths) = path {
                            removed_paths.extend(paths);
                        }
                        commit_source_keys.push(record.from_key.clone());
                        commit_target_keys.push(record.to_key.clone());
                        intents[idx].stage = TransferStage::SourceRemoved;
                        save_open_transfer(transfers_dir, &intents[idx])?;
                        outcomes[idx] = Some(SourceRemovalOutcome::Removed);
                        deleted_count += 1;
                        if let Some(TransferStopPoint::MidChunkSource(stop_at)) = options.stop_after
                            && deleted_count == stop_at
                        {
                            return Err(AppError::Refused(format!(
                                "transfer stopped at test checkpoint `MidChunkSource({stop_at})`"
                            )));
                        }
                    }
                    Err(err) => {
                        source_failed = Some(TransferFailure {
                            from_key: record.from_key,
                            uid: record.uid,
                            error: err.to_string(),
                        });
                        break;
                    }
                }
            }
            if !removed_paths.is_empty() {
                let message = format!(
                    "transfer {} -> {to_project}",
                    format_key_list(&commit_source_keys)
                );
                let notice = reverse_transfer_notice(
                    "source",
                    from_project,
                    to_project,
                    &commit_target_keys,
                );
                let checked = match removed_paths.iter().find(|p| Path::new(p).exists()) {
                    Some(p) => Err(crate::git::GitError::NoFile(format!("{p} is still there"))),
                    None => Ok(removed_paths),
                };
                write.record_transfer(&message, checked, None, &notice);
            }
            self.clear_cached_dependency_snapshot();
        }

        Ok(SourceBatchResult {
            outcomes,
            failed: source_failed,
        })
    }

    fn ensure_no_unreadable_files(&self, action: &str) -> Result<(), AppError> {
        if self.backend.has_authoritative_snapshots() {
            return Ok(());
        }
        if let ChangeSet::Snapshot { snapshot, .. } = self.backend.scan(None)?
            && !snapshot.complete
        {
            let mut paths: Vec<String> = snapshot
                .unreadable
                .into_iter()
                .chain(snapshot.unmaterialised)
                .collect();
            paths.sort();
            paths.dedup();
            let detail = if paths.is_empty() {
                String::new()
            } else {
                format!(" ({})", paths.join(", "))
            };
            return Err(AppError::Refused(format!(
                "cannot {action}: project `{}` has unreadable or unmaterialised files{detail}",
                self.project
            )));
        }
        Ok(())
    }

    fn target_holds_uid_on_disk(&self, uid: &TaskUid) -> Result<bool, AppError> {
        if self.backend.has_authoritative_snapshots() {
            return Ok(self.backend.get(uid.clone())?.is_some());
        }
        if let Some(rel) = self.index.entry_path(&self.project, uid)? {
            self.backend.hint_path(uid.clone(), rel);
            return Ok(self.backend.get(uid.clone())?.is_some());
        }
        Ok(false)
    }

    pub fn cancel_transfer_target(
        &self,
        uid: &TaskUid,
        expected_rev: Option<&Revision>,
        expected_key: Option<&TaskKey>,
        expected_text_hash: Option<&str>,
        source_path: Option<&str>,
        transfer_notice: &str,
    ) -> Result<bool, AppError> {
        self.require_capability(Capability::Delete)?;
        self.check_no_open_prefix_migration()?;
        if self.backend.is_remote() {
            let Some(expected) = expected_rev else {
                return Err(AppError::Refused(format!(
                    "cannot cancel transfer: missing written revision for `{}`",
                    self.project
                )));
            };
            return match self.backend.delete_with_expected_key(
                uid.clone(),
                Some(expected.clone()),
                expected_key.cloned(),
            ) {
                Ok(()) => {
                    let _ = self.index.forget(&self.project, uid);
                    self.clear_cached_dependency_snapshot();
                    Ok(true)
                }
                Err(BackendError::NotFound) => {
                    let _ = self.index.forget(&self.project, uid);
                    self.clear_cached_dependency_snapshot();
                    Ok(false)
                }
                Err(BackendError::RevisionMismatch) => Err(AppError::Refused(format!(
                    "cannot cancel transfer: the copy in `{}` was changed after the transfer wrote it",
                    self.project
                ))),
                Err(err) => Err(err.into()),
            };
        }
        let cfg = self.backend.load_project()?;
        self.seed_path_hint(uid);
        let Some(current) = self.backend.get(uid.clone())? else {
            self.ensure_no_unreadable_files("cancel transfer")?;
            return Ok(false);
        };
        self.ensure_target_key_fits(&current, &cfg, source_path, "cancel transfer")?;
        let text_changed = if let Some(exp_hash) = expected_text_hash {
            self.read_task_text(uid)?
                .as_deref()
                .map(text_hash)
                .as_deref()
                != Some(exp_hash)
        } else {
            false
        };
        if text_changed || expected_rev.is_some_and(|expected| &revision(&current) != expected) {
            return Err(AppError::Refused(format!(
                "cannot cancel transfer: {}/{} was changed after the transfer wrote it",
                self.project, current.key
            )));
        }
        let path = self.location(uid);
        let begin_paths = path
            .as_ref()
            .cloned()
            .map_err(|e| crate::git::GitError::NoFile(e.to_string()));
        let message = format!("cancel transfer {}", current.key);
        let write = self.begin_write(&message, begin_paths);
        let expected_for_del = revision(&current);
        let delete = || -> Result<(), AppError> {
            Ok(self.backend.delete(uid.clone(), Some(expected_for_del))?)
        };
        let forgot = if self.backend.has_authoritative_snapshots() {
            delete()?;
            self.index.forget(&self.project, uid)
        } else {
            self.index.forget_with(&self.project, uid, delete)?
        };
        if let Err(e) = forgot {
            self.warn(format!(
                "{} was removed on cancel, but the task list could not be updated: {e}",
                current.key
            ));
        }
        let removed = path.and_then(|paths| match paths.iter().find(|p| Path::new(p).exists()) {
            Some(p) => Err(crate::git::GitError::NoFile(format!("{p} is still there"))),
            None => Ok(paths),
        });
        write.record_transfer(&message, removed, None, transfer_notice);
        self.clear_cached_dependency_snapshot();
        Ok(true)
    }

    pub fn resolve_transferred_key(
        &self,
        key: &TaskKey,
    ) -> Result<Option<ResolvedTransfer>, AppError> {
        let alias = self.resolve_key_alias(key)?;
        if self.backend.is_remote() {
            if let Some(lookup) = self.backend.lookup_remote_transfer(key)? {
                return Ok(Some(
                    self.resolved_from_remote_lookup(&self.project, lookup),
                ));
            }
            if let Some(canonical) = &alias
                && let Some(lookup) = self.backend.lookup_remote_transfer(canonical)?
            {
                return Ok(Some(
                    self.resolved_from_remote_lookup(&self.project, lookup),
                ));
            }
            return Ok(None);
        }
        let transfers = self.backend.list_transfers()?;
        let matches_key = |candidate: &TaskKey| {
            candidate == key
                || alias
                    .as_ref()
                    .is_some_and(|canonical| candidate == canonical)
        };
        if let Some(first) = transfers
            .records
            .iter()
            .find(|r| r.from_key == *key)
            .or_else(|| transfers.records.iter().find(|r| matches_key(&r.from_key)))
            .cloned()
        {
            return Ok(Some(self.follow_transfer_record(first)?));
        }
        if let Some((path, reason)) = transfers.malformed.into_iter().find(|(path, _)| {
            Path::new(path)
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(TaskKey::parse)
                .is_some_and(|parsed| matches_key(&parsed))
        }) {
            return Err(AppError::Refused(format!(
                "forwarding record for {key} ({path}) is damaged or unreadable: {reason}"
            )));
        }
        Ok(None)
    }

    pub(crate) fn resolved_from_remote_lookup(
        &self,
        from_project: &str,
        lookup: RemoteTransferLookup,
    ) -> ResolvedTransfer {
        let authority = match self.foreign_reader.as_ref().and_then(|r| r.source_name()) {
            Some(src) => DependencyAuthority::Source(src.to_string()),
            None => DependencyAuthority::Local,
        };
        self.resolved_from_remote_lookup_in(from_project, &authority, lookup)
    }

    pub(crate) fn resolved_from_remote_lookup_in(
        &self,
        from_project: &str,
        authority: &DependencyAuthority,
        lookup: RemoteTransferLookup,
    ) -> ResolvedTransfer {
        let source_name = authority.source_name();
        let from_standalone_remote = source_name.is_none();
        let qualify = |proj: String| -> String {
            match source_name {
                Some(src) if !proj.contains('/') => format!("{src}/{proj}"),
                _ => proj,
            }
        };
        let is_allowed = |qualified: &str| -> bool {
            self.foreign_reader.as_ref().is_none_or(|r| {
                if r.source_name().is_some() {
                    r.is_allowed_in_source(qualified)
                } else {
                    r.is_allowed_in_authority(authority, qualified)
                }
            })
        };
        let map_hops = |hops: Vec<(String, TaskKey)>| -> Vec<TransferHop> {
            hops.into_iter()
                .map(|(p, key)| TransferHop {
                    project: qualify(p),
                    key,
                })
                .filter(|h| is_allowed(&h.project))
                .collect()
        };
        match lookup {
            RemoteTransferLookup::Live {
                uid,
                from_key,
                project,
                key,
                task,
                hops,
            } => {
                let qualified = qualify(project);
                if !is_allowed(&qualified) {
                    return ResolvedTransfer {
                        from_project: from_project.to_string(),
                        from_key,
                        uid,
                        hops: Vec::new(),
                        destination: TransferDestination::Hidden,
                        from_standalone_remote,
                    };
                }
                ResolvedTransfer {
                    from_project: from_project.to_string(),
                    from_key,
                    uid,
                    hops: map_hops(hops),
                    destination: TransferDestination::Live {
                        project: qualified,
                        key,
                        task,
                    },
                    from_standalone_remote,
                }
            }
            RemoteTransferLookup::Hidden { uid, from_key } => ResolvedTransfer {
                from_project: from_project.to_string(),
                from_key,
                uid,
                hops: Vec::new(),
                destination: TransferDestination::Hidden,
                from_standalone_remote,
            },
            RemoteTransferLookup::Deleted {
                uid,
                from_key,
                project,
                key,
                hops,
            } => {
                let qualified = qualify(project);
                if !is_allowed(&qualified) {
                    return ResolvedTransfer {
                        from_project: from_project.to_string(),
                        from_key,
                        uid,
                        hops: Vec::new(),
                        destination: TransferDestination::Hidden,
                        from_standalone_remote,
                    };
                }
                ResolvedTransfer {
                    from_project: from_project.to_string(),
                    from_key,
                    uid,
                    hops: map_hops(hops),
                    destination: TransferDestination::DeletedAt {
                        project: qualified,
                        key,
                    },
                    from_standalone_remote,
                }
            }
            RemoteTransferLookup::Unreadable {
                uid,
                from_key,
                project,
                key,
                reason,
                hops,
            } => {
                let qualified = qualify(project);
                if !is_allowed(&qualified) {
                    return ResolvedTransfer {
                        from_project: from_project.to_string(),
                        from_key,
                        uid,
                        hops: Vec::new(),
                        destination: TransferDestination::Hidden,
                        from_standalone_remote,
                    };
                }
                ResolvedTransfer {
                    from_project: from_project.to_string(),
                    from_key,
                    uid,
                    hops: map_hops(hops),
                    destination: TransferDestination::Unreadable {
                        project: qualified,
                        key,
                        reason,
                    },
                    from_standalone_remote,
                }
            }
            RemoteTransferLookup::RecordedOnly {
                uid,
                from_key,
                project,
                key,
                hops,
            } => {
                let qualified = qualify(project);
                if !is_allowed(&qualified) {
                    return ResolvedTransfer {
                        from_project: from_project.to_string(),
                        from_key,
                        uid,
                        hops: Vec::new(),
                        destination: TransferDestination::Hidden,
                        from_standalone_remote,
                    };
                }
                ResolvedTransfer {
                    from_project: from_project.to_string(),
                    from_key,
                    uid,
                    hops: map_hops(hops),
                    destination: TransferDestination::RecordedOnly {
                        project: qualified,
                        key,
                    },
                    from_standalone_remote,
                }
            }
        }
    }

    pub fn resolve_transferred_number(
        &self,
        number: u32,
    ) -> Result<Option<ResolvedTransfer>, AppError> {
        let cfg = self.backend.load_project()?;
        for prefix in cfg.all_prefixes() {
            let key = TaskKey::new(prefix.to_string(), number);
            if let Some(resolved) = self.resolve_transferred_key(&key)? {
                return Ok(Some(resolved));
            }
        }
        Ok(None)
    }

    pub(crate) fn follow_transfer_record(
        &self,
        first: TransferRecord,
    ) -> Result<ResolvedTransfer, AppError> {
        let uid = first.uid.clone();
        let from_key = first.from_key.clone();
        let mut hops = vec![TransferHop {
            project: first.to_project.clone(),
            key: first.to_key.clone(),
        }];
        let mut visited: BTreeSet<(String, TaskKey)> = BTreeSet::new();
        visited.insert((self.project.clone(), from_key.clone()));

        let others = match &self.foreign_reader {
            Some(reader) => reader.other_projects()?,
            None => Vec::new(),
        };

        for _ in 0..MAX_TRANSFER_HOPS {
            let (cur_proj, cur_key) = {
                let last = hops.last().expect("hops is non-empty");
                (last.project.clone(), last.key.clone())
            };
            if !visited.insert((cur_proj.clone(), cur_key.clone())) {
                return Ok(ResolvedTransfer {
                    from_project: self.project.clone(),
                    from_key,
                    uid,
                    hops,
                    destination: TransferDestination::RecordedOnly {
                        project: cur_proj,
                        key: cur_key,
                    },
                    from_standalone_remote: false,
                });
            }

            if cur_proj == self.project {
                self.seed_path_hint(&uid);
                if let Some(live) = self.backend.get(uid.clone())? {
                    return Ok(ResolvedTransfer {
                        from_project: self.project.clone(),
                        from_key,
                        uid,
                        hops,
                        destination: TransferDestination::Live {
                            project: self.project.clone(),
                            key: live.key.clone(),
                            task: Box::new(live),
                        },
                        from_standalone_remote: false,
                    });
                }
                let own_transfers = self.backend.list_transfers()?;
                if let Some(next) = find_next_hop(&own_transfers.records, &cur_key, &uid) {
                    hops.push(TransferHop {
                        project: next.to_project,
                        key: next.to_key,
                    });
                    continue;
                }
                if let Some(found) = self.search_uid_across_local(&uid, &others, &visited)? {
                    return Ok(ResolvedTransfer {
                        from_project: self.project.clone(),
                        from_key,
                        uid,
                        hops,
                        destination: found,
                        from_standalone_remote: false,
                    });
                }
                return Ok(ResolvedTransfer {
                    from_project: self.project.clone(),
                    from_key,
                    uid,
                    hops,
                    destination: TransferDestination::DeletedAt {
                        project: cur_proj,
                        key: cur_key,
                    },
                    from_standalone_remote: false,
                });
            }

            let Some(reader) = &self.foreign_reader else {
                return Ok(ResolvedTransfer {
                    from_project: self.project.clone(),
                    from_key,
                    uid,
                    hops,
                    destination: TransferDestination::RecordedOnly {
                        project: cur_proj,
                        key: cur_key,
                    },
                    from_standalone_remote: false,
                });
            };

            match others.iter().find(|info| info.id == cur_proj) {
                Some(info) if !info.is_local => {
                    return Ok(ResolvedTransfer {
                        from_project: self.project.clone(),
                        from_key,
                        uid,
                        hops,
                        destination: TransferDestination::Remote {
                            project: info.id.clone(),
                            key: cur_key,
                        },
                        from_standalone_remote: false,
                    });
                }
                Some(info) => match reader.read_project_fresh(&info.id) {
                    Ok(snap) => {
                        if !snap.complete {
                            return Ok(ResolvedTransfer {
                                from_project: self.project.clone(),
                                from_key,
                                uid,
                                hops,
                                destination: TransferDestination::Unreadable {
                                    project: info.id.clone(),
                                    key: cur_key,
                                    reason: format!(
                                        "project `{}` has incomplete files{}",
                                        info.id,
                                        snap.incomplete_suffix()
                                    ),
                                },
                                from_standalone_remote: false,
                            });
                        }
                        if let Some(live) = snap.tasks.into_iter().find(|t| t.uid == uid) {
                            return Ok(ResolvedTransfer {
                                from_project: self.project.clone(),
                                from_key,
                                uid,
                                hops,
                                destination: TransferDestination::Live {
                                    project: info.id.clone(),
                                    key: live.key.clone(),
                                    task: Box::new(live),
                                },
                                from_standalone_remote: false,
                            });
                        }
                        if let Some(next) = find_next_hop(&snap.transfers, &cur_key, &uid) {
                            hops.push(TransferHop {
                                project: next.to_project,
                                key: next.to_key,
                            });
                            continue;
                        }
                        if let Some(found) =
                            self.search_uid_across_local(&uid, &others, &visited)?
                        {
                            return Ok(ResolvedTransfer {
                                from_project: self.project.clone(),
                                from_key,
                                uid,
                                hops,
                                destination: found,
                                from_standalone_remote: false,
                            });
                        }
                        return Ok(ResolvedTransfer {
                            from_project: self.project.clone(),
                            from_key,
                            uid,
                            hops,
                            destination: TransferDestination::DeletedAt {
                                project: info.id.clone(),
                                key: cur_key,
                            },
                            from_standalone_remote: false,
                        });
                    }
                    Err(e) => {
                        return Ok(ResolvedTransfer {
                            from_project: self.project.clone(),
                            from_key,
                            uid,
                            hops,
                            destination: TransferDestination::Unreadable {
                                project: info.id.clone(),
                                key: cur_key,
                                reason: e.to_string(),
                            },
                            from_standalone_remote: false,
                        });
                    }
                },
                None => {
                    if reader.is_remote_project(&cur_proj) {
                        return Ok(ResolvedTransfer {
                            from_project: self.project.clone(),
                            from_key,
                            uid,
                            hops,
                            destination: TransferDestination::Remote {
                                project: cur_proj,
                                key: cur_key,
                            },
                            from_standalone_remote: false,
                        });
                    }
                    // Project IDs can differ across synced machines; fall back to a local UID scan.
                    if let Some(found) = self.search_uid_across_local(&uid, &others, &visited)? {
                        return Ok(ResolvedTransfer {
                            from_project: self.project.clone(),
                            from_key,
                            uid,
                            hops,
                            destination: found,
                            from_standalone_remote: false,
                        });
                    }
                    return Ok(ResolvedTransfer {
                        from_project: self.project.clone(),
                        from_key,
                        uid,
                        hops,
                        destination: TransferDestination::RecordedOnly {
                            project: cur_proj,
                            key: cur_key,
                        },
                        from_standalone_remote: false,
                    });
                }
            }
        }

        let last = hops.last().expect("hops is non-empty");
        Ok(ResolvedTransfer {
            from_project: self.project.clone(),
            from_key,
            uid,
            hops: hops.clone(),
            destination: TransferDestination::RecordedOnly {
                project: last.project.clone(),
                key: last.key.clone(),
            },
            from_standalone_remote: false,
        })
    }

    fn search_uid_across_local(
        &self,
        uid: &TaskUid,
        others: &[crate::ForeignProjectInfo],
        visited: &BTreeSet<(String, TaskKey)>,
    ) -> Result<Option<TransferDestination>, AppError> {
        let Some(reader) = &self.foreign_reader else {
            return Ok(None);
        };
        let already_checked: BTreeSet<&str> = visited.iter().map(|(p, _)| p.as_str()).collect();
        let hinted = self
            .index
            .other_project_uids(&self.project)?
            .remove(uid.as_str())
            .unwrap_or_default();
        let mut order: Vec<&str> = Vec::new();
        for h in &hinted {
            if !already_checked.contains(h.as_str())
                && others.iter().any(|p| p.is_local && p.id == *h)
                && !order.contains(&h.as_str())
            {
                order.push(h.as_str());
            }
        }
        for info in others {
            if info.is_local
                && info.id != self.project
                && !already_checked.contains(info.id.as_str())
                && !order.contains(&info.id.as_str())
            {
                order.push(info.id.as_str());
            }
        }
        for project_id in order {
            if let Ok(snap) = reader.read_project_fresh(project_id)
                && snap.complete
                && let Some(live) = snap.tasks.into_iter().find(|t| t.uid == *uid)
            {
                return Ok(Some(TransferDestination::Live {
                    project: project_id.to_string(),
                    key: live.key.clone(),
                    task: Box::new(live),
                }));
            }
        }
        Ok(None)
    }

    pub fn check_all_other_local_projects_readable(
        &self,
        moving_uids: &BTreeSet<TaskUid>,
        target_project: &str,
        allow_duplicate_in_target: &BTreeSet<TaskUid>,
    ) -> Result<(), AppError> {
        let Some(reader) = &self.foreign_reader else {
            return Ok(());
        };
        for info in reader.other_projects()? {
            if !info.is_local || info.id == self.project {
                continue;
            }
            let snap = reader.read_project_fresh(&info.id).map_err(|e| {
                AppError::Refused(format!(
                    "cannot transfer while project `{}` cannot be read: {e}",
                    info.id
                ))
            })?;
            if !snap.complete {
                return Err(AppError::Refused(format!(
                    "cannot transfer while project `{}` has incomplete files{}",
                    info.id,
                    snap.incomplete_suffix()
                )));
            }
            for t in &snap.tasks {
                if moving_uids.contains(&t.uid) {
                    if info.id == target_project && allow_duplicate_in_target.contains(&t.uid) {
                        continue;
                    }
                    return Err(AppError::Refused(format!(
                        "cannot transfer {}: task UID already exists in `{}` as {}",
                        t.uid.as_str(),
                        info.id,
                        t.key
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn check_cross_machine_links(
        &self,
        moving: &[&Task],
        to_project: &str,
        extra_allowed_uids: &BTreeSet<TaskUid>,
        remote_known_uids: Option<&BTreeSet<TaskUid>>,
    ) -> Result<(), AppError> {
        if moving.is_empty() {
            return Ok(());
        }
        let snapshot = self.dependency_snapshot()?;
        if !snapshot.complete {
            return Err(AppError::Refused(format!(
                "cannot check links for transfer from an incomplete project snapshot{}",
                snapshot.incomplete_suffix()
            )));
        }

        let moving_map: BTreeMap<TaskUid, &TaskKey> =
            moving.iter().map(|t| (t.uid.clone(), &t.key)).collect();
        let mut allowed_moving: BTreeSet<TaskUid> = moving_map.keys().cloned().collect();
        allowed_moving.extend(extra_allowed_uids.iter().cloned());

        let mut staying_labels: BTreeMap<TaskUid, String> = BTreeMap::new();
        let mut staying_refs: Vec<(String, Vec<String>)> = Vec::new();
        let mut staying_parents: Vec<(String, TaskUid)> = Vec::new();
        let live_uids: BTreeSet<&str> = snapshot.tasks.iter().map(|t| t.uid.as_str()).collect();
        for task in &snapshot.tasks {
            if !allowed_moving.contains(&task.uid) {
                staying_labels.insert(task.uid.clone(), task.key.to_string());
                if !task.depends_on.is_empty() {
                    staying_refs.push((task.key.to_string(), task.depends_on.clone()));
                }
                if let Some(parent) = &task.parent {
                    staying_parents.push((task.key.to_string(), parent.clone()));
                }
            }
        }
        for summary in &snapshot.cached {
            if live_uids.contains(summary.uid.as_str()) {
                continue;
            }
            if let Some(uid) = TaskUid::parse(&summary.uid)
                && !allowed_moving.contains(&uid)
            {
                staying_labels.insert(uid, summary.key.to_string());
                if !summary.depends_on.is_empty() {
                    staying_refs.push((summary.key.to_string(), summary.depends_on.clone()));
                }
                if let Some(parent) = &summary.parent {
                    staying_parents.push((summary.key.to_string(), parent.clone()));
                }
            }
        }
        for (path, links) in &snapshot.unidentified {
            if !links.is_empty() {
                staying_refs.push((path.clone(), links.clone()));
            }
        }
        for (path, parent) in &snapshot.unidentified_parents {
            staying_parents.push((path.clone(), parent.clone()));
        }

        if let Some(reader) = &self.foreign_reader {
            for info in reader.other_projects()? {
                if !info.is_local || info.id == self.project {
                    continue;
                }
                let snap = reader.read_project_fresh(&info.id).map_err(|e| {
                    AppError::Refused(format!(
                        "cannot check links for transfer while project `{}` cannot be read: {e}",
                        info.id
                    ))
                })?;
                if !snap.complete {
                    return Err(AppError::Refused(format!(
                        "cannot check links for transfer while project `{}` has incomplete files{}",
                        info.id,
                        snap.incomplete_suffix()
                    )));
                }
                let foreign_live: BTreeSet<&str> =
                    snap.tasks.iter().map(|t| t.uid.as_str()).collect();
                for task in &snap.tasks {
                    if !allowed_moving.contains(&task.uid) {
                        let label = format!("{}/{}", info.id, task.key);
                        staying_labels.insert(task.uid.clone(), label.clone());
                        if !task.depends_on.is_empty() {
                            staying_refs.push((label.clone(), task.depends_on.clone()));
                        }
                        if let Some(parent) = &task.parent {
                            staying_parents.push((label, parent.clone()));
                        }
                    }
                }
                for summary in self.index.list_tasks(&info.id, true, &[])? {
                    if foreign_live.contains(summary.uid.as_str()) {
                        continue;
                    }
                    if let Some(uid) = TaskUid::parse(&summary.uid)
                        && !allowed_moving.contains(&uid)
                    {
                        let label = format!("{}/{}", info.id, summary.key);
                        staying_labels.insert(uid, label.clone());
                        if !summary.depends_on.is_empty() {
                            staying_refs.push((label.clone(), summary.depends_on.clone()));
                        }
                        if let Some(parent) = &summary.parent {
                            staying_parents.push((label, parent.clone()));
                        }
                    }
                }
                for (path, links) in &snap.unidentified {
                    if !links.is_empty() {
                        staying_refs.push((format!("{}/{path}", info.id), links.clone()));
                    }
                }
                for (path, parent) in &snap.unidentified_parents {
                    staying_parents.push((format!("{}/{path}", info.id), parent.clone()));
                }
            }
        }

        for task in moving {
            for raw_dep in &task.depends_on {
                let Some(dep_link) = DependencyLink::parse(raw_dep) else {
                    return Err(AppError::Refused(format!(
                        "cannot transfer {} to `{to_project}`: malformed prerequisite `{raw_dep}`",
                        task.key
                    )));
                };
                if !dep_link.authority.is_local() {
                    return Err(AppError::Refused(format!(
                        "cannot transfer {} to `{to_project}`: {} depends on remote prerequisite `{raw_dep}` — remove the prerequisite first",
                        task.key, task.key
                    )));
                }
                let dep_uid = dep_link.uid;
                if dep_uid == task.uid {
                    return Err(AppError::Refused(format!(
                        "cannot transfer {} to `{to_project}`: {} cannot depend on itself",
                        task.key, task.key
                    )));
                }
                if allowed_moving.contains(&dep_uid) {
                    continue;
                }
                if let Some(staying_label) = staying_labels.get(&dep_uid) {
                    return Err(AppError::Refused(format!(
                        "cannot transfer {} to `{to_project}`: {} depends on {staying_label}, which stays on this machine — move them together or remove the prerequisite first",
                        task.key, task.key
                    )));
                }
                if let Some(remote_uids) = remote_known_uids
                    && !remote_uids.contains(&dep_uid)
                {
                    return Err(AppError::Refused(format!(
                        "cannot transfer {} to `{to_project}`: {} depends on {}, which is not in `{to_project}` or this transfer",
                        task.key,
                        task.key,
                        dep_uid.as_str()
                    )));
                }
            }
            if let Some(parent_uid) = &task.parent {
                if *parent_uid == task.uid {
                    return Err(AppError::Refused(format!(
                        "cannot transfer {} to `{to_project}`: {} cannot be its own parent",
                        task.key, task.key
                    )));
                }
                if !allowed_moving.contains(parent_uid) {
                    if let Some(staying_label) = staying_labels.get(parent_uid) {
                        return Err(AppError::Refused(format!(
                            "cannot transfer {} to `{to_project}`: {} has parent {staying_label}, which stays on this machine — move them together or remove its parent first",
                            task.key, task.key
                        )));
                    }
                    if let Some(remote_uids) = remote_known_uids
                        && !remote_uids.contains(parent_uid)
                    {
                        return Err(AppError::Refused(format!(
                            "cannot transfer {} to `{to_project}`: {} has parent {}, which is not in `{to_project}` or this transfer",
                            task.key,
                            task.key,
                            parent_uid.as_str()
                        )));
                    }
                }
            }
        }

        for (staying_label, links) in &staying_refs {
            for raw_dep in links {
                if let Some(dep_uid) = TaskUid::parse(raw_dep)
                    && let Some(moving_key) = moving_map.get(&dep_uid)
                {
                    return Err(AppError::Refused(format!(
                        "cannot transfer {moving_key} to `{to_project}`: {staying_label} depends on {moving_key} and stays on this machine — move them together or remove the prerequisite first"
                    )));
                }
            }
        }
        for (staying_label, parent_uid) in &staying_parents {
            if let Some(moving_key) = moving_map.get(parent_uid) {
                return Err(AppError::Refused(format!(
                    "cannot transfer {moving_key} to `{to_project}`: {staying_label} is a sub-task of {moving_key} and stays on this machine — move them together (or use `--with-sub-tasks`) or remove its parent first"
                )));
            }
        }

        if remote_known_uids.is_some() && moving.len() > 1 {
            let idx_by_uid: BTreeMap<&str, usize> = moving
                .iter()
                .enumerate()
                .map(|(i, t)| (t.uid.as_str(), i))
                .collect();
            let mut in_degree = vec![0usize; moving.len()];
            let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); moving.len()];
            for (i, task) in moving.iter().enumerate() {
                let mut seen = BTreeSet::new();
                for dep in &task.depends_on {
                    if let Some(uid) = TaskUid::parse(dep)
                        && let Some(&prereq) = idx_by_uid.get(uid.as_str())
                        && prereq != i
                        && seen.insert(prereq)
                    {
                        dependents[prereq].push(i);
                        in_degree[i] += 1;
                    }
                }
                if let Some(parent_uid) = &task.parent
                    && let Some(&parent_idx) = idx_by_uid.get(parent_uid.as_str())
                    && parent_idx != i
                    && seen.insert(parent_idx)
                {
                    dependents[parent_idx].push(i);
                    in_degree[i] += 1;
                }
            }
            let mut ready: BTreeSet<usize> =
                (0..moving.len()).filter(|&i| in_degree[i] == 0).collect();
            let mut placed = 0usize;
            while let Some(idx) = ready.pop_first() {
                placed += 1;
                for &dep in &dependents[idx] {
                    in_degree[dep] -= 1;
                    if in_degree[dep] == 0 {
                        ready.insert(dep);
                    }
                }
            }
            if placed < moving.len() {
                let cyclic_idx = in_degree.iter().position(|&d| d > 0).unwrap_or(0);
                return Err(AppError::Refused(format!(
                    "cannot transfer {} to `{to_project}`: tasks in this transfer have a circular prerequisite",
                    moving[cyclic_idx].key
                )));
            }
        }

        Ok(())
    }

    pub fn collect_remote_target_uids(
        &self,
        needed: &BTreeSet<TaskUid>,
    ) -> Result<BTreeSet<TaskUid>, AppError> {
        let mut known: BTreeSet<TaskUid> = self
            .cached_task_summaries()?
            .into_iter()
            .filter_map(|s| TaskUid::parse(&s.uid))
            .collect();
        if needed.iter().all(|u| known.contains(u)) {
            return Ok(known);
        }
        if let Some(reader) = &self.foreign_reader {
            for info in reader.other_project_ids()? {
                if needed.iter().all(|u| known.contains(u)) {
                    break;
                }
                if info.id == self.project {
                    continue;
                }
                if let Ok(snap) = reader.read_project_fresh(&info.id)
                    && snap.complete
                {
                    for t in snap.tasks {
                        known.insert(t.uid);
                    }
                }
            }
        }
        Ok(known)
    }

    pub fn read_tasks_for_transfer(
        &self,
        keys: &[TaskKey],
    ) -> Result<(ProjectConfig, Vec<Task>), AppError> {
        let cfg = self.backend.load_project()?;
        let tasks = self.resolve_batch_allowing_open_transfers(keys)?;
        Ok((cfg, tasks))
    }

    fn resolve_batch_allowing_open_transfers(
        &self,
        keys: &[TaskKey],
    ) -> Result<Vec<Task>, AppError> {
        let mut seen: BTreeSet<TaskUid> = BTreeSet::new();
        let mut uids: Vec<(&TaskKey, TaskUid)> = Vec::new();
        for key in keys {
            let uid = self
                .index
                .find_by_key(&self.project, key)?
                .and_then(|s| TaskUid::parse(&s.uid))
                .ok_or_else(|| AppError::NoSuchKey(key.to_string()))?;
            if seen.insert(uid.clone()) {
                if let Some(err) = self.unreadable_task_error(&uid)? {
                    return Err(err);
                }
                uids.push((key, uid));
            }
        }
        let mut stored = self.stored(uids.iter().map(|(_, uid)| uid.clone()).collect())?;
        let mut out = Vec::with_capacity(uids.len());
        for (key, uid) in uids {
            let files = stored
                .remove(&uid)
                .ok_or_else(|| AppError::NoSuchKey(key.to_string()))?;
            let task = self.only_file(files)?;
            if task.key != *key {
                return Err(AppError::Refused(format!(
                    "{key} is being renumbered; retry after reconciliation"
                )));
            }
            out.push(task);
        }
        Ok(out)
    }

    pub fn read_tasks_for_transfer_allowing_missing(
        &self,
        keys: &[TaskKey],
    ) -> Result<BTreeMap<TaskKey, Task>, AppError> {
        let mut seen: BTreeSet<TaskUid> = BTreeSet::new();
        let mut uids: Vec<(&TaskKey, TaskUid)> = Vec::new();
        for key in keys {
            let Some(uid) = self
                .index
                .find_by_key(&self.project, key)?
                .and_then(|s| TaskUid::parse(&s.uid))
            else {
                continue;
            };
            if seen.insert(uid.clone()) {
                if let Some(err) = self.unreadable_task_error(&uid)? {
                    return Err(err);
                }
                uids.push((key, uid));
            }
        }
        if uids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut stored = self.stored(uids.iter().map(|(_, uid)| uid.clone()).collect())?;
        let mut out = BTreeMap::new();
        for (key, uid) in uids {
            let Some(files) = stored.remove(&uid) else {
                continue;
            };
            let task = self.only_file(files)?;
            if task.key != *key {
                return Err(AppError::Refused(format!(
                    "{key} is being renumbered; retry after reconciliation"
                )));
            }
            out.insert(key.clone(), task);
        }
        Ok(out)
    }

    pub fn cached_task_summaries(&self) -> Result<Vec<TaskSummary>, AppError> {
        Ok(self.index.list_tasks(&self.project, true, &[])?)
    }
}

fn first_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(s)
        .to_string()
}

fn same_canonical_path(a: &str, b: &str) -> bool {
    let pa = std::fs::canonicalize(a).unwrap_or_else(|_| PathBuf::from(a));
    let pb = std::fs::canonicalize(b).unwrap_or_else(|_| PathBuf::from(b));
    pa == pb
}

fn find_next_hop(
    records: &[TransferRecord],
    cur_key: &TaskKey,
    uid: &TaskUid,
) -> Option<TransferRecord> {
    records
        .iter()
        .find(|r| r.from_key == *cur_key)
        .or_else(|| {
            let matching: Vec<&TransferRecord> = records.iter().filter(|r| r.uid == *uid).collect();
            (matching.len() == 1).then(|| matching[0])
        })
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_single_field_accepts_finite_float_and_rejects_non_finite() {
        let def = FieldDef {
            name: "score".into(),
            ty: FieldType::Float,
            required: false,
            default: None,
            label: None,
        };
        assert!(validate_single_field(&def, &FieldValue::Float(1.5)).is_ok());
        assert!(validate_single_field(&def, &FieldValue::Int(2)).is_ok());
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(
                validate_single_field(&def, &FieldValue::Float(bad)).is_err(),
                "non-finite {bad} must be rejected"
            );
        }
    }
}
