use super::api::{CommandError, CommandStatus, REQUEST_TIMEOUT_MS};
use super::writes::{generate_uuid_v4, pending_writes};
use super::{TODOIST_SOURCE, TODOIST_URL, TestOptions, TodoistAdapter};
use crate::credentials::{self, TokenError};
use crate::identity::{ProviderTaskId, derive_task_uid};
use crate::{
    AdapterRegistry, SourceError, check_source_with_adapters, known_sources_with_adapters,
    open_remote_with_adapters, refresh_source_with_adapters, save_source,
};
use cadet_core::{BackendError, PutOptions, Revision, Task, TaskUid, revision};
use cadet_registry::{Registry, SourceConfig};
use cadet_store_sqlite::SqliteIndex;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SOURCE: &str = "check";
const FIXTURE_PRIORITY: u8 = 3;
const FIXTURE_DUE_DATE: &str = "2030-01-15";
const FULL_SYNC: &str = "*";
const SYNC_RESOURCES: &str =
    r#"["user","projects","sections","items","collaborators","completed_info"]"#;
const MAX_ANSWER_BYTES: u64 = 256 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_millis(REQUEST_TIMEOUT_MS as u64);
pub const CLEANUP_RESERVE: Duration = Duration::from_secs(3 * 60 + 30);
pub const MAX_DURATION: Duration = Duration::from_secs(13 * 60 + 30);
const USAGE: &str = "usage: todoist_live_write --write";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhaseOutcome {
    NotRun,
    Ok,
    Refused,
    Uncertain,
    Failed,
    Skipped,
}

impl PhaseOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotRun => "not_run",
            Self::Ok => "ok",
            Self::Refused => "refused",
            Self::Uncertain => "uncertain",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub projects: usize,
    pub active_before: usize,
    pub active_after: Option<usize>,
    pub unrelated_checked: usize,
    pub unrelated_unchanged: usize,
    pub created: usize,
    pub edited: usize,
    pub deleted: usize,
    pub pending_journal: usize,
    pub pending_outbox: usize,
    pub create: PhaseOutcome,
    pub edit_title: PhaseOutcome,
    pub verify_preserved: PhaseOutcome,
    pub cleanup: PhaseOutcome,
    pub cleanup_verified: bool,
    pub unrelated_ok: bool,
    pub error: Option<String>,
}

impl Report {
    fn empty() -> Self {
        Self {
            projects: 0,
            active_before: 0,
            active_after: None,
            unrelated_checked: 0,
            unrelated_unchanged: 0,
            created: 0,
            edited: 0,
            deleted: 0,
            pending_journal: 0,
            pending_outbox: 0,
            create: PhaseOutcome::NotRun,
            edit_title: PhaseOutcome::NotRun,
            verify_preserved: PhaseOutcome::NotRun,
            cleanup: PhaseOutcome::NotRun,
            cleanup_verified: false,
            unrelated_ok: false,
            error: None,
        }
    }

    pub fn is_ok(&self) -> bool {
        self.create == PhaseOutcome::Ok
            && self.edit_title == PhaseOutcome::Ok
            && self.verify_preserved == PhaseOutcome::Ok
            && self.cleanup == PhaseOutcome::Ok
            && self.cleanup_verified
            && self.unrelated_ok
            && self.active_after.is_some()
            && self.pending_journal == 0
            && self.pending_outbox == 0
            && self.error.is_none()
    }

    pub fn render(&self) -> String {
        let active_after = self
            .active_after
            .map_or_else(|| "not_run".to_string(), |count| count.to_string());
        format!(
            "projects            {}\n\
active_before       {}\n\
active_after        {}\n\
unrelated_checked   {}\n\
unrelated_unchanged {}\n\
created             {}\n\
edited              {}\n\
deleted             {}\n\
pending_journal     {}\n\
pending_outbox      {}\n\
create              {}\n\
edit_title          {}\n\
verify_preserved    {}\n\
cleanup             {}\n\
cleanup_verified    {}\n\
unrelated_ok        {}\n",
            self.projects,
            self.active_before,
            active_after,
            self.unrelated_checked,
            self.unrelated_unchanged,
            self.created,
            self.edited,
            self.deleted,
            self.pending_journal,
            self.pending_outbox,
            self.create.as_str(),
            self.edit_title.as_str(),
            self.verify_preserved.as_str(),
            self.cleanup.as_str(),
            yes_no(self.cleanup_verified),
            yes_no(self.unrelated_ok),
        )
    }

    fn record_error(&mut self, message: impl Into<String>) {
        if self.error.is_none() {
            self.error = Some(message.into());
        }
    }
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

pub struct CliOutcome {
    pub code: u8,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunError {
    MissingToken(String),
    InvalidToken(String),
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    AfterCreate,
    BeforeEdit,
    AfterEdit,
    BeforeDelete,
}

#[derive(Clone)]
pub struct RunOptions {
    pub url: String,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub deadline: Instant,
    pub cleanup_reserve: Duration,
    pub before_write_send: Option<Arc<dyn Fn() + Send + Sync>>,
    pub on_step: Option<Arc<dyn Fn(Step) + Send + Sync>>,
}

impl RunOptions {
    pub fn live_default() -> Self {
        Self {
            url: TODOIST_URL.to_string(),
            now: Arc::new(|| jiff::Timestamp::now().as_millisecond()),
            deadline: Instant::now() + MAX_DURATION,
            cleanup_reserve: CLEANUP_RESERVE,
            before_write_send: None,
            on_step: None,
        }
    }

    fn emit(&self, step: Step) {
        if let Some(hook) = &self.on_step {
            hook(step);
        }
    }

    fn now_ms(&self) -> i64 {
        (self.now)()
    }

    fn adapters(&self) -> AdapterRegistry {
        let mut adapters = AdapterRegistry::default();
        adapters.register(Arc::new(TodoistAdapter::for_test(TestOptions {
            url: self.url.clone(),
            fresh_ms: 0,
            now: Arc::clone(&self.now),
            before_commit: None,
            allow_title_write: true,
            before_write_send: self.before_write_send.clone(),
        })));
        adapters
    }
}

fn work_deadline(overall: Instant, reserve: Duration) -> Instant {
    let remaining = overall.saturating_duration_since(Instant::now());
    if remaining > reserve {
        overall - reserve
    } else {
        overall
    }
}

pub fn parse_args<I>(args: I) -> Result<(), &'static str>
where
    I: IntoIterator<Item = OsString>,
{
    let args: Vec<OsString> = args.into_iter().take(2).collect();
    match args.as_slice() {
        [only] if only == "--write" => Ok(()),
        _ => Err(USAGE),
    }
}

pub fn resolve_token(token_env: &str) -> Result<String, RunError> {
    match std::env::var_os(token_env) {
        None => {
            return Err(RunError::MissingToken(format!(
                "{token_env} is not set — this check writes a synthetic task and needs a token"
            )));
        }
        Some(raw) => {
            let Some(text) = raw.to_str() else {
                return Err(RunError::InvalidToken(format!(
                    "{token_env} is not valid UTF-8"
                )));
            };
            if text.trim().is_empty() {
                return Err(RunError::MissingToken(format!(
                    "{token_env} is empty — this check writes a synthetic task and needs a token"
                )));
            }
        }
    }
    credentials::resolve_token_option(token_env).map_err(|err| match err {
        TokenError::Missing(message) => RunError::MissingToken(message),
        TokenError::Invalid(message) => RunError::InvalidToken(message),
    })
}

pub fn create_private_home(now_ms: i64) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!(
        "cadet-todoist-write-{}-{now_ms}-{}",
        std::process::id(),
        generate_uuid_v4()
    ));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(&dir)
        .map_err(|err| format!("could not create private check directory: {err}"))?;
    Ok(dir)
}

pub fn run_cli<I>(args: I, token_env: &str, options: RunOptions) -> CliOutcome
where
    I: IntoIterator<Item = OsString>,
{
    if let Err(usage) = parse_args(args) {
        return CliOutcome {
            code: 1,
            stdout: String::new(),
            stderr: format!("{usage}\n"),
        };
    }
    if let Err(err) = resolve_token(token_env) {
        return match err {
            RunError::MissingToken(message) => CliOutcome {
                code: 2,
                stdout: String::new(),
                stderr: format!("{message}\n"),
            },
            RunError::InvalidToken(message) | RunError::Failed(message) => CliOutcome {
                code: 1,
                stdout: String::new(),
                stderr: format!("{message}\n"),
            },
        };
    }
    let home = match create_private_home(options.now_ms()) {
        Ok(home) => home,
        Err(error) => {
            return CliOutcome {
                code: 1,
                stdout: String::new(),
                stderr: format!("{error}\n"),
            };
        }
    };
    let run_result = run(&home, token_env, &options);
    let cleanup_err = std::fs::remove_dir_all(&home).err();
    let mut stderr = String::new();
    if let Some(error) = &cleanup_err {
        stderr.push_str(&format!(
            "could not remove private check directory: {error}\n"
        ));
    }
    match run_result {
        Ok(report) => {
            if let Some(error) = &report.error {
                stderr.push_str(error);
                stderr.push('\n');
            }
            let code = if report.is_ok() && cleanup_err.is_none() {
                0
            } else {
                1
            };
            CliOutcome {
                code,
                stdout: report.render(),
                stderr,
            }
        }
        Err(RunError::MissingToken(message)) => {
            stderr.push_str(&message);
            stderr.push('\n');
            CliOutcome {
                code: 2,
                stdout: String::new(),
                stderr,
            }
        }
        Err(RunError::InvalidToken(message) | RunError::Failed(message)) => {
            stderr.push_str(&message);
            stderr.push('\n');
            CliOutcome {
                code: 1,
                stdout: String::new(),
                stderr,
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct FixtureUserDto {
    id: String,
    #[serde(default)]
    inbox_project_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct FixtureProjectDto {
    id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    is_deleted: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    is_archived: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    shared: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    is_shared: bool,
    #[serde(default)]
    workspace_id: Option<Value>,
    #[serde(default, deserialize_with = "null_as_default")]
    inbox_project: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    is_frozen: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct FixtureSyncAnswer {
    sync_token: String,
    full_sync: bool,
    #[serde(default)]
    user: Option<FixtureUserDto>,
    #[serde(default, deserialize_with = "null_as_default")]
    projects: Vec<FixtureProjectDto>,
    #[serde(default, deserialize_with = "null_as_default")]
    items: Vec<Value>,
    #[serde(
        default,
        alias = "collaborators_states",
        deserialize_with = "null_as_default"
    )]
    collaborator_states: Vec<Value>,
    #[serde(default, deserialize_with = "null_as_default")]
    completed_info: Vec<Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct FixtureWriteAnswer {
    #[serde(default)]
    sync_status: BTreeMap<String, CommandStatus>,
    #[serde(default)]
    temp_id_mapping: BTreeMap<String, String>,
}

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug)]
struct SyncSnapshot {
    projects: BTreeMap<String, FixtureProjectDto>,
    items: BTreeMap<String, Value>,
    collaborator_projects: BTreeSet<String>,
    completed_children: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendErrorKind {
    Refused,
    Uncertain,
}

#[derive(Debug)]
struct SendError {
    kind: SendErrorKind,
    message: String,
}

#[derive(Clone)]
struct FixtureClient {
    agent: ureq::Agent,
    endpoint: String,
    token: String,
}

impl FixtureClient {
    fn new(endpoint: String, token: String) -> Self {
        Self {
            agent: cadet_backend_remote::https_agent(&endpoint),
            endpoint,
            token,
        }
    }

    fn timeout_left(deadline: Instant) -> Result<Duration, SendError> {
        let now = Instant::now();
        if now >= deadline {
            return Err(SendError {
                kind: SendErrorKind::Uncertain,
                message: "deadline exceeded before request".into(),
            });
        }
        Ok((deadline - now).min(REQUEST_TIMEOUT))
    }

    fn user(&self, deadline: Instant) -> Result<FixtureUserDto, SendError> {
        let timeout = Self::timeout_left(deadline)?;
        let sent = self
            .agent
            .get(format!("{}/api/v1/user", self.endpoint))
            .header("Authorization", format!("Bearer {}", self.token))
            .config()
            .timeout_global(Some(timeout))
            .build()
            .call();
        self.read(sent)
    }

    fn sync(&self, checkpoint: &str, deadline: Instant) -> Result<FixtureSyncAnswer, SendError> {
        let timeout = Self::timeout_left(deadline)?;
        let sent = self
            .agent
            .post(format!("{}/api/v1/sync", self.endpoint))
            .header("Authorization", format!("Bearer {}", self.token))
            .config()
            .timeout_global(Some(timeout))
            .build()
            .send_form([
                ("sync_token", checkpoint),
                ("resource_types", SYNC_RESOURCES),
            ]);
        self.read(sent)
    }

    fn send_command(
        &self,
        commands_json: &str,
        deadline: Instant,
    ) -> Result<FixtureWriteAnswer, SendError> {
        let timeout = Self::timeout_left(deadline)?;
        let sent = self
            .agent
            .post(format!("{}/api/v1/sync", self.endpoint))
            .header("Authorization", format!("Bearer {}", self.token))
            .config()
            .timeout_global(Some(timeout))
            .build()
            .send_form([("commands", commands_json)]);
        self.read(sent)
    }

    fn full_sync_fresh(
        &self,
        expected_account: &str,
        deadline: Instant,
    ) -> Result<SyncSnapshot, SendError> {
        let full = self.sync(FULL_SYNC, deadline)?;
        if !full.full_sync {
            return Err(SendError {
                kind: SendErrorKind::Uncertain,
                message: "provider returned incremental answer for full sync".into(),
            });
        }
        verify_sync_user(full.user.as_ref(), expected_account, true)?;
        let follow = self.sync(&full.sync_token, deadline)?;
        fold_sync_answers(full, follow, expected_account)
    }

    fn read<T: serde::de::DeserializeOwned>(
        &self,
        sent: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<T, SendError> {
        let unreachable = |err: ureq::Error| SendError {
            kind: SendErrorKind::Uncertain,
            message: format!("request failed ({})", transport_error_label(&err)),
        };
        let mut answer = sent.map_err(unreachable)?;
        let status = answer.status().as_u16();
        let body = answer
            .body_mut()
            .with_config()
            .limit(MAX_ANSWER_BYTES)
            .read_to_string()
            .map_err(unreachable)?;
        if status != 200 {
            let kind = if status == 401
                || ((400..500).contains(&status) && !matches!(status, 408 | 425 | 429))
            {
                SendErrorKind::Refused
            } else {
                SendErrorKind::Uncertain
            };
            return Err(SendError {
                kind,
                message: format!("provider answered HTTP {status}"),
            });
        }
        serde_json::from_str(&body).map_err(|err| SendError {
            kind: SendErrorKind::Uncertain,
            message: format!("unreadable provider response: {}", without_content(&err)),
        })
    }
}

fn fold_sync_answers(
    full: FixtureSyncAnswer,
    follow: FixtureSyncAnswer,
    expected_account: &str,
) -> Result<SyncSnapshot, SendError> {
    verify_sync_user(follow.user.as_ref(), expected_account, follow.full_sync)?;
    let mut projects = BTreeMap::new();
    let mut items = BTreeMap::new();
    let mut collaborators: BTreeMap<(String, String), bool> = BTreeMap::new();
    let mut completed_children = BTreeSet::new();

    for answer in [full, follow] {
        if answer.full_sync {
            projects.clear();
            items.clear();
            collaborators.clear();
            completed_children.clear();
        }
        for project in answer.projects {
            if project.is_deleted {
                projects.remove(&project.id);
            } else {
                projects.insert(project.id.clone(), project);
            }
        }
        for item in answer.items {
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                return Err(SendError {
                    kind: SendErrorKind::Uncertain,
                    message: "provider returned an item without id".into(),
                });
            };
            if item.get("is_deleted") == Some(&Value::Bool(true)) {
                items.remove(id);
            } else {
                items.insert(id.to_string(), item);
            }
        }
        for entry in answer.collaborator_states {
            let Some(project_id) = entry
                .get("project_id")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
            else {
                return Err(SendError {
                    kind: SendErrorKind::Uncertain,
                    message: "provider returned malformed collaborator_states entry".into(),
                });
            };
            let user_id = entry
                .get("user_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let removed = entry.get("is_deleted") == Some(&Value::Bool(true))
                || matches!(
                    entry.get("state").and_then(Value::as_str),
                    Some("deleted" | "inactive")
                );
            // Missing user_id fails closed so an unknown entry keeps the project marked shared.
            let active = !removed || user_id.is_empty();
            collaborators.insert((project_id.to_string(), user_id), active);
        }
        for entry in answer.completed_info {
            let Some(obj) = entry.as_object() else {
                return Err(SendError {
                    kind: SendErrorKind::Uncertain,
                    message: "provider returned malformed completed_info entry".into(),
                });
            };
            let item_id = match obj.get("item_id") {
                Some(Value::String(id)) if !id.trim().is_empty() => id.as_str(),
                Some(_) => {
                    return Err(SendError {
                        kind: SendErrorKind::Uncertain,
                        message: "provider returned malformed completed_info entry".into(),
                    });
                }
                None => {
                    let is_project_or_section = ["project_id", "section_id"].iter().any(|key| {
                        obj.get(*key)
                            .and_then(Value::as_str)
                            .is_some_and(|id| !id.trim().is_empty())
                    });
                    if is_project_or_section {
                        continue;
                    }
                    return Err(SendError {
                        kind: SendErrorKind::Uncertain,
                        message: "provider returned malformed completed_info entry".into(),
                    });
                }
            };
            let has_completed = match obj.get("completed_items") {
                Some(Value::Number(count)) => count.as_u64() != Some(0),
                Some(_) | None => true,
            };
            if has_completed {
                completed_children.insert(item_id.to_string());
            } else {
                completed_children.remove(item_id);
            }
        }
    }
    let collaborator_projects = collaborators
        .into_iter()
        .filter_map(|((project_id, _), active)| active.then_some(project_id))
        .collect();
    Ok(SyncSnapshot {
        projects,
        items,
        collaborator_projects,
        completed_children,
    })
}

fn verify_sync_user(
    user: Option<&FixtureUserDto>,
    expected_account: &str,
    required: bool,
) -> Result<(), SendError> {
    match user {
        Some(user) if user.id == expected_account => Ok(()),
        Some(_) => Err(SendError {
            kind: SendErrorKind::Refused,
            message: "provider answered for a different account during sync".into(),
        }),
        None if required => Err(SendError {
            kind: SendErrorKind::Refused,
            message: "provider omitted account id during full sync".into(),
        }),
        None => Ok(()),
    }
}

fn transport_error_label(err: &ureq::Error) -> &'static str {
    match err {
        ureq::Error::Timeout(_) => "timeout",
        ureq::Error::HostNotFound => "host_not_found",
        ureq::Error::ConnectionFailed => "connection_failed",
        ureq::Error::Tls(_) => "tls_error",
        _ => "transport_error",
    }
}

fn source_error_label(err: &SourceError) -> &'static str {
    match err {
        SourceError::Config(_) => "config_error",
        SourceError::NoToken(_) => "missing_token",
        SourceError::TokenRejected(_) => "token_rejected",
        SourceError::AccessLost(_) => "access_lost",
        SourceError::ProjectDeleted(_) => "project_deleted",
        SourceError::RateLimited { .. } => "rate_limited",
        SourceError::AccountMismatch(_) => "account_mismatch",
        SourceError::Unsupported(_) => "unsupported",
        SourceError::Unreachable(_) => "unreachable",
        SourceError::ProjectUnavailable(_) => "project_unavailable",
        SourceError::NotServed(_) => "not_served",
        SourceError::Failed(_) => "failed",
    }
}

fn backend_error_label(err: &BackendError) -> &'static str {
    match err {
        BackendError::NotFound => "not_found",
        BackendError::RevisionMismatch => "revision_mismatch",
        BackendError::ProjectBusy => "project_busy",
        BackendError::Unavailable(_) => "unavailable",
        BackendError::ProjectUnavailable(_) => "project_unavailable",
        BackendError::TokenRejected => "token_rejected",
        BackendError::AccessLost(_) => "access_lost",
        BackendError::ProjectDeleted(_) => "project_deleted",
        BackendError::RateLimited { .. } => "rate_limited",
        BackendError::Unsupported { .. } => "unsupported",
        BackendError::Refused(_) => "refused",
        BackendError::WriteUnsent(_) => "write_unsent",
        BackendError::WriteUncertain(_) => "write_uncertain",
        BackendError::Io(_) => "io_error",
        _ => "backend_error",
    }
}

fn without_content(err: &serde_json::Error) -> String {
    let text = err.to_string();
    if text.starts_with("missing field") {
        return text;
    }
    format!(
        "unexpected data at line {} column {}",
        err.line(),
        err.column()
    )
}

fn is_eligible_project(
    project: &FixtureProjectDto,
    listed_ids: &BTreeSet<String>,
    collaborator_projects: &BTreeSet<String>,
) -> bool {
    listed_ids.contains(&project.id)
        && !project.is_deleted
        && !project.is_archived
        && !project.shared
        && !project.is_shared
        && !project.is_frozen
        && project.workspace_id.as_ref().is_none_or(Value::is_null)
        && !collaborator_projects.contains(&project.id)
}

fn is_target_project_eligible(
    snapshot: &SyncSnapshot,
    project_id: &str,
    listed_ids: &BTreeSet<String>,
) -> bool {
    snapshot.projects.get(project_id).is_some_and(|project| {
        is_eligible_project(project, listed_ids, &snapshot.collaborator_projects)
    })
}

fn select_target_project(
    snapshot: &SyncSnapshot,
    inbox_project_id: Option<&str>,
    listed_ids: &BTreeSet<String>,
) -> Option<String> {
    if let Some(inbox_id) = inbox_project_id
        && let Some(project) = snapshot.projects.get(inbox_id)
        && is_eligible_project(project, listed_ids, &snapshot.collaborator_projects)
    {
        return Some(project.id.clone());
    }
    if let Some(inbox) = snapshot.projects.values().find(|project| {
        project.inbox_project
            && is_eligible_project(project, listed_ids, &snapshot.collaborator_projects)
    }) {
        return Some(inbox.id.clone());
    }
    snapshot
        .projects
        .values()
        .find(|project| is_eligible_project(project, listed_ids, &snapshot.collaborator_projects))
        .map(|project| project.id.clone())
}

fn command_error_kind(err: &CommandError) -> SendErrorKind {
    if err
        .http_code
        .is_some_and(|code| (400..500).contains(&code) && !matches!(code, 408 | 425 | 429))
    {
        SendErrorKind::Refused
    } else {
        SendErrorKind::Uncertain
    }
}

fn command_error_label(err: &CommandError) -> String {
    match (err.http_code, err.error_code) {
        (Some(http), Some(code)) => format!("command rejected (HTTP {http}, code {code})"),
        (Some(http), None) => format!("command rejected (HTTP {http})"),
        (None, Some(code)) => format!("command rejected (code {code})"),
        (None, None) => "command rejected".into(),
    }
}

fn item_str<'a>(item: &'a Value, field: &str) -> Option<&'a str> {
    item.get(field).and_then(Value::as_str)
}

fn is_explicitly_false(item: &Value, field: &str) -> bool {
    item.get(field) == Some(&Value::Bool(false))
}

fn is_absent_or_false(item: &Value, field: &str) -> bool {
    matches!(item.get(field), None | Some(Value::Bool(false)))
}

fn strip_mutable_fields(value: &Value) -> Option<serde_json::Map<String, Value>> {
    let mut map = value.as_object()?.clone();
    map.remove("content");
    map.remove("updated_at");
    Some(map)
}

fn raw_json_preserved(before: &Value, after: &Value) -> bool {
    matches!(
        (strip_mutable_fields(before), strip_mutable_fields(after)),
        (Some(a), Some(b)) if a == b
    )
}

fn task_fields_preserved(before: &Task, after: &Task, expected_title: &str) -> bool {
    after.uid == before.uid
        && after.title == expected_title
        && after.created == before.created
        && after.state == before.state
        && after.due == before.due
        && after.priority == before.priority
        && after.tags == before.tags
        && after.parent == before.parent
        && after.depends_on == before.depends_on
        && after.fields == before.fields
        && after.body == before.body
}

fn matches_created_fixture(
    item: &Value,
    project_id: &str,
    expected_title: &str,
    marker: &str,
    expected_description: &str,
) -> bool {
    is_absent_or_false(item, "is_deleted")
        && is_explicitly_false(item, "checked")
        && item_str(item, "project_id") == Some(project_id)
        && item_str(item, "content")
            .is_some_and(|content| content == expected_title && content.contains(marker))
        && item_str(item, "description") == Some(expected_description)
        && item.get("priority").and_then(Value::as_u64) == Some(u64::from(FIXTURE_PRIORITY))
        && item
            .get("due")
            .and_then(|due| due.get("date"))
            .and_then(Value::as_str)
            == Some(FIXTURE_DUE_DATE)
}

fn matches_cleanup_fixture(
    item: &Value,
    project_id: &str,
    initial_title: &str,
    edited_title: &str,
    marker: &str,
    expected_description: &str,
) -> bool {
    let title_ok = item_str(item, "content").is_some_and(|content| {
        content.contains(marker) && (content == initial_title || content == edited_title)
    });
    is_absent_or_false(item, "is_deleted")
        && is_explicitly_false(item, "checked")
        && item_str(item, "project_id") == Some(project_id)
        && title_ok
        && item_str(item, "description") == Some(expected_description)
}

fn has_child_task(snapshot: &SyncSnapshot, parent_id: &str) -> bool {
    if snapshot.completed_children.contains(parent_id) {
        return true;
    }
    snapshot.items.values().any(|item| {
        item.get("is_deleted") != Some(&Value::Bool(true))
            && item_str(item, "parent_id") == Some(parent_id)
    })
}

struct CachedSnapshot {
    listed_ids: BTreeSet<String>,
    revisions: BTreeMap<TaskUid, Revision>,
    active: usize,
}

fn snapshot_cached_tasks(
    reg: &Registry,
    adapters: &AdapterRegistry,
    now_ms: i64,
) -> Result<CachedSnapshot, String> {
    refresh_source_with_adapters(reg, SOURCE, now_ms, adapters, &|_| {})
        .map_err(|err| format!("could not refresh source ({})", source_error_label(&err)))?;
    let index = SqliteIndex::open(&reg.index_path())
        .map_err(|_| "could not open local index".to_string())?;
    let sources = known_sources_with_adapters(reg, adapters).map_err(|err| {
        format!(
            "could not list known sources ({})",
            source_error_label(&err)
        )
    })?;
    let mut listed_ids = BTreeSet::new();
    let mut revisions = BTreeMap::new();
    let mut active = 0usize;
    for source in sources {
        for known in source.projects.iter().filter(|project| project.listed) {
            listed_ids.insert(known.project.remote_id().to_string());
            let tasks = index
                .list_cached_tasks(&known.project.id)
                .map_err(|_| "could not read cached tasks".to_string())?;
            for task in tasks {
                if task.state == "open" {
                    active += 1;
                }
                revisions.insert(task.uid.clone(), revision(&task));
            }
        }
    }
    Ok(CachedSnapshot {
        listed_ids,
        revisions,
        active,
    })
}

fn compare_unrelated(
    baseline: &BTreeMap<TaskUid, Revision>,
    current: &BTreeMap<TaskUid, Revision>,
    exclude: Option<&TaskUid>,
) -> (usize, bool) {
    let unchanged = baseline
        .iter()
        .filter(|(uid, rev)| current.get(*uid) == Some(*rev))
        .count();
    let no_extra = current
        .keys()
        .all(|uid| Some(uid) == exclude || baseline.contains_key(uid));
    (unchanged, unchanged == baseline.len() && no_extra)
}

fn check_local_queues(home: &Path, report: &mut Report) {
    match pending_writes(home) {
        Ok(rows) => report.pending_journal = rows.len(),
        Err(_) => {
            report.pending_journal = 1;
            report.record_error("could not inspect Todoist write journal");
        }
    }
    if home.join("outbox").exists() {
        match cadet_app::outbox::Outbox::open(home).and_then(|outbox| outbox.waiting_changes()) {
            Ok(changes) => report.pending_outbox = changes.len(),
            Err(_) => {
                report.pending_outbox = 1;
                report.record_error("could not inspect local outbox");
            }
        }
    }
}

fn check_account(
    client: &FixtureClient,
    expected_account: &str,
    deadline: Instant,
) -> Result<(), SendError> {
    let live = client.user(deadline)?;
    if live.id != expected_account {
        return Err(SendError {
            kind: SendErrorKind::Refused,
            message: "live account no longer matches initial account".into(),
        });
    }
    Ok(())
}

fn check_deadline(deadline: Instant, phase: &str) -> Result<(), String> {
    if Instant::now() >= deadline {
        return Err(format!("deadline exceeded before {phase}"));
    }
    Ok(())
}

struct FixtureIdentity<'a> {
    account_id: &'a str,
    project_id: &'a str,
    listed_ids: &'a BTreeSet<String>,
    created_id: &'a str,
    initial_title: &'a str,
    edited_title: &'a str,
    marker: &'a str,
    description: &'a str,
}

fn run_cleanup(
    client: &FixtureClient,
    fixture: &FixtureIdentity<'_>,
    deadline: Instant,
    report: &mut Report,
) {
    if let Err(err) = check_deadline(deadline, "cleanup") {
        report.cleanup = PhaseOutcome::Uncertain;
        report.record_error(err);
        return;
    }
    if let Err(err) = check_account(client, fixture.account_id, deadline) {
        report.cleanup = match err.kind {
            SendErrorKind::Refused => PhaseOutcome::Refused,
            SendErrorKind::Uncertain => PhaseOutcome::Uncertain,
        };
        report.record_error(format!("cleanup blocked: {}", err.message));
        return;
    }
    let snapshot = match client.full_sync_fresh(fixture.account_id, deadline) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            report.cleanup = match err.kind {
                SendErrorKind::Refused => PhaseOutcome::Refused,
                SendErrorKind::Uncertain => PhaseOutcome::Uncertain,
            };
            report.record_error(format!("cleanup pre-check failed: {}", err.message));
            return;
        }
    };
    if !is_target_project_eligible(&snapshot, fixture.project_id, fixture.listed_ids) {
        report.cleanup = PhaseOutcome::Refused;
        report.record_error("cleanup refused: target project is no longer eligible");
        return;
    }
    let Some(item) = snapshot.items.get(fixture.created_id) else {
        report.cleanup = PhaseOutcome::Uncertain;
        report.record_error("cleanup refused: fixture task id not found before delete");
        return;
    };
    if !matches_cleanup_fixture(
        item,
        fixture.project_id,
        fixture.initial_title,
        fixture.edited_title,
        fixture.marker,
        fixture.description,
    ) {
        report.cleanup = PhaseOutcome::Refused;
        report.record_error("cleanup refused: fixture identity or marker no longer matches");
        return;
    }
    if has_child_task(&snapshot, fixture.created_id) {
        report.cleanup = PhaseOutcome::Refused;
        report.record_error("cleanup refused: unexpected child task attached to fixture");
        return;
    }

    let delete_uuid = generate_uuid_v4();
    let delete_json = match serde_json::to_string(&json!([{
        "type": "item_delete",
        "uuid": delete_uuid,
        "args": {
            "id": fixture.created_id,
        }
    }])) {
        Ok(body) => body,
        Err(_) => {
            report.cleanup = PhaseOutcome::Failed;
            report.record_error("could not encode delete command");
            return;
        }
    };

    let answer = match client.send_command(&delete_json, deadline) {
        Ok(answer) => answer,
        Err(err) => {
            report.cleanup = match err.kind {
                SendErrorKind::Refused => PhaseOutcome::Refused,
                SendErrorKind::Uncertain => PhaseOutcome::Uncertain,
            };
            report.record_error(format!(
                "cleanup delete {}: {}",
                report.cleanup.as_str(),
                err.message
            ));
            return;
        }
    };

    match answer.sync_status.get(&delete_uuid) {
        Some(status) if status.is_ok() => {}
        Some(CommandStatus::Err(err)) => {
            report.cleanup = match command_error_kind(err) {
                SendErrorKind::Refused => PhaseOutcome::Refused,
                SendErrorKind::Uncertain => PhaseOutcome::Uncertain,
            };
            report.record_error(format!("cleanup {}", command_error_label(err)));
            return;
        }
        Some(CommandStatus::Ok(_)) => {
            report.cleanup = PhaseOutcome::Uncertain;
            report.record_error("cleanup returned unexpected sync_status");
            return;
        }
        None => {
            report.cleanup = PhaseOutcome::Uncertain;
            report.record_error("cleanup response omitted sync_status");
            return;
        }
    }

    match client.full_sync_fresh(fixture.account_id, deadline) {
        Ok(after) => {
            if after.items.contains_key(fixture.created_id) {
                report.cleanup = PhaseOutcome::Failed;
                report.record_error("cleanup verification failed: fixture task still present");
            } else {
                report.deleted = 1;
                report.cleanup = PhaseOutcome::Ok;
                report.cleanup_verified = true;
            }
        }
        Err(err) => {
            report.cleanup = PhaseOutcome::Uncertain;
            report.record_error(format!("cleanup verification failed: {}", err.message));
        }
    }
}

struct EditResult {
    edit_title: PhaseOutcome,
    verify_preserved: PhaseOutcome,
    edited: usize,
    created_uid: Option<TaskUid>,
    error: Option<String>,
}

fn perform_edit_phase(
    reg: &Registry,
    options: &RunOptions,
    client: &FixtureClient,
    fixture: &FixtureIdentity<'_>,
    raw_before: &Value,
    phase_deadline: Instant,
) -> EditResult {
    let mut result = EditResult {
        edit_title: PhaseOutcome::Failed,
        verify_preserved: PhaseOutcome::Skipped,
        edited: 0,
        created_uid: None,
        error: None,
    };
    let adapters = options.adapters();
    if let Err(err) = check_deadline(phase_deadline, "edit_title") {
        result.edit_title = PhaseOutcome::Uncertain;
        result.error = Some(err);
        return result;
    }
    if let Err(err) =
        refresh_source_with_adapters(reg, SOURCE, options.now_ms(), &adapters, &|_| {})
    {
        result.error = Some(format!(
            "refresh before title edit failed ({})",
            source_error_label(&err)
        ));
        return result;
    }
    if let Err(err) = check_deadline(phase_deadline, "open_project") {
        result.edit_title = PhaseOutcome::Uncertain;
        result.error = Some(err);
        return result;
    }
    let Ok(project) = reg.source_project(SOURCE, fixture.project_id) else {
        result.error = Some("could not resolve target project in registry".into());
        return result;
    };
    let opened = match open_remote_with_adapters(reg, &project, &adapters) {
        Ok(opened) => opened,
        Err(err) => {
            result.edit_title = match err {
                SourceError::AccountMismatch(_) => PhaseOutcome::Refused,
                _ => PhaseOutcome::Failed,
            };
            result.error = Some(format!(
                "could not open Todoist project ({})",
                source_error_label(&err)
            ));
            return result;
        }
    };
    let Some(binding) = opened.binding.as_ref() else {
        result.error = Some("opened Todoist project reported no source binding".into());
        return result;
    };
    let uid = derive_task_uid(
        &binding.key(),
        &ProviderTaskId::account_wide(fixture.created_id),
    );
    result.created_uid = Some(uid.clone());
    if let Err(err) = check_deadline(phase_deadline, "read_fixture") {
        result.edit_title = PhaseOutcome::Uncertain;
        result.error = Some(err);
        return result;
    }
    let task = match opened.backend.get(uid.clone()) {
        Ok(Some(task)) => task,
        Ok(None) => {
            result.error = Some("fixture task not found through Cadet backend".into());
            return result;
        }
        Err(err) => {
            result.error = Some(format!(
                "could not read fixture task ({})",
                backend_error_label(&err)
            ));
            return result;
        }
    };
    let expected_title_ok = task.title == fixture.initial_title
        && task.title.contains(fixture.marker)
        && task.body == fixture.description
        && task.priority.as_str() == "p2"
        && task.due.as_deref() == Some(FIXTURE_DUE_DATE)
        && task.tags.is_empty()
        && task.parent.is_none();
    if !expected_title_ok {
        result.error = Some("fixture task did not match before edit".into());
        return result;
    }
    if let Err(err) = check_deadline(phase_deadline, "put_title") {
        result.edit_title = PhaseOutcome::Uncertain;
        result.error = Some(err);
        return result;
    }
    let base_rev = revision(&task);
    let before_edit = task.clone();
    let edited_task = Task {
        title: fixture.edited_title.to_string(),
        ..task
    };
    let updated_rev = match opened
        .backend
        .put(edited_task, Some(base_rev), PutOptions::default())
    {
        Ok(updated_rev) => updated_rev,
        Err(BackendError::WriteUncertain(_)) => {
            result.edit_title = PhaseOutcome::Uncertain;
            result.error = Some("title edit outcome is uncertain".into());
            return result;
        }
        Err(
            BackendError::Refused(_)
            | BackendError::TokenRejected
            | BackendError::Unsupported { .. }
            | BackendError::RevisionMismatch
            | BackendError::WriteUnsent(_),
        ) => {
            result.edit_title = PhaseOutcome::Refused;
            result.error = Some("title edit was refused".into());
            return result;
        }
        Err(_) => {
            result.edit_title = PhaseOutcome::Failed;
            result.error = Some("title edit failed".into());
            return result;
        }
    };
    result.edited = 1;
    result.edit_title = PhaseOutcome::Ok;
    options.emit(Step::AfterEdit);
    if let Err(err) = check_deadline(phase_deadline, "verify_preserved") {
        result.verify_preserved = PhaseOutcome::Uncertain;
        result.error = Some(err);
        return result;
    }
    let after_task = match opened.backend.get(uid) {
        Ok(Some(after_task)) => after_task,
        Ok(None) => {
            result.verify_preserved = PhaseOutcome::Failed;
            result.error = Some("fixture task missing after title edit".into());
            return result;
        }
        Err(err) => {
            result.verify_preserved = PhaseOutcome::Failed;
            result.error = Some(format!(
                "post-edit reread failed ({})",
                backend_error_label(&err)
            ));
            return result;
        }
    };
    let cadet_ok = task_fields_preserved(&before_edit, &after_task, fixture.edited_title)
        && revision(&after_task) == updated_rev;
    match client.full_sync_fresh(fixture.account_id, phase_deadline) {
        Ok(sync_after) => {
            let raw_ok = sync_after.items.get(fixture.created_id).is_some_and(|raw| {
                item_str(raw, "content") == Some(fixture.edited_title)
                    && raw_json_preserved(raw_before, raw)
            });
            if cadet_ok && raw_ok {
                result.verify_preserved = PhaseOutcome::Ok;
            } else {
                result.verify_preserved = PhaseOutcome::Failed;
                result.error = Some("title edit verification failed: field mismatch".into());
            }
        }
        Err(err) => {
            result.verify_preserved = PhaseOutcome::Uncertain;
            result.error = Some(format!(
                "post-edit sync verification failed: {}",
                err.message
            ));
        }
    }
    result
}

pub fn run(home: &Path, token_env: &str, options: &RunOptions) -> Result<Report, RunError> {
    let token = resolve_token(token_env)?;
    let overall_deadline = options.deadline;
    let phase_deadline = work_deadline(overall_deadline, options.cleanup_reserve);
    let client = FixtureClient::new(options.url.clone(), token);
    let mut report = Report::empty();

    if let Err(err) = check_deadline(phase_deadline, "setup") {
        report.record_error(err);
        return Ok(report);
    }

    let user = match client.user(phase_deadline) {
        Ok(user) => user,
        Err(err) => {
            report.record_error(format!("initial user lookup failed: {}", err.message));
            return Ok(report);
        }
    };
    let account_id = user.id;
    let config = SourceConfig {
        kind: TODOIST_SOURCE.into(),
        url: Some(options.url.clone()),
        account: Some(account_id.clone()),
        projects: None,
        exclude: Vec::new(),
        token_env: Some(token_env.to_string()),
        renames: Default::default(),
    };
    let load = || {
        Registry::load_from(home.to_path_buf())
            .map_err(|_| "could not load check registry".to_string())
    };
    let mut reg = match load() {
        Ok(reg) => reg,
        Err(err) => {
            report.record_error(err);
            return Ok(report);
        }
    };
    let now_ms = options.now_ms();
    if let Err(err) = check_deadline(phase_deadline, "source discovery") {
        report.record_error(err);
        return Ok(report);
    }
    let checked = match check_source_with_adapters(
        &reg,
        SOURCE,
        config,
        None,
        false,
        &options.adapters(),
        &|_| {},
    ) {
        Ok(checked) => checked,
        Err(err) => {
            report.record_error(format!(
                "source discovery failed ({})",
                source_error_label(&err)
            ));
            return Ok(report);
        }
    };
    if checked.discovery().account.as_deref() != Some(account_id.as_str()) {
        report.record_error("source discovery returned a different account");
        return Ok(report);
    }
    if let Err(err) = save_source(&mut reg, &checked, now_ms) {
        report.record_error(format!(
            "could not save source listing ({})",
            source_error_label(&err)
        ));
        return Ok(report);
    }

    let reg = match load() {
        Ok(reg) => reg,
        Err(err) => {
            report.record_error(err);
            return Ok(report);
        }
    };
    if let Err(err) = check_deadline(phase_deadline, "baseline refresh") {
        report.record_error(err);
        return Ok(report);
    }
    let CachedSnapshot {
        listed_ids,
        revisions: baseline_tasks,
        active: active_before,
    } = match snapshot_cached_tasks(&reg, &options.adapters(), options.now_ms()) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            report.record_error(err);
            return Ok(report);
        }
    };
    report.projects = listed_ids.len();
    report.active_before = active_before;
    report.unrelated_checked = baseline_tasks.len();

    let initial_raw = match client.full_sync_fresh(&account_id, phase_deadline) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            report.record_error(format!("initial full sync failed: {}", err.message));
            return Ok(report);
        }
    };
    let Some(target_project_id) =
        select_target_project(&initial_raw, user.inbox_project_id.as_deref(), &listed_ids)
    else {
        report.record_error("no eligible personal non-shared project found for fixture");
        return Ok(report);
    };

    let run_id = generate_uuid_v4();
    let marker = format!("[cadet-synth:{run_id}]");
    let initial_title = format!("Cadet synthetic write check {marker} before");
    let edited_title = format!("Cadet synthetic write check {marker} after");
    let fixture_description = format!("Synthetic verification fixture {marker}");

    if initial_raw
        .items
        .values()
        .any(|item| item_str(item, "content").is_some_and(|text| text.contains(&marker)))
    {
        report.record_error("run marker already exists in account before create");
        return Ok(report);
    }

    if let Err(err) = check_deadline(phase_deadline, "create") {
        report.create = PhaseOutcome::Uncertain;
        report.record_error(err);
        return Ok(report);
    }
    if let Err(err) = check_account(&client, &account_id, phase_deadline) {
        report.create = match err.kind {
            SendErrorKind::Refused => PhaseOutcome::Refused,
            SendErrorKind::Uncertain => PhaseOutcome::Uncertain,
        };
        report.record_error(format!("create blocked: {}", err.message));
        return Ok(report);
    }

    let add_uuid = generate_uuid_v4();
    let temp_id = generate_uuid_v4();
    let add_json = match serde_json::to_string(&json!([{
        "type": "item_add",
        "temp_id": temp_id,
        "uuid": add_uuid,
        "args": {
            "content": initial_title,
            "description": fixture_description,
            "project_id": target_project_id,
            "priority": FIXTURE_PRIORITY,
            "due": { "date": FIXTURE_DUE_DATE },
            "labels": [],
            "auto_parse_labels": false,
            "auto_reminder": false,
        }
    }])) {
        Ok(body) => body,
        Err(_) => {
            report.create = PhaseOutcome::Failed;
            report.record_error("could not encode create command");
            return Ok(report);
        }
    };

    let add_answer = match client.send_command(&add_json, phase_deadline) {
        Ok(answer) => answer,
        Err(err) => {
            report.create = match err.kind {
                SendErrorKind::Refused => PhaseOutcome::Refused,
                SendErrorKind::Uncertain => PhaseOutcome::Uncertain,
            };
            report.cleanup = PhaseOutcome::Skipped;
            report.record_error(format!(
                "create {}: {}",
                report.create.as_str(),
                err.message
            ));
            return Ok(report);
        }
    };

    let created_id = match add_answer.sync_status.get(&add_uuid) {
        Some(status) if status.is_ok() => {
            match add_answer
                .temp_id_mapping
                .get(&temp_id)
                .map(|id| id.trim())
                .filter(|id| !id.is_empty())
            {
                Some(id) => id.to_string(),
                None => {
                    report.create = PhaseOutcome::Uncertain;
                    report.cleanup = PhaseOutcome::Skipped;
                    report.record_error("create returned ok without a usable temp_id_mapping");
                    return Ok(report);
                }
            }
        }
        Some(CommandStatus::Err(err)) => {
            report.create = match command_error_kind(err) {
                SendErrorKind::Refused => PhaseOutcome::Refused,
                SendErrorKind::Uncertain => PhaseOutcome::Uncertain,
            };
            report.cleanup = PhaseOutcome::Skipped;
            report.record_error(format!("create {}", command_error_label(err)));
            return Ok(report);
        }
        Some(CommandStatus::Ok(_)) => {
            report.create = PhaseOutcome::Uncertain;
            report.cleanup = PhaseOutcome::Skipped;
            report.record_error("create returned unexpected sync_status");
            return Ok(report);
        }
        None => {
            report.create = PhaseOutcome::Uncertain;
            report.cleanup = PhaseOutcome::Skipped;
            report.record_error("create response omitted sync_status");
            return Ok(report);
        }
    };

    if initial_raw.items.contains_key(&created_id) {
        report.create = PhaseOutcome::Uncertain;
        report.cleanup = PhaseOutcome::Skipped;
        report.record_error("create returned an id that already existed in the account");
        return Ok(report);
    }

    report.created = 1;
    let fixture = FixtureIdentity {
        account_id: &account_id,
        project_id: &target_project_id,
        listed_ids: &listed_ids,
        created_id: &created_id,
        initial_title: &initial_title,
        edited_title: &edited_title,
        marker: &marker,
        description: &fixture_description,
    };

    let raw_before = match client.full_sync_fresh(&account_id, phase_deadline) {
        Ok(snapshot) => match snapshot.items.get(&created_id).cloned() {
            Some(item)
                if matches_created_fixture(
                    &item,
                    &target_project_id,
                    &initial_title,
                    &marker,
                    &fixture_description,
                ) =>
            {
                report.create = PhaseOutcome::Ok;
                if !is_target_project_eligible(&snapshot, &target_project_id, &listed_ids) {
                    report.edit_title = PhaseOutcome::Refused;
                    report.verify_preserved = PhaseOutcome::Skipped;
                    report.record_error("edit refused: target project is no longer eligible");
                    None
                } else {
                    Some(item)
                }
            }
            Some(_) => {
                report.create = PhaseOutcome::Failed;
                report.edit_title = PhaseOutcome::Skipped;
                report.verify_preserved = PhaseOutcome::Skipped;
                report
                    .record_error("create verification failed: fixture fields or marker mismatch");
                None
            }
            None => {
                report.create = PhaseOutcome::Uncertain;
                report.edit_title = PhaseOutcome::Skipped;
                report.verify_preserved = PhaseOutcome::Skipped;
                report.record_error("create verification failed: returned id missing from sync");
                None
            }
        },
        Err(err) => {
            report.create = PhaseOutcome::Uncertain;
            report.edit_title = PhaseOutcome::Skipped;
            report.verify_preserved = PhaseOutcome::Skipped;
            report.record_error(format!("create verification sync failed: {}", err.message));
            None
        }
    };

    if let Some(raw_before) = raw_before {
        options.emit(Step::AfterCreate);
        options.emit(Step::BeforeEdit);
        let edit = perform_edit_phase(
            &reg,
            options,
            &client,
            &fixture,
            &raw_before,
            phase_deadline,
        );
        report.edit_title = edit.edit_title;
        report.verify_preserved = edit.verify_preserved;
        report.edited = edit.edited;
        let created_uid = edit.created_uid;
        if let Some(err) = edit.error {
            report.record_error(err);
        }

        check_local_queues(home, &mut report);

        if report.verify_preserved == PhaseOutcome::Ok {
            match check_deadline(phase_deadline, "post-edit unrelated check")
                .and_then(|()| snapshot_cached_tasks(&reg, &options.adapters(), options.now_ms()))
            {
                Ok(current) => {
                    let (unchanged, ok) = compare_unrelated(
                        &baseline_tasks,
                        &current.revisions,
                        created_uid.as_ref(),
                    );
                    report.unrelated_unchanged = unchanged;
                    report.unrelated_ok = ok;
                    if !ok {
                        report.record_error("unrelated task changed after title edit");
                    }
                }
                Err(err) => {
                    report.unrelated_ok = false;
                    report.record_error(format!("post-edit unrelated task check failed: {err}"));
                }
            }
        }
    }

    options.emit(Step::BeforeDelete);
    run_cleanup(&client, &fixture, overall_deadline, &mut report);

    if report.cleanup_verified {
        match check_deadline(overall_deadline, "post-cleanup refresh")
            .and_then(|()| snapshot_cached_tasks(&reg, &options.adapters(), options.now_ms()))
        {
            Ok(after) => {
                report.active_after = Some(after.active);
                let (unchanged, ok) = compare_unrelated(&baseline_tasks, &after.revisions, None);
                report.unrelated_unchanged = unchanged;
                let projects_ok = after.listed_ids == listed_ids;
                let counts_ok = after.active == active_before;
                let overall_ok = ok && projects_ok && counts_ok;
                if report.verify_preserved == PhaseOutcome::Ok {
                    report.unrelated_ok = report.unrelated_ok && overall_ok;
                } else {
                    report.unrelated_ok = overall_ok;
                }
                if !overall_ok {
                    report.record_error("post-cleanup account state differs from baseline");
                }
            }
            Err(err) => {
                report.unrelated_ok = false;
                report.record_error(format!("post-cleanup refresh failed: {err}"));
            }
        }
    }

    check_local_queues(home, &mut report);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_accepts_only_sole_write_flag() {
        assert!(parse_args([OsString::from("--write")]).is_ok());
        assert!(parse_args(Vec::<OsString>::new()).is_err());
        assert!(parse_args([OsString::from("--read")]).is_err());
        assert!(parse_args([OsString::from("--write"), OsString::from("--extra")]).is_err());
        assert!(parse_args([OsString::from("--write"), OsString::from("--write")]).is_err());
    }

    #[test]
    fn select_target_project_skips_shared_is_shared_workspace_collaborator_archived_frozen() {
        let listed = BTreeSet::from([
            "p-shared".into(),
            "p-is-shared".into(),
            "p-workspace".into(),
            "p-collab".into(),
            "p-archived".into(),
            "p-frozen".into(),
            "p-personal".into(),
            "p-z-inbox".into(),
        ]);
        let make = |id: &str| FixtureProjectDto {
            id: id.to_string(),
            is_deleted: false,
            is_archived: false,
            shared: false,
            is_shared: false,
            workspace_id: None,
            inbox_project: false,
            is_frozen: false,
        };
        let snapshot = SyncSnapshot {
            projects: BTreeMap::from([
                (
                    "p-shared".into(),
                    FixtureProjectDto {
                        shared: true,
                        inbox_project: true,
                        ..make("p-shared")
                    },
                ),
                (
                    "p-is-shared".into(),
                    FixtureProjectDto {
                        is_shared: true,
                        ..make("p-is-shared")
                    },
                ),
                (
                    "p-workspace".into(),
                    FixtureProjectDto {
                        workspace_id: Some(json!(12345)),
                        ..make("p-workspace")
                    },
                ),
                ("p-collab".into(), make("p-collab")),
                (
                    "p-archived".into(),
                    FixtureProjectDto {
                        is_archived: true,
                        ..make("p-archived")
                    },
                ),
                (
                    "p-frozen".into(),
                    FixtureProjectDto {
                        is_frozen: true,
                        ..make("p-frozen")
                    },
                ),
                ("p-personal".into(), make("p-personal")),
                ("p-z-inbox".into(), make("p-z-inbox")),
            ]),
            items: BTreeMap::new(),
            collaborator_projects: BTreeSet::from(["p-collab".into()]),
            completed_children: BTreeSet::new(),
        };
        assert_eq!(
            select_target_project(&snapshot, Some("p-z-inbox"), &listed).as_deref(),
            Some("p-z-inbox")
        );
        assert_eq!(
            select_target_project(&snapshot, Some("p-shared"), &listed).as_deref(),
            Some("p-personal")
        );
        assert_eq!(
            select_target_project(&snapshot, Some("p-is-shared"), &listed).as_deref(),
            Some("p-personal")
        );
        assert_eq!(
            select_target_project(&snapshot, Some("p-workspace"), &listed).as_deref(),
            Some("p-personal")
        );
        assert_eq!(
            select_target_project(&snapshot, Some("p-collab"), &listed).as_deref(),
            Some("p-personal")
        );
        let ineligible_only = SyncSnapshot {
            projects: BTreeMap::from([
                (
                    "p-is-shared".into(),
                    FixtureProjectDto {
                        is_shared: true,
                        ..make("p-is-shared")
                    },
                ),
                (
                    "p-workspace".into(),
                    FixtureProjectDto {
                        workspace_id: Some(json!("ws-1")),
                        ..make("p-workspace")
                    },
                ),
                ("p-collab".into(), make("p-collab")),
            ]),
            items: BTreeMap::new(),
            collaborator_projects: BTreeSet::from(["p-collab".into()]),
            completed_children: BTreeSet::new(),
        };
        assert_eq!(
            select_target_project(&ineligible_only, Some("p-is-shared"), &listed),
            None
        );
    }

    #[test]
    fn raw_json_preservation_ignores_only_content_and_updated_at() {
        let before = json!({
            "id": "synth-1",
            "content": "before",
            "updated_at": "2027-01-01T00:00:00Z",
            "description": "keep",
            "priority": 3,
            "x_provider_meta": {"a": 1},
        });
        let unchanged_other = json!({
            "id": "synth-1",
            "content": "after",
            "updated_at": "2027-01-01T00:01:00Z",
            "description": "keep",
            "priority": 3,
            "x_provider_meta": {"a": 1},
        });
        let changed_meta = json!({
            "id": "synth-1",
            "content": "after",
            "updated_at": "2027-01-01T00:01:00Z",
            "description": "keep",
            "priority": 3,
            "x_provider_meta": {"a": 2},
        });
        assert!(raw_json_preserved(&before, &unchanged_other));
        assert!(!raw_json_preserved(&before, &changed_meta));
    }

    #[test]
    fn cleanup_check_requires_exact_marker_explicit_booleans_and_rejects_children() {
        let marker = "[cadet-synth:abc]";
        let initial = format!("Cadet synthetic write check {marker} before");
        let edited = format!("Cadet synthetic write check {marker} after");
        let desc = format!("Synthetic verification fixture {marker}");
        let valid = json!({
            "id": "synth-1",
            "project_id": "p-1",
            "content": edited,
            "description": desc,
            "checked": false,
            "is_deleted": false,
        });
        assert!(matches_cleanup_fixture(
            &valid, "p-1", &initial, &edited, marker, &desc
        ));
        let malformed_checked = json!({
            "id": "synth-1",
            "project_id": "p-1",
            "content": edited,
            "description": desc,
            "checked": 1,
            "is_deleted": false,
        });
        assert!(!matches_cleanup_fixture(
            &malformed_checked,
            "p-1",
            &initial,
            &edited,
            marker,
            &desc
        ));
        let malformed_deleted = json!({
            "id": "synth-1",
            "project_id": "p-1",
            "content": edited,
            "description": desc,
            "checked": false,
            "is_deleted": "true",
        });
        assert!(!matches_cleanup_fixture(
            &malformed_deleted,
            "p-1",
            &initial,
            &edited,
            marker,
            &desc
        ));
        let snapshot_with_child = SyncSnapshot {
            projects: BTreeMap::new(),
            items: BTreeMap::from([
                ("synth-1".into(), valid.clone()),
                (
                    "child-1".into(),
                    json!({"id": "child-1", "parent_id": "synth-1", "is_deleted": false}),
                ),
            ]),
            collaborator_projects: BTreeSet::new(),
            completed_children: BTreeSet::new(),
        };
        assert!(has_child_task(&snapshot_with_child, "synth-1"));
        let snapshot_with_completed_child = SyncSnapshot {
            projects: BTreeMap::new(),
            items: BTreeMap::from([("synth-1".into(), valid.clone())]),
            collaborator_projects: BTreeSet::new(),
            completed_children: BTreeSet::from(["synth-1".into()]),
        };
        assert!(has_child_task(&snapshot_with_completed_child, "synth-1"));
        let snapshot_deleted_child = SyncSnapshot {
            projects: BTreeMap::new(),
            items: BTreeMap::from([
                ("synth-1".into(), valid),
                (
                    "child-1".into(),
                    json!({"id": "child-1", "parent_id": "synth-1", "is_deleted": true}),
                ),
            ]),
            collaborator_projects: BTreeSet::new(),
            completed_children: BTreeSet::new(),
        };
        assert!(!has_child_task(&snapshot_deleted_child, "synth-1"));
    }

    #[test]
    fn report_renders_not_run_for_unmeasured_active_after() {
        let report = Report::empty();
        assert!(!report.is_ok());
        assert!(report.render().contains("active_after        not_run\n"));
    }

    #[test]
    fn fold_sync_answers_clears_on_follow_full_sync_and_fails_closed() {
        let user = Some(FixtureUserDto {
            id: "u-alpha".into(),
            inbox_project_id: None,
        });
        let full = FixtureSyncAnswer {
            sync_token: "c1".into(),
            full_sync: true,
            user: user.clone(),
            projects: Vec::new(),
            items: vec![json!({"id": "t-stale"})],
            collaborator_states: vec![json!({"project_id": "p-1", "is_deleted": true})],
            completed_info: vec![
                json!({"project_id": "p-1", "archived_sections": 0, "completed_items": 3}),
                json!({"section_id": "s-1", "completed_items": 2}),
                json!({"item_id": "t-parent", "completed_items": "bad"}),
                json!({"item_id": "t-missing-count"}),
            ],
        };
        let follow_missing_user = FixtureSyncAnswer {
            sync_token: "c2".into(),
            full_sync: true,
            user: None,
            projects: Vec::new(),
            items: Vec::new(),
            collaborator_states: Vec::new(),
            completed_info: Vec::new(),
        };
        assert_eq!(
            fold_sync_answers(full.clone(), follow_missing_user, "u-alpha")
                .unwrap_err()
                .kind,
            SendErrorKind::Refused
        );
        let follow_full = FixtureSyncAnswer {
            sync_token: "c2".into(),
            full_sync: true,
            user: user.clone(),
            projects: Vec::new(),
            items: vec![json!({"id": "t-fresh"})],
            collaborator_states: Vec::new(),
            completed_info: Vec::new(),
        };
        let snap = fold_sync_answers(full.clone(), follow_full, "u-alpha").unwrap();
        assert!(!snap.items.contains_key("t-stale"));
        assert!(snap.items.contains_key("t-fresh"));
        assert!(snap.collaborator_projects.is_empty());
        assert!(snap.completed_children.is_empty());
        let follow_inc = FixtureSyncAnswer {
            sync_token: "c2".into(),
            full_sync: false,
            user: user.clone(),
            projects: Vec::new(),
            items: Vec::new(),
            collaborator_states: Vec::new(),
            completed_info: Vec::new(),
        };
        let inc_snap = fold_sync_answers(full.clone(), follow_inc, "u-alpha").unwrap();
        assert!(inc_snap.collaborator_projects.contains("p-1"));
        assert!(inc_snap.completed_children.contains("t-parent"));
        assert!(inc_snap.completed_children.contains("t-missing-count"));
        let follow_missing_item_id = FixtureSyncAnswer {
            sync_token: "c2".into(),
            full_sync: false,
            user: user.clone(),
            projects: Vec::new(),
            items: Vec::new(),
            collaborator_states: Vec::new(),
            completed_info: vec![json!({"completed_items": 1})],
        };
        assert_eq!(
            fold_sync_answers(full.clone(), follow_missing_item_id, "u-alpha")
                .unwrap_err()
                .kind,
            SendErrorKind::Uncertain
        );
        for bad_completed in [
            json!("bad"),
            json!({"item_id": ""}),
            json!({"item_id": 123}),
        ] {
            let follow_bad = FixtureSyncAnswer {
                sync_token: "c2".into(),
                full_sync: false,
                user: user.clone(),
                projects: Vec::new(),
                items: Vec::new(),
                collaborator_states: Vec::new(),
                completed_info: vec![bad_completed],
            };
            assert_eq!(
                fold_sync_answers(full.clone(), follow_bad, "u-alpha")
                    .unwrap_err()
                    .kind,
                SendErrorKind::Uncertain
            );
        }
        let follow_bad_collab = FixtureSyncAnswer {
            sync_token: "c2".into(),
            full_sync: false,
            user,
            projects: Vec::new(),
            items: Vec::new(),
            collaborator_states: vec![json!({"user_id": "u-other", "state": "active"})],
            completed_info: Vec::new(),
        };
        assert_eq!(
            fold_sync_answers(full, follow_bad_collab, "u-alpha")
                .unwrap_err()
                .kind,
            SendErrorKind::Uncertain
        );
    }
}
