use cadet_core::{
    CoreError, FieldValue, Priorities, Priority, Task, TaskKey, TaskUid, WriteOperation,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

mod url;
pub use url::{is_loopback, is_non_loopback_http, is_same_address, normalize_base_url};

// Requests sent by one client command carry the same value, so the server can undo them together.
pub const COMMAND_HEADER: &str = "x-cadet-command";

// On the answer to a write that is saved but missing from the server's undo history.
pub const UNRECORDED_HEADER: &str = "x-cadet-unrecorded";

pub const VERSION_HEADER: &str = "x-cadet-version";

const MAX_SERVER_VERSION_BYTES: usize = 128;

pub fn normalize_server_version(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_SERVER_VERSION_BYTES
        || !trimmed.chars().all(|c| c.is_ascii_graphic())
    {
        return None;
    }
    Some(trimmed.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageKind {
    Markdown,
    Sqlite,
    #[serde(other)]
    Unknown,
}

impl StorageKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Markdown => "markdown",
            Self::Sqlite => "sqlite",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "markdown" => Self::Markdown,
            "sqlite" => Self::Sqlite,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Unauthorized,
    BadRequest,
    NotFound,
    ProjectNotFound,
    Conflict,
    KeySpaceExhausted,
    RevisionMismatch,
    UnsafeOwnership,
    PayloadTooLarge,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSummaryDto {
    pub id: String,
    pub config_toml: String,
    pub config_version: i64,
    pub change_seq: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_shared_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<StorageKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateProjectRequest {
    pub id: String,
    pub config_toml: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorKindDto {
    Individual,
    Automated,
    Shared,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub kind: ActorKindDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectConfigResponse {
    pub config_toml: String,
    pub version: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<StorageKind>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checks_operations: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_transfer: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_custom_priorities: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_parent: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_remote_undo: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteUndoEffectDto {
    Removed,
    Restored,
    Changed {
        values: Vec<(String, String)>,
        body: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteUndoTaskDto {
    pub key: String,
    pub title: String,
    pub effect: RemoteUndoEffectDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteUndoPreviewResponse {
    pub actor_id: String,
    pub command_id: String,
    pub op_id: String,
    pub preview_token: String,
    pub at: String,
    pub changes: Vec<String>,
    pub keys: Vec<String>,
    pub tasks: Vec<RemoteUndoTaskDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteUndoExecuteRequest {
    pub command_id: String,
    pub op_id: String,
    pub preview_token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteUndoExecuteResponse {
    pub actor_id: String,
    pub command_id: String,
    pub op_id: String,
    pub undo_commit_id: String,
    pub preview_token: String,
    pub at: String,
    pub changes: Vec<String>,
    pub keys: Vec<String>,
    pub tasks: Vec<RemoteUndoTaskDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RemoteUndoStatusResponse {
    Applied { undo_commit_id: String },
    NotApplied,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateProjectConfigRequest {
    pub config_toml: String,
    pub expected_version: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextKeyRequest {
    pub prefix: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextKeyResponse {
    pub number: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorityDto {
    High,
    Normal,
    Low,
}

impl PriorityDto {
    pub fn from_priority(p: &Priority, priorities: &Priorities) -> Self {
        Self::from_legacy(&priorities.legacy_priority(p))
    }

    pub fn from_legacy(p: &Priority) -> Self {
        match p.as_str() {
            "high" => Self::High,
            "low" => Self::Low,
            _ => Self::Normal,
        }
    }
}

impl From<PriorityDto> for Priority {
    fn from(p: PriorityDto) -> Self {
        match p {
            PriorityDto::High => Self::High,
            PriorityDto::Normal => Self::Normal,
            PriorityDto::Low => Self::Low,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum FieldValueDto {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Date(String),
    List(Vec<String>),
}

impl From<&FieldValue> for FieldValueDto {
    fn from(v: &FieldValue) -> Self {
        match v {
            FieldValue::Str(s) => Self::Str(s.clone()),
            FieldValue::Int(i) => Self::Int(*i),
            FieldValue::Float(f) => Self::Float(*f),
            FieldValue::Bool(b) => Self::Bool(*b),
            FieldValue::Date(d) => Self::Date(d.clone()),
            FieldValue::List(items) => Self::List(items.clone()),
        }
    }
}

impl TryFrom<FieldValueDto> for FieldValue {
    type Error = String;

    fn try_from(v: FieldValueDto) -> Result<Self, Self::Error> {
        match v {
            FieldValueDto::Str(s) => Ok(Self::Str(s)),
            FieldValueDto::Int(i) => Ok(Self::Int(i)),
            FieldValueDto::Float(f) => {
                if !f.is_finite() {
                    return Err(format!("non-finite float field value: {f}"));
                }
                Ok(Self::Float(f))
            }
            FieldValueDto::Bool(b) => Ok(Self::Bool(b)),
            FieldValueDto::Date(d) => Ok(Self::Date(d)),
            FieldValueDto::List(items) => Ok(Self::List(items)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskDto {
    pub uid: String,
    pub key: String,
    pub title: String,
    pub state: String,
    pub created: String,
    pub updated: String,
    pub due: Option<String>,
    pub priority: PriorityDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority_name: Option<String>,
    pub tags: Vec<String>,
    pub renumbered_from: Option<String>,
    pub possible_duplicate_of: Option<String>,
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_hidden_sub_tasks: bool,
    pub fields: BTreeMap<String, FieldValueDto>,
    pub body: String,
}

impl TaskDto {
    fn from_parts(t: &Task, priority: PriorityDto, priority_name: Option<String>) -> Self {
        Self {
            uid: t.uid.as_str().to_string(),
            key: t.key.to_string(),
            title: t.title.clone(),
            state: t.state.clone(),
            created: t.created.to_string(),
            updated: t.updated.to_string(),
            due: t.due.clone(),
            priority,
            priority_name,
            tags: t.tags.clone(),
            renumbered_from: t.renumbered_from.as_ref().map(TaskKey::to_string),
            possible_duplicate_of: t
                .possible_duplicate_of
                .as_ref()
                .map(|u| u.as_str().to_string()),
            depends_on: t.depends_on.clone(),
            parent: t.parent.as_ref().map(|u| u.as_str().to_string()),
            has_hidden_sub_tasks: false,
            fields: t
                .fields
                .iter()
                .map(|(k, v)| (k.clone(), FieldValueDto::from(v)))
                .collect(),
            body: t.body.clone(),
        }
    }

    pub fn from_task(t: &Task, priorities: &Priorities) -> Self {
        Self::from_parts(
            t,
            PriorityDto::from_priority(&t.priority, priorities),
            Some(t.priority.as_str().to_string()),
        )
    }

    pub fn with_hidden_sub_tasks(mut self, has_hidden_sub_tasks: bool) -> Self {
        self.has_hidden_sub_tasks = has_hidden_sub_tasks;
        self
    }

    pub fn from_task_legacy(t: &Task) -> Result<Self, CoreError> {
        if !t.priority.is_legacy() {
            return Err(CoreError::UnknownPriority {
                value: t.priority.as_str().to_string(),
                declared: vec!["high".into(), "normal".into(), "low".into()],
            });
        }
        Ok(Self::from_parts(
            t,
            PriorityDto::from_legacy(&t.priority),
            None,
        ))
    }
}

impl TryFrom<TaskDto> for Task {
    type Error = String;

    fn try_from(dto: TaskDto) -> Result<Self, Self::Error> {
        let uid = TaskUid::parse(&dto.uid).ok_or_else(|| format!("invalid uid `{}`", dto.uid))?;
        let key = TaskKey::parse(&dto.key).ok_or_else(|| format!("invalid key `{}`", dto.key))?;
        let created = dto
            .created
            .parse::<jiff::Timestamp>()
            .map_err(|e| format!("invalid created timestamp `{}`: {e}", dto.created))?;
        let updated = dto
            .updated
            .parse::<jiff::Timestamp>()
            .map_err(|e| format!("invalid updated timestamp `{}`: {e}", dto.updated))?;
        let renumbered_from = dto
            .renumbered_from
            .as_deref()
            .map(|s| TaskKey::parse(s).ok_or_else(|| format!("invalid renumbered_from `{s}`")))
            .transpose()?;
        let possible_duplicate_of = dto
            .possible_duplicate_of
            .as_deref()
            .map(|s| {
                TaskUid::parse(s).ok_or_else(|| format!("invalid possible_duplicate_of `{s}`"))
            })
            .transpose()?;
        let parent = dto
            .parent
            .as_deref()
            .map(|s| TaskUid::parse(s).ok_or_else(|| format!("invalid parent `{s}`")))
            .transpose()?;
        let mut fields = BTreeMap::new();
        for (name, val) in dto.fields {
            fields.insert(
                name.clone(),
                FieldValue::try_from(val).map_err(|e| format!("field `{name}`: {e}"))?,
            );
        }
        let priority = match dto.priority_name {
            Some(name) => {
                cadet_core::validate_priority_name(&name)
                    .map_err(|e| format!("invalid priority_name `{name}`: {e}"))?;
                Priority::from(name)
            }
            None => Priority::from(dto.priority),
        };
        Ok(Self {
            uid,
            key,
            title: dto.title,
            state: dto.state,
            created,
            updated,
            due: dto.due,
            priority,
            tags: dto.tags,
            renumbered_from,
            possible_duplicate_of,
            depends_on: dto.depends_on,
            parent,
            fields,
            body: dto.body,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteOperationDto {
    Edit,
    Claim,
    Release,
    MoveUnchecked,
}

impl From<WriteOperation> for WriteOperationDto {
    fn from(operation: WriteOperation) -> Self {
        match operation {
            WriteOperation::Edit => Self::Edit,
            WriteOperation::Claim => Self::Claim,
            WriteOperation::Release => Self::Release,
            WriteOperation::MoveUnchecked => Self::MoveUnchecked,
        }
    }
}

impl From<WriteOperationDto> for WriteOperation {
    fn from(operation: WriteOperationDto) -> Self {
        match operation {
            WriteOperationDto::Edit => Self::Edit,
            WriteOperationDto::Claim => Self::Claim,
            WriteOperationDto::Release => Self::Release,
            WriteOperationDto::MoveUnchecked => Self::MoveUnchecked,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PutTaskRequest {
    pub task: TaskDto,
    pub expected_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<WriteOperationDto>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub normalize_due_spelling: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub set: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_from: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub parent_aware: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_open_sub_tasks: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutTaskResponse {
    pub revision: String,
    pub seq: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GetTaskResponse {
    pub task: TaskDto,
    pub revision: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub priority_undeclared: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScanResponse {
    Snapshot {
        complete: bool,
        tasks: Vec<TaskDto>,
        cursor: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        sub_tasks_incomplete: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sub_task_projects: Vec<String>,
    },
    Delta {
        upserts: Vec<TaskDto>,
        deletes: Vec<String>,
        cursor: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        sub_tasks_incomplete: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sub_task_projects: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnownedResponse {
    pub uids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferHopDto {
    pub project: String,
    pub key: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TransferLookupResponse {
    Live {
        uid: String,
        from_key: String,
        project: String,
        key: String,
        task: Box<TaskDto>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        hops: Vec<TransferHopDto>,
    },
    Hidden {
        uid: String,
        from_key: String,
    },
    Deleted {
        uid: String,
        from_key: String,
        project: String,
        key: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        hops: Vec<TransferHopDto>,
    },
    Unreadable {
        uid: String,
        from_key: String,
        project: String,
        key: String,
        reason: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        hops: Vec<TransferHopDto>,
    },
    RecordedOnly {
        uid: String,
        from_key: String,
        project: String,
        key: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        hops: Vec<TransferHopDto>,
    },
}

pub fn validate_undo_token(field: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    if value.len() > 256 {
        return Err(format!("{field} must be at most 256 characters"));
    }
    if !value.chars().all(|c| c.is_ascii_graphic()) {
        return Err(format!(
            "{field} must contain only printable ASCII characters without whitespace"
        ));
    }
    Ok(())
}

pub fn validate_actor_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("identity id must not be empty".into());
    }
    if id.len() > 64 {
        return Err("identity id must be at most 64 characters".into());
    }
    let bytes = id.as_bytes();
    let starts_valid = matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9');
    let rest_valid = bytes[1..]
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.'));
    if !starts_valid || !rest_valid {
        return Err(
            "invalid identity id: start with an ASCII lowercase letter or digit and use only lowercase ASCII letters, digits, `-`, `_`, or `.`"
                .into(),
        );
    }
    Ok(())
}

pub fn validate_project_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("project id must not be empty".into());
    }
    if id.len() > 64 {
        return Err("project id must be at most 64 characters".into());
    }
    if id == "." || id == ".." {
        return Err(format!("invalid project id `{id}`"));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(format!(
            "invalid project id `{id}`: use only ASCII letters, digits, `-`, `_`, or `.`"
        ));
    }
    Ok(())
}

pub fn validate_new_project_id(id: &str) -> Result<(), String> {
    validate_project_id(id)?;
    if id.starts_with('.') {
        return Err(format!(
            "invalid project id `{id}`: must not start with `.`"
        ));
    }
    if id.contains("..") {
        return Err(format!("invalid project id `{id}`: must not contain `..`"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full_task() -> Task {
        let mut fields = BTreeMap::new();
        fields.insert(
            "s".into(),
            FieldValue::Str("hello\nworld: \"quoted\"".into()),
        );
        fields.insert("i".into(), FieldValue::Int(-42));
        fields.insert("f".into(), FieldValue::Float(3.5));
        fields.insert("b".into(), FieldValue::Bool(true));
        fields.insert("d".into(), FieldValue::Date("2026-12-22".into()));
        fields.insert("empty_list".into(), FieldValue::List(vec![]));
        fields.insert(
            "list".into(),
            FieldValue::List(vec!["".into(), "a\u{1f}b".into()]),
        );

        Task {
            uid: TaskUid::generate(),
            key: TaskKey::new("WRK", 7),
            title: "title: with [brackets] & \"quotes\"\n---".into(),
            state: "doing".into(),
            created: "2026-01-02T03:04:05.123456Z".parse().unwrap(),
            updated: "2026-01-03T04:05:06.654321Z".parse().unwrap(),
            due: Some("Dec 31, 2026".into()),
            priority: Priority::High,
            tags: vec!["tag:1".into(), "with space".into(), "unicode-✓".into()],
            renumbered_from: Some(TaskKey::new("OLD", 3)),
            possible_duplicate_of: Some(TaskUid::generate()),
            depends_on: vec![
                TaskUid::generate().as_str().to_string(),
                "legacy-ref".into(),
            ],
            parent: None,
            fields,
            body: "---\nfrontmatter: fake\n---\nbody with\ttabs and \u{1f} separators\n".into(),
        }
    }

    #[test]
    fn task_dto_json_round_trips_all_fields() {
        let original = full_task();
        let dto = TaskDto::from_task_legacy(&original).unwrap();
        let json = serde_json::to_string(&dto).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["priority"], serde_json::json!("high"));
        assert_eq!(
            value["fields"]["s"],
            serde_json::json!({"kind": "str", "value": "hello\nworld: \"quoted\""})
        );
        assert_eq!(
            value["fields"]["i"],
            serde_json::json!({"kind": "int", "value": -42})
        );
        assert_eq!(
            value["fields"]["f"],
            serde_json::json!({"kind": "float", "value": 3.5})
        );
        assert_eq!(
            value["fields"]["b"],
            serde_json::json!({"kind": "bool", "value": true})
        );
        assert_eq!(
            value["fields"]["d"],
            serde_json::json!({"kind": "date", "value": "2026-12-22"})
        );
        assert_eq!(
            value["fields"]["empty_list"],
            serde_json::json!({"kind": "list", "value": []})
        );
        assert_eq!(
            value["fields"]["list"],
            serde_json::json!({"kind": "list", "value": ["", "a\u{1f}b"]})
        );

        let decoded: TaskDto = serde_json::from_str(&json).unwrap();
        let round_tripped = Task::try_from(decoded).unwrap();
        assert_eq!(round_tripped, original);
    }

    #[test]
    fn task_dto_rejects_invalid_identifiers_timestamps_and_non_finite_floats() {
        let base = TaskDto::from_task_legacy(&full_task()).unwrap();

        let mut bad_uid = base.clone();
        bad_uid.uid = "not-a-ulid".into();
        let err = Task::try_from(bad_uid).unwrap_err();
        assert!(err.contains("uid"), "unexpected error: {err}");

        let mut bad_key = base.clone();
        bad_key.key = "NO_DASH".into();
        let err = Task::try_from(bad_key).unwrap_err();
        assert!(err.contains("key"), "unexpected error: {err}");

        let mut bad_created = base.clone();
        bad_created.created = "yesterday".into();
        let err = Task::try_from(bad_created).unwrap_err();
        assert!(err.contains("created"), "unexpected error: {err}");

        let mut bad_updated = base.clone();
        bad_updated.updated = "tomorrow".into();
        let err = Task::try_from(bad_updated).unwrap_err();
        assert!(err.contains("updated"), "unexpected error: {err}");

        let mut bad_renumbered = base.clone();
        bad_renumbered.renumbered_from = Some("bad".into());
        let err = Task::try_from(bad_renumbered).unwrap_err();
        assert!(err.contains("renumbered_from"), "unexpected error: {err}");

        let mut bad_dup = base.clone();
        bad_dup.possible_duplicate_of = Some("bad".into());
        let err = Task::try_from(bad_dup).unwrap_err();
        assert!(
            err.contains("possible_duplicate_of"),
            "unexpected error: {err}"
        );

        for non_finite in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut bad_float = base.clone();
            bad_float
                .fields
                .insert("f".into(), FieldValueDto::Float(non_finite));
            let err = Task::try_from(bad_float).unwrap_err();
            assert!(
                err.contains("field `f`") && err.contains("non-finite float"),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn scan_response_and_error_response_round_trip_json() {
        let dto = TaskDto::from_task_legacy(&full_task()).unwrap();
        let snap = ScanResponse::Snapshot {
            complete: true,
            tasks: vec![dto.clone()],
            cursor: "01ABC:12".into(),
            sub_tasks_incomplete: false,
            sub_task_projects: Vec::new(),
        };
        let snap_json = serde_json::to_string(&snap).unwrap();
        let snap_val: serde_json::Value = serde_json::from_str(&snap_json).unwrap();
        assert_eq!(snap_val["kind"], serde_json::json!("snapshot"));
        assert_eq!(snap_val["complete"], serde_json::json!(true));
        assert_eq!(snap_val["cursor"], serde_json::json!("01ABC:12"));
        assert_eq!(
            serde_json::from_str::<ScanResponse>(&snap_json).unwrap(),
            snap
        );

        let delta = ScanResponse::Delta {
            upserts: vec![dto],
            deletes: vec![TaskUid::generate().as_str().to_string()],
            cursor: "01ABC:13".into(),
            sub_tasks_incomplete: false,
            sub_task_projects: Vec::new(),
        };
        let delta_json = serde_json::to_string(&delta).unwrap();
        let delta_val: serde_json::Value = serde_json::from_str(&delta_json).unwrap();
        assert_eq!(delta_val["kind"], serde_json::json!("delta"));
        assert_eq!(delta_val["cursor"], serde_json::json!("01ABC:13"));
        assert_eq!(
            serde_json::from_str::<ScanResponse>(&delta_json).unwrap(),
            delta
        );

        let err = ErrorResponse {
            code: ErrorCode::RevisionMismatch,
            message: "stale".into(),
        };
        let err_json = serde_json::to_string(&err).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&err_json).unwrap(),
            serde_json::json!({"code": "revision_mismatch", "message": "stale"})
        );
        assert_eq!(
            serde_json::from_str::<ErrorResponse>(&err_json).unwrap(),
            err
        );
    }

    #[test]
    fn validate_project_id_checks_bounds_and_charset() {
        assert!(validate_project_id("work").is_ok());
        assert!(validate_project_id("my-proj_1.2").is_ok());
        assert!(validate_project_id(&"a".repeat(64)).is_ok());

        assert!(validate_project_id("").is_err());
        assert!(validate_project_id(&"a".repeat(65)).is_err());
        assert!(validate_project_id(".").is_err());
        assert!(validate_project_id("..").is_err());
        assert!(validate_project_id("a/b").is_err());
        assert!(validate_project_id("a\\b").is_err());
        assert!(validate_project_id("a b").is_err());
        assert!(validate_project_id("café").is_err());
    }

    #[test]
    fn validate_new_project_id_rejects_leading_dot_and_double_dot() {
        assert!(validate_new_project_id("work").is_ok());
        assert!(validate_new_project_id("my-proj_1.2").is_ok());
        for bad in [
            "", ".", "..", ".hidden", "..hidden", "a..b", "a/b", "a\\b", "a b",
        ] {
            assert!(validate_new_project_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn create_project_and_summary_keep_backward_compatible_json() {
        let req_default = CreateProjectRequest {
            id: "work".into(),
            config_toml: "[project]".into(),
            force: false,
        };
        let req_json = serde_json::to_string(&req_default).unwrap();
        assert!(!req_json.contains("force"), "{req_json}");
        let old_decoded: CreateProjectRequest =
            serde_json::from_str(r#"{"id":"work","config_toml":"[project]"}"#).unwrap();
        assert_eq!(old_decoded, req_default);

        let req_forced = CreateProjectRequest {
            id: "work".into(),
            config_toml: "[project]".into(),
            force: true,
        };
        let forced_json = serde_json::to_string(&req_forced).unwrap();
        assert_eq!(
            serde_json::from_str::<CreateProjectRequest>(&forced_json).unwrap(),
            req_forced
        );

        let summary_shared = ProjectSummaryDto {
            id: "work".into(),
            config_toml: "[project]".into(),
            config_version: 1,
            change_seq: 0,
            not_shared_reason: None,
            storage: None,
        };
        let summary_json = serde_json::to_string(&summary_shared).unwrap();
        assert!(
            !summary_json.contains("not_shared_reason"),
            "{summary_json}"
        );
        assert!(!summary_json.contains("\"storage\""), "{summary_json}");
        let old_summary: ProjectSummaryDto = serde_json::from_str(
            r#"{"id":"work","config_toml":"[project]","config_version":1,"change_seq":0}"#,
        )
        .unwrap();
        assert_eq!(old_summary, summary_shared);

        let summary_unshared = ProjectSummaryDto {
            not_shared_reason: Some("the server's `projects` setting in server.toml".into()),
            ..summary_shared
        };
        let unshared_json = serde_json::to_string(&summary_unshared).unwrap();
        assert_eq!(
            serde_json::from_str::<ProjectSummaryDto>(&unshared_json).unwrap(),
            summary_unshared
        );
    }

    #[test]
    fn transfer_protocol_types_round_trip_and_default_old_payloads() {
        let old_cfg: ProjectConfigResponse =
            serde_json::from_str(r#"{"config_toml":"[project]","version":1}"#).unwrap();
        assert!(!old_cfg.checks_operations);
        assert!(!old_cfg.supports_transfer);
        assert!(!old_cfg.supports_custom_priorities);
        assert!(!old_cfg.supports_parent);
        assert!(!old_cfg.supports_remote_undo);

        let new_cfg = ProjectConfigResponse {
            config_toml: "[project]".into(),
            version: 2,
            storage: Some(StorageKind::Markdown),
            checks_operations: true,
            supports_transfer: true,
            supports_custom_priorities: true,
            supports_parent: true,
            supports_remote_undo: true,
        };
        let cfg_json = serde_json::to_string(&new_cfg).unwrap();
        assert_eq!(
            serde_json::from_str::<ProjectConfigResponse>(&cfg_json).unwrap(),
            new_cfg
        );

        let individual = IdentityResponse {
            id: Some("alice".into()),
            kind: ActorKindDto::Individual,
        };
        let individual_json = serde_json::to_string(&individual).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&individual_json).unwrap(),
            serde_json::json!({"id": "alice", "kind": "individual"})
        );
        assert_eq!(
            serde_json::from_str::<IdentityResponse>(&individual_json).unwrap(),
            individual
        );

        let shared = IdentityResponse {
            id: None,
            kind: ActorKindDto::Shared,
        };
        let shared_json = serde_json::to_string(&shared).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&shared_json).unwrap(),
            serde_json::json!({"kind": "shared"})
        );
        assert_eq!(
            serde_json::from_str::<IdentityResponse>(&shared_json).unwrap(),
            shared
        );

        assert!(validate_actor_id("alice").is_ok());
        assert!(validate_actor_id("bot-01_sync.a").is_ok());
        assert!(validate_actor_id(&"a".repeat(64)).is_ok());
        for bad in [
            "",
            "Alice",
            ".alice",
            "-alice",
            "_alice",
            "alice/1",
            "alice:1",
            "alice bob",
            &"a".repeat(65),
        ] {
            assert!(validate_actor_id(bad).is_err(), "{bad:?}");
        }

        let dto = TaskDto::from_task_legacy(&full_task()).unwrap();
        let put = PutTaskRequest {
            task: dto.clone(),
            expected_revision: None,
            operation: Some(WriteOperationDto::Edit),
            normalize_due_spelling: true,
            set: BTreeSet::new(),
            transfer_from: Some("work/WRK-1".into()),
            parent_aware: true,
            allow_open_sub_tasks: false,
        };
        let put_json = serde_json::to_string(&put).unwrap();
        assert_eq!(
            serde_json::from_str::<PutTaskRequest>(&put_json).unwrap(),
            put
        );

        let responses = vec![
            TransferLookupResponse::Live {
                uid: dto.uid.clone(),
                from_key: "OLD-1".into(),
                project: "target".into(),
                key: "TGT-2".into(),
                task: Box::new(dto.clone()),
                hops: vec![TransferHopDto {
                    project: "target".into(),
                    key: "TGT-2".into(),
                }],
            },
            TransferLookupResponse::Hidden {
                uid: dto.uid.clone(),
                from_key: "OLD-1".into(),
            },
            TransferLookupResponse::Deleted {
                uid: dto.uid.clone(),
                from_key: "OLD-1".into(),
                project: "target".into(),
                key: "TGT-2".into(),
                hops: Vec::new(),
            },
            TransferLookupResponse::Unreadable {
                uid: dto.uid.clone(),
                from_key: "OLD-1".into(),
                project: "target".into(),
                key: "TGT-2".into(),
                reason: "incomplete".into(),
                hops: Vec::new(),
            },
            TransferLookupResponse::RecordedOnly {
                uid: dto.uid,
                from_key: "OLD-1".into(),
                project: "target".into(),
                key: "TGT-2".into(),
                hops: Vec::new(),
            },
        ];
        for resp in responses {
            let encoded = serde_json::to_string(&resp).unwrap();
            let decoded: TransferLookupResponse = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, resp);
        }
    }

    #[test]
    fn from_task_legacy_rejects_custom_priority_and_omits_priority_name_for_legacy() {
        let legacy_task = full_task();
        let dto = TaskDto::from_task_legacy(&legacy_task).unwrap();
        assert_eq!(dto.priority, PriorityDto::High);
        assert_eq!(dto.priority_name, None);
        let json = serde_json::to_string(&dto).unwrap();
        assert!(!json.contains("priority_name"), "{json}");

        let mut custom_task = full_task();
        custom_task.priority = Priority::from("max");
        let err = TaskDto::from_task_legacy(&custom_task).unwrap_err();
        assert!(
            matches!(err, CoreError::UnknownPriority { ref value, .. } if value == "max"),
            "{err:?}"
        );
    }

    #[test]
    fn storage_kind_and_summary_preserve_bidirectional_compatibility() {
        let legacy: ProjectSummaryDto = serde_json::from_str(
            r#"{"id":"work","config_toml":"[project]","config_version":1,"change_seq":0}"#,
        )
        .unwrap();
        assert_eq!(legacy.storage, None);

        let unfamiliar: ProjectSummaryDto = serde_json::from_str(
            r#"{"id":"work","config_toml":"[project]","config_version":1,"change_seq":0,"storage":"postgres"}"#,
        )
        .unwrap();
        assert_eq!(unfamiliar.storage, Some(StorageKind::Unknown));

        let unfamiliar_cfg: ProjectConfigResponse = serde_json::from_str(
            r#"{"config_toml":"[project]","version":1,"storage":"future-store"}"#,
        )
        .unwrap();
        assert_eq!(unfamiliar_cfg.storage, Some(StorageKind::Unknown));

        let summary = ProjectSummaryDto {
            id: "notes".into(),
            config_toml: "[project]".into(),
            config_version: 3,
            change_seq: 1,
            not_shared_reason: None,
            storage: Some(StorageKind::Markdown),
        };
        let encoded = serde_json::to_string(&summary).unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(value["storage"], serde_json::json!("markdown"));

        #[derive(Deserialize)]
        struct LegacySummary {
            id: String,
            config_version: i64,
        }
        let decoded_by_legacy: LegacySummary = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded_by_legacy.id, "notes");
        assert_eq!(decoded_by_legacy.config_version, 3);

        assert_eq!(
            normalize_server_version(" 0.1.0+913c2f2 \r\n"),
            Some("0.1.0+913c2f2".into())
        );
        assert_eq!(normalize_server_version("   "), None);
        assert_eq!(normalize_server_version("0.1.0\nspoof"), None);
        assert_eq!(normalize_server_version("0.1.0 extra"), None);
        assert_eq!(normalize_server_version("0.1.0\u{202e}spoof"), None);
        assert_eq!(normalize_server_version("0.1.0\u{2066}iso"), None);
        assert_eq!(normalize_server_version("0.1.0\u{2028}line"), None);
        assert_eq!(normalize_server_version("0.1.0\u{2029}para"), None);
        assert_eq!(
            normalize_server_version(&"a".repeat(128)),
            Some("a".repeat(128))
        );
        assert_eq!(normalize_server_version(&"a".repeat(129)), None);
    }

    #[test]
    fn remote_undo_protocol_types_round_trip_and_reject_unknown_fields() {
        let preview = RemoteUndoPreviewResponse {
            actor_id: "alice".into(),
            command_id: TaskUid::generate().as_str().to_string(),
            op_id: "0123456789abcdef".into(),
            preview_token: "fedcba9876543210".into(),
            at: "2026-12-29T12:00:00Z".into(),
            changes: vec!["update WRK-1".into()],
            keys: vec!["WRK-1".into()],
            tasks: vec![
                RemoteUndoTaskDto {
                    key: "WRK-1".into(),
                    title: "Fix bug".into(),
                    effect: RemoteUndoEffectDto::Changed {
                        values: vec![("state".into(), "todo".into())],
                        body: true,
                    },
                },
                RemoteUndoTaskDto {
                    key: "WRK-2".into(),
                    title: "New".into(),
                    effect: RemoteUndoEffectDto::Removed,
                },
                RemoteUndoTaskDto {
                    key: "WRK-3".into(),
                    title: "Old".into(),
                    effect: RemoteUndoEffectDto::Restored,
                },
            ],
        };
        let preview_json = serde_json::to_string(&preview).unwrap();
        assert_eq!(
            serde_json::from_str::<RemoteUndoPreviewResponse>(&preview_json).unwrap(),
            preview
        );

        let exec_req = RemoteUndoExecuteRequest {
            command_id: preview.command_id.clone(),
            op_id: preview.op_id.clone(),
            preview_token: preview.preview_token.clone(),
        };
        let exec_req_json = serde_json::to_string(&exec_req).unwrap();
        assert_eq!(
            serde_json::from_str::<RemoteUndoExecuteRequest>(&exec_req_json).unwrap(),
            exec_req
        );

        let with_force = serde_json::json!({
            "command_id": exec_req.command_id,
            "op_id": exec_req.op_id,
            "preview_token": exec_req.preview_token,
            "force": true,
        })
        .to_string();
        assert!(serde_json::from_str::<RemoteUndoExecuteRequest>(&with_force).is_err());

        let exec_resp = RemoteUndoExecuteResponse {
            actor_id: preview.actor_id.clone(),
            command_id: preview.command_id.clone(),
            op_id: preview.op_id.clone(),
            undo_commit_id: "abcdef0123456789".into(),
            preview_token: preview.preview_token.clone(),
            at: preview.at.clone(),
            changes: preview.changes.clone(),
            keys: preview.keys.clone(),
            tasks: preview.tasks.clone(),
        };
        let exec_resp_json = serde_json::to_string(&exec_resp).unwrap();
        assert_eq!(
            serde_json::from_str::<RemoteUndoExecuteResponse>(&exec_resp_json).unwrap(),
            exec_resp
        );

        for status in [
            RemoteUndoStatusResponse::Applied {
                undo_commit_id: "abcdef0123456789".into(),
            },
            RemoteUndoStatusResponse::NotApplied,
        ] {
            let encoded = serde_json::to_string(&status).unwrap();
            assert_eq!(
                serde_json::from_str::<RemoteUndoStatusResponse>(&encoded).unwrap(),
                status
            );
        }

        assert!(validate_undo_token("op_id", "abc123").is_ok());
        assert!(validate_undo_token("op_id", "").is_err());
        assert!(validate_undo_token("op_id", "abc 123").is_err());
        assert!(validate_undo_token("op_id", "abc\n123").is_err());
        assert!(validate_undo_token("op_id", "abc\u{202e}123").is_err());
        assert!(validate_undo_token("op_id", "abc\u{2066}123").is_err());
        assert!(validate_undo_token("op_id", "café").is_err());
        assert!(validate_undo_token("op_id", &"a".repeat(257)).is_err());
    }
}
