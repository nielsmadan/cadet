use crate::auth::{self, AuthRegistry, AuthenticatedActor};
use crate::storage::{ProjectRecord, ScanResult, Storage, StorageError, WriteIntent, Written};
use axum::body::HttpBody;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Extension, FromRequest, Path, Query, Request, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_LENGTH, ETAG, IF_NONE_MATCH, VARY};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router, middleware};
use cadet_core::{Revision, Task, TaskKey, TaskUid, WriteOperation, revision};
use cadet_remote_protocol::{
    COMMAND_HEADER, CreateProjectRequest, ErrorCode, ErrorResponse, GetTaskResponse,
    HealthResponse, IdentityResponse, NextKeyRequest, NextKeyResponse, ProjectConfigResponse,
    ProjectSummaryDto, PutTaskRequest, PutTaskResponse, ScanResponse, TaskDto,
    TransferLookupResponse, UNRECORDED_HEADER, UnownedResponse, UpdateProjectConfigRequest,
    VERSION_HEADER,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tower_http::trace::TraceLayer;

pub const DEFAULT_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
pub const DEFAULT_BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct AppState {
    pub storage: Arc<dyn Storage>,
    pub auth: AuthRegistry,
    pub max_body_bytes: usize,
    pub body_read_timeout: Duration,
}

impl AppState {
    pub fn new(storage: Arc<dyn Storage>, token: String, max_body_bytes: usize) -> Self {
        Self::with_auth(
            storage,
            AuthRegistry::from_legacy_raw(token),
            max_body_bytes,
        )
    }

    pub fn with_auth(storage: Arc<dyn Storage>, auth: AuthRegistry, max_body_bytes: usize) -> Self {
        Self {
            storage,
            auth,
            max_body_bytes,
            body_read_timeout: DEFAULT_BODY_READ_TIMEOUT,
        }
    }

    pub fn with_body_read_timeout(mut self, timeout: Duration) -> Self {
        self.body_read_timeout = timeout;
        self
    }
}

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: ErrorCode,
    message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    pub fn from_storage(err: StorageError) -> Self {
        match err {
            StorageError::BadRequest(msg) => {
                Self::new(StatusCode::BAD_REQUEST, ErrorCode::BadRequest, msg)
            }
            StorageError::ProjectNotFound(id) => Self::new(
                StatusCode::NOT_FOUND,
                ErrorCode::ProjectNotFound,
                format!("project not found: {id}"),
            ),
            StorageError::NotFound(uid) => Self::new(
                StatusCode::NOT_FOUND,
                ErrorCode::NotFound,
                format!("task not found: {uid}"),
            ),
            StorageError::Conflict(msg) => {
                Self::new(StatusCode::CONFLICT, ErrorCode::Conflict, msg)
            }
            StorageError::KeySpaceExhausted(msg) => {
                Self::new(StatusCode::CONFLICT, ErrorCode::KeySpaceExhausted, msg)
            }
            StorageError::RevisionMismatch => Self::new(
                StatusCode::CONFLICT,
                ErrorCode::RevisionMismatch,
                "revision mismatch",
            ),
            StorageError::UnsafeOwnership(msg) => Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                ErrorCode::UnsafeOwnership,
                msg,
            ),
            StorageError::Unavailable(msg) => {
                Self::new(StatusCode::SERVICE_UNAVAILABLE, ErrorCode::Internal, msg)
            }
            StorageError::Internal(err) => {
                tracing::error!(error = %err, "internal storage error");
                Self::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ErrorCode::Internal,
                    "internal server error",
                )
            }
        }
    }
}

impl From<StorageError> for ApiError {
    fn from(err: StorageError) -> Self {
        Self::from_storage(err)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorResponse {
                code: self.code,
                message: self.message,
            }),
        )
            .into_response()
    }
}

pub struct JsonBody<T>(pub T);

impl<T> FromRequest<AppState> for JsonBody<T>
where
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &AppState) -> Result<Self, Self::Rejection> {
        let limit = state.max_body_bytes;
        if let Some(raw_len) = req.headers().get(CONTENT_LENGTH)
            && let Ok(len_str) = raw_len.to_str()
            && let Ok(len) = len_str.trim().parse::<u64>()
            && len > limit as u64
        {
            return Err(payload_too_large(limit));
        }

        let mut body = req.into_body();
        let mut buf = Vec::new();
        let read_all = async {
            while let Some(frame) =
                std::future::poll_fn(|cx| HttpBody::poll_frame(Pin::new(&mut body), cx)).await
            {
                let frame = frame.map_err(|_| {
                    ApiError::new(
                        StatusCode::BAD_REQUEST,
                        ErrorCode::BadRequest,
                        "failed to read request body",
                    )
                })?;
                if let Ok(chunk) = frame.into_data() {
                    if buf.len().saturating_add(chunk.len()) > limit {
                        return Err(payload_too_large(limit));
                    }
                    buf.extend_from_slice(&chunk);
                }
            }
            Ok(())
        };
        match tokio::time::timeout(state.body_read_timeout, read_all).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(err),
            Err(_) => {
                return Err(ApiError::new(
                    StatusCode::REQUEST_TIMEOUT,
                    ErrorCode::BadRequest,
                    "request body timed out",
                ));
            }
        }

        let value = serde_json::from_slice(&buf).map_err(|err| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
                format!("invalid JSON body: {err}"),
            )
        })?;
        Ok(Self(value))
    }
}

fn payload_too_large(limit: usize) -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        ErrorCode::PayloadTooLarge,
        format!("request body exceeds {limit} bytes"),
    )
}

#[derive(Deserialize)]
struct ConfigQuery {
    #[serde(default)]
    check_transfer: bool,
    #[serde(default)]
    identity_bound: bool,
}

#[derive(Deserialize)]
struct ScanQuery {
    since: Option<String>,
}

#[derive(Deserialize)]
struct DeleteTaskQuery {
    expected_revision: Option<String>,
    expected_key: Option<String>,
    #[serde(default)]
    strict_revision: bool,
    #[serde(default)]
    parent_aware: bool,
}

pub fn build_router(state: AppState) -> Router {
    let v1 = Router::new()
        .route("/identity", get(get_identity))
        .route("/projects", get(list_projects).post(create_project))
        .route(
            "/projects/{project_id}/config",
            get(get_project_config).put(update_project_config),
        )
        .route("/projects/{project_id}/next-key", post(next_key))
        .route("/projects/{project_id}/scan", get(scan))
        .route(
            "/projects/{project_id}/tasks/{uid}",
            get(get_task).put(put_task).delete(delete_task),
        )
        .route(
            "/projects/{project_id}/transfers/{key}",
            get(lookup_transfer),
        )
        .route("/projects/{project_id}/unowned", get(unowned_tasks))
        .fallback(|| async {
            ApiError::new(
                StatusCode::NOT_FOUND,
                ErrorCode::NotFound,
                "route not found",
            )
        })
        .layer(middleware::from_fn(add_server_version_header))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_bearer,
        ));

    Router::new()
        .route("/healthz", get(healthz))
        .nest("/v1", v1)
        // Log only method and path so Authorization headers and query strings never enter spans.
        .layer(TraceLayer::new_for_http().make_span_with(|req: &Request| {
            tracing::info_span!(
                "http_request",
                method = %req.method(),
                path = %req.uri().path(),
            )
        }))
        .with_state(state)
}

async fn healthz(State(state): State<AppState>) -> Result<Json<HealthResponse>, ApiError> {
    if let Err(err) = state.storage.health_check().await {
        tracing::error!(error = %err, "health check failed");
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::Internal,
            "storage unavailable",
        ));
    }
    Ok(Json(HealthResponse {
        status: "ok".into(),
        version: env!("CADET_VERSION").into(),
    }))
}

async fn get_identity(Extension(actor): Extension<AuthenticatedActor>) -> Response {
    let mut response = Json(IdentityResponse {
        id: actor.id().map(str::to_owned),
        kind: actor.kind_dto(),
    })
    .into_response();
    response
        .headers_mut()
        .insert(VARY, HeaderValue::from_static("Authorization"));
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn list_projects(
    State(state): State<AppState>,
) -> Result<Json<Vec<ProjectSummaryDto>>, ApiError> {
    let projects = state.storage.list_projects().await?;
    Ok(Json(projects.into_iter().map(project_summary).collect()))
}

async fn create_project(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<CreateProjectRequest>,
) -> Result<(StatusCode, Json<ProjectSummaryDto>), ApiError> {
    let created = state
        .storage
        .create_project_with_options(body.id, body.config_toml, body.force)
        .await?;
    Ok((StatusCode::CREATED, Json(project_summary(created))))
}

async fn get_project_config(
    State(state): State<AppState>,
    Extension(actor): Extension<AuthenticatedActor>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
    query: Result<Query<ConfigQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|e| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            format!("invalid query parameters: {e}"),
        )
    })?;
    let record = state
        .storage
        .get_project(&project_id)
        .await?
        .ok_or_else(|| ApiError::from_storage(StorageError::ProjectNotFound(project_id.clone())))?;
    if query.check_transfer {
        state.storage.check_transfer_readiness(&project_id).await?;
    }
    let checks_operations = state.storage.checks_operations()
        && (actor == AuthenticatedActor::LegacyShared || query.identity_bound);
    let etag = config_etag(
        record.config_version,
        state.storage.checks_operations(),
        checks_operations,
    );
    if !query.check_transfer && if_none_match_hits(&headers, &etag) {
        return Ok(etag_response(StatusCode::NOT_MODIFIED, &etag, None));
    }
    Ok(etag_response(
        StatusCode::OK,
        &etag,
        Some(ProjectConfigResponse {
            config_toml: record.config_toml,
            version: record.config_version,
            storage: record.storage,
            checks_operations,
            supports_transfer: state.storage.supports_transfer(),
            supports_custom_priorities: state.storage.supports_custom_priorities(),
            supports_parent: state.storage.supports_parent(),
        }),
    ))
}

async fn update_project_config(
    State(state): State<AppState>,
    Extension(actor): Extension<AuthenticatedActor>,
    Path(project_id): Path<String>,
    query: Result<Query<ConfigQuery>, QueryRejection>,
    JsonBody(body): JsonBody<UpdateProjectConfigRequest>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|e| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            format!("invalid query parameters: {e}"),
        )
    })?;
    let record = state
        .storage
        .save_project_config(&project_id, body.config_toml, body.expected_version)
        .await?;
    let checks_operations = state.storage.checks_operations()
        && (actor == AuthenticatedActor::LegacyShared || query.identity_bound);
    let etag = config_etag(
        record.config_version,
        state.storage.checks_operations(),
        checks_operations,
    );
    Ok(etag_response(
        StatusCode::OK,
        &etag,
        Some(ProjectConfigResponse {
            config_toml: record.config_toml,
            version: record.config_version,
            storage: record.storage,
            checks_operations,
            supports_transfer: state.storage.supports_transfer(),
            supports_custom_priorities: state.storage.supports_custom_priorities(),
            supports_parent: state.storage.supports_parent(),
        }),
    ))
}

async fn next_key(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    JsonBody(body): JsonBody<NextKeyRequest>,
) -> Result<Json<NextKeyResponse>, ApiError> {
    let number = state
        .storage
        .allocate_key_number(&project_id, &body.prefix)
        .await?;
    Ok(Json(NextKeyResponse { number }))
}

async fn scan(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    query: Result<Query<ScanQuery>, QueryRejection>,
) -> Result<Json<ScanResponse>, ApiError> {
    let Query(query) = query.map_err(|e| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            format!("invalid query parameters: {e}"),
        )
    })?;
    let since = query.since.as_deref().filter(|s| !s.is_empty());
    let res = state.storage.scan(&project_id, since).await?;
    let body = match res {
        ScanResult::Snapshot {
            complete,
            tasks,
            priorities,
            cursor,
            hidden_sub_task_uids,
            sub_tasks_incomplete,
            sub_task_projects,
        } => ScanResponse::Snapshot {
            complete,
            tasks: tasks
                .iter()
                .map(|t| {
                    TaskDto::from_task(t, &priorities)
                        .with_hidden_sub_tasks(hidden_sub_task_uids.contains(&t.uid))
                })
                .collect(),
            cursor,
            sub_tasks_incomplete,
            sub_task_projects,
        },
        ScanResult::Delta {
            upserts,
            deletes,
            priorities,
            cursor,
            sub_tasks_incomplete,
            sub_task_projects,
        } => ScanResponse::Delta {
            upserts: upserts
                .iter()
                .map(|t| TaskDto::from_task(t, &priorities))
                .collect(),
            deletes: deletes
                .into_iter()
                .map(|u| u.as_str().to_string())
                .collect(),
            cursor,
            sub_tasks_incomplete,
            sub_task_projects,
        },
    };
    Ok(Json(body))
}

async fn get_task(
    State(state): State<AppState>,
    Path((project_id, raw_uid)): Path<(String, String)>,
) -> Result<Json<GetTaskResponse>, ApiError> {
    let uid = parse_uid(&raw_uid)?;
    let got = state
        .storage
        .get_task_with_priorities(&project_id, uid)
        .await?
        .ok_or_else(|| ApiError::from_storage(StorageError::NotFound(raw_uid)))?;
    let rev = revision(&got.task).as_str().to_string();
    Ok(Json(GetTaskResponse {
        task: TaskDto::from_task(&got.task, &got.priorities),
        revision: rev,
        priority_undeclared: got.priority_undeclared,
    }))
}

async fn put_task(
    State(state): State<AppState>,
    Path((project_id, raw_uid)): Path<(String, String)>,
    headers: HeaderMap,
    JsonBody(body): JsonBody<PutTaskRequest>,
) -> Result<(HeaderMap, Json<PutTaskResponse>), ApiError> {
    let path_uid = parse_uid(&raw_uid)?;
    let priority_from_client_name = body.task.priority_name.is_some();
    let task = Task::try_from(body.task)
        .map_err(|msg| ApiError::new(StatusCode::BAD_REQUEST, ErrorCode::BadRequest, msg))?;
    if task.uid != path_uid {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            format!(
                "path uid `{}` does not match body task uid `{}`",
                path_uid.as_str(),
                task.uid.as_str()
            ),
        ));
    }
    if let Some(ref from) = body.transfer_from
        && !cadet_core::is_valid_transfer_from(from)
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            "invalid transfer source label",
        ));
    }
    let expected = body.expected_revision.map(Revision::from_raw);
    let intent = WriteIntent {
        command: command_of(&headers),
        operation: body.operation.map(WriteOperation::from),
        normalize_due_spelling: body.normalize_due_spelling,
        set: body.set,
        transfer_from: body.transfer_from,
        priority_from_client_name,
        parent_aware: body.parent_aware,
        allow_open_sub_tasks: body.allow_open_sub_tasks,
    };
    let (rev, written) = state
        .storage
        .put_task(&project_id, task, expected, intent)
        .await?;
    let answer = PutTaskResponse {
        revision: rev.as_str().to_string(),
        seq: written.seq,
    };
    Ok((headers_for(written), Json(answer)))
}

async fn delete_task(
    State(state): State<AppState>,
    Path((project_id, raw_uid)): Path<(String, String)>,
    headers: HeaderMap,
    query: Result<Query<DeleteTaskQuery>, QueryRejection>,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    let uid = parse_uid(&raw_uid)?;
    let Query(query) = query.map_err(|e| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            format!("invalid query parameters: {e}"),
        )
    })?;
    let expected = query
        .expected_revision
        .filter(|s| !s.trim().is_empty())
        .map(Revision::from_raw);
    let expected_key = match query.expected_key.filter(|s| !s.trim().is_empty()) {
        Some(raw) => {
            if !cadet_core::is_safe_transfer_key_raw(&raw) {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    ErrorCode::BadRequest,
                    "invalid expected_key",
                ));
            }
            let parsed = TaskKey::parse(&raw).ok_or_else(|| {
                ApiError::new(
                    StatusCode::BAD_REQUEST,
                    ErrorCode::BadRequest,
                    format!("invalid expected_key `{raw}`"),
                )
            })?;
            Some(parsed)
        }
        None => None,
    };
    let written = state
        .storage
        .delete_task_with_key(
            &project_id,
            uid,
            expected,
            expected_key,
            query.strict_revision,
            query.parent_aware,
            command_of(&headers),
        )
        .await?;
    Ok((StatusCode::NO_CONTENT, headers_for(written)))
}

async fn unowned_tasks(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
) -> Result<Json<UnownedResponse>, ApiError> {
    let uids = state.storage.unowned_task_uids(&project_id).await?;
    Ok(Json(UnownedResponse {
        uids: uids.into_iter().map(|u| u.as_str().to_string()).collect(),
    }))
}

async fn lookup_transfer(
    State(state): State<AppState>,
    Path((project_id, raw_key)): Path<(String, String)>,
) -> Result<Json<TransferLookupResponse>, ApiError> {
    if !cadet_core::is_safe_transfer_key_raw(&raw_key) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            "invalid task key",
        ));
    }
    let key = TaskKey::parse(&raw_key).ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            format!("invalid task key `{raw_key}`"),
        )
    })?;
    let found = state
        .storage
        .lookup_transfer(&project_id, key.clone())
        .await?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                ErrorCode::NotFound,
                format!("no transfer record for {key}"),
            )
        })?;
    Ok(Json(found))
}

fn project_summary(p: ProjectRecord) -> ProjectSummaryDto {
    ProjectSummaryDto {
        id: p.id,
        config_toml: p.config_toml,
        config_version: p.config_version,
        change_seq: p.change_seq,
        not_shared_reason: p.not_shared_reason,
        storage: p.storage,
    }
}

async fn add_server_version_header(req: Request, next: middleware::Next) -> Response {
    let mut resp = next.run(req).await;
    resp.headers_mut().insert(
        HeaderName::from_static(VERSION_HEADER),
        HeaderValue::from_static(env!("CADET_VERSION")),
    );
    resp
}

fn headers_for(written: Written) -> HeaderMap {
    written
        .unrecorded
        .then(|| {
            (
                HeaderName::from_static(UNRECORDED_HEADER),
                HeaderValue::from_static("1"),
            )
        })
        .into_iter()
        .collect()
}

fn command_of(headers: &HeaderMap) -> Option<TaskUid> {
    TaskUid::parse(headers.get(COMMAND_HEADER)?.to_str().ok()?)
}

fn parse_uid(raw: &str) -> Result<TaskUid, ApiError> {
    TaskUid::parse(raw).ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            format!("invalid uid `{raw}`"),
        )
    })
}

fn if_none_match_hits(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|candidate| {
            let normalized = candidate.strip_prefix("W/").unwrap_or(candidate);
            normalized == "*" || normalized == etag
        })
}

fn config_etag(version: i64, storage_checks_operations: bool, checks_operations: bool) -> String {
    if checks_operations == storage_checks_operations {
        format!("\"{version}\"")
    } else {
        format!("\"{version}:{}\"", u8::from(checks_operations))
    }
}

fn etag_response(status: StatusCode, etag: &str, body: Option<ProjectConfigResponse>) -> Response {
    let mut resp = match body {
        Some(payload) => (status, Json(payload)).into_response(),
        None => status.into_response(),
    };
    if let Ok(val) = HeaderValue::from_str(etag) {
        resp.headers_mut().insert(ETAG, val);
    }
    resp.headers_mut()
        .insert(VARY, HeaderValue::from_static("Authorization"));
    resp
}
