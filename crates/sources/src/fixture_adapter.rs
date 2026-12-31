use crate::adapter::{
    AccountBinding, AdapterDescriptor, ConnectContext, DiscoveredProject, ListingCompleteness,
    OpenProjectOptions, ProjectAccess, SourceAdapter, SourceBackend, SourceConnection,
    SourceDiscovery,
};
use crate::identity::{ProviderTaskId, ProviderTaskRecord, derive_task_uid, map_provider_tasks};
use crate::{SourceError, credentials};
use cadet_core::{
    Backend, BackendError, ChangeSet, Cursor, Observed, Priority, ProjectConfig, PutOptions,
    Revision, Snapshot, SourceCapabilities, Task, TaskKey, TaskUid, Workflow, revision,
};
use cadet_registry::SourceConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

pub const FIXTURE_SOURCE: &str = "fixture";

pub struct ReadOnlyFixtureAdapter;

impl SourceAdapter for ReadOnlyFixtureAdapter {
    fn descriptor(&self) -> AdapterDescriptor {
        AdapterDescriptor {
            kind: FIXTURE_SOURCE.to_string(),
            label: "Read-only fixture".to_string(),
            requires_url: true,
            default_url: None,
            requires_explicit_account: true,
            capabilities: SourceCapabilities::read_only(),
        }
    }

    fn validate_config(&self, name: &str, config: &SourceConfig) -> Result<(), SourceError> {
        let Some(url) = config.url.as_deref() else {
            return Err(SourceError::Config(format!(
                "source `{name}`: missing `url`"
            )));
        };
        cadet_backend_remote::normalize_base_url(url)
            .map_err(|err| SourceError::Config(format!("source `{name}`: invalid `url`: {err}")))?;
        Ok(())
    }

    fn connect(
        &self,
        ctx: ConnectContext<'_>,
        warn: &dyn Fn(&str),
    ) -> Result<Arc<dyn SourceConnection>, SourceError> {
        let url = ctx.config.url.as_deref().ok_or_else(|| {
            SourceError::Config(format!("source `{}`: missing `url`", ctx.source_name))
        })?;
        let endpoint = cadet_backend_remote::normalize_base_url(url).map_err(|err| {
            SourceError::Config(format!(
                "source `{}`: invalid `url`: {err}",
                ctx.source_name
            ))
        })?;
        let insecure = credentials::insecure_url_warning(&endpoint);
        for warning in ctx.token.warnings.iter().chain(&insecure) {
            warn(warning);
        }
        let proxy =
            ureq::Proxy::try_from_env().filter(|_| !cadet_backend_remote::is_loopback(&endpoint));
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(10)))
            .max_redirects(0)
            .http_status_as_error(false)
            .proxy(proxy)
            .build()
            .into();
        Ok(Arc::new(FixtureConnection {
            source_name: ctx.source_name.to_string(),
            endpoint,
            token: ctx.token.value,
            agent,
        }))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FixtureWhoami {
    pub account_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FixtureProjectItem {
    pub id: String,
    pub provider_id: String,
    pub name: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FixtureProjectsPage {
    pub account_id: Option<String>,
    pub projects: Vec<FixtureProjectItem>,
    pub next_cursor: Option<String>,
    pub checkpoint: Option<String>,
    #[serde(default)]
    pub partial: bool,
    pub partial_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FixtureProjectConfigDto {
    pub account_id: Option<String>,
    pub name: String,
    pub prefix: String,
    pub states: Vec<String>,
    pub initial: String,
    pub terminal: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FixtureTaskDto {
    pub provider_id: String,
    #[serde(default)]
    pub id_scope: Option<String>,
    pub title: String,
    pub state: String,
    pub created: String,
    pub updated: String,
    pub due: Option<String>,
    #[serde(default = "default_priority")]
    pub priority: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub parent_id: Option<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub body: String,
}

fn default_priority() -> String {
    "normal".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FixtureTasksPage {
    pub account_id: Option<String>,
    pub mode: String,
    pub tasks: Vec<FixtureTaskDto>,
    #[serde(default)]
    pub deleted_ids: Vec<String>,
    pub next_cursor: Option<String>,
    pub checkpoint: Option<String>,
    pub partial_reason: Option<String>,
}

#[derive(Clone)]
struct FixtureConnection {
    source_name: String,
    endpoint: String,
    token: String,
    agent: ureq::Agent,
}

impl FixtureConnection {
    fn get_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T, BackendError> {
        let url = format!("{}{path}", self.endpoint);
        let response = self
            .agent
            .get(&url)
            .header("Authorization", &format!("Bearer {}", self.token))
            .call()
            .map_err(|err| BackendError::Unavailable(err.to_string()))?;
        let status = response.status().as_u16();
        let retry_after_ms = response
            .headers()
            .get("Retry-After")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|secs| secs.saturating_mul(1000));
        let body = response
            .into_body()
            .read_to_string()
            .map_err(|err| BackendError::Unavailable(err.to_string()))?;
        match status {
            200 => serde_json::from_str(&body)
                .map_err(|err| BackendError::Io(format!("malformed fixture response: {err}"))),
            401 => Err(BackendError::TokenRejected),
            403 => Err(BackendError::AccessLost(non_empty_body(
                &body,
                "permission denied by fixture source",
            ))),
            404 => Err(BackendError::NotFound),
            410 => Err(BackendError::ProjectDeleted(non_empty_body(
                &body,
                "project deleted on fixture source",
            ))),
            429 => Err(BackendError::RateLimited {
                reason: non_empty_body(&body, "fixture rate limit exceeded"),
                retry_after_ms,
            }),
            500..=599 => Err(BackendError::Unavailable(non_empty_body(
                &body,
                &format!("fixture server returned HTTP {status}"),
            ))),
            other => Err(BackendError::Io(format!(
                "fixture server returned unexpected HTTP {other}"
            ))),
        }
    }

    fn verify_account(&self, expected: &str, reported: Option<&str>) -> Result<(), BackendError> {
        match reported.map(str::trim) {
            Some(actual) if !actual.is_empty() && actual == expected => Ok(()),
            Some(actual) if !actual.is_empty() => Err(BackendError::Refused(format!(
                "fixture account mismatch: expected `{expected}`, got `{actual}`"
            ))),
            _ => Err(BackendError::Refused(
                "fixture response omitted a verifiable account identity".into(),
            )),
        }
    }

    fn resolve_live_account(&self) -> Result<String, SourceError> {
        let whoami: FixtureWhoami = self
            .get_json("/whoami")
            .map_err(|err| SourceError::from_backend(&self.source_name, &err))?;
        let raw = whoami.account_id.ok_or_else(|| {
            SourceError::AccountMismatch(format!(
                "source `{}` did not report an account identity",
                self.source_name
            ))
        })?;
        let binding = AccountBinding::parse_explicit(&raw)?;
        Ok(binding.as_id().unwrap_or("").to_string())
    }
}

fn non_empty_body(body: &str, fallback: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn parse_project_access(raw: &str) -> ProjectAccess {
    match raw {
        "listed" => ProjectAccess::Listed,
        "lost_access" => ProjectAccess::LostAccess,
        "deleted" => ProjectAccess::Deleted,
        _ => ProjectAccess::Unlisted,
    }
}

impl SourceConnection for FixtureConnection {
    fn kind(&self) -> &str {
        FIXTURE_SOURCE
    }

    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::read_only()
    }

    fn account_id(&self) -> Result<Option<String>, SourceError> {
        Ok(Some(self.resolve_live_account()?))
    }

    fn discover(&self, checkpoint: Option<&[u8]>) -> Result<SourceDiscovery, SourceError> {
        let account = self.resolve_live_account()?;
        let mut cursor = checkpoint
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let mut collected = Vec::new();
        let mut final_checkpoint: Option<Vec<u8>> = None;
        let mut partial_reason: Option<String> = None;
        let mut is_partial = false;
        let mut pages = 0usize;

        loop {
            pages += 1;
            if pages > 64 {
                is_partial = true;
                partial_reason = Some("pagination exceeded limit".into());
                break;
            }
            let path = match &cursor {
                Some(cp) => format!("/projects?cursor={}", url_encode(cp)),
                None => "/projects".to_string(),
            };
            let page = match self.get_json::<FixtureProjectsPage>(&path) {
                Ok(page) => page,
                Err(err)
                    if !collected.is_empty()
                        && matches!(
                            err,
                            BackendError::Unavailable(_)
                                | BackendError::RateLimited { .. }
                                | BackendError::Io(_)
                        ) =>
                {
                    is_partial = true;
                    partial_reason = Some(err.to_string());
                    break;
                }
                Err(err) => return Err(SourceError::from_backend(&self.source_name, &err)),
            };
            if let Err(err) = self.verify_account(&account, page.account_id.as_deref()) {
                return Err(SourceError::AccountMismatch(err.to_string()));
            }
            for item in page.projects {
                collected.push(DiscoveredProject {
                    id: item.id,
                    provider_id: item.provider_id,
                    display_name: item.name,
                    storage: None,
                    access: parse_project_access(&item.status),
                    capabilities: SourceCapabilities::read_only(),
                });
            }
            if page.partial {
                is_partial = true;
                partial_reason = page
                    .partial_reason
                    .or_else(|| Some("source returned a partial project list".into()));
                break;
            }
            if let Some(next) = page.next_cursor.filter(|s| !s.is_empty()) {
                cursor = Some(next);
            } else {
                final_checkpoint = page
                    .checkpoint
                    .filter(|s| !s.is_empty())
                    .map(String::into_bytes);
                break;
            }
        }

        let completeness = if is_partial {
            ListingCompleteness::Partial {
                reason: partial_reason,
            }
        } else {
            ListingCompleteness::Complete
        };
        Ok(SourceDiscovery {
            account: Some(account),
            server_version: None,
            projects: collected,
            completeness,
            checkpoint: (!is_partial).then_some(final_checkpoint).flatten(),
            capabilities: SourceCapabilities::read_only(),
            is_stored: false,
        })
    }

    fn open_project(
        &self,
        project_id: &str,
        options: OpenProjectOptions,
    ) -> Result<Box<dyn SourceBackend>, SourceError> {
        let account = self.resolve_live_account()?;
        let binding_key = options.source_binding_key.unwrap_or_else(|| {
            crate::adapter::SourceBinding {
                source: self.source_name.clone(),
                provider: FIXTURE_SOURCE.to_string(),
                endpoint: self.endpoint.clone(),
                account: AccountBinding::Explicit(account.clone()),
            }
            .key()
        });
        Ok(Box::new(FixtureProjectBackend {
            conn: self.clone(),
            account,
            project_id: project_id.to_string(),
            binding_key,
            index_path: options.index_path,
            config_cache: Arc::new(RwLock::new(None)),
        }))
    }
}

struct FixtureProjectBackend {
    conn: FixtureConnection,
    account: String,
    project_id: String,
    binding_key: String,
    index_path: Option<PathBuf>,
    config_cache: Arc<RwLock<Option<ProjectConfig>>>,
}

impl FixtureProjectBackend {
    fn unsupported(capability: &str) -> BackendError {
        BackendError::Unsupported {
            capability: capability.to_string(),
        }
    }

    fn parse_provider_id(
        project_id: &str,
        scope: Option<&str>,
        raw: &str,
    ) -> Result<ProviderTaskId, BackendError> {
        if let Some(rest) = raw.strip_prefix("project:") {
            let (target_project, task_id) = rest.split_once(':').ok_or_else(|| {
                BackendError::Io(format!("invalid project-scoped fixture task id `{raw}`"))
            })?;
            return Ok(ProviderTaskId::project_scoped(target_project, task_id));
        }
        match scope.unwrap_or("account") {
            "account" => Ok(ProviderTaskId::account_wide(raw)),
            "project" => Ok(ProviderTaskId::project_scoped(project_id, raw)),
            other => Err(BackendError::Io(format!(
                "unknown fixture task id scope `{other}`"
            ))),
        }
    }

    fn convert_dto(
        project_id: &str,
        dto: FixtureTaskDto,
    ) -> Result<ProviderTaskRecord, BackendError> {
        let created = dto
            .created
            .parse()
            .map_err(|err| BackendError::Io(format!("invalid fixture created timestamp: {err}")))?;
        let updated = dto
            .updated
            .parse()
            .map_err(|err| BackendError::Io(format!("invalid fixture updated timestamp: {err}")))?;
        let scope = dto.id_scope.as_deref();
        let id = Self::parse_provider_id(project_id, scope, &dto.provider_id)?;
        let parent_id = dto
            .parent_id
            .as_deref()
            .map(|raw| Self::parse_provider_id(project_id, scope, raw))
            .transpose()?;
        let depends_on = dto
            .depends_on
            .iter()
            .map(|raw| Self::parse_provider_id(project_id, scope, raw))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ProviderTaskRecord {
            id,
            title: dto.title,
            state: dto.state,
            created,
            updated,
            due: dto.due,
            priority: Priority::new(dto.priority),
            tags: dto.tags,
            parent_id,
            depends_on,
            fields: BTreeMap::new(),
            body: dto.body,
        })
    }

    fn fetch_config(&self) -> Result<ProjectConfig, BackendError> {
        let dto: FixtureProjectConfigDto = self.conn.get_json(&format!(
            "/projects/{}/config",
            url_encode(&self.project_id)
        ))?;
        self.conn
            .verify_account(&self.account, dto.account_id.as_deref())?;
        let cfg = ProjectConfig {
            id: self.project_id.clone(),
            name: dto.name,
            prefix: dto.prefix,
            prefix_aliases: Vec::new(),
            include: Vec::new(),
            exclude: Vec::new(),
            workflow: Workflow {
                states: dto.states,
                initial: dto.initial,
                terminal: dto.terminal,
                transitions: BTreeMap::new(),
            },
            priorities: Default::default(),
            fields: Vec::new(),
            defaults: Default::default(),
            require_hold_reason: false,
        };
        if let Ok(mut guard) = self.config_cache.write() {
            *guard = Some(cfg.clone());
        }
        Ok(cfg)
    }
}

impl SourceBackend for FixtureProjectBackend {
    fn source_capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::read_only()
    }

    fn with_command(self: Box<Self>, _command: TaskUid) -> Box<dyn SourceBackend> {
        self
    }

    fn with_queued_errors(self: Box<Self>) -> Box<dyn SourceBackend> {
        self
    }

    fn with_cached_read_timeout(self: Box<Self>) -> Box<dyn SourceBackend> {
        self
    }

    fn clone_backend(&self) -> Option<Box<dyn SourceBackend>> {
        Some(Box::new(Self {
            conn: self.conn.clone(),
            account: self.account.clone(),
            project_id: self.project_id.clone(),
            binding_key: self.binding_key.clone(),
            index_path: self.index_path.clone(),
            config_cache: Arc::clone(&self.config_cache),
        }))
    }

    fn connection(&self) -> Option<Arc<dyn SourceConnection>> {
        Some(Arc::new(self.conn.clone()))
    }

    fn into_backend(self: Box<Self>) -> Box<dyn Backend> {
        self
    }
}

impl Backend for FixtureProjectBackend {
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::read_only()
    }

    fn load_project(&self) -> Result<ProjectConfig, BackendError> {
        if let Ok(guard) = self.config_cache.read()
            && let Some(cfg) = guard.as_ref()
        {
            return Ok(cfg.clone());
        }
        self.fetch_config()
    }

    fn save_project(&self, _cfg: ProjectConfig) -> Result<(), BackendError> {
        Err(Self::unsupported("updating project configuration"))
    }

    fn get(&self, uid: TaskUid) -> Result<Option<Task>, BackendError> {
        match self.scan(None)? {
            ChangeSet::Snapshot { tasks, .. } => {
                Ok(tasks.into_values().find(|task| task.uid == uid))
            }
            ChangeSet::Delta { upserts, .. } | ChangeSet::Partial { upserts, .. } => {
                Ok(upserts.into_iter().find(|task| task.uid == uid))
            }
        }
    }

    fn put(
        &self,
        _task: Task,
        _expected: Option<Revision>,
        _options: PutOptions,
    ) -> Result<Revision, BackendError> {
        Err(Self::unsupported("writing tasks"))
    }

    fn delete(&self, _uid: TaskUid, _expected: Option<Revision>) -> Result<(), BackendError> {
        Err(Self::unsupported("deleting tasks"))
    }

    fn adopt(
        &self,
        _path: String,
        _uid: TaskUid,
        _key: TaskKey,
        _now: jiff::Timestamp,
        _possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Task, BackendError> {
        Err(Self::unsupported("adopting tasks"))
    }

    fn adopt_reserving_key(
        &self,
        _path: String,
        _uid: TaskUid,
        _prefix: String,
        _floor: u32,
        _now: jiff::Timestamp,
        _possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Option<Task>, BackendError> {
        Err(Self::unsupported("adopting tasks"))
    }

    fn allocate_key_number(&self, _prefix: String) -> Result<Option<u32>, BackendError> {
        Err(Self::unsupported("allocating key numbers"))
    }

    fn persist_high_water(&self, _min_value: u32) -> Result<(), BackendError> {
        Err(Self::unsupported("persisting key high-water mark"))
    }

    fn reserve_next_key_number(&self, _floor: u32) -> Result<Option<u32>, BackendError> {
        Err(Self::unsupported("reserving key numbers"))
    }

    fn remove_transfer(&self, _from_key: TaskKey, _uid: TaskUid) -> Result<(), BackendError> {
        Err(Self::unsupported("removing transfer records"))
    }

    fn scan(&self, since: Option<Cursor>) -> Result<ChangeSet, BackendError> {
        let cfg = self.fetch_config()?;
        let since_str = since
            .as_ref()
            .and_then(|c| std::str::from_utf8(&c.0).ok())
            .filter(|s| !s.is_empty() && *s != "0");
        let mut cursor = since_str.map(str::to_string);
        let mut mode: Option<String> = None;
        let mut records = Vec::new();
        let mut deleted_provider_ids = Vec::new();
        let mut final_checkpoint: Option<Cursor> = None;
        let mut partial_reason: Option<String> = None;
        let mut is_partial = false;
        let mut pages = 0usize;

        loop {
            pages += 1;
            if pages > 64 {
                is_partial = true;
                partial_reason = Some("task pagination exceeded limit".into());
                break;
            }
            let path = match &cursor {
                Some(cp) => format!(
                    "/projects/{}/tasks?since={}",
                    url_encode(&self.project_id),
                    url_encode(cp)
                ),
                None => format!("/projects/{}/tasks", url_encode(&self.project_id)),
            };
            let page = match self.conn.get_json::<FixtureTasksPage>(&path) {
                Ok(page) => page,
                Err(err)
                    if (!records.is_empty() || !deleted_provider_ids.is_empty())
                        && matches!(
                            err,
                            BackendError::Unavailable(_)
                                | BackendError::RateLimited { .. }
                                | BackendError::Io(_)
                        ) =>
                {
                    is_partial = true;
                    partial_reason = Some(err.to_string());
                    break;
                }
                Err(err) => return Err(err),
            };
            self.conn
                .verify_account(&self.account, page.account_id.as_deref())?;
            if mode.is_none() {
                mode = Some(page.mode.clone());
            }
            for dto in page.tasks {
                records.push(Self::convert_dto(&self.project_id, dto)?);
            }
            deleted_provider_ids.extend(page.deleted_ids);
            if page.mode == "partial" {
                is_partial = true;
                partial_reason = page
                    .partial_reason
                    .or_else(|| Some("source returned a partial task page".into()));
                break;
            }
            if let Some(next) = page.next_cursor.filter(|s| !s.is_empty()) {
                cursor = Some(next);
            } else {
                final_checkpoint = page
                    .checkpoint
                    .filter(|s| !s.is_empty())
                    .map(|s| Cursor(s.into_bytes()));
                break;
            }
        }

        let mapped = map_provider_tasks(
            self.index_path.as_deref(),
            &self.binding_key,
            &self.project_id,
            &cfg.prefix,
            records,
        )?;
        let deletes: Vec<TaskUid> = deleted_provider_ids
            .iter()
            .map(|raw| {
                let id = Self::parse_provider_id(&self.project_id, None, raw)?;
                Ok(derive_task_uid(&self.binding_key, &id))
            })
            .collect::<Result<Vec<_>, BackendError>>()?;

        if is_partial {
            return Ok(ChangeSet::Partial {
                upserts: mapped,
                deletes,
                reason: partial_reason,
            });
        }
        if mode.as_deref() == Some("delta") {
            return match final_checkpoint {
                Some(cursor) => Ok(ChangeSet::Delta {
                    upserts: mapped,
                    deletes,
                    cursor,
                }),
                None => Ok(ChangeSet::Partial {
                    upserts: mapped,
                    deletes,
                    reason: Some("delta response omitted checkpoint".into()),
                }),
            };
        }
        let observed = mapped
            .iter()
            .map(|task| Observed {
                path: task.uid.as_str().to_string(),
                uid: Some(task.uid.clone()),
                revision: revision(task),
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
            })
            .collect();
        let tasks = mapped
            .into_iter()
            .map(|task| (task.uid.as_str().to_string(), task))
            .collect();
        Ok(ChangeSet::Snapshot {
            snapshot: Snapshot {
                observed,
                complete: true,
                unreadable: Vec::new(),
                non_tasks: Vec::new(),
                unmaterialised: Vec::new(),
                unreadable_keys: Vec::new(),
                unidentified_parents: Vec::new(),
                hidden_sub_task_uids: Default::default(),
                sub_tasks_incomplete: false,
                sub_task_projects: Vec::new(),
                path_filter: None,
            },
            tasks,
            cursor: final_checkpoint,
        })
    }

    fn has_authoritative_snapshots(&self) -> bool {
        true
    }

    fn snapshots_are_complete_truth(&self) -> bool {
        true
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn store_id(&self) -> Result<Option<String>, BackendError> {
        Ok(Some(self.binding_key.clone()))
    }

    fn supports_custom_priorities(&self) -> Result<bool, BackendError> {
        Ok(false)
    }

    fn supports_parent(&self) -> Result<bool, BackendError> {
        Ok(true)
    }
}

fn url_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub mod mock_server {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    #[derive(Debug, Clone)]
    pub struct MockResponse {
        pub status: u16,
        pub body: String,
        pub retry_after: Option<u64>,
    }

    impl MockResponse {
        pub fn json<T: Serialize>(value: &T) -> Self {
            Self {
                status: 200,
                body: serde_json::to_string(value).expect("serialize fixture json"),
                retry_after: None,
            }
        }

        pub fn status(status: u16, body: impl Into<String>) -> Self {
            Self {
                status,
                body: body.into(),
                retry_after: None,
            }
        }

        pub fn rate_limited(body: impl Into<String>, retry_after_secs: u64) -> Self {
            Self {
                status: 429,
                body: body.into(),
                retry_after: Some(retry_after_secs),
            }
        }
    }

    pub struct MockRequest {
        pub method: String,
        pub path: String,
        pub token: Option<String>,
        pub body: String,
    }

    type Handler = Arc<dyn Fn(&MockRequest) -> MockResponse + Send + Sync>;

    pub struct MockFixtureServer {
        pub url: String,
        requests: Arc<Mutex<Vec<(String, String)>>>,
        write_requests: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl MockFixtureServer {
        pub fn start(
            handler: impl Fn(&str, &str, Option<&str>) -> MockResponse + Send + Sync + 'static,
        ) -> Self {
            Self::start_reading_bodies(move |request| {
                handler(&request.method, &request.path, request.token.as_deref())
            })
        }

        pub fn start_reading_bodies(
            handler: impl Fn(&MockRequest) -> MockResponse + Send + Sync + 'static,
        ) -> Self {
            Self::start_at("127.0.0.1:0", handler)
        }

        pub fn start_at(
            address: &str,
            handler: impl Fn(&MockRequest) -> MockResponse + Send + Sync + 'static,
        ) -> Self {
            let listener = TcpListener::bind(address).expect("bind mock fixture server");
            listener
                .set_nonblocking(true)
                .expect("set nonblocking on fixture listener");
            let addr = listener.local_addr().expect("local addr");
            let requests = Arc::new(Mutex::new(Vec::new()));
            let write_requests = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let handler: Handler = Arc::new(handler);

            let reqs_bg = Arc::clone(&requests);
            let writes_bg = Arc::clone(&write_requests);
            let stop_bg = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            handle_connection(stream, &handler, &reqs_bg, &writes_bg);
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                url: format!("http://{addr}"),
                requests,
                write_requests,
                stop,
                handle: Some(handle),
            }
        }

        pub fn request_count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }

        pub fn requests(&self) -> Vec<(String, String)> {
            self.requests.lock().unwrap().clone()
        }

        pub fn clear_requests(&self) {
            self.requests.lock().unwrap().clear();
            self.write_requests.store(0, Ordering::SeqCst);
        }

        pub fn write_request_count(&self) -> usize {
            self.write_requests.load(Ordering::SeqCst)
        }
    }

    impl Drop for MockFixtureServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn handle_connection(
        mut stream: TcpStream,
        handler: &Handler,
        requests: &Mutex<Vec<(String, String)>>,
        write_requests: &AtomicUsize,
    ) {
        let mut reader = BufReader::new(match stream.try_clone() {
            Ok(s) => s,
            Err(_) => return,
        });
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).is_err() || request_line.is_empty() {
            return;
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("GET").to_string();
        let path = parts.next().unwrap_or("/").to_string();
        let mut auth: Option<String> = None;
        let mut length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                if k.eq_ignore_ascii_case("authorization") {
                    auth = v.trim().strip_prefix("Bearer ").map(str::to_string);
                } else if k.eq_ignore_ascii_case("content-length") {
                    length = v.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = vec![0u8; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        requests
            .lock()
            .unwrap()
            .push((method.clone(), path.clone()));
        if !matches!(method.as_str(), "GET" | "HEAD") {
            write_requests.fetch_add(1, Ordering::SeqCst);
        }
        let resp = handler(&MockRequest {
            method,
            path,
            token: auth,
            body: String::from_utf8_lossy(&body).into_owned(),
        });
        let reason = match resp.status {
            200 => "OK",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            410 => "Gone",
            429 => "Too Many Requests",
            503 => "Service Unavailable",
            _ => "Error",
        };
        let mut header = format!(
            "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            resp.status,
            resp.body.len()
        );
        if let Some(secs) = resp.retry_after {
            header.push_str(&format!("Retry-After: {secs}\r\n"));
        }
        header.push_str("\r\n");
        let _ = stream.write_all(header.as_bytes());
        let _ = stream.write_all(resp.body.as_bytes());
        let _ = stream.flush();
    }
}
