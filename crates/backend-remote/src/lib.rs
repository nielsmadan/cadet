use cadet_core::{
    Backend, BackendError, ChangeSet, Cursor, Observed, ProjectConfig, PutOptions,
    RemoteTransferLookup, Revision, Snapshot, Task, TaskKey, TaskUid,
    UNSUPPORTED_CUSTOM_PRIORITIES_MESSAGE, UNSUPPORTED_PARENT_MESSAGE, revision,
};
pub use cadet_remote_protocol::{
    ActorKindDto, IdentityResponse as RemoteIdentity, StorageKind, is_loopback,
    is_non_loopback_http, is_same_address, normalize_base_url, normalize_server_version,
};
use cadet_remote_protocol::{
    COMMAND_HEADER, CreateProjectRequest, ErrorCode, ErrorResponse, GetTaskResponse,
    IdentityResponse, NextKeyRequest, NextKeyResponse, ProjectConfigResponse, ProjectSummaryDto,
    PutTaskRequest, PutTaskResponse, RemoteUndoEffectDto, RemoteUndoExecuteRequest,
    RemoteUndoExecuteResponse, RemoteUndoPreviewResponse, RemoteUndoStatusResponse,
    RemoteUndoTaskDto, ScanResponse, TaskDto, TransferLookupResponse, UNRECORDED_HEADER,
    UnownedResponse, UpdateProjectConfigRequest, VERSION_HEADER, WriteOperationDto,
    validate_actor_id, validate_project_id, validate_undo_token,
};
use std::collections::BTreeMap;
use std::fmt;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use ureq::http::{Request, Response, StatusCode, Uri};
use ureq::middleware::MiddlewareNext;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::{Agent, Body, Proxy, SendBody};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const GLOBAL_TIMEOUT: Duration = Duration::from_secs(30);
// Longer than the 10 s a server may wait for one busy project before leaving it out.
const LISTING_TIMEOUT: Duration = Duration::from_secs(15);
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESPONSE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: u64 = 64 * 1024;
const MAX_ERROR_SNIPPET_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedProject {
    pub id: String,
    pub storage: Option<StorageKind>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerListing {
    pub server_version: Option<String>,
    pub projects: Vec<ListedProject>,
}

struct CachedConfig {
    ticket: u64,
    version: i64,
    etag: String,
    toml: String,
    config: ProjectConfig,
    storage: Option<StorageKind>,
    server_version: Option<String>,
    supports_custom_priorities: Option<bool>,
    supports_parent: Option<bool>,
    supports_remote_undo: Option<bool>,
}

struct FetchedConfig {
    toml: String,
    version: i64,
    config: ProjectConfig,
    supports_transfer: Option<bool>,
    supports_custom_priorities: Option<bool>,
    supports_parent: Option<bool>,
    supports_remote_undo: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteUndoEffect {
    Removed,
    Restored,
    Changed {
        values: Vec<(String, String)>,
        body: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteUndoTask {
    pub key: TaskKey,
    pub title: String,
    pub effect: RemoteUndoEffect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteUndoPreview {
    pub actor_id: String,
    pub command_id: TaskUid,
    pub op_id: String,
    pub preview_token: String,
    pub at: jiff::Timestamp,
    pub changes: Vec<String>,
    pub keys: Vec<TaskKey>,
    pub tasks: Vec<RemoteUndoTask>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteUndoOutcome {
    pub actor_id: String,
    pub command_id: TaskUid,
    pub op_id: String,
    pub undo_commit_id: String,
    pub preview_token: String,
    pub at: jiff::Timestamp,
    pub changes: Vec<String>,
    pub keys: Vec<TaskKey>,
    pub tasks: Vec<RemoteUndoTask>,
    pub confirmed_after_lost_reply: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteUndoStatus {
    Applied { undo_commit_id: String },
    NotApplied,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedProject {
    pub id: String,
    pub config_toml: String,
    pub config_version: i64,
    pub not_shared_reason: Option<String>,
}

#[derive(Clone)]
pub struct RemoteServer {
    agent: Agent,
    base_url: String,
    token: String,
    label_messages: bool,
}

#[derive(Clone)]
pub struct RemoteBackend {
    server: RemoteServer,
    project_id: String,
    config_cache: Arc<RwLock<Option<CachedConfig>>>,
    config_ticket: Arc<AtomicU64>,
    checks_operations: Arc<AtomicBool>,
    command: Option<TaskUid>,
    warnings: Arc<Mutex<Vec<String>>>,
    read_timeout: Option<Duration>,
    last_scan_meta: Arc<Mutex<cadet_core::ScanSubTaskMeta>>,
    display_key: Option<DisplayKey>,
    queued_errors: bool,
}

type DisplayKey = Arc<dyn Fn(&TaskKey) -> String + Send + Sync>;

impl fmt::Debug for RemoteServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteServer")
            .field("base_url", &self.base_url)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

impl fmt::Debug for RemoteBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteBackend")
            .field("base_url", &self.server.base_url)
            .field("project_id", &self.project_id)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

fn read_server_version(resp: &Response<Body>) -> Option<String> {
    let raw = resp.headers().get(VERSION_HEADER)?.to_str().ok()?;
    normalize_server_version(raw)
}

// A proxy cannot reach this machine's own loopback address, and would read the token.
fn proxy_for(url: &str) -> Option<Proxy> {
    Proxy::try_from_env().filter(|_| !is_loopback(url))
}

pub fn uses_proxy(url: &str) -> bool {
    let uri = url.parse::<Uri>();
    proxy_for(url).is_some_and(|proxy| uri.is_ok_and(|uri| !proxy.is_no_proxy(&uri)))
}

pub fn https_agent(base_url: &str) -> Agent {
    RemoteServer::agent(base_url, || {})
}

impl RemoteServer {
    pub fn new(base_url: impl AsRef<str>, token: impl Into<String>) -> Result<Self, BackendError> {
        let base_url = normalize_base_url(base_url.as_ref()).map_err(BackendError::Io)?;
        let token = token.into();
        if token.is_empty() || token.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(BackendError::Io("invalid remote token".into()));
        }

        Ok(Self {
            agent: Self::agent(&base_url, || {}),
            base_url,
            token,
            label_messages: false,
        })
    }

    fn agent(base_url: &str, on_accepted: impl Fn() + Send + Sync + 'static) -> Agent {
        // rustls 0.23.48+ deprecates ring for lacking PQ KEM; ring avoids aws-lc-rs's cmake/C++ CI dependency.
        #[allow(deprecated)]
        let crypto = Arc::new(rustls::crypto::ring::default_provider());
        let tls_config = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::WebPki)
            .unversioned_rustls_crypto_provider(crypto)
            .build();
        let accepted = std::sync::Once::new();
        Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(GLOBAL_TIMEOUT))
            .tls_config(tls_config)
            .proxy(proxy_for(base_url))
            .middleware(move |request: Request<SendBody>, next: MiddlewareNext| {
                let answer = next.handle(request)?;
                if answer.status().is_success() || answer.status() == StatusCode::NOT_MODIFIED {
                    accepted.call_once(&on_accepted);
                }
                Ok(answer)
            })
            .build()
            .new_agent()
    }

    pub fn project(&self, project_id: impl Into<String>) -> Result<RemoteBackend, BackendError> {
        let project_id = project_id.into();
        validate_project_id(&project_id).map_err(BackendError::Io)?;
        Ok(RemoteBackend {
            server: Self {
                label_messages: false,
                ..self.clone()
            },
            project_id,
            config_cache: Arc::new(RwLock::new(None)),
            config_ticket: Arc::new(AtomicU64::new(0)),
            checks_operations: Arc::new(AtomicBool::new(false)),
            command: None,
            warnings: Arc::default(),
            read_timeout: None,
            last_scan_meta: Arc::default(),
            display_key: None,
            queued_errors: false,
        })
    }

    pub fn identity(&self) -> Result<Option<IdentityResponse>, BackendError> {
        let mut resp = self
            .agent
            .get(format!("{}/v1/identity", self.base_url))
            .header("Authorization", self.bearer_header())
            .config()
            .timeout_global(Some(LISTING_TIMEOUT))
            .build()
            .call()
            .map_err(|err| self.map_transport_error(err))?;
        let status = resp.status().as_u16();
        if status == 404 {
            let bytes = read_error_body(&mut resp);
            if serde_json::from_slice::<ErrorResponse>(&bytes)
                .is_ok_and(|err| err.code == ErrorCode::NotFound)
            {
                return Ok(None);
            }
            return Err(BackendError::Io(
                self.format_fallback_message(status, &bytes),
            ));
        }
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.error_for_status(status, &bytes));
        }
        let payload: IdentityResponse = self.read_json(resp)?;
        validate_identity_response(&payload, |msg| self.redact(msg))?;
        Ok(Some(payload))
    }

    pub fn list_projects(&self) -> Result<ServerListing, BackendError> {
        let mut resp = self
            .agent
            .get(format!("{}/v1/projects", self.base_url))
            .header("Authorization", self.bearer_header())
            .config()
            .timeout_global(Some(LISTING_TIMEOUT))
            .build()
            .call()
            .map_err(|err| self.map_transport_error(err))?;
        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.error_for_status(status, &bytes));
        }
        let server_version = read_server_version(&resp);
        let listed: Vec<ProjectSummaryDto> = self.read_json(resp)?;
        let projects = listed
            .into_iter()
            .map(|project| {
                validate_project_id(&project.id)
                    .map(|()| ListedProject {
                        id: project.id,
                        storage: project.storage,
                    })
                    .map_err(|_| {
                        BackendError::Io("the server listed a project with an invalid id".into())
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ServerListing {
            server_version,
            projects,
        })
    }

    pub fn project_ids(&self) -> Result<Vec<String>, BackendError> {
        Ok(self
            .list_projects()?
            .projects
            .into_iter()
            .map(|project| project.id)
            .collect())
    }

    pub fn create_project(
        &self,
        project_id: &str,
        config_toml: &str,
        force: bool,
    ) -> Result<CreatedProject, BackendError> {
        validate_project_id(project_id).map_err(BackendError::Io)?;
        let url = format!("{}/v1/projects", self.base_url);
        let body = CreateProjectRequest {
            id: project_id.to_string(),
            config_toml: config_toml.to_string(),
            force,
        };
        let mut resp = self
            .agent
            .post(&url)
            .header("Authorization", self.bearer_header())
            .send_json(&body)
            .map_err(|err| self.map_transport_error(err))?;

        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.error_for_status(status, &bytes));
        }

        let summary: ProjectSummaryDto = self.read_json(resp)?;
        Ok(CreatedProject {
            id: summary.id,
            config_toml: summary.config_toml,
            config_version: summary.config_version,
            not_shared_reason: summary.not_shared_reason,
        })
    }

    fn bearer_header(&self) -> String {
        format!("Bearer {}", self.token)
    }

    fn read_json<T: serde::de::DeserializeOwned>(
        &self,
        mut resp: Response<Body>,
    ) -> Result<T, BackendError> {
        let bytes = resp
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE_BYTES)
            .read_to_vec()
            .map_err(|err| self.map_transport_error(err))?;
        serde_json::from_slice(&bytes)
            .map_err(|err| BackendError::Io(self.redact(&format!("invalid response JSON: {err}"))))
    }

    fn map_transport_error(&self, err: ureq::Error) -> BackendError {
        match err {
            ureq::Error::Rustls(_)
            | ureq::Error::Tls(_)
            | ureq::Error::Pem(_)
            | ureq::Error::TlsRequired => {
                BackendError::Io(self.redact(&format!("TLS error: {err}")))
            }
            // rustls::complete_io wraps handshake/certificate errors inside io::Error(InvalidData).
            ureq::Error::Io(ref io_err) if is_rustls_io_error(io_err) => {
                BackendError::Io(self.redact(&format!("TLS error: {io_err}")))
            }
            ureq::Error::HostNotFound
            | ureq::Error::ConnectionFailed
            | ureq::Error::Timeout(_)
            | ureq::Error::Io(_)
            | ureq::Error::ConnectProxyFailed(_) => {
                BackendError::Unavailable(self.redact(&err.to_string()))
            }
            ureq::Error::Http(_) => {
                BackendError::Io("failed to construct remote HTTP request".into())
            }
            other => BackendError::Io(self.redact(&other.to_string())),
        }
    }

    fn format_fallback_message(&self, status: u16, body: &[u8]) -> String {
        let text = String::from_utf8_lossy(body);
        let redacted = self.redacted_line(&text);
        if redacted.is_empty() {
            return format!("HTTP {status}");
        }
        let truncated: String = redacted.chars().take(MAX_ERROR_SNIPPET_CHARS).collect();
        format!("HTTP {status}: {}", self.server_message(truncated))
    }

    fn one_line(&self, msg: &str) -> String {
        self.server_message(self.redacted_line(msg))
    }

    fn redacted_line(&self, msg: &str) -> String {
        self.redact(&msg.split_whitespace().collect::<Vec<_>>().join(" "))
    }

    fn server_message(&self, text: String) -> String {
        if self.label_messages && !text.is_empty() {
            format!("the server says: \"{text}\"")
        } else {
            text
        }
    }

    fn redact(&self, msg: &str) -> String {
        if self.token.is_empty() {
            msg.to_string()
        } else {
            msg.replace(&self.token, "[REDACTED]")
        }
    }

    fn error_for_status(&self, status: u16, body: &[u8]) -> BackendError {
        let parsed = serde_json::from_slice::<ErrorResponse>(body).ok();
        let message = match &parsed {
            Some(err) => self.one_line(&err.message),
            None => self.format_fallback_message(status, body),
        };
        let code = parsed.map(|err| err.code);
        match status {
            304 => BackendError::Io("unexpected HTTP 304 Not Modified from remote server".into()),
            300..=399 => BackendError::Io(format!(
                "unexpected redirect from remote server (HTTP {status})"
            )),
            401 | 403 => BackendError::TokenRejected,
            404 => BackendError::NotFound,
            409 if code == Some(ErrorCode::RevisionMismatch) => BackendError::RevisionMismatch,
            409 if code == Some(ErrorCode::KeySpaceExhausted) => BackendError::KeySpaceExhausted,
            422 if code == Some(ErrorCode::UnsafeOwnership) => {
                BackendError::UnsafeOwnership(message)
            }
            400 if code == Some(ErrorCode::BadRequest) => BackendError::Refused(message),
            409 if code == Some(ErrorCode::Conflict) => BackendError::Refused(message),
            503 if code.is_some() => BackendError::ProjectUnavailable(message),
            502..=504 | 520..=524 => BackendError::Unavailable(message),
            _ => BackendError::Io(message),
        }
    }
}

impl RemoteBackend {
    fn note_unrecorded(&self, answer: &Response<Body>) {
        if !answer.headers().contains_key(UNRECORDED_HEADER) {
            return;
        }
        let warning = "change saved, but the server could not record it in its safety net — \
                       `undo` there cannot take this change back";
        let mut warnings = self.warnings.lock().unwrap_or_else(|e| e.into_inner());
        if !warnings.iter().any(|earlier| earlier == warning) {
            warnings.push(warning.into());
        }
    }

    pub fn new(
        base_url: impl AsRef<str>,
        project_id: impl Into<String>,
        token: impl Into<String>,
    ) -> Result<Self, BackendError> {
        RemoteServer::new(base_url, token)?.project(project_id)
    }

    pub fn server(&self) -> &RemoteServer {
        &self.server
    }

    pub fn server_storage(&self) -> Option<StorageKind> {
        self.config_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|cached| cached.storage)
    }

    pub fn server_version(&self) -> Option<String> {
        self.config_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|cached| cached.server_version.clone())
    }

    pub fn with_client_messages(
        mut self,
        display_key: impl Fn(&TaskKey) -> String + Send + Sync + 'static,
    ) -> Self {
        self.server.label_messages = true;
        self.display_key = Some(Arc::new(display_key));
        self
    }

    pub fn with_queued_errors(mut self) -> Self {
        self.queued_errors = true;
        self
    }

    fn write_may_have_reached_server(&self, error: &ureq::Error) -> bool {
        let refused = self.queued_errors
            && matches!(error, ureq::Error::Io(error)
                if error.kind() == std::io::ErrorKind::ConnectionRefused);
        !refused && may_have_reached_server(error)
    }

    fn unsent_write_error(&self, error: BackendError) -> BackendError {
        match error {
            BackendError::Unavailable(reason) if self.queued_errors => {
                BackendError::WriteUnsent(reason)
            }
            other => other,
        }
    }

    fn uncertain_put(&self, error: BackendError, key: &TaskKey) -> BackendError {
        let shown = self
            .display_key
            .as_ref()
            .map_or_else(|| key.to_string(), |display| display(key));
        uncertain_put_error(error, &shown)
    }

    // Runs `then` once, when the server has accepted the token. A note it returns becomes a warning.
    pub fn on_accepted(
        mut self,
        then: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        let warnings = self.warnings.clone();
        self.server.agent = RemoteServer::agent(&self.server.base_url, move || {
            let note = then();
            let mut warnings = warnings.lock().unwrap_or_else(|e| e.into_inner());
            warnings.extend(note);
        });
        self
    }

    // For one user command: the server undoes adjacent writes that share this id together.
    pub fn for_command(self, id: TaskUid) -> Self {
        Self {
            command: Some(id),
            ..self
        }
    }

    pub fn with_cached_read_timeout(mut self) -> Self {
        self.read_timeout = Some(LISTING_TIMEOUT);
        self
    }

    pub fn project_exists(&self) -> Result<bool, BackendError> {
        let ticket = self.take_config_ticket();
        let url = self.config_endpoint();
        let mut resp = self
            .server
            .agent
            .get(&url)
            .query("identity_bound", "true")
            .header("Authorization", self.server.bearer_header())
            .call()
            .map_err(|err| self.server.map_transport_error(err))?;

        let status = resp.status().as_u16();
        match status {
            200..=299 => {
                let server_version = read_server_version(&resp);
                let etag = response_etag(&resp);
                let payload: ProjectConfigResponse = self.server.read_json(resp)?;
                self.checks_operations
                    .store(payload.checks_operations, Ordering::Relaxed);
                let cfg = self.parse_config(&payload.config_toml)?;
                self.store_cached_config(
                    ticket,
                    payload.version,
                    etag.unwrap_or_else(|| format!("\"{}\"", payload.version)),
                    payload.config_toml,
                    cfg,
                    payload.storage,
                    server_version,
                    Some(payload.supports_custom_priorities),
                    Some(payload.supports_parent),
                    Some(payload.supports_remote_undo),
                );
                Ok(true)
            }
            404 => {
                let bytes = read_error_body(&mut resp);
                if let Ok(err) = serde_json::from_slice::<ErrorResponse>(&bytes)
                    && err.code == ErrorCode::ProjectNotFound
                {
                    self.clear_cached_config();
                    return Ok(false);
                }
                Err(self.classify_error_status(status, &bytes, false))
            }
            _ => {
                let bytes = read_error_body(&mut resp);
                Err(self.classify_error_status(status, &bytes, false))
            }
        }
    }

    pub fn create_project(&self, config_toml: &str) -> Result<(), BackendError> {
        self.create_project_with_force(config_toml, false)
            .map(|_| ())
    }

    pub fn create_project_with_force(
        &self,
        config_toml: &str,
        force: bool,
    ) -> Result<CreatedProject, BackendError> {
        let ticket = self.take_config_ticket();
        let url = format!("{}/v1/projects", self.server.base_url);
        let body = CreateProjectRequest {
            id: self.project_id.clone(),
            config_toml: config_toml.to_string(),
            force,
        };
        let mut resp = self
            .server
            .agent
            .post(&url)
            .header("Authorization", self.server.bearer_header())
            .send_json(&body)
            .map_err(|err| self.server.map_transport_error(err))?;

        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.classify_error_status(status, &bytes, true));
        }

        let server_version = read_server_version(&resp);
        let summary: ProjectSummaryDto = self.server.read_json(resp)?;
        if summary.not_shared_reason.is_none() {
            let cfg = self.parse_config(&summary.config_toml)?;
            self.store_cached_config(
                ticket,
                summary.config_version,
                format!("\"{}\"", summary.config_version),
                summary.config_toml.clone(),
                cfg,
                summary.storage,
                server_version,
                None,
                None,
                None,
            );
        }
        Ok(CreatedProject {
            id: summary.id,
            config_toml: summary.config_toml,
            config_version: summary.config_version,
            not_shared_reason: summary.not_shared_reason,
        })
    }

    pub fn load_project_toml(&self) -> Result<(String, i64), BackendError> {
        let fetched = self.fetch_project_config()?;
        Ok((fetched.toml, fetched.version))
    }

    pub fn load_project_config_fresh(&self) -> Result<(ProjectConfig, bool), BackendError> {
        let fetched = self.fetch_project_config_with(None, false, true)?;
        let supports_transfer = fetched.supports_transfer.ok_or_else(|| {
            BackendError::Io("remote server did not return a fresh project config".into())
        })?;
        Ok((fetched.config, supports_transfer))
    }

    pub fn cached_supports_remote_undo(&self) -> Option<bool> {
        self.config_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|cached| cached.supports_remote_undo)
    }

    pub fn supports_remote_undo(&self) -> Result<bool, BackendError> {
        if let Some(supported) = self.cached_supports_remote_undo() {
            return Ok(supported);
        }
        self.load_project_supports_remote_undo_fresh()
    }

    pub fn load_project_supports_remote_undo_fresh(&self) -> Result<bool, BackendError> {
        let fetched = self.fetch_project_config_with(None, false, false)?;
        Ok(fetched.supports_remote_undo.unwrap_or(false))
    }

    pub fn preview_remote_undo(&self) -> Result<RemoteUndoPreview, BackendError> {
        let url = format!("{}/undo/preview", self.project_url());
        let req = self
            .server
            .agent
            .post(&url)
            .header("Authorization", self.server.bearer_header());
        let mut resp = match self.read_timeout {
            Some(limit) => req
                .config()
                .timeout_global(Some(limit))
                .build()
                .send_empty(),
            None => req.send_empty(),
        }
        .map_err(|err| self.server.map_transport_error(err))?;

        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.classify_undo_error(status, &bytes));
        }

        let payload: RemoteUndoPreviewResponse = self.server.read_json(resp)?;
        self.parse_remote_undo_preview(payload)
    }

    pub fn execute_remote_undo(
        &self,
        preview: &RemoteUndoPreview,
    ) -> Result<RemoteUndoOutcome, BackendError> {
        validate_undo_token("op_id", &preview.op_id).map_err(BackendError::Refused)?;
        validate_undo_token("preview_token", &preview.preview_token)
            .map_err(BackendError::Refused)?;
        let url = format!("{}/undo", self.project_url());
        let body = RemoteUndoExecuteRequest {
            command_id: preview.command_id.as_str().to_string(),
            op_id: preview.op_id.clone(),
            preview_token: preview.preview_token.clone(),
        };
        let mut resp = match self
            .server
            .agent
            .post(&url)
            .header("Authorization", self.server.bearer_header())
            .send_json(&body)
        {
            Ok(resp) => resp,
            Err(err) => {
                let uncertain = undo_may_have_reached_server(&err);
                let mapped = self.server.map_transport_error(err);
                if !uncertain {
                    return Err(mapped);
                }
                return self.reconcile_uncertain_undo(preview, mapped, false);
            }
        };

        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            let mapped = self.classify_undo_error(status, &bytes);
            if is_uncertain_write_status(status) {
                if is_definite_pre_lock_undo_503(status, &bytes) {
                    return Err(mapped);
                }
                let fall_back_to_mapped = is_known_pre_apply_undo_503(status, &bytes);
                return self.reconcile_uncertain_undo(preview, mapped, fall_back_to_mapped);
            }
            return Err(mapped);
        }

        match self.server.read_json::<RemoteUndoExecuteResponse>(resp) {
            Ok(payload) => self.parse_remote_undo_outcome(payload, preview),
            Err(mapped) => self.reconcile_uncertain_undo(preview, mapped, false),
        }
    }

    pub fn remote_undo_status(
        &self,
        command_id: &TaskUid,
        op_id: &str,
        preview_token: &str,
    ) -> Result<RemoteUndoStatus, BackendError> {
        self.remote_undo_status_with_timeout(command_id, op_id, preview_token, self.read_timeout)
    }

    pub fn save_project_toml(
        &self,
        config_toml: &str,
        expected_version: Option<i64>,
    ) -> Result<i64, BackendError> {
        if let Ok(cfg) = ProjectConfig::parse(config_toml)
            && !cfg.priorities.is_default()
        {
            let fetched = self.fetch_project_config_with(None, false, false)?;
            if !fetched.supports_custom_priorities.unwrap_or(false) {
                return Err(BackendError::Refused(
                    UNSUPPORTED_CUSTOM_PRIORITIES_MESSAGE.into(),
                ));
            }
        }
        let ticket = self.take_config_ticket();
        let url = self.config_endpoint();
        let body = UpdateProjectConfigRequest {
            config_toml: config_toml.to_string(),
            expected_version,
        };
        let mut resp = self
            .server
            .agent
            .put(&url)
            .query("identity_bound", "true")
            .header("Authorization", self.server.bearer_header())
            .send_json(&body)
            .map_err(|err| self.server.map_transport_error(err))?;

        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.classify_error_status(status, &bytes, true));
        }

        let server_version = read_server_version(&resp);
        let etag = response_etag(&resp);
        let payload: ProjectConfigResponse = self.server.read_json(resp)?;
        self.checks_operations
            .store(payload.checks_operations, Ordering::Relaxed);
        let cfg = self.parse_config(&payload.config_toml)?;
        self.store_cached_config(
            ticket,
            payload.version,
            etag.unwrap_or_else(|| format!("\"{}\"", payload.version)),
            payload.config_toml,
            cfg,
            payload.storage,
            server_version,
            Some(payload.supports_custom_priorities),
            Some(payload.supports_parent),
            Some(payload.supports_remote_undo),
        );
        Ok(payload.version)
    }

    fn send_read(
        &self,
        req: ureq::RequestBuilder<ureq::typestate::WithoutBody>,
    ) -> Result<Response<Body>, BackendError> {
        match self.read_timeout {
            Some(limit) => req.config().timeout_global(Some(limit)).build().call(),
            None => req.call(),
        }
        .map_err(|err| self.server.map_transport_error(err))
    }

    fn fetch_project_config(&self) -> Result<FetchedConfig, BackendError> {
        let cached_etag = self
            .config_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|c| c.etag.clone());
        self.fetch_project_config_with(cached_etag.as_deref(), true, false)
    }

    fn fetch_project_config_with(
        &self,
        if_none_match: Option<&str>,
        allow_retry: bool,
        check_transfer: bool,
    ) -> Result<FetchedConfig, BackendError> {
        let ticket = self.take_config_ticket();
        let url = self.config_endpoint();
        let mut req = self
            .server
            .agent
            .get(&url)
            .query("identity_bound", "true")
            .header("Authorization", self.server.bearer_header());
        if check_transfer {
            req = req.query("check_transfer", "true");
        }
        if let Some(etag) = if_none_match {
            req = req.header("If-None-Match", etag);
        }
        let mut resp = self.send_read(req)?;
        let status = resp.status().as_u16();
        match status {
            304 => {
                let server_version = read_server_version(&resp);
                if let Some(expected) = if_none_match {
                    let mut cache = self.config_cache.write().unwrap_or_else(|e| e.into_inner());
                    if let Some(cached) = cache.as_mut()
                        && cached.etag == expected
                    {
                        cached.server_version = server_version;
                        return Ok(FetchedConfig {
                            toml: cached.toml.clone(),
                            version: cached.version,
                            config: cached.config.clone(),
                            supports_transfer: None,
                            supports_custom_priorities: cached.supports_custom_priorities,
                            supports_parent: cached.supports_parent,
                            supports_remote_undo: cached.supports_remote_undo,
                        });
                    }
                }
                if allow_retry {
                    return self.fetch_project_config_with(None, false, check_transfer);
                }
                Err(BackendError::Io(
                    "remote server returned 304 without a matching cached config".into(),
                ))
            }
            200..=299 => {
                let server_version = read_server_version(&resp);
                let etag = response_etag(&resp);
                let payload: ProjectConfigResponse = self.server.read_json(resp)?;
                self.checks_operations
                    .store(payload.checks_operations, Ordering::Relaxed);
                let cfg = self.parse_config(&payload.config_toml)?;
                self.store_cached_config(
                    ticket,
                    payload.version,
                    etag.unwrap_or_else(|| format!("\"{}\"", payload.version)),
                    payload.config_toml.clone(),
                    cfg.clone(),
                    payload.storage,
                    server_version,
                    Some(payload.supports_custom_priorities),
                    Some(payload.supports_parent),
                    Some(payload.supports_remote_undo),
                );
                Ok(FetchedConfig {
                    toml: payload.config_toml,
                    version: payload.version,
                    config: cfg,
                    supports_transfer: Some(payload.supports_transfer),
                    supports_custom_priorities: Some(payload.supports_custom_priorities),
                    supports_parent: Some(payload.supports_parent),
                    supports_remote_undo: Some(payload.supports_remote_undo),
                })
            }
            _ => {
                let bytes = read_error_body(&mut resp);
                Err(self.classify_error_status(status, &bytes, true))
            }
        }
    }

    fn project_url(&self) -> String {
        format!("{}/v1/projects/{}", self.server.base_url, self.project_id)
    }

    fn config_endpoint(&self) -> String {
        format!("{}/config", self.project_url())
    }

    fn task_url(&self, uid: &TaskUid) -> String {
        format!("{}/tasks/{}", self.project_url(), uid.as_str())
    }

    fn take_config_ticket(&self) -> u64 {
        self.config_ticket.fetch_add(1, Ordering::AcqRel) + 1
    }

    #[allow(clippy::too_many_arguments)]
    fn store_cached_config(
        &self,
        ticket: u64,
        version: i64,
        etag: String,
        toml: String,
        config: ProjectConfig,
        storage: Option<StorageKind>,
        server_version: Option<String>,
        supports_custom_priorities: Option<bool>,
        supports_parent: Option<bool>,
        supports_remote_undo: Option<bool>,
    ) {
        let mut cache = self.config_cache.write().unwrap_or_else(|e| e.into_inner());
        if cache
            .as_ref()
            .is_some_and(|existing| ticket < existing.ticket)
        {
            return;
        }
        *cache = Some(CachedConfig {
            ticket,
            version,
            etag,
            toml,
            config,
            storage,
            server_version,
            supports_custom_priorities,
            supports_parent,
            supports_remote_undo,
        });
    }

    fn clear_cached_config(&self) {
        *self.config_cache.write().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn cached_config_and_support(&self) -> Result<(ProjectConfig, bool, bool), BackendError> {
        if let Some(cached) = self
            .config_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            && let (Some(supported_prio), Some(supported_parent)) =
                (cached.supports_custom_priorities, cached.supports_parent)
        {
            return Ok((cached.config.clone(), supported_prio, supported_parent));
        }
        let fetched = self.fetch_project_config_with(None, false, false)?;
        Ok((
            fetched.config,
            fetched.supports_custom_priorities.unwrap_or(false),
            fetched.supports_parent.unwrap_or(false),
        ))
    }

    fn parse_config(&self, toml: &str) -> Result<ProjectConfig, BackendError> {
        ProjectConfig::parse(toml).map_err(|err| BackendError::MalformedProjectConfig {
            path: self.config_endpoint(),
            reason: self.server.redact(&err.to_string()),
        })
    }

    fn get_response_with_timeout(
        &self,
        uid: TaskUid,
        timeout: Option<Duration>,
    ) -> Result<Option<(Task, bool)>, BackendError> {
        let url = self.task_url(&uid);
        let req = self
            .server
            .agent
            .get(&url)
            .header("Authorization", self.server.bearer_header());
        let mut resp = match timeout {
            Some(limit) => req.config().timeout_global(Some(limit)).build().call(),
            None => req.call(),
        }
        .map_err(|err| self.server.map_transport_error(err))?;

        let status = resp.status().as_u16();
        if status == 404 {
            let bytes = read_error_body(&mut resp);
            if let Ok(err) = serde_json::from_slice::<ErrorResponse>(&bytes)
                && err.code == ErrorCode::NotFound
            {
                return Ok(None);
            }
            if self.queued_errors {
                return Err(self.classify_error_status(status, &bytes, false));
            }
            return Err(BackendError::NotFound);
        }
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.classify_error_status(status, &bytes, false));
        }

        let payload: GetTaskResponse = self.server.read_json(resp)?;
        let path = payload.task.uid.clone();
        let priority_undeclared = payload.priority_undeclared;
        let task = Task::try_from(payload.task).map_err(|reason| BackendError::Malformed {
            path,
            reason: self.server.redact(&reason),
        })?;
        Ok(Some((task, priority_undeclared)))
    }

    fn get_with_timeout(
        &self,
        uid: TaskUid,
        timeout: Option<Duration>,
    ) -> Result<Option<Task>, BackendError> {
        Ok(self
            .get_response_with_timeout(uid, timeout)?
            .map(|(t, _)| t))
    }

    fn confirm_put(&self, sent: &Task, allow_reallocated_key: bool) -> Option<Revision> {
        match self.get_with_timeout(sent.uid.clone(), Some(CONFIRM_TIMEOUT)) {
            Ok(Some(got))
                if if allow_reallocated_key {
                    tasks_match_ignoring_key(sent, &got)
                } else {
                    tasks_match(sent, &got)
                } =>
            {
                Some(revision(&got))
            }
            _ => None,
        }
    }

    fn confirm_delete(&self, uid: &TaskUid) -> bool {
        matches!(
            self.get_with_timeout(uid.clone(), Some(CONFIRM_TIMEOUT)),
            Ok(None)
        )
    }

    fn classify_404(&self, body: &[u8]) -> BackendError {
        if self.queued_errors {
            return self.classify_error_status(404, body, false);
        }
        let parsed = serde_json::from_slice::<ErrorResponse>(body).ok();
        match parsed {
            Some(err) if err.code == ErrorCode::NotFound => BackendError::NotFound,
            Some(err) if err.code == ErrorCode::ProjectNotFound => {
                self.clear_cached_config();
                BackendError::ProjectUnavailable(self.server.one_line(&err.message))
            }
            Some(err) => BackendError::ProjectUnavailable(self.server.one_line(&err.message)),
            None => {
                BackendError::ProjectUnavailable(self.server.format_fallback_message(404, body))
            }
        }
    }

    fn classify_error_status(&self, status: u16, body: &[u8], is_config: bool) -> BackendError {
        let parsed = serde_json::from_slice::<ErrorResponse>(body).ok();
        if status == 404
            && parsed
                .as_ref()
                .is_some_and(|err| err.code == ErrorCode::ProjectNotFound)
        {
            self.clear_cached_config();
            if self.queued_errors {
                return BackendError::ProjectNotShared;
            }
        }
        if status == 400 && is_config {
            return BackendError::MalformedProjectConfig {
                path: self.config_endpoint(),
                reason: parsed.map_or_else(
                    || self.server.format_fallback_message(status, body),
                    |err| self.server.one_line(&err.message),
                ),
            };
        }
        let error = self.server.error_for_status(status, body);
        if !self.queued_errors {
            return error;
        }
        match (status, error) {
            (503, BackendError::ProjectUnavailable(_))
                if parsed.as_ref().is_some_and(|err| {
                    matches!(
                        err.message.as_str(),
                        "the project is busy — try again"
                            | "the client disconnected before the write started"
                    )
                }) =>
            {
                BackendError::ProjectBusy
            }
            (500..=599, BackendError::Unavailable(reason)) => {
                BackendError::ProjectUnavailable(reason)
            }
            (400 | 409 | 413 | 422, BackendError::Io(reason)) => BackendError::Refused(reason),
            (404, BackendError::NotFound)
                if parsed
                    .as_ref()
                    .is_none_or(|err| err.code != ErrorCode::NotFound) =>
            {
                BackendError::Io(self.server.format_fallback_message(status, body))
            }
            (_, error) => error,
        }
    }
}

impl Backend for RemoteBackend {
    fn capabilities(&self) -> cadet_core::SourceCapabilities {
        cadet_core::SourceCapabilities::full()
    }

    fn load_project(&self) -> Result<ProjectConfig, BackendError> {
        Ok(self.fetch_project_config()?.config)
    }

    fn load_project_fresh_for_transfer(&self) -> Result<(ProjectConfig, bool), BackendError> {
        self.load_project_config_fresh()
    }

    fn save_project(&self, cfg: ProjectConfig) -> Result<(), BackendError> {
        self.save_project_toml(&cfg.render_toml(), None)?;
        Ok(())
    }

    fn get(&self, uid: TaskUid) -> Result<Option<Task>, BackendError> {
        self.get_with_timeout(uid, self.read_timeout)
    }

    fn raw_priority(&self, uid: TaskUid) -> Result<Option<Option<String>>, BackendError> {
        Ok(self
            .get_response_with_timeout(uid, self.read_timeout)?
            .map(|(task, undeclared)| (!undeclared).then(|| task.priority.as_str().to_string())))
    }

    fn check_ownership(&self, _uid: TaskUid) -> Result<(), BackendError> {
        Ok(())
    }

    fn unowned_task_uids(&self) -> Result<Vec<TaskUid>, BackendError> {
        let url = format!("{}/unowned", self.project_url());
        let mut resp = self
            .server
            .agent
            .get(&url)
            .header("Authorization", self.server.bearer_header())
            .call()
            .map_err(|err| self.server.map_transport_error(err))?;

        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.classify_error_status(status, &bytes, false));
        }

        let payload: UnownedResponse = self.server.read_json(resp)?;
        payload
            .uids
            .into_iter()
            .map(|raw| {
                TaskUid::parse(&raw).ok_or_else(|| BackendError::Malformed {
                    path: raw,
                    reason: "invalid uid in unowned response".into(),
                })
            })
            .collect()
    }

    fn put(
        &self,
        task: Task,
        expected: Option<Revision>,
        options: PutOptions,
    ) -> Result<Revision, BackendError> {
        let (cfg, supports_custom, supports_parent) = self.cached_config_and_support()?;
        if !supports_custom && !task.priority.is_legacy() {
            return Err(BackendError::Refused(
                UNSUPPORTED_CUSTOM_PRIORITIES_MESSAGE.into(),
            ));
        }
        if !supports_parent && (task.parent.is_some() || options.set.contains("parent")) {
            return Err(BackendError::Refused(UNSUPPORTED_PARENT_MESSAGE.into()));
        }
        let url = self.task_url(&task.uid);
        let is_transfer = options.transfer_from.is_some();
        let dto = if supports_custom {
            TaskDto::from_task(&task, &cfg.priorities)
        } else {
            TaskDto::from_task_legacy(&task)
                .map_err(|_| BackendError::Refused(UNSUPPORTED_CUSTOM_PRIORITIES_MESSAGE.into()))?
        };
        let body = PutTaskRequest {
            task: dto,
            expected_revision: expected.map(|r| r.as_str().to_string()),
            operation: Some(WriteOperationDto::from(options.operation)),
            normalize_due_spelling: options.normalize_due_spelling,
            set: options.set,
            transfer_from: options.transfer_from,
            parent_aware: supports_parent,
            allow_open_sub_tasks: options.allow_open_sub_tasks,
        };
        let mut req = self
            .server
            .agent
            .put(&url)
            .header("Authorization", self.server.bearer_header());
        if let Some(id) = &self.command {
            req = req.header(COMMAND_HEADER, id.as_str());
        }
        let mut resp = match req.send_json(&body) {
            Ok(resp) => resp,
            Err(err) => {
                let uncertain = self.write_may_have_reached_server(&err);
                let mapped = self.server.map_transport_error(err);
                if !uncertain {
                    return Err(self.unsent_write_error(mapped));
                }
                if self.queued_errors {
                    return Err(mapped);
                }
                if let Some(rev) = self.confirm_put(&task, is_transfer) {
                    return Ok(rev);
                }
                return Err(self.uncertain_put(mapped, &task.key));
            }
        };

        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            let mapped = self.classify_error_status(status, &bytes, false);
            if !self.queued_errors && is_uncertain_write_status(status) {
                if let Some(rev) = self.confirm_put(&task, is_transfer) {
                    return Ok(rev);
                }
                if status == 503 && serde_json::from_slice::<ErrorResponse>(&bytes).is_ok() {
                    return Err(mapped);
                }
                return Err(self.uncertain_put(mapped, &task.key));
            }
            return Err(mapped);
        }

        self.note_unrecorded(&resp);
        match self.server.read_json::<PutTaskResponse>(resp) {
            Ok(payload) => Ok(Revision::from_raw(payload.revision)),
            Err(mapped) if !self.queued_errors => {
                if let Some(rev) = self.confirm_put(&task, is_transfer) {
                    return Ok(rev);
                }
                Err(self.uncertain_put(mapped, &task.key))
            }
            Err(mapped) => Err(mapped),
        }
    }

    fn delete(&self, uid: TaskUid, expected: Option<Revision>) -> Result<(), BackendError> {
        self.delete_inner(uid, expected, None)
    }

    fn delete_with_expected_key(
        &self,
        uid: TaskUid,
        expected: Option<Revision>,
        expected_key: Option<TaskKey>,
    ) -> Result<(), BackendError> {
        self.delete_inner(uid, expected, expected_key)
    }

    fn drain_warnings(&self) -> Vec<String> {
        let mut warnings = self.warnings.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *warnings)
    }

    fn last_scan_sub_task_meta(&self) -> cadet_core::ScanSubTaskMeta {
        self.last_scan_meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn adopt(
        &self,
        _path: String,
        _uid: TaskUid,
        _key: TaskKey,
        _now: jiff::Timestamp,
        _possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Task, BackendError> {
        Err(BackendError::Unsupported {
            capability: "adopting task files".into(),
        })
    }

    fn scan(&self, since: Option<Cursor>) -> Result<ChangeSet, BackendError> {
        let url = format!("{}/scan", self.project_url());
        let mut req = self
            .server
            .agent
            .get(&url)
            .header("Authorization", self.server.bearer_header());
        if let Some(cursor) = since
            && let Ok(s) = std::str::from_utf8(&cursor.0)
            && !s.is_empty()
            && !s.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            req = req.query("since", s);
        }

        let mut resp = self.send_read(req)?;
        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.classify_error_status(status, &bytes, false));
        }

        let payload: ScanResponse = self.server.read_json(resp)?;
        match payload {
            ScanResponse::Snapshot {
                complete,
                tasks,
                cursor,
                sub_tasks_incomplete,
                sub_task_projects,
            } => {
                let mut observed = Vec::with_capacity(tasks.len());
                let mut task_map = BTreeMap::new();
                let mut hidden_sub_task_uids = std::collections::BTreeSet::new();
                for dto in tasks {
                    let path = dto.uid.clone();
                    let has_hidden = dto.has_hidden_sub_tasks;
                    let task = Task::try_from(dto).map_err(|reason| BackendError::Malformed {
                        path,
                        reason: self.server.redact(&reason),
                    })?;
                    if has_hidden {
                        hidden_sub_task_uids.insert(task.uid.clone());
                    }
                    let uid_str = task.uid.as_str().to_string();
                    observed.push(Observed {
                        uid: Some(task.uid.clone()),
                        path: uid_str.clone(),
                        revision: revision(&task),
                        unsafe_dependency_target: false,
                        unidentified_dependencies: Vec::new(),
                    });
                    task_map.insert(uid_str, task);
                }
                for raw_id in &sub_task_projects {
                    if validate_project_id(raw_id).is_err() {
                        return Err(BackendError::Malformed {
                            path: raw_id.clone(),
                            reason: "invalid project id in scan sub_task_projects".into(),
                        });
                    }
                }
                *self
                    .last_scan_meta
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = cadet_core::ScanSubTaskMeta {
                    sub_task_projects: sub_task_projects.clone(),
                    hidden_sub_task_uids: hidden_sub_task_uids.clone(),
                    sub_tasks_incomplete,
                };
                Ok(ChangeSet::Snapshot {
                    snapshot: Snapshot {
                        complete,
                        observed,
                        hidden_sub_task_uids,
                        sub_tasks_incomplete,
                        sub_task_projects,
                        ..Default::default()
                    },
                    tasks: task_map,
                    cursor: Some(Cursor(cursor.into_bytes())),
                })
            }
            ScanResponse::Delta {
                upserts,
                deletes,
                cursor,
                sub_tasks_incomplete,
                sub_task_projects,
            } => {
                let mut parsed_upserts = Vec::with_capacity(upserts.len());
                for dto in upserts {
                    let path = dto.uid.clone();
                    let task = Task::try_from(dto).map_err(|reason| BackendError::Malformed {
                        path,
                        reason: self.server.redact(&reason),
                    })?;
                    parsed_upserts.push(task);
                }
                for raw_id in &sub_task_projects {
                    if validate_project_id(raw_id).is_err() {
                        return Err(BackendError::Malformed {
                            path: raw_id.clone(),
                            reason: "invalid project id in scan delta sub_task_projects".into(),
                        });
                    }
                }
                let mut parsed_deletes = Vec::with_capacity(deletes.len());
                for raw in deletes {
                    let uid = TaskUid::parse(&raw).ok_or_else(|| BackendError::Malformed {
                        path: raw,
                        reason: "invalid uid in scan delta deletes".into(),
                    })?;
                    parsed_deletes.push(uid);
                }
                {
                    let mut meta = self
                        .last_scan_meta
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    meta.sub_task_projects = sub_task_projects;
                    meta.sub_tasks_incomplete = sub_tasks_incomplete;
                }
                Ok(ChangeSet::Delta {
                    upserts: parsed_upserts,
                    deletes: parsed_deletes,
                    cursor: Cursor(cursor.into_bytes()),
                })
            }
        }
    }

    fn location_of(&self, _uid: TaskUid) -> Result<Option<String>, BackendError> {
        Ok(None)
    }

    fn allocate_key_number(&self, prefix: String) -> Result<Option<u32>, BackendError> {
        let url = format!("{}/next-key", self.project_url());
        let body = NextKeyRequest { prefix };
        let mut resp = self
            .server
            .agent
            .post(&url)
            .header("Authorization", self.server.bearer_header())
            .send_json(&body)
            .map_err(|err| self.server.map_transport_error(err))?;

        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.classify_error_status(status, &bytes, false));
        }

        let payload: NextKeyResponse = self.server.read_json(resp)?;
        Ok(Some(payload.number))
    }

    fn has_authoritative_snapshots(&self) -> bool {
        true
    }

    fn rechecks_claims(&self) -> bool {
        self.checks_operations.load(Ordering::Relaxed)
    }

    fn supports_custom_priorities(&self) -> Result<bool, BackendError> {
        Ok(self.cached_config_and_support()?.1)
    }

    fn supports_parent(&self) -> Result<bool, BackendError> {
        Ok(self.cached_config_and_support()?.2)
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn lookup_remote_transfer(
        &self,
        key: &TaskKey,
    ) -> Result<Option<RemoteTransferLookup>, BackendError> {
        let raw_key = key.to_string();
        if !cadet_core::is_safe_transfer_key_raw(&raw_key) {
            return Err(BackendError::Refused("invalid task key".into()));
        }
        let encoded_key = encode_path_segment(&raw_key);
        let url = format!("{}/transfers/{encoded_key}", self.project_url());
        let req = self
            .server
            .agent
            .get(&url)
            .header("Authorization", self.server.bearer_header());
        let mut resp = self.send_read(req)?;
        let status = resp.status().as_u16();
        if status == 404 {
            let bytes = read_error_body(&mut resp);
            // Only Cadet's own `not_found` says the key never moved; a proxy's 404 page is not an answer.
            if serde_json::from_slice::<ErrorResponse>(&bytes)
                .is_ok_and(|err| err.code == ErrorCode::NotFound)
            {
                return Ok(None);
            }
            return Err(self.classify_404(&bytes));
        }
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.classify_error_status(status, &bytes, false));
        }
        let payload: TransferLookupResponse = self.server.read_json(resp)?;
        self.parse_transfer_lookup(payload).map(Some)
    }
}

impl RemoteBackend {
    fn delete_inner(
        &self,
        uid: TaskUid,
        expected: Option<Revision>,
        expected_key: Option<TaskKey>,
    ) -> Result<(), BackendError> {
        let url = self.task_url(&uid);
        let mut req = self
            .server
            .agent
            .delete(&url)
            .header("Authorization", self.server.bearer_header());
        if let Some(id) = &self.command {
            req = req.header(COMMAND_HEADER, id.as_str());
        }
        if let Some(rev) = expected {
            req = req
                .query("expected_revision", rev.as_str())
                .query("strict_revision", "true")
                .query("parent_aware", "true");
        }
        let expected_key_str = expected_key.as_ref().map(TaskKey::to_string);
        if let Some(key_str) = expected_key_str.as_deref() {
            req = req.query("expected_key", key_str);
        }

        let mut resp = match req.call() {
            Ok(resp) => resp,
            Err(err) => {
                let uncertain = self.write_may_have_reached_server(&err);
                let mapped = self.server.map_transport_error(err);
                if !uncertain {
                    return Err(self.unsent_write_error(mapped));
                }
                if self.queued_errors {
                    return Err(mapped);
                }
                if self.confirm_delete(&uid) {
                    return Ok(());
                }
                return Err(uncertain_delete_error(mapped));
            }
        };
        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            if status == 404 {
                return Err(self.classify_404(&bytes));
            }
            let mapped = self.classify_error_status(status, &bytes, false);
            if !self.queued_errors && is_uncertain_write_status(status) {
                if self.confirm_delete(&uid) {
                    return Ok(());
                }
                if status == 503 && serde_json::from_slice::<ErrorResponse>(&bytes).is_ok() {
                    return Err(mapped);
                }
                return Err(uncertain_delete_error(mapped));
            }
            return Err(mapped);
        }
        self.note_unrecorded(&resp);
        Ok(())
    }

    fn parse_transfer_lookup(
        &self,
        payload: TransferLookupResponse,
    ) -> Result<RemoteTransferLookup, BackendError> {
        let parse_uid = |raw: &str| {
            TaskUid::parse(raw).ok_or_else(|| BackendError::Malformed {
                path: self.server.redact(raw),
                reason: "invalid uid in transfer lookup response".into(),
            })
        };
        let parse_key = |raw: &str| {
            if !cadet_core::is_safe_transfer_key_raw(raw) {
                return Err(BackendError::Malformed {
                    path: self.server.redact(raw),
                    reason: "invalid key in transfer lookup response".into(),
                });
            }
            TaskKey::parse(raw).ok_or_else(|| BackendError::Malformed {
                path: self.server.redact(raw),
                reason: "invalid key in transfer lookup response".into(),
            })
        };
        let parse_project = |raw: String| -> Result<String, BackendError> {
            validate_project_id(&raw).map_err(|reason| BackendError::Malformed {
                path: self.server.redact(&raw),
                reason: self.server.redact(&reason),
            })?;
            Ok(raw)
        };
        let parse_hops = |hops: Vec<cadet_remote_protocol::TransferHopDto>| {
            hops.into_iter()
                .map(|h| Ok((parse_project(h.project)?, parse_key(&h.key)?)))
                .collect::<Result<Vec<_>, BackendError>>()
        };
        let mapped = match payload {
            TransferLookupResponse::Live {
                uid,
                from_key,
                project,
                key,
                task,
                hops,
            } => {
                let path = self.server.redact(&task.uid);
                let parsed_task =
                    Task::try_from(*task).map_err(|reason| BackendError::Malformed {
                        path,
                        reason: self.server.redact(&reason),
                    })?;
                RemoteTransferLookup::Live {
                    uid: parse_uid(&uid)?,
                    from_key: parse_key(&from_key)?,
                    project: parse_project(project)?,
                    key: parse_key(&key)?,
                    task: Box::new(parsed_task),
                    hops: parse_hops(hops)?,
                }
            }
            TransferLookupResponse::Hidden { uid, from_key } => RemoteTransferLookup::Hidden {
                uid: parse_uid(&uid)?,
                from_key: parse_key(&from_key)?,
            },
            TransferLookupResponse::Deleted {
                uid,
                from_key,
                project,
                key,
                hops,
            } => RemoteTransferLookup::Deleted {
                uid: parse_uid(&uid)?,
                from_key: parse_key(&from_key)?,
                project: parse_project(project)?,
                key: parse_key(&key)?,
                hops: parse_hops(hops)?,
            },
            TransferLookupResponse::Unreadable {
                uid,
                from_key,
                project,
                key,
                reason,
                hops,
            } => RemoteTransferLookup::Unreadable {
                uid: parse_uid(&uid)?,
                from_key: parse_key(&from_key)?,
                project: parse_project(project)?,
                key: parse_key(&key)?,
                reason: self.server.one_line(&reason),
                hops: parse_hops(hops)?,
            },
            TransferLookupResponse::RecordedOnly {
                uid,
                from_key,
                project,
                key,
                hops,
            } => RemoteTransferLookup::RecordedOnly {
                uid: parse_uid(&uid)?,
                from_key: parse_key(&from_key)?,
                project: parse_project(project)?,
                key: parse_key(&key)?,
                hops: parse_hops(hops)?,
            },
        };
        Ok(mapped)
    }

    fn remote_undo_status_with_timeout(
        &self,
        command_id: &TaskUid,
        op_id: &str,
        preview_token: &str,
        timeout: Option<Duration>,
    ) -> Result<RemoteUndoStatus, BackendError> {
        validate_undo_token("op_id", op_id).map_err(BackendError::Refused)?;
        validate_undo_token("preview_token", preview_token).map_err(BackendError::Refused)?;
        let url = format!("{}/undo/status", self.project_url());
        let req = self
            .server
            .agent
            .get(&url)
            .header("Authorization", self.server.bearer_header())
            .query("command_id", command_id.as_str())
            .query("op_id", op_id)
            .query("preview_token", preview_token);
        let mut resp = match timeout {
            Some(limit) => req.config().timeout_global(Some(limit)).build().call(),
            None => req.call(),
        }
        .map_err(|err| self.server.map_transport_error(err))?;

        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.classify_undo_error(status, &bytes));
        }

        let payload: RemoteUndoStatusResponse = self.server.read_json(resp)?;
        match payload {
            RemoteUndoStatusResponse::Applied { undo_commit_id } => {
                validate_undo_token("undo_commit_id", &undo_commit_id).map_err(|reason| {
                    BackendError::Malformed {
                        path: format!("{}/undo/status", self.project_url()),
                        reason: self.server.redact(&reason),
                    }
                })?;
                Ok(RemoteUndoStatus::Applied { undo_commit_id })
            }
            RemoteUndoStatusResponse::NotApplied => Ok(RemoteUndoStatus::NotApplied),
        }
    }

    fn reconcile_uncertain_undo(
        &self,
        preview: &RemoteUndoPreview,
        mapped: BackendError,
        fall_back_to_mapped: bool,
    ) -> Result<RemoteUndoOutcome, BackendError> {
        match self.remote_undo_status_with_timeout(
            &preview.command_id,
            &preview.op_id,
            &preview.preview_token,
            Some(CONFIRM_TIMEOUT),
        ) {
            Ok(RemoteUndoStatus::Applied { undo_commit_id }) => Ok(RemoteUndoOutcome {
                actor_id: preview.actor_id.clone(),
                command_id: preview.command_id.clone(),
                op_id: preview.op_id.clone(),
                undo_commit_id,
                preview_token: preview.preview_token.clone(),
                at: preview.at,
                changes: preview.changes.clone(),
                keys: preview.keys.clone(),
                tasks: preview.tasks.clone(),
                confirmed_after_lost_reply: true,
            }),
            Ok(RemoteUndoStatus::NotApplied) => Err(mapped),
            Err(status_err)
                if fall_back_to_mapped && !matches!(status_err, BackendError::Refused(_)) =>
            {
                Err(mapped)
            }
            Err(_) => Err(uncertain_undo_error(mapped)),
        }
    }

    fn classify_undo_error(&self, status: u16, body: &[u8]) -> BackendError {
        if status == 404 {
            let parsed = serde_json::from_slice::<ErrorResponse>(body).ok();
            return match parsed {
                Some(err) if err.code == ErrorCode::NotFound => BackendError::Unsupported {
                    capability: "remote undo — update cadet-server".into(),
                },
                Some(err) if err.code == ErrorCode::ProjectNotFound => {
                    self.clear_cached_config();
                    BackendError::ProjectUnavailable(self.server.one_line(&err.message))
                }
                Some(err) => BackendError::Io(self.server.one_line(&err.message)),
                None => BackendError::Io(self.server.format_fallback_message(404, body)),
            };
        }
        self.classify_error_status(status, body, false)
    }

    fn parse_undo_keys(
        &self,
        path: &str,
        raw_keys: Vec<String>,
    ) -> Result<Vec<TaskKey>, BackendError> {
        raw_keys
            .into_iter()
            .map(|raw| {
                if !cadet_core::is_safe_transfer_key_raw(&raw) {
                    return Err(BackendError::Malformed {
                        path: path.into(),
                        reason: self.server.redact(&format!("invalid task key `{raw}`")),
                    });
                }
                TaskKey::parse(&raw).ok_or_else(|| BackendError::Malformed {
                    path: path.into(),
                    reason: self.server.redact(&format!("invalid task key `{raw}`")),
                })
            })
            .collect()
    }

    fn parse_undo_tasks(
        &self,
        path: &str,
        raw_tasks: Vec<RemoteUndoTaskDto>,
    ) -> Result<Vec<RemoteUndoTask>, BackendError> {
        raw_tasks
            .into_iter()
            .map(|dto| {
                if !cadet_core::is_safe_transfer_key_raw(&dto.key) {
                    return Err(BackendError::Malformed {
                        path: path.into(),
                        reason: self
                            .server
                            .redact(&format!("invalid task key `{}`", dto.key)),
                    });
                }
                let key = TaskKey::parse(&dto.key).ok_or_else(|| BackendError::Malformed {
                    path: path.into(),
                    reason: self
                        .server
                        .redact(&format!("invalid task key `{}`", dto.key)),
                })?;
                let effect = match dto.effect {
                    RemoteUndoEffectDto::Removed => RemoteUndoEffect::Removed,
                    RemoteUndoEffectDto::Restored => RemoteUndoEffect::Restored,
                    RemoteUndoEffectDto::Changed { values, body } => {
                        RemoteUndoEffect::Changed { values, body }
                    }
                };
                Ok(RemoteUndoTask {
                    key,
                    title: dto.title,
                    effect,
                })
            })
            .collect()
    }

    fn parse_remote_undo_preview(
        &self,
        payload: RemoteUndoPreviewResponse,
    ) -> Result<RemoteUndoPreview, BackendError> {
        let path = format!("{}/undo/preview", self.project_url());
        let malformed = |reason: String| BackendError::Malformed {
            path: path.clone(),
            reason: self.server.redact(&reason),
        };
        validate_actor_id(&payload.actor_id).map_err(malformed)?;
        let command_id = TaskUid::parse(&payload.command_id)
            .ok_or_else(|| malformed(format!("invalid command_id `{}`", payload.command_id)))?;
        validate_undo_token("op_id", &payload.op_id).map_err(malformed)?;
        validate_undo_token("preview_token", &payload.preview_token).map_err(malformed)?;
        let at = payload
            .at
            .parse::<jiff::Timestamp>()
            .map_err(|err| malformed(format!("invalid timestamp `{}`: {err}", payload.at)))?;
        let keys = self.parse_undo_keys(&path, payload.keys)?;
        let tasks = self.parse_undo_tasks(&path, payload.tasks)?;
        Ok(RemoteUndoPreview {
            actor_id: payload.actor_id,
            command_id,
            op_id: payload.op_id,
            preview_token: payload.preview_token,
            at,
            changes: payload.changes,
            keys,
            tasks,
        })
    }

    fn parse_remote_undo_outcome(
        &self,
        payload: RemoteUndoExecuteResponse,
        expected: &RemoteUndoPreview,
    ) -> Result<RemoteUndoOutcome, BackendError> {
        let path = format!("{}/undo", self.project_url());
        let malformed = |reason: String| BackendError::Malformed {
            path: path.clone(),
            reason: self.server.redact(&reason),
        };
        validate_actor_id(&payload.actor_id).map_err(malformed)?;
        let command_id = TaskUid::parse(&payload.command_id)
            .ok_or_else(|| malformed(format!("invalid command_id `{}`", payload.command_id)))?;
        validate_undo_token("op_id", &payload.op_id).map_err(malformed)?;
        validate_undo_token("undo_commit_id", &payload.undo_commit_id).map_err(malformed)?;
        validate_undo_token("preview_token", &payload.preview_token).map_err(malformed)?;
        if payload.actor_id != expected.actor_id
            || command_id != expected.command_id
            || payload.op_id != expected.op_id
            || payload.preview_token != expected.preview_token
        {
            return Err(malformed(
                "undo response did not match the requested preview".into(),
            ));
        }
        let at = payload
            .at
            .parse::<jiff::Timestamp>()
            .map_err(|err| malformed(format!("invalid timestamp `{}`: {err}", payload.at)))?;
        let keys = self.parse_undo_keys(&path, payload.keys)?;
        let tasks = self.parse_undo_tasks(&path, payload.tasks)?;
        Ok(RemoteUndoOutcome {
            actor_id: payload.actor_id,
            command_id,
            op_id: payload.op_id,
            undo_commit_id: payload.undo_commit_id,
            preview_token: payload.preview_token,
            at,
            changes: payload.changes,
            keys,
            tasks,
            confirmed_after_lost_reply: false,
        })
    }
}

fn encode_path_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn validate_identity_response(
    resp: &IdentityResponse,
    redact: impl Fn(&str) -> String,
) -> Result<(), BackendError> {
    let malformed = |reason: String| BackendError::Malformed {
        path: "/v1/identity".into(),
        reason: redact(&reason),
    };
    match (resp.kind, resp.id.as_deref()) {
        (ActorKindDto::Shared, None) => Ok(()),
        (ActorKindDto::Shared, Some(_)) => Err(malformed(
            "shared server identity must not include an id".into(),
        )),
        (ActorKindDto::Individual | ActorKindDto::Automated, Some(id)) => {
            validate_actor_id(id).map_err(malformed)
        }
        (ActorKindDto::Individual | ActorKindDto::Automated, None) => {
            Err(malformed("identified server actor is missing an id".into()))
        }
    }
}

fn response_etag(resp: &Response<Body>) -> Option<String> {
    resp.headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

fn read_error_body(resp: &mut Response<Body>) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = resp
        .body_mut()
        .with_config()
        .limit(MAX_ERROR_BODY_BYTES + 1)
        .reader()
        .take(MAX_ERROR_BODY_BYTES)
        .read_to_end(&mut buf);
    buf
}

fn rustls_io_error(err: &std::io::Error) -> Option<&rustls::Error> {
    err.get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
}

fn is_rustls_io_error(err: &std::io::Error) -> bool {
    rustls_io_error(err).is_some()
}

fn is_pre_send_rustls_error(err: &rustls::Error) -> bool {
    matches!(
        err,
        rustls::Error::InvalidCertificate(_)
            | rustls::Error::InvalidCertRevocationList(_)
            | rustls::Error::NoCertificatesPresented
            | rustls::Error::UnsupportedNameType
            | rustls::Error::NoApplicationProtocol
            | rustls::Error::HandshakeNotComplete
            | rustls::Error::InappropriateHandshakeMessage { .. }
            | rustls::Error::FailedToGetCurrentTime
            | rustls::Error::FailedToGetRandomBytes
            | rustls::Error::PeerIncompatible(_)
            | rustls::Error::InvalidEncryptedClientHello(_)
            | rustls::Error::BadMaxFragmentSize
            | rustls::Error::InconsistentKeys(_)
    )
}

fn is_definite_pre_lock_undo_503(status: u16, body: &[u8]) -> bool {
    status == 503
        && serde_json::from_slice::<ErrorResponse>(body).is_ok_and(|err| {
            matches!(
                err.message.as_str(),
                "the project is busy — try again"
                    | "the client disconnected before the write started"
                    | "the project cannot be locked"
                    | "the server's project configuration cannot be read"
                    | "the project's configuration cannot be read"
            )
        })
}

fn is_known_pre_apply_undo_503(status: u16, body: &[u8]) -> bool {
    status == 503
        && serde_json::from_slice::<ErrorResponse>(body).is_ok_and(|err| {
            err.code == ErrorCode::Internal
                && matches!(
                    err.message.as_str(),
                    "git is unavailable on the server"
                        | "the project folder cannot be opened for undo inspection"
                        | "the project's undo history cannot be read"
                        | "the project's store is unavailable"
                        | "transfer state could not be verified for undo"
                        | "prefix migration state could not be verified for undo"
                        | "the project configuration could not be read for undo inspection"
                        | "the project could not be read for undo inspection"
                        | "transfer records could not be read for undo inspection"
                        | "the project index could not be read for undo inspection"
                        | "project dependencies could not be verified for undo"
                        | "project hierarchy could not be inspected for undo"
                        | "project hierarchy lock could not be acquired for undo"
                        | "project hierarchy could not be verified for undo"
                        | "the project index could not be updated for undo"
                )
        })
}

fn is_uncertain_write_status(status: u16) -> bool {
    status == 500 || (502..=504).contains(&status) || (520..=524).contains(&status)
}

fn undo_may_have_reached_server(err: &ureq::Error) -> bool {
    if let ureq::Error::Io(io_err) = err
        && matches!(
            io_err.kind(),
            std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::NetworkUnreachable
                | std::io::ErrorKind::HostUnreachable
                | std::io::ErrorKind::AddrNotAvailable
        )
    {
        return false;
    }
    may_have_reached_server(err)
}

fn may_have_reached_server(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed
        | ureq::Error::ConnectProxyFailed(_)
        | ureq::Error::Http(_)
        | ureq::Error::Tls(_)
        | ureq::Error::Pem(_)
        | ureq::Error::TlsRequired => false,
        ureq::Error::Rustls(rustls_err) => !is_pre_send_rustls_error(rustls_err),
        ureq::Error::Timeout(ureq::Timeout::Connect | ureq::Timeout::Resolve) => false,
        ureq::Error::Io(io_err) => {
            rustls_io_error(io_err).is_none_or(|rustls_err| !is_pre_send_rustls_error(rustls_err))
        }
        ureq::Error::Timeout(_) => true,
        _ => true,
    }
}

fn tasks_match(sent: &Task, got: &Task) -> bool {
    got.key == sent.key && tasks_match_ignoring_key(sent, got)
}

fn tasks_match_ignoring_key(sent: &Task, got: &Task) -> bool {
    if got.uid != sent.uid
        || got.key.prefix != sent.key.prefix
        || got.created != sent.created
        || got.updated != sent.updated
    {
        return false;
    }
    let mut probe = sent.clone();
    probe.key = got.key.clone();
    probe.renumbered_from = got.renumbered_from.clone();
    probe.possible_duplicate_of = got.possible_duplicate_of.clone();
    revision(&probe) == revision(got)
}

fn error_reason(err: BackendError) -> String {
    match err {
        BackendError::Unavailable(msg) | BackendError::WriteUncertain(msg) => msg,
        other => other.to_string(),
    }
}

fn uncertain_put_error(err: BackendError, key: &str) -> BackendError {
    BackendError::WriteUncertain(format!(
        "{}; the change may have been saved — check with `cadet show {key}`",
        error_reason(err)
    ))
}

fn uncertain_delete_error(err: BackendError) -> BackendError {
    BackendError::WriteUncertain(format!(
        "{}; the deletion may have been saved — check with `cadet ls`",
        error_reason(err)
    ))
}

fn uncertain_undo_error(err: BackendError) -> BackendError {
    BackendError::WriteUncertain(format!(
        "{}; the undo may have been applied — check with `cadet ls`",
        error_reason(err)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_rejects_empty_and_whitespace_tokens() {
        for bad in ["", " ", "   ", "tok en", "tok\ten", "tok\nen", " token"] {
            assert!(
                RemoteBackend::new("http://127.0.0.1:8080", "work", bad).is_err(),
                "expected error for token {bad:?}"
            );
        }
    }

    #[test]
    fn transport_errors_classify_tls_separately_from_unavailable() {
        let server = RemoteServer::new("http://127.0.0.1:8080", "secret-tok").unwrap();

        let rustls_err = rustls::Error::InappropriateMessage {
            expect_types: Vec::new(),
            got_type: rustls::ContentType::Alert,
        };
        assert!(matches!(
            server.map_transport_error(ureq::Error::Rustls(rustls_err.clone())),
            BackendError::Io(msg) if msg.contains("TLS error")
        ));

        let wrapped_io = std::io::Error::new(std::io::ErrorKind::InvalidData, rustls_err);
        assert!(matches!(
            server.map_transport_error(ureq::Error::Io(wrapped_io)),
            BackendError::Io(msg) if msg.contains("TLS error")
        ));

        let plain_io = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset");
        assert!(matches!(
            server.map_transport_error(ureq::Error::Io(plain_io)),
            BackendError::Unavailable(_)
        ));
    }

    #[test]
    fn error_for_status_distinguishes_cadet_503_from_proxy_503() {
        let server = RemoteServer::new("http://127.0.0.1:8080", "secret").unwrap();
        let cadet_body = br#"{"code":"internal","message":"6 of 10 task files are missing"}"#;
        assert!(matches!(
            server.error_for_status(503, cadet_body),
            BackendError::ProjectUnavailable(msg) if msg.contains("6 of 10 task files are missing")
        ));

        let proxy_body = b"<html><body>503 Service Unavailable</body></html>";
        assert!(matches!(
            server.error_for_status(503, proxy_body),
            BackendError::Unavailable(_)
        ));
    }

    #[test]
    fn server_messages_keep_their_keys_and_their_error_classification() {
        let backend = RemoteBackend::new("http://127.0.0.1:8080", "work", "secret")
            .unwrap()
            .with_client_messages(|key| format!("desk/{}", key.number));
        let body = br#"{"code":"conflict","message":"WRK-4 refers to WRK-2: secret"}"#;
        let error = backend.classify_error_status(409, body, false);
        assert!(matches!(error, BackendError::Refused(_)));
        assert_eq!(
            error.to_string(),
            "the server says: \"WRK-4 refers to WRK-2: [REDACTED]\""
        );
        let unrenamed = backend.server().project("other").unwrap();
        assert_eq!(
            unrenamed
                .classify_error_status(409, body, false)
                .to_string(),
            "WRK-4 refers to WRK-2: [REDACTED]"
        );
    }

    #[test]
    fn debug_redacts_token() {
        let backend = RemoteBackend::new("http://127.0.0.1:8080", "work", "super-secret").unwrap();
        let dbg = format!("{backend:?}");
        assert!(dbg.contains("http://127.0.0.1:8080"));
        assert!(dbg.contains("work"));
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains("super-secret"));
        let dbg = format!("{:?}", backend.server);
        assert!(dbg.contains("[REDACTED]") && !dbg.contains("super-secret"));
    }

    #[test]
    fn config_cache_does_not_regress_to_older_version() {
        let backend = RemoteBackend::new("http://127.0.0.1:8080", "work", "secret").unwrap();
        let toml_v1 = "[project]\nid = \"work\"\nname = \"V1\"\nprefix = \"WRK\"\n[workflow]\nstates = [\"todo\"]\ninitial = \"todo\"\nterminal = []\n";
        let toml_v2 = "[project]\nid = \"work\"\nname = \"V2\"\nprefix = \"WRK\"\n[workflow]\nstates = [\"todo\"]\ninitial = \"todo\"\nterminal = []\n";
        let cfg_v1 = ProjectConfig::parse(toml_v1).unwrap();
        let cfg_v2 = ProjectConfig::parse(toml_v2).unwrap();

        backend.store_cached_config(
            2,
            2,
            "\"2\"".into(),
            toml_v2.into(),
            cfg_v2,
            Some(StorageKind::Markdown),
            Some("0.1.0+2222222".into()),
            Some(true),
            Some(true),
            Some(true),
        );
        backend.store_cached_config(
            1,
            1,
            "\"1\"".into(),
            toml_v1.into(),
            cfg_v1.clone(),
            Some(StorageKind::Sqlite),
            Some("0.1.0+1111111".into()),
            Some(false),
            Some(false),
            Some(false),
        );

        {
            let guard = backend.config_cache.read().unwrap();
            let cached = guard.as_ref().unwrap();
            assert_eq!(cached.version, 2);
            assert_eq!(cached.toml, toml_v2);
            assert_eq!(cached.config.name, "V2");
            assert_eq!(cached.supports_remote_undo, Some(true));
        }

        backend.store_cached_config(
            3,
            1,
            "\"1\"".into(),
            toml_v1.into(),
            cfg_v1,
            Some(StorageKind::Sqlite),
            Some("0.1.0+1111111".into()),
            Some(false),
            Some(false),
            Some(false),
        );
        let guard = backend.config_cache.read().unwrap();
        let cached = guard.as_ref().unwrap();
        assert_eq!(cached.version, 1);
        assert_eq!(cached.toml, toml_v1);
        assert_eq!(cached.config.name, "V1");
        assert_eq!(cached.supports_remote_undo, Some(false));
    }

    fn sample_task(updated_ms: i64, owner: &str, state: &str) -> Task {
        let mut fields = BTreeMap::new();
        fields.insert("owner".into(), cadet_core::FieldValue::Str(owner.into()));
        Task {
            uid: TaskUid::parse("01M00000000000000000000001").unwrap(),
            key: TaskKey::new("WRK", 1),
            title: "Sample".into(),
            state: state.into(),
            created: jiff::Timestamp::from_millisecond(1_700_000_000_000).unwrap(),
            updated: jiff::Timestamp::from_millisecond(updated_ms).unwrap(),
            due: Some("2026-12-31".into()),
            priority: cadet_core::Priority::Normal,
            tags: vec!["a".into()],
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
            fields,
            body: "body".into(),
        }
    }

    #[test]
    fn tasks_match_requires_all_sent_fields_including_updated() {
        let sent = sample_task(1_700_000_001_000, "alice", "doing");
        assert!(tasks_match(&sent, &sent));

        let older_claim = sample_task(1_700_000_000_500, "alice", "doing");
        assert!(!tasks_match(&sent, &older_claim));

        let other_owner = sample_task(1_700_000_001_000, "bob", "doing");
        assert!(!tasks_match(&sent, &other_owner));

        let mut different_due = sent.clone();
        different_due.due = Some("2027-01-01".into());
        assert!(!tasks_match(&sent, &different_due));
    }

    #[test]
    fn uncertain_errors_do_not_double_prefix_unavailable() {
        let put_err =
            uncertain_put_error(BackendError::Unavailable("timeout: global".into()), "WRK-1");
        assert!(matches!(put_err, BackendError::WriteUncertain(_)));
        assert_eq!(
            put_err.to_string(),
            "backend unavailable: timeout: global; the change may have been saved — check with `cadet show WRK-1`"
        );

        let del_err = uncertain_delete_error(BackendError::Unavailable("timeout: global".into()));
        assert!(matches!(del_err, BackendError::WriteUncertain(_)));
        assert_eq!(
            del_err.to_string(),
            "backend unavailable: timeout: global; the deletion may have been saved — check with `cadet ls`"
        );
    }

    #[test]
    fn may_have_reached_server_distinguishes_pre_send_and_post_send_errors() {
        assert!(!may_have_reached_server(&ureq::Error::ConnectionFailed));
        assert!(!may_have_reached_server(&ureq::Error::HostNotFound));
        assert!(!may_have_reached_server(&ureq::Error::Timeout(
            ureq::Timeout::Connect
        )));
        assert!(!may_have_reached_server(&ureq::Error::Timeout(
            ureq::Timeout::Resolve
        )));
        assert!(may_have_reached_server(&ureq::Error::Timeout(
            ureq::Timeout::Global
        )));
        assert!(may_have_reached_server(&ureq::Error::Timeout(
            ureq::Timeout::RecvResponse
        )));
        assert!(may_have_reached_server(&ureq::Error::Io(
            std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset")
        )));

        let pre_send_cert =
            rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer);
        assert!(!may_have_reached_server(&ureq::Error::Rustls(
            pre_send_cert.clone()
        )));
        assert!(!may_have_reached_server(&ureq::Error::Io(
            std::io::Error::new(std::io::ErrorKind::InvalidData, pre_send_cert)
        )));
        assert!(!may_have_reached_server(&ureq::Error::Io(
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                rustls::Error::NoApplicationProtocol
            )
        )));

        for post_handshake in [
            rustls::Error::DecryptError,
            rustls::Error::PeerSentOversizedRecord,
            rustls::Error::AlertReceived(rustls::AlertDescription::InternalError),
            rustls::Error::InappropriateMessage {
                expect_types: Vec::new(),
                got_type: rustls::ContentType::Alert,
            },
        ] {
            assert!(
                may_have_reached_server(&ureq::Error::Rustls(post_handshake.clone())),
                "expected post-handshake rustls error to be uncertain: {post_handshake:?}"
            );
            let wrapped = std::io::Error::new(std::io::ErrorKind::InvalidData, post_handshake);
            assert!(
                may_have_reached_server(&ureq::Error::Io(wrapped)),
                "expected wrapped post-handshake rustls io error to be uncertain"
            );
        }
    }

    #[test]
    fn proxy_520_to_524_are_classified_as_unavailable_and_uncertain_writes() {
        let server = RemoteServer::new("http://127.0.0.1:8080", "secret").unwrap();
        for status in 520..=524 {
            assert!(
                is_uncertain_write_status(status),
                "expected HTTP {status} to be uncertain on write"
            );
            let body = format!("<html><body>{status} Proxy Error</body></html>");
            assert!(
                matches!(
                    server.error_for_status(status, body.as_bytes()),
                    BackendError::Unavailable(_)
                ),
                "expected HTTP {status} to map to Unavailable"
            );
        }
        for status in [400, 401, 403, 404, 409, 422, 501, 505] {
            assert!(
                !is_uncertain_write_status(status),
                "expected HTTP {status} not to be treated as uncertain write"
            );
        }
    }

    #[test]
    fn encode_path_segment_and_lookup_key_validation() {
        assert_eq!(encode_path_segment("WRK-42"), "WRK-42");
        assert_eq!(encode_path_segment("A?b#c%d e"), "A%3Fb%23c%25d%20e");
        let backend = RemoteBackend::new("http://127.0.0.1:1", "work", "secret-token").unwrap();
        let traversal = TaskKey::new("../other/tasks", 1);
        let err = backend.lookup_remote_transfer(&traversal).unwrap_err();
        assert!(matches!(err, BackendError::Refused(_)), "{err:?}");
        let ctrl = TaskKey::new("WRK\n", 1);
        let err = backend.lookup_remote_transfer(&ctrl).unwrap_err();
        assert!(matches!(err, BackendError::Refused(_)), "{err:?}");
    }

    #[test]
    fn delete_404_distinguishes_task_not_found_from_project_not_found_and_proxy_404() {
        let backend = RemoteBackend::new("http://127.0.0.1:1", "work", "secret-token").unwrap();
        let task_404 = br#"{"code":"not_found","message":"task missing"}"#;
        assert!(matches!(
            backend.classify_404(task_404),
            BackendError::NotFound
        ));

        let proj_404 = br#"{"code":"project_not_found","message":"project work not found"}"#;
        assert!(matches!(
            backend.classify_404(proj_404),
            BackendError::ProjectUnavailable(msg) if msg.contains("project work not found")
        ));

        let proxy_404 = b"<html>404 Not Found</html>";
        assert!(matches!(
            backend.classify_404(proxy_404),
            BackendError::ProjectUnavailable(_)
        ));
    }

    #[test]
    fn parse_transfer_lookup_validates_project_ids_and_redacts_tokens() {
        let token = "super-secret-tok";
        let backend = RemoteBackend::new("http://127.0.0.1:1", "work", token).unwrap();
        let uid = TaskUid::generate();
        let sample = sample_task(1_700_000_001_000, "alice", "todo");

        let bad_proj = TransferLookupResponse::Live {
            uid: uid.as_str().into(),
            from_key: "WRK-1".into(),
            project: "../evil".into(),
            key: "EVL-1".into(),
            task: Box::new(TaskDto::from_task_legacy(&sample).unwrap()),
            hops: Vec::new(),
        };
        assert!(matches!(
            backend.parse_transfer_lookup(bad_proj),
            Err(BackendError::Malformed { .. })
        ));

        let bad_hop = TransferLookupResponse::Deleted {
            uid: uid.as_str().into(),
            from_key: "WRK-1".into(),
            project: "other".into(),
            key: "OTH-1".into(),
            hops: vec![cadet_remote_protocol::TransferHopDto {
                project: "bad/slash".into(),
                key: "BAD-1".into(),
            }],
        };
        assert!(matches!(
            backend.parse_transfer_lookup(bad_hop),
            Err(BackendError::Malformed { .. })
        ));

        let bad_key = TransferLookupResponse::Hidden {
            uid: uid.as_str().into(),
            from_key: "WRK\x1b[31m-1".into(),
        };
        assert!(matches!(
            backend.parse_transfer_lookup(bad_key),
            Err(BackendError::Malformed { .. })
        ));

        let bad_uid = TransferLookupResponse::Hidden {
            uid: format!("not-a-uid-{token}"),
            from_key: "WRK-1".into(),
        };
        let err_str = backend
            .parse_transfer_lookup(bad_uid)
            .unwrap_err()
            .to_string();
        assert!(!err_str.contains(token), "{err_str}");
        assert!(err_str.contains("[REDACTED]"), "{err_str}");

        let unreadable = TransferLookupResponse::Unreadable {
            uid: uid.as_str().into(),
            from_key: "WRK-1".into(),
            project: "other".into(),
            key: "OTH-1".into(),
            reason: format!("line1 {token}\nline2"),
            hops: Vec::new(),
        };
        match backend.parse_transfer_lookup(unreadable).unwrap() {
            RemoteTransferLookup::Unreadable { reason, .. } => {
                assert!(!reason.contains(token), "{reason}");
                assert!(!reason.contains('\n'), "{reason}");
                assert!(reason.contains("[REDACTED]"), "{reason}");
            }
            other => panic!("expected Unreadable, got {other:?}"),
        }
    }

    #[test]
    fn tasks_match_ignoring_key_uses_canonical_equivalence() {
        let mut sent = sample_task(1_700_000_001_000, "alice", "doing");
        let mut got = sent.clone();
        got.key = TaskKey::new("WRK", 99);
        got.renumbered_from = Some(TaskKey::new("WRK", 1));
        assert!(tasks_match_ignoring_key(&sent, &got));

        got.key = TaskKey::new("OTH", 99);
        assert!(!tasks_match_ignoring_key(&sent, &got));

        sent.title = "different".into();
        got.key = TaskKey::new("WRK", 99);
        assert!(!tasks_match_ignoring_key(&sent, &got));
    }
}
