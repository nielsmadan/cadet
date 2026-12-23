use cadet_core::{
    Backend, BackendError, ChangeSet, Cursor, Observed, ProjectConfig, PutOptions, Revision,
    Snapshot, Task, TaskKey, TaskUid, revision,
};
use cadet_remote_protocol::{
    CreateProjectRequest, ErrorCode, ErrorResponse, GetTaskResponse, NextKeyRequest,
    NextKeyResponse, ProjectConfigResponse, ProjectSummaryDto, PutTaskRequest, PutTaskResponse,
    ScanResponse, TaskDto, UnownedResponse, UpdateProjectConfigRequest, validate_project_id,
};
use std::collections::BTreeMap;
use std::fmt;
use std::io::Read;
use std::net::IpAddr;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use ureq::Agent;
use ureq::Body;
use ureq::http::Response;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const GLOBAL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: u64 = 64 * 1024;
const MAX_ERROR_SNIPPET_CHARS: usize = 200;

struct CachedConfig {
    version: i64,
    toml: String,
    config: ProjectConfig,
}

#[derive(Clone)]
pub struct RemoteBackend {
    agent: Agent,
    base_url: String,
    project_id: String,
    token: String,
    config_cache: Arc<RwLock<Option<CachedConfig>>>,
}

impl fmt::Debug for RemoteBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteBackend")
            .field("base_url", &self.base_url)
            .field("project_id", &self.project_id)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

impl RemoteBackend {
    pub fn new(
        base_url: impl AsRef<str>,
        project_id: impl Into<String>,
        token: impl Into<String>,
    ) -> Result<Self, BackendError> {
        let base_url = normalize_base_url(base_url.as_ref()).map_err(BackendError::Io)?;
        let project_id = project_id.into();
        validate_project_id(&project_id).map_err(BackendError::Io)?;
        let token = token.into();
        if token.is_empty() || token.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(BackendError::Io("invalid remote token".into()));
        }

        // rustls 0.23.48+ deprecates ring for lacking PQ KEM; ring avoids aws-lc-rs's cmake/C++ CI dependency.
        #[allow(deprecated)]
        let crypto = Arc::new(rustls::crypto::ring::default_provider());
        let tls_config = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::WebPki)
            .unversioned_rustls_crypto_provider(crypto)
            .build();
        let agent = Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(GLOBAL_TIMEOUT))
            .tls_config(tls_config)
            .build()
            .new_agent();

        Ok(Self {
            agent,
            base_url,
            project_id,
            token,
            config_cache: Arc::new(RwLock::new(None)),
        })
    }

    pub fn project_exists(&self) -> Result<bool, BackendError> {
        let url = self.config_endpoint();
        let mut resp = self
            .agent
            .get(&url)
            .header("Authorization", self.bearer_header())
            .call()
            .map_err(|err| self.map_transport_error(err))?;

        let status = resp.status().as_u16();
        match status {
            200..=299 => {
                let payload: ProjectConfigResponse = self.read_json(resp)?;
                let cfg = self.parse_config(&payload.config_toml)?;
                self.store_cached_config(payload.version, payload.config_toml, cfg);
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
        let url = format!("{}/v1/projects", self.base_url);
        let body = CreateProjectRequest {
            id: self.project_id.clone(),
            config_toml: config_toml.to_string(),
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
            return Err(self.classify_error_status(status, &bytes, true));
        }

        let summary: ProjectSummaryDto = self.read_json(resp)?;
        let cfg = self.parse_config(&summary.config_toml)?;
        self.store_cached_config(summary.config_version, summary.config_toml, cfg);
        Ok(())
    }

    pub fn load_project_toml(&self) -> Result<(String, i64), BackendError> {
        let (toml, version, _) = self.fetch_project_config()?;
        Ok((toml, version))
    }

    pub fn save_project_toml(
        &self,
        config_toml: &str,
        expected_version: Option<i64>,
    ) -> Result<i64, BackendError> {
        let url = self.config_endpoint();
        let body = UpdateProjectConfigRequest {
            config_toml: config_toml.to_string(),
            expected_version,
        };
        let mut resp = self
            .agent
            .put(&url)
            .header("Authorization", self.bearer_header())
            .send_json(&body)
            .map_err(|err| self.map_transport_error(err))?;

        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.classify_error_status(status, &bytes, true));
        }

        let payload: ProjectConfigResponse = self.read_json(resp)?;
        let cfg = self.parse_config(&payload.config_toml)?;
        self.store_cached_config(payload.version, payload.config_toml, cfg);
        Ok(payload.version)
    }

    fn fetch_project_config(&self) -> Result<(String, i64, ProjectConfig), BackendError> {
        let cached_version = self
            .config_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|c| c.version);
        self.fetch_project_config_with(cached_version, true)
    }

    fn fetch_project_config_with(
        &self,
        if_none_match_version: Option<i64>,
        allow_retry: bool,
    ) -> Result<(String, i64, ProjectConfig), BackendError> {
        let url = self.config_endpoint();
        let mut req = self
            .agent
            .get(&url)
            .header("Authorization", self.bearer_header());
        if let Some(version) = if_none_match_version {
            req = req.header("If-None-Match", format!("\"{version}\""));
        }

        let mut resp = req.call().map_err(|err| self.map_transport_error(err))?;
        let status = resp.status().as_u16();
        match status {
            304 => {
                if let Some(expected) = if_none_match_version {
                    let cache = self.config_cache.read().unwrap_or_else(|e| e.into_inner());
                    if let Some(cached) = cache.as_ref()
                        && cached.version == expected
                    {
                        return Ok((cached.toml.clone(), cached.version, cached.config.clone()));
                    }
                }
                if allow_retry {
                    return self.fetch_project_config_with(None, false);
                }
                Err(BackendError::Io(
                    "remote server returned 304 without a matching cached config".into(),
                ))
            }
            200..=299 => {
                let payload: ProjectConfigResponse = self.read_json(resp)?;
                let cfg = self.parse_config(&payload.config_toml)?;
                self.store_cached_config(payload.version, payload.config_toml.clone(), cfg.clone());
                Ok((payload.config_toml, payload.version, cfg))
            }
            _ => {
                let bytes = read_error_body(&mut resp);
                Err(self.classify_error_status(status, &bytes, true))
            }
        }
    }

    fn bearer_header(&self) -> String {
        format!("Bearer {}", self.token)
    }

    fn project_url(&self) -> String {
        format!("{}/v1/projects/{}", self.base_url, self.project_id)
    }

    fn config_endpoint(&self) -> String {
        format!("{}/config", self.project_url())
    }

    fn task_url(&self, uid: &TaskUid) -> String {
        format!("{}/tasks/{}", self.project_url(), uid.as_str())
    }

    fn store_cached_config(&self, version: i64, toml: String, config: ProjectConfig) {
        let mut cache = self.config_cache.write().unwrap_or_else(|e| e.into_inner());
        if cache
            .as_ref()
            .is_some_and(|existing| version < existing.version)
        {
            return;
        }
        *cache = Some(CachedConfig {
            version,
            toml,
            config,
        });
    }

    fn clear_cached_config(&self) {
        *self.config_cache.write().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn parse_config(&self, toml: &str) -> Result<ProjectConfig, BackendError> {
        ProjectConfig::parse(toml).map_err(|err| BackendError::MalformedProjectConfig {
            path: self.config_endpoint(),
            reason: self.redact(&err.to_string()),
        })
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

    fn classify_error_status(&self, status: u16, body: &[u8], is_config: bool) -> BackendError {
        let parsed = serde_json::from_slice::<ErrorResponse>(body).ok();
        let message = match &parsed {
            Some(err) => self.redact(&err.message),
            None => self.format_fallback_message(status, body),
        };
        let code = parsed.map(|err| err.code);

        if status == 404 && code == Some(ErrorCode::ProjectNotFound) {
            self.clear_cached_config();
        }

        match status {
            304 => BackendError::Io("unexpected HTTP 304 Not Modified from remote server".into()),
            300..=399 => BackendError::Io(format!(
                "unexpected redirect from remote server (HTTP {status})"
            )),
            400 if is_config => BackendError::MalformedProjectConfig {
                path: self.config_endpoint(),
                reason: message,
            },
            401 | 403 => BackendError::Io("authentication failed — check your remote token".into()),
            404 => BackendError::NotFound,
            409 if code == Some(ErrorCode::RevisionMismatch) => BackendError::RevisionMismatch,
            409 if code == Some(ErrorCode::KeySpaceExhausted) => BackendError::KeySpaceExhausted,
            422 if code == Some(ErrorCode::UnsafeOwnership) => {
                BackendError::UnsafeOwnership(message)
            }
            502..=504 => BackendError::Unavailable(message),
            _ => BackendError::Io(message),
        }
    }

    fn format_fallback_message(&self, status: u16, body: &[u8]) -> String {
        let text = String::from_utf8_lossy(body);
        let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let redacted = self.redact(&compact);
        if redacted.is_empty() {
            return format!("HTTP {status}");
        }
        let truncated: String = redacted.chars().take(MAX_ERROR_SNIPPET_CHARS).collect();
        format!("HTTP {status}: {truncated}")
    }

    fn redact(&self, msg: &str) -> String {
        if self.token.is_empty() {
            msg.to_string()
        } else {
            msg.replace(&self.token, "[REDACTED]")
        }
    }
}

impl Backend for RemoteBackend {
    fn load_project(&self) -> Result<ProjectConfig, BackendError> {
        let (_, _, cfg) = self.fetch_project_config()?;
        Ok(cfg)
    }

    fn save_project(&self, cfg: ProjectConfig) -> Result<(), BackendError> {
        self.save_project_toml(&cfg.render_toml(), None)?;
        Ok(())
    }

    fn get(&self, uid: TaskUid) -> Result<Option<Task>, BackendError> {
        let url = self.task_url(&uid);
        let mut resp = self
            .agent
            .get(&url)
            .header("Authorization", self.bearer_header())
            .call()
            .map_err(|err| self.map_transport_error(err))?;

        let status = resp.status().as_u16();
        if status == 404 {
            let bytes = read_error_body(&mut resp);
            if let Ok(err) = serde_json::from_slice::<ErrorResponse>(&bytes)
                && err.code == ErrorCode::NotFound
            {
                return Ok(None);
            }
            return Err(BackendError::NotFound);
        }
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.classify_error_status(status, &bytes, false));
        }

        let payload: GetTaskResponse = self.read_json(resp)?;
        let path = payload.task.uid.clone();
        let task = Task::try_from(payload.task).map_err(|reason| BackendError::Malformed {
            path,
            reason: self.redact(&reason),
        })?;
        Ok(Some(task))
    }

    fn check_ownership(&self, _uid: TaskUid) -> Result<(), BackendError> {
        Ok(())
    }

    fn unowned_task_uids(&self) -> Result<Vec<TaskUid>, BackendError> {
        let url = format!("{}/unowned", self.project_url());
        let mut resp = self
            .agent
            .get(&url)
            .header("Authorization", self.bearer_header())
            .call()
            .map_err(|err| self.map_transport_error(err))?;

        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.classify_error_status(status, &bytes, false));
        }

        let payload: UnownedResponse = self.read_json(resp)?;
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
        _options: PutOptions,
    ) -> Result<Revision, BackendError> {
        let url = self.task_url(&task.uid);
        let body = PutTaskRequest {
            task: TaskDto::from(&task),
            expected_revision: expected.map(|r| r.as_str().to_string()),
        };
        let mut resp = self
            .agent
            .put(&url)
            .header("Authorization", self.bearer_header())
            .send_json(&body)
            .map_err(|err| self.map_transport_error(err))?;

        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.classify_error_status(status, &bytes, false));
        }

        let payload: PutTaskResponse = self.read_json(resp)?;
        Ok(Revision::from_raw(payload.revision))
    }

    fn delete(&self, uid: TaskUid, expected: Option<Revision>) -> Result<(), BackendError> {
        let url = self.task_url(&uid);
        let mut req = self
            .agent
            .delete(&url)
            .header("Authorization", self.bearer_header());
        if let Some(rev) = expected {
            req = req.query("expected_revision", rev.as_str());
        }

        let mut resp = req.call().map_err(|err| self.map_transport_error(err))?;
        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.classify_error_status(status, &bytes, false));
        }
        Ok(())
    }

    fn adopt(
        &self,
        _path: String,
        _uid: TaskUid,
        _key: TaskKey,
        _now: jiff::Timestamp,
    ) -> Result<Task, BackendError> {
        Err(BackendError::Unsupported {
            capability: "adopting task files".into(),
        })
    }

    fn scan(&self, since: Option<Cursor>) -> Result<ChangeSet, BackendError> {
        let url = format!("{}/scan", self.project_url());
        let mut req = self
            .agent
            .get(&url)
            .header("Authorization", self.bearer_header());
        if let Some(cursor) = since
            && let Ok(s) = std::str::from_utf8(&cursor.0)
            && !s.is_empty()
            && !s.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            req = req.query("since", s);
        }

        let mut resp = req.call().map_err(|err| self.map_transport_error(err))?;
        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.classify_error_status(status, &bytes, false));
        }

        let payload: ScanResponse = self.read_json(resp)?;
        match payload {
            ScanResponse::Snapshot {
                complete,
                tasks,
                cursor,
            } => {
                let mut observed = Vec::with_capacity(tasks.len());
                let mut task_map = BTreeMap::new();
                for dto in tasks {
                    let path = dto.uid.clone();
                    let task = Task::try_from(dto).map_err(|reason| BackendError::Malformed {
                        path,
                        reason: self.redact(&reason),
                    })?;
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
                Ok(ChangeSet::Snapshot {
                    snapshot: Snapshot { complete, observed },
                    tasks: task_map,
                    cursor: Some(Cursor(cursor.into_bytes())),
                })
            }
            ScanResponse::Delta {
                upserts,
                deletes,
                cursor,
            } => {
                let mut parsed_upserts = Vec::with_capacity(upserts.len());
                for dto in upserts {
                    let path = dto.uid.clone();
                    let task = Task::try_from(dto).map_err(|reason| BackendError::Malformed {
                        path,
                        reason: self.redact(&reason),
                    })?;
                    parsed_upserts.push(task);
                }
                let mut parsed_deletes = Vec::with_capacity(deletes.len());
                for raw in deletes {
                    let uid = TaskUid::parse(&raw).ok_or_else(|| BackendError::Malformed {
                        path: raw,
                        reason: "invalid uid in scan delta deletes".into(),
                    })?;
                    parsed_deletes.push(uid);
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
            .agent
            .post(&url)
            .header("Authorization", self.bearer_header())
            .send_json(&body)
            .map_err(|err| self.map_transport_error(err))?;

        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let bytes = read_error_body(&mut resp);
            return Err(self.classify_error_status(status, &bytes, false));
        }

        let payload: NextKeyResponse = self.read_json(resp)?;
        Ok(Some(payload.number))
    }

    fn has_authoritative_snapshots(&self) -> bool {
        true
    }
}

pub fn normalize_base_url(raw: &str) -> Result<String, String> {
    if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("remote URL must not contain whitespace or control characters".into());
    }
    if raw.contains('?') {
        return Err("remote URL must not contain a query string".into());
    }
    if raw.contains('#') {
        return Err("remote URL must not contain a fragment".into());
    }
    if raw.contains('@') {
        return Err("remote URL must not contain userinfo".into());
    }
    if raw.contains('\\') {
        return Err("remote URL must not contain backslashes".into());
    }

    let (scheme_raw, rest) = raw
        .split_once("://")
        .ok_or_else(|| "remote URL must use http:// or https://".to_string())?;
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err("remote URL must use http:// or https://".into());
    }

    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err("remote URL must include a host".into());
    }

    let host_port = if authority.starts_with('[') {
        let close = authority
            .find(']')
            .ok_or_else(|| "remote URL has an unclosed IPv6 host bracket".to_string())?;
        let host = &authority[..=close];
        if host.len() == 2 {
            return Err("remote URL must include a host".into());
        }
        let after = &authority[close + 1..];
        if let Some(port) = after.strip_prefix(':') {
            validate_port(port)?;
            format!("{}:{port}", host.to_ascii_lowercase())
        } else if after.is_empty() {
            host.to_ascii_lowercase()
        } else {
            return Err("remote URL has an invalid authority".into());
        }
    } else {
        if authority.contains('[') || authority.contains(']') {
            return Err("remote URL has invalid brackets in host".into());
        }
        match authority.split_once(':') {
            Some((host, port)) => {
                if host.is_empty() {
                    return Err("remote URL must include a host".into());
                }
                if port.contains(':') {
                    return Err("remote URL IPv6 hosts must be wrapped in brackets".into());
                }
                validate_port(port)?;
                format!("{}:{port}", host.to_ascii_lowercase())
            }
            None => authority.to_ascii_lowercase(),
        }
    };

    let trimmed_path = path.trim_end_matches('/');
    Ok(format!("{scheme}://{host_port}{trimmed_path}"))
}

pub fn is_non_loopback_http(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, right)| right);
    let host = if let Some(inner) = host_port.strip_prefix('[') {
        inner.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return false;
    }
    if host == "localhost" || host == "localhost." || host.ends_with(".localhost") {
        return false;
    }
    !host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn validate_port(port: &str) -> Result<(), String> {
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid port `{port}` in remote URL"));
    }
    let parsed: u16 = port
        .parse()
        .map_err(|_| format!("invalid port `{port}` in remote URL"))?;
    if parsed == 0 {
        return Err("port in remote URL must be greater than 0".into());
    }
    Ok(())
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

fn is_rustls_io_error(err: &std::io::Error) -> bool {
    err.get_ref()
        .is_some_and(|inner| inner.is::<rustls::Error>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_base_url_lowercases_and_trims() {
        assert_eq!(
            normalize_base_url("HTTPS://Example.COM:8443/api///").unwrap(),
            "https://example.com:8443/api"
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:8080/").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            normalize_base_url("http://[2001:DB8::1]:9000/").unwrap(),
            "http://[2001:db8::1]:9000"
        );
        assert_eq!(normalize_base_url("http://[::1]/").unwrap(), "http://[::1]");

        for bad in [
            "",
            "example.com",
            "ftp://example.com",
            "https://",
            "https:///path",
            "https://user:pass@example.com",
            "https://example.com?foo=bar",
            "https://example.com#frag",
            " https://example.com",
            "https://example.com/a b",
            "https://example.com:abc",
            "https://example.com:0",
            "https://example.com:99999",
            "https://example.com:",
            "https://[::1",
            "https://example.com\\foo",
            "http://evil.com\\@localhost",
        ] {
            assert!(
                normalize_base_url(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn non_loopback_http_detection() {
        assert!(is_non_loopback_http("http://example.com"));
        assert!(is_non_loopback_http("http://192.168.1.5:8080"));
        assert!(is_non_loopback_http("http://evil.com\\@localhost"));
        assert!(!is_non_loopback_http("https://example.com"));
        assert!(!is_non_loopback_http("http://127.0.0.1:8080"));
        assert!(!is_non_loopback_http("http://127.0.0.2:8080"));
        assert!(!is_non_loopback_http("http://localhost:8080"));
        assert!(!is_non_loopback_http("http://sub.localhost:8080"));
        assert!(!is_non_loopback_http("http://[::1]:8080"));
        assert!(!is_non_loopback_http("http://[0:0:0:0:0:0:0:1]:8080"));
    }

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
        let backend = RemoteBackend::new("http://127.0.0.1:8080", "work", "secret-tok").unwrap();

        let rustls_err = rustls::Error::InappropriateMessage {
            expect_types: Vec::new(),
            got_type: rustls::ContentType::Alert,
        };
        assert!(matches!(
            backend.map_transport_error(ureq::Error::Rustls(rustls_err.clone())),
            BackendError::Io(msg) if msg.contains("TLS error")
        ));

        let wrapped_io = std::io::Error::new(std::io::ErrorKind::InvalidData, rustls_err);
        assert!(matches!(
            backend.map_transport_error(ureq::Error::Io(wrapped_io)),
            BackendError::Io(msg) if msg.contains("TLS error")
        ));

        let plain_io = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset");
        assert!(matches!(
            backend.map_transport_error(ureq::Error::Io(plain_io)),
            BackendError::Unavailable(_)
        ));
    }

    #[test]
    fn debug_redacts_token() {
        let backend = RemoteBackend::new("http://127.0.0.1:8080", "work", "super-secret").unwrap();
        let dbg = format!("{backend:?}");
        assert!(dbg.contains("http://127.0.0.1:8080"));
        assert!(dbg.contains("work"));
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains("super-secret"));
    }

    #[test]
    fn config_cache_does_not_regress_to_older_version() {
        let backend = RemoteBackend::new("http://127.0.0.1:8080", "work", "secret").unwrap();
        let toml_v1 = "[project]\nid = \"work\"\nname = \"V1\"\nprefix = \"WRK\"\n[workflow]\nstates = [\"todo\"]\ninitial = \"todo\"\nterminal = []\n";
        let toml_v2 = "[project]\nid = \"work\"\nname = \"V2\"\nprefix = \"WRK\"\n[workflow]\nstates = [\"todo\"]\ninitial = \"todo\"\nterminal = []\n";
        let cfg_v1 = ProjectConfig::parse(toml_v1).unwrap();
        let cfg_v2 = ProjectConfig::parse(toml_v2).unwrap();

        backend.store_cached_config(2, toml_v2.into(), cfg_v2);
        backend.store_cached_config(1, toml_v1.into(), cfg_v1);

        let guard = backend.config_cache.read().unwrap();
        let cached = guard.as_ref().unwrap();
        assert_eq!(cached.version, 2);
        assert_eq!(cached.toml, toml_v2);
        assert_eq!(cached.config.name, "V2");
    }
}
